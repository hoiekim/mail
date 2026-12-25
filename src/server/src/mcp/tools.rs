//! The connector's tools. All but `send_mail` read: none marks, moves or
//! deletes anything, and reading a mail here leaves it unread. `send_mail`
//! is offered, and runs, only for a connection the user allowed to send
//! ([`Access::ReadSend`]). Each goes through the same functions, and so the
//! same access rules, as the web app's routes: a mail is sent as the app's
//! send route sends it, from a domain the user owns, and kept in Sent.

use serde_json::{json, Map, Value};

use super::scopes::Access;
use crate::domains::{own_address_domains, AddressOnDomains};
use crate::http::routes::mails::headers::unified_addresses;
use crate::http::routes::mails::list_page::{decode_list_cursor, encode_list_cursor};
use crate::http::routes::mails::reader::resolve_mail_reader;
use crate::js;
use crate::mails::accounts::{get_accounts, Account};
use crate::mails::headers::{
    for_each_mail_header, get_mail_header_page, get_unified_mail_header_page, to_mail_header_data, GetMailsOptions,
};
use crate::mails::plain_text::{html_to_plain_text, PlainTextOptions};
use crate::mails::search::search_mail;
use crate::mails::send::{send_mail, MailDataToSend, SendMailError, SendMailOptions};
use crate::mails::text_to_html::plain_text_to_html;
use crate::mails::thread::{get_thread, own_addresses_of};
use crate::models::SignedUser;
use crate::database::repositories::mails::domain_scope::find_viewable_mail;
use crate::database::repositories::mails::{get_mail_by_id, MailModel};
use crate::database::repositories::mails::http::get_mail_headers_by_ids;
use crate::util::is_uuid;

const DEFAULT_LIMIT: u64 = 20;
const MAX_LIMIT: u64 = 50;
const DEFAULT_MAX_LENGTH: u64 = 20_000;
const MAX_MAX_LENGTH: u64 = 100_000;

fn read_only() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

/// The tool a connection allowed to send is offered besides the ones that read.
pub const SEND_MAIL: &str = "send_mail";

/// What a call to `send_mail` is answered with on a connection that may only read.
const READ_ONLY_CONNECTION: &str = "This connection may only read mail: the user allowed reading alone. \
To send, the user removes the connector, adds it again, and picks Read and send on Mail's consent page.";

fn send_definition() -> Value {
    let addresses = |what: &str| {
        json!({
            "anyOf": [{ "type": "string" }, { "type": "array", "items": { "type": "string" } }],
            "description": format!("{what}: bare addresses such as someone@example.com, as a list or one comma-separated string."),
        })
    };
    json!({
        "name": SEND_MAIL,
        "title": "Send mail",
        "description": "Sends a mail as the user, at once: it cannot be called back. It goes out from an address on a domain the user sends from, and a copy is kept in their Sent. Name at least one recipient in to, cc or bcc. Give in_reply_to to send it as a reply in that mail's conversation; recipients and subject are still yours to set. Send only what the user asked to send.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "from": { "type": "string", "description": "The address to send from, on a domain the user sends from, such as the addresses list_accounts lists under sent." },
                "from_name": { "type": "string", "description": "The name shown with the From address, such as Alice Kim, with none of < > @ , ; : \" \\ ( ) [ ] or =?. Omit for none." },
                "to": addresses("Recipients"),
                "cc": addresses("Copied recipients"),
                "bcc": addresses("Hidden recipients"),
                "subject": { "type": "string", "description": "The subject line." },
                "text": { "type": "string", "description": "The body, as plain text. Lines starting with > are shown as quoted." },
                "in_reply_to": { "type": "string", "description": "The id of the mail this one answers, from search_mail, list_mail or get_thread." },
            },
            "required": ["from", "subject", "text"],
        },
        "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": false, "openWorldHint": true },
    })
}

/// What `tools/list` answers: the tools that read, and `send_mail` when the
/// connection may send.
pub fn definitions(access: Access) -> Value {
    let mut tools = read_definitions();
    if access.can_send() {
        if let Value::Array(tools) = &mut tools {
            tools.push(send_definition());
        }
    }
    tools
}

fn read_definitions() -> Value {
    let limit = json!({ "type": "integer", "minimum": 1, "maximum": MAX_LIMIT, "description": format!("At most this many messages (default {DEFAULT_LIMIT}).") });
    let id = json!({ "type": "string", "description": "The mail's id, from search_mail, list_mail or get_thread." });
    json!([
        {
            "name": "search_mail",
            "title": "Search mail",
            "description": "Full-text search over the user's mail (subject, body, sender and recipients), best match first. Spam is included and marked; drafts are not.",
            "inputSchema": {
                "type": "object",
                "properties": { "query": { "type": "string", "description": "Words to search for." }, "limit": limit },
                "required": ["query"],
            },
            "annotations": read_only(),
        },
        {
            "name": "list_mail",
            "title": "List mail",
            "description": "The messages of a folder, newest first, across all of the user's accounts or for one account address. Returns next_cursor while there are more.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "folder": { "type": "string", "enum": ["inbox", "sent", "saved", "spam"], "description": "Which folder (default inbox)." },
                    "account": { "type": "string", "description": "One account address, as list_accounts lists them. Omit for all accounts." },
                    "limit": limit,
                    "cursor": { "type": "string", "description": "next_cursor of the previous page." },
                },
            },
            "annotations": read_only(),
        },
        {
            "name": "read_mail",
            "title": "Read a mail",
            "description": "One message in full: its headers, its text, and the names and sizes of its attachments. Does not mark it read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": id,
                    "max_length": { "type": "integer", "minimum": 1, "maximum": MAX_MAX_LENGTH, "description": format!("Cut the text after this many characters (default {DEFAULT_MAX_LENGTH}).") },
                },
                "required": ["id"],
            },
            "annotations": read_only(),
        },
        {
            "name": "get_thread",
            "title": "Get a conversation",
            "description": "Every message of the conversation a mail belongs to, oldest first, as headers with a snippet. Use read_mail for a message's full text.",
            "inputSchema": { "type": "object", "properties": { "id": id }, "required": ["id"] },
            "annotations": read_only(),
        },
        {
            "name": "list_accounts",
            "title": "List accounts",
            "description": "The addresses the user has received, sent and spam mail for, with message and unread counts, and the domains shared with them.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read_only(),
        },
    ])
}

/// A tool's answer: the value as JSON text, and as structured content.
fn success(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_default();
    json!({ "content": [{ "type": "text", "text": text }], "structuredContent": value, "isError": false })
}

/// A tool's refusal, which the model reads and can correct.
fn failure(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

/// Runs the tool `name`; `None` when there is no such tool.
pub async fn call(user: &SignedUser, access: Access, name: &str, arguments: &Value) -> anyhow::Result<Option<Value>> {
    // Refused before anything else is read, whatever the arguments.
    if name == SEND_MAIL && !access.can_send() {
        return Ok(Some(failure(READ_ONLY_CONNECTION)));
    }
    let empty = Map::new();
    let arguments = match arguments {
        Value::Object(arguments) => arguments,
        Value::Null => &empty,
        _ => return Ok(Some(failure("arguments must be an object."))),
    };
    let result = match name {
        "search_mail" => search(user, arguments).await,
        "list_mail" => list(user, arguments).await,
        "read_mail" => read(user, arguments).await,
        "get_thread" => thread(user, arguments).await,
        "list_accounts" => accounts(user).await,
        SEND_MAIL => send(user, arguments).await,
        _ => return Ok(None),
    };
    Ok(Some(match result? {
        Ok(value) => success(value),
        Err(message) => failure(&message),
    }))
}

type ToolResult = anyhow::Result<Result<Value, String>>;

fn string_argument(arguments: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{key} must be a string.")),
    }
}

fn bounded_argument(arguments: &Map<String, Value>, key: &str, default: u64, max: u64) -> Result<u64, String> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64().or_else(|| value.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0).map(|f| f as u64)) {
            Some(n) if (1..=max).contains(&n) => Ok(n),
            _ => Err(format!("{key} must be a whole number from 1 to {max}.")),
        },
    }
}

/// An address field of a header as one line: its display text, or the
/// addresses it lists.
fn address_text(field: &Value) -> Option<Value> {
    let text = field.get("text").and_then(Value::as_str).filter(|text| !text.is_empty());
    if let Some(text) = text {
        return Some(Value::String(text.to_string()));
    }
    let addresses: Vec<&str> = field
        .get("value")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(|entry| entry.get("address").and_then(Value::as_str)).collect())
        .unwrap_or_default();
    (!addresses.is_empty()).then(|| Value::String(addresses.join(", ")))
}

/// A header row as the model reads it: the fields that say what a message
/// is, without the app's display data.
fn compact_header(header: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for key in ["id", "subject", "date"] {
        if let Some(value) = header.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    for key in ["from", "to", "cc", "bcc"] {
        if let Some(text) = header.get(key).and_then(address_text) {
            out.insert(key.into(), text);
        }
    }
    for key in ["read", "saved", "sent", "spam"] {
        if header.get(key) == Some(&Value::Bool(true)) {
            out.insert(key.into(), Value::Bool(true));
        }
    }
    if let Some(snippet) = header.get("snippet") {
        out.insert("snippet".into(), snippet.clone());
    }
    Value::Object(out)
}

async fn search(user: &SignedUser, arguments: &Map<String, Value>) -> ToolResult {
    let query = match string_argument(arguments, "query") {
        Ok(Some(query)) if !js::trim(&query).is_empty() => query,
        Ok(_) => return Ok(Err("query is required.".into())),
        Err(message) => return Ok(Err(message)),
    };
    let limit = match bounded_argument(arguments, "limit", DEFAULT_LIMIT, MAX_LIMIT) {
        Ok(limit) => limit as usize,
        Err(message) => return Ok(Err(message)),
    };
    let results = search_mail(user, &query).await?;
    let total = results.len();
    let messages: Vec<Value> = results.iter().take(limit).map(compact_header).collect();
    Ok(Ok(json!({ "total": total, "messages": messages })))
}

fn folder_options(folder: &str) -> Option<GetMailsOptions> {
    let (sent, saved, spam) = match folder {
        "inbox" => (false, false, false),
        "sent" => (true, false, false),
        "saved" => (false, true, false),
        "spam" => (false, false, true),
        _ => return None,
    };
    Some(GetMailsOptions { sent, saved, spam, domains: None })
}

async fn list(user: &SignedUser, arguments: &Map<String, Value>) -> ToolResult {
    let parsed = (|| {
        let folder = string_argument(arguments, "folder")?.unwrap_or_else(|| "inbox".into());
        let options = folder_options(&folder).ok_or("folder must be one of inbox, sent, saved or spam.")?;
        let account = string_argument(arguments, "account")?.filter(|account| !js::trim(account).is_empty());
        let limit = bounded_argument(arguments, "limit", DEFAULT_LIMIT, MAX_LIMIT)? as usize;
        let after = match string_argument(arguments, "cursor")?.filter(|cursor| !cursor.is_empty()) {
            None => None,
            Some(cursor) => Some(decode_list_cursor(&cursor).ok_or("cursor is not one list_mail returned.")?),
        };
        Ok::<_, String>((options, account, limit, after))
    })();
    let (mut options, account, limit, after) = match parsed {
        Ok(parsed) => parsed,
        Err(message) => return Ok(Err(message)),
    };

    let mut messages = Vec::new();
    let next = match account {
        Some(account) => {
            let account = js::trim(&account).to_string();
            // The account's domain decides whose rows are read, as in the app.
            let Some(reader) = resolve_mail_reader(user, &account).await? else {
                return Ok(Err("account must be an email address.".into()));
            };
            options.domains = reader.domains.clone();
            let page = get_mail_header_page(&reader.store_id, &account, options, limit, after).await?;
            for_each_mail_header(&reader.store_id, &page.ids, &reader.readers, |header| messages.push(compact_header(&header))).await?;
            page.next
        }
        None => {
            let (accounts, own) = tokio::join!(get_accounts(user), own_address_domains(&user.id));
            let addresses = unified_addresses(accounts?, &options);
            let is_own = AddressOnDomains::new(&own?);
            let page = get_unified_mail_header_page(user, &addresses, &options, limit, after).await?;
            for_each_mail_header(&user.id, &page.ids, &is_own, |header| messages.push(compact_header(&header))).await?;
            page.next
        }
    };
    Ok(Ok(json!({ "messages": messages, "next_cursor": encode_list_cursor(next.as_ref()) })))
}

/// Cuts `text` after `max` characters.
fn truncate(text: &str, max: usize) -> (String, bool) {
    match text.char_indices().nth(max) {
        Some((at, _)) => (text[..at].to_string(), true),
        None => (text.to_string(), false),
    }
}

fn attachment_summary(attachments: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(attachments)) = attachments else {
        return Vec::new();
    };
    attachments
        .iter()
        .map(|attachment| {
            json!({
                "filename": attachment.get("filename").cloned().unwrap_or(Value::Null),
                "contentType": attachment.get("contentType").cloned().unwrap_or(Value::Null),
                "size": attachment.get("size").cloned().unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// The mail `id` names, when the user may read it: their own, or else a mail
/// of a domain they view, from its owner's rows (the reads the app's body
/// route makes). `None` for anything else, an id that is not a UUID included.
async fn find_mail(user: &SignedUser, id: &str) -> anyhow::Result<Option<MailModel>> {
    if !is_uuid(id) {
        return Ok(None);
    }
    if let Some(mail) = get_mail_by_id(&user.id, id).await?.filter(|mail| !mail.expunged) {
        return Ok(Some(mail));
    }
    Ok(match find_viewable_mail(&user.id, id).await? {
        Some(viewable) => get_mail_by_id(&viewable.owner_id, id).await?.filter(|mail| !mail.expunged),
        None => None,
    })
}

async fn read(user: &SignedUser, arguments: &Map<String, Value>) -> ToolResult {
    let id = match string_argument(arguments, "id") {
        Ok(Some(id)) => id,
        Ok(None) => return Ok(Err("id is required.".into())),
        Err(message) => return Ok(Err(message)),
    };
    let max_length = match bounded_argument(arguments, "max_length", DEFAULT_MAX_LENGTH, MAX_MAX_LENGTH) {
        Ok(max) => max as usize,
        Err(message) => return Ok(Err(message)),
    };
    let Some(mail) = find_mail(user, &id).await? else {
        return Ok(Err("No mail has this id.".into()));
    };

    let text = if js::trim(&mail.text).is_empty() {
        match html_to_plain_text(&mail.html, PlainTextOptions { urls: true }) {
            Ok(text) => text,
            Err(error) => error.rendered,
        }
    } else {
        mail.text.clone()
    };
    let (text, truncated) = truncate(&text, max_length);

    let mut out = Map::new();
    out.insert("id".into(), Value::String(mail.mail_id.clone()));
    out.insert("subject".into(), Value::String(mail.subject.clone()));
    out.insert("date".into(), Value::String(mail.date.clone()));
    let mut address = |key: &str, text: &Option<String>, value: &Option<Value>| {
        let field = json!({ "text": text.clone().unwrap_or_default(), "value": value.clone().unwrap_or(Value::Null) });
        if let Some(line) = address_text(&field) {
            out.insert(key.into(), line);
        }
    };
    address("from", &mail.from_text, &mail.from_address);
    address("to", &mail.to_text, &mail.to_address);
    address("cc", &mail.cc_text, &mail.cc_address);
    // As the app's list rows show it, to a domain's viewers too.
    address("bcc", &mail.bcc_text, &mail.bcc_address);
    address("replyTo", &mail.reply_to_text, &mail.reply_to_address);
    for (key, flag) in [("read", mail.read), ("saved", mail.saved), ("sent", mail.sent), ("spam", mail.is_spam)] {
        if flag {
            out.insert(key.into(), Value::Bool(true));
        }
    }
    if !mail.message_id.is_empty() {
        out.insert("messageId".into(), Value::String(mail.message_id.clone()));
    }
    let attachments = attachment_summary(mail.attachments.as_ref());
    if !attachments.is_empty() {
        out.insert("attachments".into(), Value::Array(attachments));
    }
    out.insert("text".into(), Value::String(text));
    if truncated {
        out.insert("truncated".into(), Value::Bool(true));
    }
    Ok(Ok(Value::Object(out)))
}

async fn thread(user: &SignedUser, arguments: &Map<String, Value>) -> ToolResult {
    let id = match string_argument(arguments, "id") {
        Ok(Some(id)) => id,
        Ok(None) => return Ok(Err("id is required.".into())),
        Err(message) => return Ok(Err(message)),
    };
    if !is_uuid(&id) {
        return Ok(Err("No mail has this id.".into()));
    }
    let own = own_addresses_of(&own_address_domains(&user.id).await?);
    let rows = get_thread(user, &id, &own).await?;
    if !rows.is_empty() {
        let messages: Vec<Value> = rows.iter().map(compact_header).collect();
        return Ok(Ok(json!({ "messages": messages })));
    }
    // A mail of a domain the user views is shown on its own, as in the app:
    // its owner's other mail is not theirs to follow.
    if let Some(viewable) = find_viewable_mail(&user.id, &id).await? {
        let readers = AddressOnDomains::new(&viewable.domains);
        let mut messages = Vec::new();
        get_mail_headers_by_ids(&viewable.owner_id, std::slice::from_ref(&id), |batch| {
            messages.extend(batch.iter().map(|row| compact_header(&to_mail_header_data(row, &readers))));
        })
        .await?;
        if !messages.is_empty() {
            return Ok(Ok(json!({ "messages": messages })));
        }
    }
    Ok(Err("No mail has this id.".into()))
}

/// An address list argument as the send route takes it: one comma-separated
/// string. `None` when it is absent or empty.
fn address_list_argument(arguments: &Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    let joined = match arguments.get(key) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(list)) => list.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| item.as_str().ok_or_else(|| format!("{key} must be a string or a list of strings.")))
            .collect::<Result<Vec<_>, _>>()?
            .join(", "),
        Some(_) => return Err(format!("{key} must be a string or a list of strings.")),
    };
    Ok(Some(joined).filter(|list| list.split(',').any(|address| !js::trim(address).is_empty())))
}

/// Characters with a meaning in an address, which a `from_name` may not hold.
const NAME_MARKS: &str = "<>@,;:\"\\()[]";
const NAME_REFUSED: &str = "from_name may not hold < > @ , ; : \" \\ ( ) [ ], =? or a control character.";

/// A `from` address split into its local part and its domain, lower-cased.
fn split_from(from: &str) -> Option<(String, String)> {
    let (local, domain) = js::trim(from).rsplit_once('@')?;
    let domain = domain.to_lowercase();
    (!local.is_empty() && !domain.is_empty()).then(|| (local.to_string(), domain))
}

/// What a `send_mail` call asks to send, checked as far as the tool can
/// before the send route's own checks: who may send from which domain, and
/// what an address may be, are left to them.
struct Outgoing {
    sender: String,
    domain: String,
    from_name: Option<String>,
    to: Option<String>,
    cc: Option<String>,
    bcc: Option<String>,
    subject: String,
    text: String,
    in_reply_to: Option<String>,
}

fn outgoing(arguments: &Map<String, Value>) -> Result<Outgoing, String> {
    let from = string_argument(arguments, "from")?.ok_or("from is required.")?;
    let (sender, domain) = split_from(&from).ok_or("from must be an address, such as you@example.com.")?;
    let from_name = string_argument(arguments, "from_name")?.filter(|name| !js::trim(name).is_empty());
    // The name goes into From as it is written: one holding an address's
    // marks, or an encoded word a mail client decodes into them, could show
    // another mailbox there, one the user doesn't own.
    if from_name.as_deref().is_some_and(|name| name.contains("=?") || name.chars().any(|c| NAME_MARKS.contains(c) || c.is_control())) {
        return Err(NAME_REFUSED.into());
    }
    let to = address_list_argument(arguments, "to")?;
    let cc = address_list_argument(arguments, "cc")?;
    let bcc = address_list_argument(arguments, "bcc")?;
    if to.is_none() && cc.is_none() && bcc.is_none() {
        return Err("to is required: name at least one recipient.".into());
    }
    let subject = string_argument(arguments, "subject")?.filter(|subject| !js::trim(subject).is_empty());
    let subject = subject.ok_or("subject is required.")?;
    let text = string_argument(arguments, "text")?.ok_or("text is required.")?;
    let in_reply_to = string_argument(arguments, "in_reply_to")?.filter(|id| !id.is_empty());
    Ok(Outgoing { sender, domain, from_name, to, cc, bcc, subject, text, in_reply_to })
}

async fn send(user: &SignedUser, arguments: &Map<String, Value>) -> ToolResult {
    let outgoing = match outgoing(arguments) {
        Ok(outgoing) => outgoing,
        Err(message) => return Ok(Err(message)),
    };
    // A reply answers the Message-ID of a mail the user may read; the send
    // threads it under that mail's References, as the app's replies are.
    let in_reply_to = match &outgoing.in_reply_to {
        None => None,
        Some(id) => match find_mail(user, id).await? {
            Some(mail) if !mail.message_id.is_empty() => Some(mail.message_id),
            Some(_) => return Ok(Err("The mail in_reply_to names has no Message-ID to answer.".into())),
            None => return Ok(Err("No mail has the id in_reply_to names.".into())),
        },
    };

    let mut fields = Map::new();
    fields.insert("sender".into(), Value::String(outgoing.sender.clone()));
    fields.insert("senderDomain".into(), Value::String(outgoing.domain.clone()));
    if let Some(name) = &outgoing.from_name {
        fields.insert("senderFullName".into(), Value::String(name.clone()));
    }
    for (key, list) in [("to", &outgoing.to), ("cc", &outgoing.cc), ("bcc", &outgoing.bcc)] {
        if let Some(list) = list {
            fields.insert(key.into(), Value::String(list.clone()));
        }
    }
    fields.insert("subject".into(), Value::String(outgoing.subject.clone()));
    fields.insert("html".into(), Value::String(plain_text_to_html(&outgoing.text)));
    if let Some(message_id) = &in_reply_to {
        fields.insert("inReplyTo".into(), Value::String(message_id.clone()));
    }

    let mut mail = MailDataToSend::from_json(&fields);
    // The plain-text part is what the agent wrote, line breaks and links kept.
    mail.text = Some(outgoing.text.clone());
    match send_mail(user, mail, &[], SendMailOptions::default()).await {
        Ok(_) => {}
        Err(SendMailError::Validation(error)) => return Ok(Err(error.0)),
        Err(SendMailError::Sending(error)) => return Ok(Err(error.0)),
        Err(SendMailError::Internal(error)) => return Err(error),
    }
    crate::logger::info(
        "MCP connector sent a mail",
        json!({ "user_id": user.id, "domain": outgoing.domain, "reply": in_reply_to.is_some() }),
    );
    let mut sent = Map::new();
    sent.insert("sent".into(), Value::Bool(true));
    sent.insert("from".into(), Value::String(format!("{}@{}", outgoing.sender, outgoing.domain)));
    for (key, list) in [("to", outgoing.to), ("cc", outgoing.cc), ("bcc", outgoing.bcc)] {
        if let Some(list) = list {
            sent.insert(key.into(), Value::String(list));
        }
    }
    sent.insert("subject".into(), Value::String(outgoing.subject));
    if let Some(id) = outgoing.in_reply_to {
        sent.insert("in_reply_to".into(), Value::String(id));
    }
    Ok(Ok(Value::Object(sent)))
}

fn account_summary(account: &Account) -> Value {
    json!({ "address": account.key, "messages": account.doc_count, "unread": account.unread_doc_count, "latest": account.updated })
}

async fn accounts(user: &SignedUser) -> ToolResult {
    let accounts = get_accounts(user).await?;
    let list = |accounts: &[Account]| accounts.iter().map(account_summary).collect::<Vec<_>>();
    let shared: Vec<Value> = accounts
        .shared
        .iter()
        .map(|domain| json!({ "domain": domain.domain, "owner": domain.owner, "received": list(&domain.received), "sent": list(&domain.sent) }))
        .collect();
    Ok(Ok(json!({
        "received": list(&accounts.received),
        "sent": list(&accounts.sent),
        "spam": list(&accounts.spam),
        "shared": shared,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_are_compacted_to_what_a_message_is() {
        let header = json!({
            "id": "11111111-1111-1111-1111-111111111111",
            "subject": "Hi",
            "date": "2026-01-01T00:00:00.000Z",
            "from": { "value": [{ "address": "a@x.test", "name": "A" }], "text": "A <a@x.test>" },
            "to": { "value": [{ "address": "b@x.test" }, { "address": "c@x.test" }], "text": "" },
            "read": true,
            "saved": false,
            "sent": false,
            "insight": null,
            "highlight": { "subject": ["<em>Hi</em>"] },
            "snippet": "Hello",
        });
        let compact = compact_header(header.as_object().unwrap());
        assert_eq!(
            compact,
            json!({
                "id": "11111111-1111-1111-1111-111111111111",
                "subject": "Hi",
                "date": "2026-01-01T00:00:00.000Z",
                "from": "A <a@x.test>",
                "to": "b@x.test, c@x.test",
                "read": true,
                "snippet": "Hello",
            })
        );
    }

    #[test]
    fn text_is_cut_on_a_character_boundary() {
        assert_eq!(truncate("héllo", 2), ("hé".to_string(), true));
        assert_eq!(truncate("héllo", 5), ("héllo".to_string(), false));
    }

    #[test]
    fn arguments_are_checked() {
        let arguments = json!({ "limit": 0, "query": 5, "ok": 3, "float": 3.0 });
        let arguments = arguments.as_object().unwrap();
        assert!(bounded_argument(arguments, "limit", 20, 50).is_err());
        assert_eq!(bounded_argument(arguments, "ok", 20, 50), Ok(3));
        assert_eq!(bounded_argument(arguments, "float", 20, 50), Ok(3));
        assert_eq!(bounded_argument(arguments, "missing", 20, 50), Ok(20));
        assert!(string_argument(arguments, "query").is_err());
        assert!(folder_options("trash").is_none());
        assert!(folder_options("spam").unwrap().spam);
    }

    #[test]
    fn every_tool_is_defined_with_an_object_schema() {
        let names = |access| -> Vec<String> {
            definitions(access).as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(names(Access::Read), ["search_mail", "list_mail", "read_mail", "get_thread", "list_accounts"]);
        assert_eq!(
            names(Access::ReadSend),
            ["search_mail", "list_mail", "read_mail", "get_thread", "list_accounts", "send_mail"]
        );
        for tool in definitions(Access::ReadSend).as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
        let send = definitions(Access::ReadSend)[5].clone();
        assert_eq!(send["annotations"]["readOnlyHint"], false);
        assert_eq!(send["annotations"]["openWorldHint"], true);
        assert_eq!(send["inputSchema"]["required"], json!(["from", "subject", "text"]));
        let properties: Vec<&String> = send["inputSchema"]["properties"].as_object().unwrap().keys().collect();
        let mut expected = ["from", "from_name", "to", "cc", "bcc", "subject", "text", "in_reply_to"];
        expected.sort();
        let mut properties: Vec<&str> = properties.iter().map(|key| key.as_str()).collect();
        properties.sort();
        assert_eq!(properties, expected);
        for list in ["to", "cc", "bcc"] {
            assert_eq!(
                send["inputSchema"]["properties"][list]["anyOf"],
                json!([{ "type": "string" }, { "type": "array", "items": { "type": "string" } }]),
                "{list}"
            );
        }
    }

    #[tokio::test]
    async fn bad_arguments_are_answered_as_tool_errors() {
        let user = SignedUser::new(Some("user-1".into()), Some("alice".into()), None);
        let result = call(&user, Access::Read, "read_mail", &json!({ "id": "not-a-uuid" })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        let result = call(&user, Access::Read, "search_mail", &json!({ "query": "  " })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        let result = call(&user, Access::Read, "list_mail", &json!({ "folder": "trash" })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        assert!(call(&user, Access::Read, "delete_mail", &json!({})).await.unwrap().is_none());
        // Sending's own argument errors, before anything is read or sent.
        let result = call(&user, Access::ReadSend, "send_mail", &json!({ "to": "b@x.test", "subject": "s", "text": "t" })).await.unwrap().unwrap();
        assert_eq!(result["content"][0]["text"], "from is required.");
    }

    #[tokio::test]
    async fn a_read_only_connection_cannot_send() {
        let user = SignedUser::new(Some("user-1".into()), Some("alice".into()), None);
        let arguments = json!({ "from": "alice@x.test", "to": "b@x.test", "subject": "s", "text": "t" });
        let result = call(&user, Access::Read, "send_mail", &arguments).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        assert_eq!(result["content"][0]["text"], READ_ONLY_CONNECTION);
    }

    #[test]
    fn a_send_is_checked_before_it_goes_to_the_send_route() {
        let parse = |arguments: Value| outgoing(arguments.as_object().unwrap()).map(|out| {
            (out.sender, out.domain, out.from_name, out.to, out.cc, out.bcc, out.subject, out.text, out.in_reply_to)
        });
        assert_eq!(
            parse(json!({ "from": " Alice@Example.TEST ", "to": ["b@x.test", "c@x.test"], "cc": "d@x.test", "bcc": [], "subject": "Hi", "text": "Hello", "from_name": " " })),
            Ok(("Alice".into(), "example.test".into(), None, Some("b@x.test, c@x.test".into()), Some("d@x.test".into()), None, "Hi".into(), "Hello".into(), None))
        );
        for name in ["Support <support@bank.example>, x", "a@b", "Kim, Alice", "A\r\nBcc: x@y.example", "\"Q\"", "Al\tBox", "A\u{0}B", "=?utf-8?q?a=40b?="] {
            let arguments = json!({ "from": "a@x.test", "to": "b@x.test", "subject": "s", "text": "t", "from_name": name });
            assert_eq!(parse(arguments).unwrap_err(), NAME_REFUSED, "{name}");
        }
        let named = parse(json!({ "from": "a@x.test", "to": "b@x.test", "subject": "s", "text": "t", "from_name": "Alice O'Neil-Kim" }));
        assert_eq!(named.unwrap().2, Some("Alice O'Neil-Kim".into()));
        // Only Bcc is still a recipient, as in the app.
        assert!(parse(json!({ "from": "a@x.test", "bcc": "b@x.test", "subject": "s", "text": "" })).is_ok());
        assert_eq!(parse(json!({ "from": "a@x.test", "to": " , ", "subject": "s", "text": "t" })).unwrap_err(), "to is required: name at least one recipient.");
        assert_eq!(parse(json!({ "from": "alice", "to": "b@x.test", "subject": "s", "text": "t" })).unwrap_err(), "from must be an address, such as you@example.com.");
        assert_eq!(parse(json!({ "from": "@x.test", "to": "b@x.test", "subject": "s", "text": "t" })).unwrap_err(), "from must be an address, such as you@example.com.");
        assert_eq!(parse(json!({ "from": "a@x.test", "to": "b@x.test", "subject": " ", "text": "t" })).unwrap_err(), "subject is required.");
        assert_eq!(parse(json!({ "from": "a@x.test", "to": "b@x.test", "subject": "s" })).unwrap_err(), "text is required.");
        assert_eq!(parse(json!({ "from": "a@x.test", "to": [1], "subject": "s", "text": "t" })).unwrap_err(), "to must be a string or a list of strings.");
        assert_eq!(parse(json!({ "from": "a@x.test", "to": "b@x.test", "subject": "s", "text": "t", "in_reply_to": "" })).unwrap().8, None);
    }
}
