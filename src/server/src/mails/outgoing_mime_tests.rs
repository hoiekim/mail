use std::path::Path;

use serde_json::json;

use super::*;
use crate::mime::address::{OneOrMany, ParsedAddress};
use crate::mime::parser::{parse_message, ParseOptions, ParsedMessage};

const FRAMING: Framing<'static> =
    Framing { message_id: "<id-1@example.com>", date: "Thu, 01 Jan 2026 00:00:00 +0000", boundary: "=_b" };

fn message() -> MailgunMessage {
    MailgunMessage {
        from: "Zoë Example <zoe@example.com>".into(),
        to: vec!["Bob, Jr. <bob@example.org>".into(), "carol@example.net".into()],
        cc: Some("dave@example.net, ".into()),
        bcc: Some("hidden@example.net".into()),
        subject: json!("Café plans ☕"),
        html: json!("<p>Hello</p>"),
        text: Some("Hello".into()),
        attachment: Vec::new(),
        in_reply_to: Some("<earlier@example.org>".into()),
        references: Some("<first@example.org> <earlier@example.org>".into()),
    }
}

async fn parsed(composed: &Composed, dir: &Path) -> ParsedMessage {
    let bytes = composed.clone().into_bytes(None);
    parse_message(bytes.as_slice(), &ParseOptions { attachment_dir: dir.to_path_buf() }).await.unwrap()
}

fn addresses(list: &OneOrMany<ParsedAddress>) -> Vec<(String, String)> {
    list.as_slice()
        .iter()
        .flat_map(|header| &header.value)
        .map(|entry| (entry.name.clone(), entry.address.clone().unwrap_or_default()))
        .collect()
}

fn decoded_words(value: &str) -> String {
    value
        .split("\r\n ")
        .map(|word| {
            let encoded = word.strip_prefix("=?UTF-8?B?").unwrap().strip_suffix("?=").unwrap();
            String::from_utf8(BASE64.decode(encoded).unwrap()).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn a_message_has_its_headers_in_order_and_no_bcc() {
    let composed = compose(&message(), &FRAMING).await.unwrap();
    let names: Vec<&str> = composed.headers.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(
        names,
        ["From", "To", "Cc", "Subject", "Date", "Message-ID", "In-Reply-To", "References", "MIME-Version", "Content-Type"]
    );
    let value = |name: &str| composed.headers.iter().find(|(header, _)| header == name).unwrap().1.as_str();
    assert_eq!(value("To"), "\"Bob, Jr.\" <bob@example.org>,\r\n carol@example.net");
    assert_eq!(value("Cc"), "dave@example.net");
    assert_eq!(value("References"), "<first@example.org>\r\n <earlier@example.org>");
    assert_eq!(value("Content-Type"), "multipart/alternative; boundary=\"=_b-alt\"");
    assert!(!String::from_utf8(composed.clone().into_bytes(None)).unwrap().contains("hidden@example.net"));
}

#[tokio::test]
async fn a_mail_reader_reads_back_what_was_composed() {
    let dir = tempfile::tempdir().unwrap();
    let message = parsed(&compose(&message(), &FRAMING).await.unwrap(), dir.path()).await;
    assert_eq!(message.subject.as_deref(), Some("Café plans ☕"));
    let from = &message.from.as_ref().unwrap().value[0];
    assert_eq!((from.name.as_str(), from.address.as_deref()), ("Zoë Example", Some("zoe@example.com")));
    assert_eq!(
        addresses(message.to.as_ref().unwrap()),
        [("Bob, Jr.".to_string(), "bob@example.org".to_string()), (String::new(), "carol@example.net".to_string())]
    );
    assert_eq!(addresses(message.cc.as_ref().unwrap()), [(String::new(), "dave@example.net".to_string())]);
    assert!(message.bcc.is_none());
    assert_eq!(message.text.as_deref().map(str::trim_end), Some("Hello"));
    assert_eq!(message.html.as_deref().map(str::trim_end), Some("<p>Hello</p>"));
    assert_eq!(message.in_reply_to.as_deref(), Some("<earlier@example.org>"));
    assert!(message.attachments.is_empty());
}

#[tokio::test]
async fn attachments_ride_beside_the_text_with_their_names_and_safe_types() {
    let dir = tempfile::tempdir().unwrap();
    let (report, notes) = (dir.path().join("report"), dir.path().join("notes"));
    std::fs::write(&report, [0u8, 1, 2, 255].repeat(100)).unwrap();
    std::fs::write(&notes, b"plain notes").unwrap();
    let mut with_files = message();
    with_files.attachment = vec![
        MailgunAttachment {
            path: report.to_string_lossy().into_owned(),
            filename: "résumé.pdf".into(),
            content_type: "application/pdf".into(),
        },
        MailgunAttachment {
            path: notes.to_string_lossy().into_owned(),
            filename: "say \"hi\".txt".into(),
            content_type: "text/plain\r\nX-Evil: 1".into(),
        },
    ];
    let composed = compose(&with_files, &FRAMING).await.unwrap();
    assert_eq!(composed.headers.last().unwrap().1, "multipart/mixed; boundary=\"=_b\"");
    let wire = String::from_utf8(composed.clone().into_bytes(None)).unwrap();
    assert!(wire.contains("filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"));
    assert!(wire.contains("Content-Type: application/octet-stream\r\n"));
    assert!(!wire.contains("X-Evil"));

    let out = tempfile::tempdir().unwrap();
    let message = parsed(&composed, out.path()).await;
    assert_eq!(message.text.as_deref().map(str::trim_end), Some("Hello"));
    let files: Vec<(Option<&str>, Vec<u8>)> =
        message.attachments.iter().map(|file| (file.filename.as_deref(), std::fs::read(&file.path).unwrap())).collect();
    assert_eq!(
        files,
        [(Some("résumé.pdf"), [0u8, 1, 2, 255].repeat(100)), (Some("say \"hi\".txt"), b"plain notes".to_vec())]
    );
    assert_eq!(message.attachments[0].content_type, "application/pdf");
}

#[tokio::test]
async fn a_missing_attachment_fails_the_compose() {
    let mut with_files = message();
    with_files.attachment =
        vec![MailgunAttachment { path: "/nonexistent/file".into(), filename: "a".into(), content_type: "text/plain".into() }];
    assert!(compose(&with_files, &FRAMING).await.is_err());
}

#[test]
fn header_text_is_kept_folded_or_encoded() {
    assert_eq!(encode_header_text("Plain words"), "Plain words");
    // A line break would end the header; each becomes a space.
    assert_eq!(encode_header_text("one\r\ntwo"), "one  two");
    // Text that reads like an encoded word is encoded, so it reads as itself.
    assert_eq!(decoded_words(&encode_header_text("=?x?=")), "=?x?=");

    let long = "word ".repeat(200).trim_end().to_string();
    let folded = encode_header_text(&long);
    assert!(folded.split("\r\n").all(|line| line.len() <= FOLD_AT && !line.trim().is_empty()), "{folded}");
    assert_eq!(folded.replace("\r\n", ""), long);

    // A word too long to fold is encoded instead, and so is any non-ASCII.
    let unbroken = "x".repeat(200);
    assert_eq!(decoded_words(&encode_header_text(&unbroken)), unbroken);
    let accented = "é".repeat(100) + "☕";
    let encoded = encode_header_text(&accented);
    assert!(encoded.split("\r\n ").all(|word| word.len() <= 75), "{encoded}");
    assert_eq!(decoded_words(&encoded), accented);
}

#[test]
fn a_mailbox_splits_into_its_name_and_address() {
    assert_eq!(split_mailbox("Ann <ann@example.com>"), (Some("Ann"), "ann@example.com"));
    assert_eq!(split_mailbox("\"Doe, Ann\" <ann@example.com>"), (Some("Doe, Ann"), "ann@example.com"));
    assert_eq!(split_mailbox(" <ann@example.com> "), (None, "ann@example.com"));
    assert_eq!(split_mailbox(" ann@example.com "), (None, "ann@example.com"));
}

#[test]
fn the_signature_goes_first_and_an_empty_line_ends_the_headers() {
    let composed = Composed { headers: vec![("Subject".into(), "Hi".into())], body: b"body\r\n".to_vec() };
    assert_eq!(composed.clone().into_bytes(Some("v=1; b=x")), b"DKIM-Signature: v=1; b=x\r\nSubject: Hi\r\n\r\nbody\r\n");
    assert_eq!(composed.clone().into_bytes(None), b"Subject: Hi\r\n\r\nbody\r\n");
}

#[test]
fn writing_out_moves_the_body_into_its_room_rather_than_copying_it() {
    let mut body = Vec::with_capacity(1024);
    body.extend_from_slice(b"body\r\n");
    let at = body.as_ptr();
    let written = Composed { headers: vec![("Subject".into(), "Hi".into())], body }.into_bytes(Some("v=1; b=x"));
    assert_eq!(written.as_ptr(), at, "the same buffer");
    assert!(written.capacity() - written.len() >= END_OF_DATA, "room for the end of data");
    // A body with no room to spare gets the head's and the end of data's
    // at once, so ending it doesn't grow it again.
    let tight = Composed { headers: vec![("Subject".into(), "Hi".into())], body: b"body\r\n".to_vec() };
    let written = tight.into_bytes(Some("v=1; b=x"));
    assert!(written.capacity() - written.len() >= END_OF_DATA, "room for the end of data, made with the head's");
}

#[tokio::test]
async fn the_size_bound_holds_the_message_written_out_and_signed_and_is_close() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("report");
    std::fs::write(&file, [7u8; 100_000]).unwrap();
    let mut with_files = message();
    with_files.subject = json!("Ünïcödé ".repeat(40));
    with_files.attachment = vec![MailgunAttachment {
        path: file.to_string_lossy().into_owned(),
        filename: "résumé.pdf".into(),
        content_type: "application/pdf".into(),
    }];
    // Short display names come to several times their length encoded.
    let mut many = message();
    many.to = (0..250).map(|i| format!("é<a{i}@b>")).collect();
    many.cc = Some((0..250).map(|i| format!("é<c{i}@d>")).collect::<Vec<_>>().join(","));
    for message in [message(), with_files, many] {
        let mailboxes = message.to.len() + message.cc.as_deref().map_or(0, |cc| cc.split(',').count()) + 1;
        let bound = written_bound(&message).await.unwrap();
        let composed = compose(&message, &FRAMING).await.unwrap();
        assert!(composed.body.capacity() >= bound, "one buffer, sized once");
        let written = composed.into_bytes(Some(&"x".repeat(SIGNATURE_ROOM - 20))).len() + END_OF_DATA;
        assert!(written <= bound, "{written} > {bound}");
        assert!(bound - written < 8 * 1024 + MAILBOX_ROOM * mailboxes, "{bound} is far above {written}");
    }
}

/// Base64 the plain way: all of it, then cut into lines.
fn base64_whole_then_cut(bytes: &[u8]) -> String {
    let encoded = BASE64.encode(bytes);
    encoded.as_bytes().chunks(BASE64_LINE).map(|line| format!("{}\r\n", std::str::from_utf8(line).unwrap())).collect()
}

#[test]
fn base64_is_written_line_by_line_as_if_cut_from_the_whole() {
    let bytes: Vec<u8> = (0..=255u8).cycle().take(BASE64_LINE_BYTES * 3 + 5).collect();
    for len in [0, 1, 2, 3, BASE64_LINE_BYTES - 1, BASE64_LINE_BYTES, BASE64_LINE_BYTES + 1, bytes.len()] {
        let mut lines = Vec::new();
        push_base64_lines(&mut lines, &bytes[..len]);
        let lines = String::from_utf8(lines).unwrap();
        assert_eq!(lines, base64_whole_then_cut(&bytes[..len]), "{len}");
        assert_eq!(lines.len(), base64_lines_len(len), "{len}");
    }
}

#[tokio::test]
async fn a_file_is_encoded_a_piece_at_a_time_as_if_read_whole() {
    let dir = tempfile::tempdir().unwrap();
    for len in [0, 10, ATTACHMENT_PIECE, ATTACHMENT_PIECE * 2 + 100] {
        let bytes: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
        let path = dir.path().join(format!("file-{len}"));
        std::fs::write(&path, &bytes).unwrap();
        let mut out = b"head\r\n".to_vec();
        push_base64_file(&mut out, path.to_str().unwrap()).await.unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("head\r\n{}", base64_whole_then_cut(&bytes)), "{len}");
    }
}
