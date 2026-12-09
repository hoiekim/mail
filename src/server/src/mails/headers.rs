//! Mail list rows: the per-account list, the unified list, their pages and
//! deltas.

use serde_json::{json, Map, Value};

use super::snippet::build_snippet;
use crate::domains::AddressOnDomains;
use crate::js;
use crate::models::SignedUser;
use crate::postgres::repositories::mails::http::{
    self as repository, GetMailHeadersOptions, ListCursor, MailHeaderResult, UnifiedMailHeadersOptions,
};
use crate::postgres::DbResult;

/// Which per-account list to read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GetMailsOptions {
    pub sent: bool,
    pub saved: bool,
    pub spam: bool,
    /// Only the mail of these of the owner's domains: a viewer's read.
    pub domains: Option<Vec<String>>,
}

/// What a delta answers: rows changed since, ids gone since, and when to ask from next.
#[derive(Debug, Clone, Default)]
pub struct MailHeadersDelta {
    pub as_of: String,
    pub headers: Vec<Value>,
    pub expunged_ids: Vec<String>,
}

impl MailHeadersDelta {
    /// `{as_of, headers, expunged_ids}`, the route's body.
    pub fn to_json(&self) -> Value {
        json!({ "as_of": self.as_of, "headers": self.headers, "expunged_ids": self.expunged_ids })
    }
}

/// The full list's page size: the unpaged list returns up to this many headers.
const FULL_LIST_SIZE: i64 = 10_000;

fn column<'a>(row: &'a Map<String, Value>, key: &str) -> &'a Value {
    row.get(key).unwrap_or(&Value::Null)
}

/// `{ value: <column>, text: <text column> || "" }` when the address column
/// is truthy, as the list rows carry it.
fn address_field(row: &Map<String, Value>, address: &str, text: &str) -> Option<Value> {
    let value = column(row, address);
    if !js::is_truthy(value) {
        return None;
    }
    let text = match column(row, text) {
        Value::String(text) => text.clone(),
        _ => String::new(),
    };
    Some(json!({ "value": value, "text": text }))
}

fn insert_some(target: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        target.insert(key.to_string(), value);
    }
}

/// `if (!value) default`: the fallback `MailHeaderData` puts in place of a
/// falsy field.
fn bool_or_false(value: &Value) -> Value {
    if js::is_truthy(value) {
        value.clone()
    } else {
        Value::Bool(false)
    }
}

fn subject_of(row: &Map<String, Value>) -> Value {
    let subject = column(row, "subject");
    if js::is_truthy(subject) {
        subject.clone()
    } else {
        Value::String(String::new())
    }
}

fn date_of(row: &Map<String, Value>) -> Value {
    let date = column(row, "date");
    if js::is_truthy(date) {
        date.clone()
    } else {
        Value::String(js::now_iso())
    }
}

fn snippet_of(row: &Map<String, Value>) -> Option<Value> {
    build_snippet(column(row, "text_prefix").as_str()).map(Value::String)
}

fn is_recipient_in(entry: &Value, readers: &AddressOnDomains) -> bool {
    entry.get("address").and_then(Value::as_str).is_some_and(|address| readers.matches(address))
}

/// A received row's `envelopeTo` as its reader may see it. Every owner a
/// message is delivered to stores the whole envelope, Bcc recipients on other
/// people's domains included, so only the recipients on the reader's domains
/// are shown: the owner's own domains, or for a viewer the domain they view.
pub fn envelope_to_of(row: &Map<String, Value>, readers: &AddressOnDomains) -> Option<Value> {
    let value = column(row, "envelope_to");
    if !js::is_truthy(value) {
        return None;
    }
    if js::is_truthy(column(row, "sent")) {
        return Some(json!({ "value": value, "text": "" }));
    }
    let entries = match value {
        Value::Array(entries) => entries.as_slice(),
        entry => std::slice::from_ref(entry),
    };
    let own: Vec<&Value> = entries.iter().filter(|entry| is_recipient_in(entry, readers)).collect();
    Some(json!({ "value": own, "text": "" }))
}

/// `value?.length` read as a truthy number: a non-empty list or string.
fn has_length(value: &Value) -> bool {
    match value {
        Value::Array(items) => !items.is_empty(),
        Value::String(text) => !text.is_empty(),
        _ => false,
    }
}

/// A list row as its reader sees it (`readers` as for [`envelope_to_of`]), in the shape and key
/// order the client reads: `id, subject, date, from?, to?, cc?, bcc?,
/// envelopeTo?, read, saved, sent, insight, snippet?, messageId?, inReplyTo?,
/// references?`.
pub fn to_mail_header_data(row: &MailHeaderResult, readers: &AddressOnDomains) -> Map<String, Value> {
    let mut header = Map::new();
    header.insert("id".into(), column(row, "mail_id").clone());
    header.insert("subject".into(), subject_of(row));
    header.insert("date".into(), date_of(row));
    insert_some(&mut header, "from", address_field(row, "from_address", "from_text"));
    insert_some(&mut header, "to", address_field(row, "to_address", "to_text"));
    insert_some(&mut header, "cc", address_field(row, "cc_address", "cc_text"));
    insert_some(&mut header, "bcc", address_field(row, "bcc_address", "bcc_text"));
    insert_some(&mut header, "envelopeTo", envelope_to_of(row, readers));
    header.insert("read".into(), bool_or_false(column(row, "read")));
    header.insert("saved".into(), bool_or_false(column(row, "saved")));
    header.insert("sent".into(), bool_or_false(column(row, "sent")));
    header.insert("insight".into(), column(row, "insight").clone());
    insert_some(&mut header, "snippet", snippet_of(row));
    let message_id = column(row, "message_id");
    if js::is_truthy(message_id) {
        header.insert("messageId".into(), message_id.clone());
    }
    let in_reply_to = column(row, "in_reply_to");
    if js::is_truthy(in_reply_to) {
        header.insert("inReplyTo".into(), in_reply_to.clone());
    }
    let references = column(row, "reference_ids");
    if has_length(references) {
        header.insert("references".into(), references.clone());
    }
    header
}

/// A search row as its owner sees it: `id, subject, date, from?,
/// to?, read, saved, sent, insight, cc?, bcc?, envelopeTo?, highlight,
/// snippet?, spam?`, with no thread ids.
pub fn to_search_header_data(
    row: &MailHeaderResult,
    highlight: &Map<String, Value>,
    readers: &AddressOnDomains,
) -> Map<String, Value> {
    let mut header = Map::new();
    header.insert("id".into(), column(row, "mail_id").clone());
    header.insert("subject".into(), subject_of(row));
    header.insert("date".into(), date_of(row));
    insert_some(&mut header, "from", address_field(row, "from_address", "from_text"));
    insert_some(&mut header, "to", address_field(row, "to_address", "to_text"));
    header.insert("read".into(), bool_or_false(column(row, "read")));
    header.insert("saved".into(), bool_or_false(column(row, "saved")));
    header.insert("sent".into(), bool_or_false(column(row, "sent")));
    header.insert("insight".into(), column(row, "insight").clone());
    insert_some(&mut header, "cc", address_field(row, "cc_address", "cc_text"));
    insert_some(&mut header, "bcc", address_field(row, "bcc_address", "bcc_text"));
    insert_some(&mut header, "envelopeTo", envelope_to_of(row, readers));
    header.insert("highlight".into(), Value::Object(highlight.clone()));
    insert_some(&mut header, "snippet", snippet_of(row));
    if js::is_truthy(column(row, "is_spam")) {
        header.insert("spam".into(), Value::Bool(true));
    }
    header
}

fn header_options(options: GetMailsOptions) -> GetMailHeadersOptions {
    GetMailHeadersOptions {
        sent: options.sent,
        saved: options.saved,
        spam: options.spam,
        domains: options.domains,
        ..Default::default()
    }
}

/// The ordered ids of a whole per-account list (newest first, at most 10000),
/// from the rows of `store_id`: the user's own, or a viewed domain's owner's.
pub async fn get_mail_header_ids(store_id: &str, address: &str, options: GetMailsOptions) -> DbResult<Vec<String>> {
    let options = GetMailHeadersOptions { from: Some(0), size: Some(FULL_LIST_SIZE), ..header_options(options) };
    repository::get_mail_header_ids(store_id, address, &options).await
}

/// One page of ids and where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailHeaderPage {
    pub ids: Vec<String>,
    pub next: Option<ListCursor>,
}

/// Up to `limit` ids of the list, starting after `after` (or at the top).
pub async fn get_mail_header_page(
    store_id: &str,
    address: &str,
    options: GetMailsOptions,
    limit: usize,
    after: Option<ListCursor>,
) -> DbResult<MailHeaderPage> {
    let options = GetMailHeadersOptions { after, ..header_options(options) };
    let page = repository::get_mail_header_id_page(store_id, address, &options, limit).await?;
    Ok(MailHeaderPage { ids: page.ids, next: page.next })
}

/// The unified list's options for the folder `options` names.
fn unified_options(options: &GetMailsOptions) -> UnifiedMailHeadersOptions {
    UnifiedMailHeadersOptions { sent: options.sent, saved: options.saved, spam: options.spam, ..Default::default() }
}

/// The unified list's [`get_mail_header_page`].
pub async fn get_unified_mail_header_page(
    user: &SignedUser,
    addresses: &[String],
    options: &GetMailsOptions,
    limit: usize,
    after: Option<ListCursor>,
) -> DbResult<MailHeaderPage> {
    let options = UnifiedMailHeadersOptions { after, ..unified_options(options) };
    let page = repository::get_unified_mail_header_id_page(&user.id, addresses, &options, limit).await?;
    Ok(MailHeaderPage { ids: page.ids, next: page.next })
}

/// The ordered ids of the whole unified list (unread first, at most 10000).
pub async fn get_unified_mail_header_ids(
    user: &SignedUser,
    addresses: &[String],
    options: &GetMailsOptions,
) -> DbResult<Vec<String>> {
    let options = UnifiedMailHeadersOptions { from: Some(0), size: Some(FULL_LIST_SIZE), ..unified_options(options) };
    repository::get_unified_mail_header_ids(&user.id, addresses, &options).await
}

/// The rows of `ids` in `store_id`'s rows, in that order, a batch at a time,
/// each mapped to its list row and handed to `sink`.
pub async fn for_each_mail_header(
    store_id: &str,
    ids: &[String],
    readers: &AddressOnDomains,
    mut sink: impl FnMut(Map<String, Value>),
) -> DbResult<()> {
    repository::get_mail_headers_by_ids(store_id, ids, |rows| {
        for row in &rows {
            sink(to_mail_header_data(row, readers));
        }
    })
    .await
}

pub async fn get_mail_headers_delta(
    store_id: &str,
    address: &str,
    options: GetMailsOptions,
    since: &str,
    readers: &AddressOnDomains,
) -> MailHeadersDelta {
    let delta = repository::get_mail_headers_delta(store_id, address, &header_options(options), since).await;
    MailHeadersDelta {
        as_of: delta.as_of,
        headers: delta.headers.iter().map(|row| Value::Object(to_mail_header_data(row, readers))).collect(),
        expunged_ids: delta.expunged_ids,
    }
}

pub async fn get_unified_mail_headers_delta(
    user: &SignedUser,
    addresses: &[String],
    options: &GetMailsOptions,
    since: &str,
    readers: &AddressOnDomains,
) -> MailHeadersDelta {
    let delta = repository::get_unified_mail_headers_delta(&user.id, addresses, &unified_options(options), since).await;
    MailHeadersDelta {
        as_of: delta.as_of,
        headers: delta.headers.iter().map(|row| Value::Object(to_mail_header_data(row, readers))).collect(),
        expunged_ids: delta.expunged_ids,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(value: Value) -> MailHeaderResult {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn a_list_row_keeps_the_client_key_order_and_drops_absent_fields() {
        let header = to_mail_header_data(
            &row(json!({
                "mail_id": "m", "user_id": "u", "subject": "Hi", "date": "2026-01-01T00:00:00.000Z",
                "from_address": [{ "name": "A", "address": "a@x.test" }], "from_text": null,
                "to_address": null, "to_text": "ignored",
                "cc_address": [], "cc_text": "c",
                "bcc_address": null, "bcc_text": null,
                "envelope_to": [{ "address": "me@x.test" }],
                "read": true, "saved": false, "sent": true, "is_spam": false, "insight": null,
                "text_prefix": "Hello there\n> quoted",
                "message_id": "<m@x>", "in_reply_to": null, "reference_ids": [],
            })),
            &AddressOnDomains::new(&["x.test"]),
        );
        assert_eq!(
            serde_json::to_string(&header).unwrap(),
            r#"{"id":"m","subject":"Hi","date":"2026-01-01T00:00:00.000Z","from":{"value":[{"name":"A","address":"a@x.test"}],"text":""},"cc":{"value":[],"text":"c"},"envelopeTo":{"value":[{"address":"me@x.test"}],"text":""},"read":true,"saved":false,"sent":true,"insight":null,"snippet":"Hello there","messageId":"<m@x>"}"#
        );
    }

    #[test]
    fn a_null_subject_and_flags_take_their_defaults() {
        let header = to_mail_header_data(
            &row(json!({
                "mail_id": "m", "subject": null, "date": "d", "read": null, "saved": null, "sent": null,
                "insight": { "summary": ["s"] }, "text_prefix": "", "message_id": "",
                "in_reply_to": "<p@x>", "reference_ids": ["<a>", "<b>"],
            })),
            &AddressOnDomains::default(),
        );
        assert_eq!(
            serde_json::to_string(&header).unwrap(),
            r#"{"id":"m","subject":"","date":"d","read":false,"saved":false,"sent":false,"insight":{"summary":["s"]},"inReplyTo":"<p@x>","references":["<a>","<b>"]}"#
        );
    }

    #[test]
    fn a_search_row_has_its_own_order_and_labels_spam() {
        let mut highlight = Map::new();
        highlight.insert("subject".into(), json!(["<em>Hi</em>"]));
        let header = to_search_header_data(
            &row(json!({
                "mail_id": "m", "subject": "Hi", "date": "d",
                "from_address": [{ "address": "a@x" }], "from_text": "a@x",
                "cc_address": [{ "address": "c@x" }], "cc_text": "c@x",
                "read": false, "saved": true, "sent": false, "is_spam": true, "insight": null,
                "text_prefix": "Body", "message_id": "<m@x>",
            })),
            &highlight,
            &AddressOnDomains::default(),
        );
        let keys: Vec<&str> = header.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["id", "subject", "date", "from", "read", "saved", "sent", "insight", "cc", "highlight", "snippet", "spam"]
        );
    }

    // Regression: a received row stores the whole SMTP envelope, and the
    // lists returned it as is, so a recipient Bcc'd alone was named to every
    // other local recipient of the same delivery.

    fn at(local: &str, label: Option<&str>) -> Value {
        let domain = crate::util::get_domain();
        match label {
            Some(label) => json!({ "address": format!("{local}@{label}.{domain}") }),
            None => json!({ "address": format!("{local}@{domain}") }),
        }
    }

    /// The domains each user owns: their own name, and for admin the bare zone too.
    fn own(username: &str) -> AddressOnDomains {
        let domain = crate::util::get_domain();
        if username == "admin" {
            AddressOnDomains::new(&[domain.clone(), format!("admin.{domain}")])
        } else {
            AddressOnDomains::new(&[format!("{username}.{domain}")])
        }
    }

    fn envelope(envelope_to: Value, sent: bool, username: &str) -> Option<Value> {
        envelope_to_of(&row(json!({ "envelope_to": envelope_to, "sent": sent })), &own(username))
    }

    #[test]
    fn a_received_envelope_keeps_only_the_addresses_on_the_readers_domains() {
        let stored = json!([
            at("one", Some("alice")),
            at("hidden", Some("bob")),
            { "address": "x@remote.example" },
            at("two", Some("alice")),
        ]);
        assert_eq!(
            envelope(stored.clone(), false, "alice"),
            Some(json!({ "value": [at("one", Some("alice")), at("two", Some("alice"))], "text": "" }))
        );
        assert_eq!(envelope(stored, false, "bob"), Some(json!({ "value": [at("hidden", Some("bob"))], "text": "" })));
    }

    #[test]
    fn every_domain_the_reader_owns_counts() {
        let stored = json!([at("hello", None), at("x", Some("admin")), at("y", Some("alice"))]);
        assert_eq!(
            envelope(stored, false, "admin"),
            Some(json!({ "value": [at("hello", None), at("x", Some("admin"))], "text": "" }))
        );
    }

    #[test]
    fn an_emptied_envelope_is_an_empty_list_and_a_missing_one_is_left_out() {
        assert_eq!(envelope(json!([at("x", Some("bob"))]), false, "alice"), Some(json!({ "value": [], "text": "" })));
        assert_eq!(envelope(json!([]), false, "alice"), Some(json!({ "value": [], "text": "" })));
        assert_eq!(envelope(Value::Null, false, "alice"), None);
    }

    #[test]
    fn entries_that_are_not_addresses_are_dropped_and_a_bare_object_is_one_entry() {
        let stored = json!(["a", 1, null, { "address": 5 }, at("me", Some("alice"))]);
        assert_eq!(envelope(stored, false, "alice"), Some(json!({ "value": [at("me", Some("alice"))], "text": "" })));
        assert_eq!(
            envelope(at("me", Some("alice")), false, "alice"),
            Some(json!({ "value": [at("me", Some("alice"))], "text": "" }))
        );
        assert_eq!(envelope(at("me", Some("bob")), false, "alice"), Some(json!({ "value": [], "text": "" })));
    }

    #[test]
    fn a_sent_envelope_is_left_whole() {
        let stored = json!([{ "address": "friend@remote.example" }, at("hidden", Some("bob"))]);
        assert_eq!(envelope(stored.clone(), true, "alice"), Some(json!({ "value": stored, "text": "" })));
    }
}
