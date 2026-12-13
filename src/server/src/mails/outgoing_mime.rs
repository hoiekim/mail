//! The RFC 5322 message for mail this server delivers itself: what Mailgun
//! builds from the same fields when it sends.

use std::borrow::Cow;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde_json::Value;
use tokio::io::AsyncReadExt;

use super::mailgun::{MailgunAttachment, MailgunMessage};
use super::send::js_string;

/// Base64 lines are cut here (RFC 2045 §6.8).
const BASE64_LINE: usize = 76;
/// The bytes one base64 line encodes.
const BASE64_LINE_BYTES: usize = BASE64_LINE / 4 * 3;
/// How much of an attachment is read at a time: whole lines' worth, so each
/// piece's lines run on from the last.
const ATTACHMENT_PIECE: usize = BASE64_LINE_BYTES * 1024;
/// UTF-8 bytes per encoded word: 52 characters of base64, so that a line
/// with the word and a header's name stays within 78 (RFC 5322 §2.1.1).
const ENCODED_WORD_BYTES: usize = 39;
/// Header text is folded before a word that would take a line past this.
const FOLD_AT: usize = 70;

/// A message as headers and a body, kept apart so the headers can be
/// signed before the message is written out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Composed {
    /// Each header's name and value; a long value carries its own folds.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Composed {
    /// The message as sent: `signature` (a `DKIM-Signature` value) first,
    /// then the headers, an empty line and the body. The body's own buffer
    /// takes the head in front, within the room [`compose`] kept for it, and
    /// SMTP's end of data after: the body is moved, not copied.
    pub fn into_bytes(self, signature: Option<&str>) -> Vec<u8> {
        let mut head = String::new();
        if let Some(signature) = signature {
            head.push_str(&format!("DKIM-Signature: {signature}\r\n"));
        }
        for (name, value) in &self.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let mut out = self.body;
        out.reserve(head.len() + END_OF_DATA);
        out.splice(0..0, head.into_bytes());
        out
    }
}

/// What SMTP adds after the message at most: a line break and `.`.
const END_OF_DATA: usize = b"\r\n.\r\n".len();
/// A `DKIM-Signature` header at most, with a 4096-bit key.
const SIGNATURE_ROOM: usize = 1024;
/// The fixed headers and the MIME framing of the parts at most.
const FRAMING_ROOM: usize = 1024;
/// One attachment's part headers at most, besides its name and type.
const PART_ROOM: usize = 256;

/// What a mailbox in an address list takes besides twice its length: the
/// overhead of its display name's encoded words, its address's brackets
/// and the `,\r\n ` that puts it on a line of its own.
const MAILBOX_ROOM: usize = 32;

/// `value` as [`js_string`] gives it, without a copy when it is a string.
fn as_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        other => Cow::Owned(js_string(other)),
    }
}

/// How long an address list of `entries` comes to at most.
fn mailbox_list_bound<'a>(entries: impl IntoIterator<Item = &'a str>) -> usize {
    entries.into_iter().map(|entry| 2 * entry.len() + MAILBOX_ROOM).sum()
}

/// How long the headers of `message` are at most, signature included.
/// Encoded words, quoting and folding take a field to less than twice its
/// length, and a little more for each word or mailbox.
fn header_bound(message: &MailgunMessage) -> usize {
    let lists = mailbox_list_bound(message.to.iter().map(String::as_str))
        + mailbox_list_bound(message.cc.as_deref().into_iter().flat_map(|cc| cc.split(',')))
        + mailbox_list_bound([message.from.as_str()]);
    let fields = [
        as_text(&message.subject).len(),
        message.in_reply_to.as_deref().map_or(0, str::len),
        message.references.as_deref().map_or(0, str::len),
    ];
    SIGNATURE_ROOM + FRAMING_ROOM + lists + 2 * fields.iter().sum::<usize>()
}

/// How long the body of `message` is at most, from its attachments' sizes
/// on disk; nothing is read.
async fn body_bound(message: &MailgunMessage) -> std::io::Result<usize> {
    let text = message.text.as_deref().map_or(0, str::len);
    let mut bound = FRAMING_ROOM + base64_lines_len(text) + base64_lines_len(as_text(&message.html).len());
    for MailgunAttachment { path, filename, content_type } in &message.attachment {
        let size = usize::try_from(tokio::fs::metadata(path).await?.len()).unwrap_or(usize::MAX);
        bound = bound.saturating_add(PART_ROOM + 3 * filename.len() + content_type.len() + base64_lines_len(size));
    }
    Ok(bound)
}

/// How many bytes `message` comes to at most, written out and signed:
/// what [`compose`] will hold while it is delivered. Only the attachments'
/// sizes are read.
pub async fn written_bound(message: &MailgunMessage) -> std::io::Result<usize> {
    Ok(header_bound(message).saturating_add(body_bound(message).await?).saturating_add(END_OF_DATA))
}

/// Line breaks would end a header early; they become spaces.
fn one_line(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
}

/// `text` folded before the words that would take a line past [`FOLD_AT`],
/// or `None` when a word alone is longer. Unfolding gives `text` back.
fn fold_words(text: &str) -> Option<String> {
    let mut lines = vec![String::new()];
    for (index, word) in text.split(' ').enumerate() {
        if word.len() > FOLD_AT {
            return None;
        }
        let line = lines.last_mut().expect("one line at least");
        if index == 0 {
            line.push_str(word);
        } else if word.is_empty() || line.len() + 1 + word.len() <= FOLD_AT {
            // A line of spaces alone can't be folded onto (RFC 5322 §3.2.2).
            line.push(' ');
            line.push_str(word);
        } else {
            lines.push(format!(" {word}"));
        }
    }
    Some(lines.join("\r\n"))
}

/// `text` as a header value: as it is, folded, when it is printable ASCII,
/// otherwise as RFC 2047 encoded words, each folded onto its own line.
pub fn encode_header_text(text: &str) -> String {
    let text = one_line(text);
    if text.bytes().all(|byte| (0x20..0x7f).contains(&byte)) && !text.contains("=?") {
        if let Some(folded) = fold_words(&text) {
            return folded;
        }
    }
    let mut words = Vec::new();
    let mut chunk = String::new();
    for c in text.chars() {
        if chunk.len() + c.len_utf8() > ENCODED_WORD_BYTES {
            words.push(format!("=?UTF-8?B?{}?=", BASE64.encode(&chunk)));
            chunk.clear();
        }
        chunk.push(c);
    }
    if !chunk.is_empty() {
        words.push(format!("=?UTF-8?B?{}?=", BASE64.encode(&chunk)));
    }
    words.join("\r\n ")
}

/// A display name as a header writes it: encoded when it isn't ASCII,
/// quoted when it holds a character with a meaning in an address.
fn display_name(name: &str) -> String {
    let name = one_line(name).trim().to_string();
    if !name.is_ascii() {
        return encode_header_text(&name);
    }
    if name.chars().any(|c| "()<>[]:;@\\,.\"".contains(c)) {
        return format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    }
    name
}

/// An address as a list holds it, `Name <local@domain>` or `local@domain`:
/// the display name, and the address alone.
pub fn split_mailbox(entry: &str) -> (Option<&str>, &str) {
    let entry = entry.trim();
    match (entry.rfind('<'), entry.ends_with('>')) {
        (Some(open), true) => {
            let name = entry[..open].trim().trim_matches('"').trim();
            (Some(name).filter(|name| !name.is_empty()), entry[open + 1..entry.len() - 1].trim())
        }
        _ => (None, entry),
    }
}

/// A mailbox for an address header.
fn mailbox(entry: &str) -> String {
    match split_mailbox(entry) {
        (Some(name), address) => format!("{} <{}>", display_name(name), one_line(address)),
        (None, address) => one_line(address),
    }
}

/// A list of mailboxes, one per line after the first.
fn mailbox_list<'a>(entries: impl IntoIterator<Item = &'a str>) -> String {
    entries.into_iter().map(mailbox).collect::<Vec<_>>().join(",\r\n ")
}

/// How long `len` bytes are in base64 lines.
fn base64_lines_len(len: usize) -> usize {
    len.div_ceil(BASE64_LINE_BYTES).saturating_mul(2).saturating_add(len.div_ceil(3).saturating_mul(4))
}

/// Appends `bytes` to `out` in base64, in lines of 76 characters, each
/// encoded where it goes.
fn push_base64_lines(out: &mut Vec<u8>, bytes: &[u8]) {
    out.reserve(base64_lines_len(bytes.len()));
    for chunk in bytes.chunks(BASE64_LINE_BYTES) {
        let start = out.len();
        out.resize(start + BASE64_LINE, 0);
        let written = BASE64.encode_slice(chunk, &mut out[start..]).expect("a line has room for its bytes");
        out.truncate(start + written);
        out.extend_from_slice(b"\r\n");
    }
}

/// Appends the file at `path` to `out` in base64 lines, read a piece at a
/// time, so that only its encoding is held.
async fn push_base64_file(out: &mut Vec<u8>, path: &str) -> std::io::Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = usize::try_from(file.metadata().await?.len()).unwrap_or(usize::MAX);
    out.reserve(base64_lines_len(len));
    let mut piece = vec![0; ATTACHMENT_PIECE];
    loop {
        let mut filled = 0;
        while filled < piece.len() {
            match file.read(&mut piece[filled..]).await? {
                0 => break,
                read => filled += read,
            }
        }
        push_base64_lines(out, &piece[..filled]);
        if filled < piece.len() {
            return Ok(());
        }
    }
}

/// A file name for `Content-Disposition`: quoted when it is ASCII, and as
/// an RFC 2231 extended value otherwise.
fn filename_parameter(name: &str) -> String {
    let name = one_line(name);
    if name.is_ascii() {
        return format!("filename=\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    }
    let encoded: String = name
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => (byte as char).to_string(),
            _ => format!("%{byte:02X}"),
        })
        .collect();
    format!("filename*=UTF-8''{encoded}")
}

/// A content type safe to write in a header: the one given when it looks
/// like `type/subtype`, `application/octet-stream` otherwise.
fn safe_content_type(content_type: &str) -> &str {
    let looks_right = content_type.split_once('/').is_some_and(|(kind, sub)| {
        let token = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b));
        token(kind) && token(sub)
    });
    if looks_right {
        content_type
    } else {
        "application/octet-stream"
    }
}

/// Appends the text and HTML of a mail as alternative parts in base64,
/// each encoded where it goes.
fn push_alternatives(out: &mut Vec<u8>, boundary: &str, text: &str, html: &str) {
    for (subtype, content) in [("plain", text), ("html", html)] {
        out.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: text/{subtype}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n")
                .as_bytes(),
        );
        push_base64_lines(out, content.as_bytes());
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
}

/// What composing needs besides the message: its id and date, and the
/// boundary each multipart uses (fixed in tests).
pub struct Framing<'a> {
    pub message_id: &'a str,
    /// An RFC 5322 date, such as `Thu, 01 Jan 2026 00:00:00 +0000`.
    pub date: &'a str,
    pub boundary: &'a str,
}

/// The message: text and HTML as alternatives, and the attachments, read
/// from disk, beside them.
pub async fn compose(message: &MailgunMessage, framing: &Framing<'_>) -> std::io::Result<Composed> {
    let mut headers = vec![("From".to_string(), mailbox(&message.from))];
    if !message.to.is_empty() {
        headers.push(("To".to_string(), mailbox_list(message.to.iter().map(String::as_str))));
    }
    let cc: Vec<&str> = message.cc.as_deref().map(|cc| cc.split(',').filter(|e| !e.trim().is_empty()).collect()).unwrap_or_default();
    if !cc.is_empty() {
        headers.push(("Cc".to_string(), mailbox_list(cc)));
    }
    headers.push(("Subject".to_string(), encode_header_text(&as_text(&message.subject))));
    headers.push(("Date".to_string(), one_line(framing.date)));
    headers.push(("Message-ID".to_string(), one_line(framing.message_id)));
    if let Some(in_reply_to) = message.in_reply_to.as_deref().filter(|id| !id.is_empty()) {
        headers.push(("In-Reply-To".to_string(), one_line(in_reply_to)));
    }
    if let Some(references) = message.references.as_deref().filter(|ids| !ids.trim().is_empty()) {
        let ids: Vec<String> = one_line(references).split_whitespace().map(str::to_string).collect();
        headers.push(("References".to_string(), ids.join("\r\n ")));
    }
    headers.push(("MIME-Version".to_string(), "1.0".to_string()));

    // One buffer, sized once, with room for the head that goes in front
    // of the body when it is written out. Every part is written into it
    // where it goes, the mail's text and HTML included.
    let mut body = Vec::with_capacity(written_bound(message).await?);
    let alternative = format!("{}-alt", framing.boundary);
    let html = as_text(&message.html);
    let text = message.text.as_deref().unwrap_or_default();
    if message.attachment.is_empty() {
        headers.push(("Content-Type".to_string(), format!("multipart/alternative; boundary=\"{alternative}\"")));
        push_alternatives(&mut body, &alternative, text, &html);
        return Ok(Composed { headers, body });
    }

    let mixed = framing.boundary;
    headers.push(("Content-Type".to_string(), format!("multipart/mixed; boundary=\"{mixed}\"")));
    body.extend_from_slice(format!("--{mixed}\r\nContent-Type: multipart/alternative; boundary=\"{alternative}\"\r\n\r\n").as_bytes());
    push_alternatives(&mut body, &alternative, text, &html);
    for MailgunAttachment { path, filename, content_type } in &message.attachment {
        body.extend_from_slice(
            format!(
                "--{mixed}\r\nContent-Type: {}\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; {}\r\n\r\n",
                safe_content_type(content_type),
                filename_parameter(filename),
            )
            .as_bytes(),
        );
        push_base64_file(&mut body, path).await?;
    }
    body.extend_from_slice(format!("--{mixed}--\r\n").as_bytes());
    Ok(Composed { headers, body })
}

#[cfg(test)]
#[path = "outgoing_mime_tests.rs"]
mod tests;
