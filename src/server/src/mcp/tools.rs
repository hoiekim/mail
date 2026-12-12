//! The connector's tools. All of them read: none marks, moves, sends or
//! deletes anything, and reading a mail here leaves it unread. Each reads
//! through the same functions, and so the same access rules, as the web
//! app's routes.

use serde_json::{json, Map, Value};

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
use crate::mails::thread::{get_thread, own_addresses_of};
use crate::models::SignedUser;
use crate::postgres::repositories::mails::domain_scope::find_viewable_mail;
use crate::postgres::repositories::mails::get_mail_by_id;
use crate::postgres::repositories::mails::http::get_mail_headers_by_ids;
use crate::util::is_uuid;

const DEFAULT_LIMIT: u64 = 20;
const MAX_LIMIT: u64 = 50;
const DEFAULT_MAX_LENGTH: u64 = 20_000;
const MAX_MAX_LENGTH: u64 = 100_000;

fn read_only() -> Value {
    json!({ "readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false })
}

/// What `tools/list` answers.
pub fn definitions() -> Value {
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
pub async fn call(user: &SignedUser, name: &str, arguments: &Value) -> anyhow::Result<Option<Value>> {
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
    if !is_uuid(&id) {
        return Ok(Err("No mail has this id.".into()));
    }
    // The user's own mail, or else a mail of a domain they view, from its
    // owner's rows: the reads the app's body route makes.
    let (mail, own) = match get_mail_by_id(&user.id, &id).await?.filter(|mail| !mail.expunged) {
        Some(mail) => (Some(mail), true),
        None => match find_viewable_mail(&user.id, &id).await? {
            Some(viewable) => (get_mail_by_id(&viewable.owner_id, &id).await?.filter(|mail| !mail.expunged), false),
            None => (None, false),
        },
    };
    let Some(mail) = mail else {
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
    // Bcc is the sender's own record: shown on the user's own mail only.
    if own {
        address("bcc", &mail.bcc_text, &mail.bcc_address);
    }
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
        let definitions = definitions();
        let names: Vec<&str> = definitions.as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["search_mail", "list_mail", "read_mail", "get_thread", "list_accounts"]);
        for tool in definitions.as_array().unwrap() {
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn bad_arguments_are_answered_as_tool_errors() {
        let user = SignedUser::new(Some("user-1".into()), Some("alice".into()), None);
        let result = call(&user, "read_mail", &json!({ "id": "not-a-uuid" })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        let result = call(&user, "search_mail", &json!({ "query": "  " })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        let result = call(&user, "list_mail", &json!({ "folder": "trash" })).await.unwrap().unwrap();
        assert_eq!(result["isError"], true);
        assert!(call(&user, "delete_mail", &json!({})).await.unwrap().is_none());
    }
}
