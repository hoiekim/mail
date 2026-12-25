//! Mail queries for the IMAP server: counts, range reads, SEARCH, STORE,
//! EXPUNGE and the chunked body readers.
//!
//! A mailbox argument is the raw IMAP box path for a mapped box
//! (`INBOX/accounts/sales`, `Sent Messages/accounts/sales`, a user-created
//! `Archive`), the view's name for a utility view (`Drafts`), and `None` for
//! the two views with no name of their own, `INBOX` and the unified
//! `Sent Messages`. For a mapped box that is the exact string the write side
//! stores in `mail_mailbox_uid.mailbox`.
//!
//! Most of these absorb a database fault: they log it and answer as if the
//! mailbox were empty. `expunge_deleted_mails`, `expunge_mails_by_uid` and
//! the chunk readers report theirs.
//!
//! ```ignore
//! let mails = get_mails_by_range(user_id, None, false, 1.0, 50.0, true, &["mail_id", "read"], None, None).await;
//! let mut chunks = std::pin::pin!(pg_text_chunks(mail_id, user_id, TextColumn::Text, PG_TEXT_CHUNK_CHARS));
//! while let Some(chunk) = chunks.try_next().await? { /* … */ }
//! ```

// `DbError`, the crate's error type, is 152 bytes; the helpers here return it
// as the repositories do. Boxing it is `error.rs`'s call.
#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;

use futures_util::future::{BoxFuture, FutureExt};
use futures_util::stream::{self, Stream};
use hoie_database_client::{col, val, Expr, Query};
use serde_json::{json, Value};

use super::counters::get_next_modseq;
use super::imap_query::{
    build_all_uids_query, build_count_messages_query, build_expunge_deleted_filters,
    build_expunge_deleted_inbox_query, build_expunge_deleted_select_query, build_expunge_uids_filters,
    build_expunge_uids_select_query, build_first_unseen_uid_query, build_mail_flag_updates_query,
    build_mails_by_range_query, build_scoped_expunge_deleted_select_query, build_domain_expunge_uids_select_query,
    build_search_mails_by_uid_query, mail_is, mails, mapped_box, whole_number, SimplifiedCriterion, Window,
};
use super::inflight::single_flight;
use super::model::{
    mails_table, PartialMailModel, ANSWERED, DELETED, DRAFT, EXPUNGED, MAIL_ID, MODSEQ, READ, SAVED, UID_DOMAIN,
    UPDATED, USER_ID,
};
use super::set_flags_query::build_set_mail_flags_queries;
use super::table::{run, Filter, Record, SetValue};
use super::views::uses_domain_uid_space;
use crate::imap::session_format::BodySource;
use crate::imap::types::{json_number, json_string, StoreOperation};
use crate::logger;
use crate::postgres::{DbError, DbResult};

// Part of this module's surface; the definitions live beside the queries
// that consume them.
pub use super::imap_query::{build_criterion_clause, MATCH_NONE};

// ---------------------------------------------------------------------------
// Chunked body reads
// ---------------------------------------------------------------------------

/// How many characters one round trip of [`pg_text_chunks`] reads. A
/// character is at most 4 bytes of UTF-8, so a chunk is at most 48 000 bytes
/// and fits the 48 KiB slices the base64 emitter works in. `substr` on text
/// counts characters, so this is in characters, not bytes.
pub const PG_TEXT_CHUNK_CHARS: usize = 12_000;

/// How many bytes one round trip of [`pg_byte_chunks`] reads: 48 KiB, the
/// base64 emitter's slice size. Divisible by 3, so every chunk but the last
/// base64-encodes with nothing carried over the chunk boundary.
pub const PG_TEXT_CHUNK_BYTES: usize = 48 * 1024;

const _: () = assert!(
    PG_TEXT_CHUNK_BYTES.is_multiple_of(3),
    "PG_TEXT_CHUNK_BYTES must be divisible by 3 so per-chunk base64 encoding needs no cross-chunk carry"
);

/// The body column a chunk reader reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextColumn {
    Text,
    Html,
}

impl TextColumn {
    /// The column's name.
    pub fn as_str(self) -> &'static str {
        match self {
            TextColumn::Text => "text",
            TextColumn::Html => "html",
        }
    }

    /// The column, of the mail aliased `m`.
    fn column(self) -> Expr {
        match self {
            TextColumn::Text => col("m.text"),
            TextColumn::Html => col("m.html"),
        }
    }
}

impl From<BodySource> for TextColumn {
    fn from(source: BodySource) -> TextColumn {
        match source {
            BodySource::Text => TextColumn::Text,
            BodySource::Html => TextColumn::Html,
        }
    }
}

/// The one-row read a chunk reader pages with: `chunk`, a slice of the
/// mail's body, if the mail is the user's; no row otherwise.
fn chunk_query(mail_id: &str, user_id: &str, chunk: Expr) -> Query {
    Query::table("mails").alias("m").key(mails().key([mail_id])).filter(mail_is(USER_ID, user_id)).select("chunk", chunk)
}

/// The `take` characters of the column from the 1-based character `offset`.
fn text_chunk_query(mail_id: &str, user_id: &str, source_column: TextColumn, offset: usize, take: usize) -> Query {
    chunk_query(mail_id, user_id, source_column.column().substr(val(offset as i64), val(take as i64)))
}

/// The `take` bytes of the column's UTF-8 from the 1-based byte `offset`.
fn byte_chunk_query(mail_id: &str, user_id: &str, source_column: TextColumn, offset: usize, take: usize) -> Query {
    chunk_query(mail_id, user_id, source_column.column().substr_bytes(val(offset as i64), val(take as i64)))
}

/// Streams one mail's `text` or `html` column in chunks of at most
/// `chunk_chars` characters ([`PG_TEXT_CHUNK_CHARS`] in production), one
/// `substr(<column>, offset, take)` round trip per chunk, so the whole column
/// is never in memory, here or in the database's answer. It pairs with the
/// `text_octets` / `html_octets` projections of [`get_mails_by_range`]: the
/// caller sizes the literal from the octet count, then streams the body from
/// here.
///
/// The stream ends after a chunk shorter than `chunk_chars`, or an empty one,
/// which is what `substr` answers for an offset past the end of the column.
/// A failed read is yielded and ends it.
pub fn pg_text_chunks(
    mail_id: &str,
    user_id: &str,
    source_column: TextColumn,
    chunk_chars: usize,
) -> impl Stream<Item = DbResult<String>> + Send + 'static {
    let (mail_id, user_id) = (mail_id.to_string(), user_id.to_string());
    page_by_code_points(
        move |offset, take| {
            let query = text_chunk_query(&mail_id, &user_id, source_column, offset, take);
            async move {
                let result = run(query).await?;
                let chunk = result.rows.first().and_then(|row| row.get("chunk")).and_then(Value::as_str);
                Ok(chunk.unwrap_or_default().to_string())
            }
        },
        chunk_chars,
    )
}

/// Pages through a text of unknown length: asks `read_chunk(offset, take)`
/// for `chunk_chars` characters at a time, from the 1-based character
/// `offset`, until a chunk comes back short or empty.
///
/// The offset advances by the characters (code points) a chunk holds, not by
/// its length in UTF-16 units or in bytes, so no character at a chunk
/// boundary is skipped or read twice.
pub fn page_by_code_points<F, Fut, E>(read_chunk: F, chunk_chars: usize) -> impl Stream<Item = Result<String, E>>
where
    F: FnMut(usize, usize) -> Fut,
    Fut: Future<Output = Result<String, E>>,
{
    stream::try_unfold((read_chunk, Some(1usize)), move |(mut read_chunk, offset)| async move {
        let Some(offset) = offset else {
            return Ok(None);
        };
        let chunk = read_chunk(offset, chunk_chars).await?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let code_points = chunk.chars().count();
        let next = (code_points >= chunk_chars).then_some(offset + code_points);
        Ok(Some((chunk, (read_chunk, next))))
    })
}

/// A bytes value as the pool returns it, in hexadecimal; nothing for NULL.
fn bytea(value: Option<&Value>) -> DbResult<Vec<u8>> {
    match value.and_then(Value::as_str) {
        Some(encoded) => hex::decode(encoded).map_err(|error| DbError::new(format!("unreadable bytea chunk: {error}"))),
        None => Ok(Vec::new()),
    }
}

/// Streams one mail's `text` or `html` column as its UTF-8 bytes, in chunks
/// of at most `chunk_bytes` ([`PG_TEXT_CHUNK_BYTES`] in production) starting
/// at the 1-based byte `start_byte` (1 for the whole column).
///
/// `substr_bytes` is byte-indexed and reads only the part of the value the
/// range covers, which is what a consumer that base64-encodes wants: a
/// partial fetch seeks straight to a 3-byte boundary instead of draining
/// from the start. A chunk may end inside a multi-byte character; the bytes
/// concatenate correctly. Use [`pg_text_chunks`] when the consumer needs
/// text.
pub fn pg_byte_chunks(
    mail_id: &str,
    user_id: &str,
    source_column: TextColumn,
    start_byte: usize,
    chunk_bytes: usize,
) -> impl Stream<Item = DbResult<Vec<u8>>> + Send + 'static {
    let (mail_id, user_id) = (mail_id.to_string(), user_id.to_string());
    stream::try_unfold(Some(start_byte), move |offset| {
        let query = offset.map(|offset| byte_chunk_query(&mail_id, &user_id, source_column, offset, chunk_bytes));
        async move {
            let (Some(offset), Some(query)) = (offset, query) else {
                return Ok(None);
            };
            let result = run(query).await?;
            let chunk = bytea(result.rows.first().and_then(|row| row.get("chunk")))?;
            if chunk.is_empty() {
                return Ok(None);
            }
            let next = (chunk.len() >= chunk_bytes).then_some(offset + chunk.len());
            Ok(Some((chunk, next)))
        }
    })
}

// ---------------------------------------------------------------------------
// Reading rows
// ---------------------------------------------------------------------------

fn integer(row: &Record, column: &str) -> Option<i64> {
    let value = row.get(column)?;
    value.as_i64().or_else(|| value.as_f64().map(|number| number as i64))
}

/// Whether JavaScript reads the value as true in a condition.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn flag(row: &Record, column: &str) -> bool {
    row.get(column).and_then(Value::as_bool).unwrap_or(false)
}

fn text(row: &Record, column: &str) -> String {
    row.get(column).and_then(Value::as_str).unwrap_or_default().to_string()
}

/// `parseInt(value || "0", 10)` of a count column.
fn count(row: Option<&Record>, column: &str) -> i64 {
    match row.and_then(|row| row.get(column)) {
        Some(Value::Number(number)) => number.as_i64().unwrap_or_else(|| number.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(digits)) => {
            let digits = digits.trim_start();
            let end = digits
                .char_indices()
                .find(|(at, c)| !(c.is_ascii_digit() || (*at == 0 && matches!(c, '-' | '+'))))
                .map_or(digits.len(), |(at, _)| at);
            digits[..end].parse().unwrap_or(0)
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Counts
// ---------------------------------------------------------------------------

/// How many messages a mailbox shows, and how many of them are unread.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MessageCounts {
    pub total: i64,
    pub unread: i64,
}

/// Counts the messages of a mailbox. A database fault reads as an empty
/// mailbox.
pub async fn count_messages(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> MessageCounts {
    match run(build_count_messages_query(user_id, mailbox, sent, domains)).await {
        Ok(result) => {
            let row = result.rows.first();
            MessageCounts { total: count(row, "total"), unread: count(row, "unread") }
        }
        Err(error) => {
            logger::error_with("Failed to count messages", json!({}), &error);
            MessageCounts::default()
        }
    }
}

// ---------------------------------------------------------------------------
// Range reads
// ---------------------------------------------------------------------------

/// The rows of a range read, keyed by `mail_id`, in the order the mailbox
/// lists them: ascending UID. Shared between the callers one read served.
pub type MailsByRange = Arc<Vec<(String, PartialMailModel)>>;

/// `JSON.stringify` of the arguments, with the field list sorted so that the
/// order a caller names its fields in does not split one read into two.
#[allow(clippy::too_many_arguments)]
fn inflight_key(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: f64,
    end: f64,
    use_uid: bool,
    fields: &[String],
    changed_since: Option<f64>,
    domains: Option<&[String]>,
) -> String {
    let mut sorted: Vec<&String> = fields.iter().collect();
    // JavaScript orders strings by UTF-16 code unit.
    sorted.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    format!(
        "[{},{},{sent},{},{},{use_uid},[{}],{},{}]",
        json_string(user_id),
        mailbox.map_or_else(|| "null".to_string(), json_string),
        json_number(start),
        json_number(end),
        sorted.iter().map(|field| json_string(field)).collect::<Vec<_>>().join(","),
        changed_since.map_or_else(|| "null".to_string(), json_number),
        domains.map_or_else(
            || "null".to_string(),
            |domains| format!("[{}]", domains.iter().map(|domain| json_string(domain)).collect::<Vec<_>>().join(","))
        ),
    )
}

/// The IMAP range read over `mails`: the messages `start..=end` of a mailbox,
/// by UID when `use_uid` and by 1-based sequence number otherwise, each with
/// the `fields` asked for (see [`build_mails_by_range_query`]). A database
/// fault, a range or mod-sequence that is not a whole number, or a row that
/// fails validation, reads as no messages.
///
/// Concurrent identical calls (same user, mailbox, range and field set) share
/// one read and receive the same rows: a client that pipelines duplicate
/// `UID FETCH <uid> BODY[]` commands would otherwise load the same multi-MB
/// body once per command. A strict subset of the fields is a different
/// projection and does not coalesce.
///
/// The read starts when this is called, not when the future is first polled.
#[allow(clippy::too_many_arguments)]
pub fn get_mails_by_range<S: AsRef<str>>(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: f64,
    end: f64,
    use_uid: bool,
    fields: &[S],
    changed_since: Option<f64>,
    domains: Option<&[String]>,
) -> BoxFuture<'static, MailsByRange> {
    let fields: Vec<String> = fields.iter().map(|field| field.as_ref().to_string()).collect();
    let key = inflight_key(user_id, mailbox, sent, start, end, use_uid, &fields, changed_since, domains);
    let (user_id, mailbox) = (user_id.to_string(), mailbox.map(str::to_string));
    let domains: Option<Vec<String>> = domains.map(<[String]>::to_vec);
    let work = move || async move {
        Arc::new(
            get_mails_by_range_uncoalesced(
                &user_id,
                mailbox.as_deref(),
                sent,
                start,
                end,
                use_uid,
                &fields,
                changed_since,
                domains.as_deref(),
            )
            .await,
        )
    };
    #[cfg(test)]
    if testing::reads_inline() {
        return work().boxed();
    }
    single_flight(&key, work).boxed()
}

#[allow(clippy::too_many_arguments)]
async fn get_mails_by_range_uncoalesced(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: f64,
    end: f64,
    use_uid: bool,
    fields: &[String],
    changed_since: Option<f64>,
    domains: Option<&[String]>,
) -> Vec<(String, PartialMailModel)> {
    let read = async {
        let query =
            build_mails_by_range_query(user_id, mailbox, sent, start, end, use_uid, fields, changed_since, domains)?;
        let result = run(query.query).await?;
        let mut mails: Vec<(String, PartialMailModel)> = Vec::with_capacity(result.rows.len());
        // A repeated id keeps its first place and takes the later row.
        let mut places: HashMap<String, usize> = HashMap::with_capacity(result.rows.len());
        for row in &result.rows {
            let model = PartialMailModel::new(&query.selected_fields, row)?;
            let mail_id = text(row, MAIL_ID);
            match places.get(&mail_id) {
                Some(place) => mails[*place].1 = model,
                None => {
                    places.insert(mail_id.clone(), mails.len());
                    mails.push((mail_id, model));
                }
            }
        }
        anyhow::Ok(mails)
    };
    read.await.unwrap_or_else(|error| {
        logger::error_with("Failed to get mails by range", json!({}), &error);
        Vec::new()
    })
}

// ---------------------------------------------------------------------------
// STORE
// ---------------------------------------------------------------------------

/// One message a STORE addressed, as it stands afterwards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedMailFlags {
    /// The row's id. The caller needs it to keep the `Starred` and `Trash`
    /// pivots in step with `saved` and `deleted` (see `sync_mailbox_pivot`).
    pub mail_id: String,
    pub uid: i64,
    pub read: bool,
    pub saved: bool,
    pub deleted: bool,
    pub draft: bool,
    pub answered: bool,
    /// The mod-sequence this STORE stamped, shared by every row it changed:
    /// the MODSEQ item of the untagged FETCH a CONDSTORE client gets.
    pub modseq: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SetMailFlagsResult {
    pub updated: Vec<UpdatedMailFlags>,
    /// UIDs the range matched whose mod-sequence exceeded the caller's
    /// UNCHANGEDSINCE. Their flags are untouched and they belong in the
    /// tagged MODIFIED response code (RFC 7162 §3.1.3). Always empty for an
    /// unconditional STORE.
    pub failed: Vec<i64>,
}

/// What a STORE does with the flags it names (RFC 3501 §6.4.6); a `.SILENT`
/// item is the same operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOperationType {
    /// `FLAGS`: replace the message's flags with the ones named.
    Flags,
    /// `+FLAGS`: add the ones named, leave the others.
    Add,
    /// `-FLAGS`: remove the ones named, leave the others.
    Remove,
}

impl StoreOperationType {
    pub fn as_str(self) -> &'static str {
        match self {
            StoreOperationType::Flags => "FLAGS",
            StoreOperationType::Add => "+FLAGS",
            StoreOperationType::Remove => "-FLAGS",
        }
    }

    pub fn parse(value: &str) -> Option<StoreOperationType> {
        [StoreOperationType::Flags, StoreOperationType::Add, StoreOperationType::Remove]
            .into_iter()
            .find(|operation| operation.as_str() == value)
    }
}

impl From<StoreOperation> for StoreOperationType {
    fn from(operation: StoreOperation) -> StoreOperationType {
        match operation {
            StoreOperation::Flags | StoreOperation::FlagsSilent => StoreOperationType::Flags,
            StoreOperation::AddFlags | StoreOperation::AddFlagsSilent => StoreOperationType::Add,
            StoreOperation::RemoveFlags | StoreOperation::RemoveFlagsSilent => StoreOperationType::Remove,
        }
    }
}

/// The five flags the server stores, with the column each lives in.
const STORED_FLAGS: [(&str, &str); 5] = [
    ("\\Seen", READ),
    ("\\Flagged", SAVED),
    ("\\Deleted", DELETED),
    ("\\Draft", DRAFT),
    ("\\Answered", ANSWERED),
];

/// The flag columns a STORE assigns and the value each takes, in column
/// order. Empty when the operation touches no flag the server stores (an
/// empty `+FLAGS ()`, or only keywords), which is a legal no-op that
/// `set_mail_flags` serves without an UPDATE. `FLAGS` always assigns all
/// five, so it is never empty. Flag names are matched as written: `\seen` is
/// not `\Seen`.
pub fn build_flag_set_clause<S: AsRef<str>>(operation: StoreOperationType, flags: &[S]) -> Vec<(&'static str, bool)> {
    let has_flag = |flag: &str| flags.iter().any(|named| named.as_ref() == flag);
    let assign_named = |value: bool| {
        STORED_FLAGS.iter().filter(|(flag, _)| has_flag(flag)).map(|(_, column)| (*column, value)).collect()
    };
    match operation {
        StoreOperationType::Add => assign_named(true),
        StoreOperationType::Remove => assign_named(false),
        StoreOperationType::Flags => STORED_FLAGS.iter().map(|(flag, column)| (*column, has_flag(flag))).collect(),
    }
}

fn to_updated_mail_flags(row: &Record) -> UpdatedMailFlags {
    UpdatedMailFlags {
        mail_id: text(row, MAIL_ID),
        uid: integer(row, "uid").unwrap_or(0),
        read: flag(row, READ),
        saved: flag(row, SAVED),
        deleted: flag(row, DELETED),
        draft: flag(row, DRAFT),
        answered: flag(row, ANSWERED),
        modseq: integer(row, MODSEQ).unwrap_or(0),
    }
}

/// The ends `build_set_mail_flags_queries` takes for a window it rebuilds
/// as `window`. Positions this far out address nothing, so an end past the
/// largest integer is cut to it.
fn store_ends(window: Window) -> (i64, i64) {
    match window {
        Window::Uids { low, high } => (low, high),
        Window::Positions { offset, limit } => {
            let offset = offset as i64;
            (offset + 1, offset.saturating_add(limit as i64))
        }
    }
}

/// Applies a STORE to the messages `start..=end` of a mailbox (UIDs when
/// `use_uid`, sequence numbers otherwise) and returns each message it
/// addressed as it stands afterwards.
///
/// With `unchanged_since` (RFC 7162 §3.1.3) only rows whose mod-sequence is
/// at most that value are changed; the others keep their flags and come back
/// in `failed`. Every row starts at mod-sequence 1, so `UNCHANGEDSINCE 0`
/// fails every message, as the RFC requires.
///
/// One mod-sequence is reserved per STORE and stamped on every row it
/// changes. A STORE that names no stored flag changes nothing and reserves
/// nothing: it answers with the rows' current flags. A database fault, a
/// range or UNCHANGEDSINCE that is not a whole number, or a domain box's UID
/// past the INTEGER range ([`domain_uid`](super::imap_query::domain_uid)),
/// reads as a STORE that addressed no message; the numbers are checked after
/// the reservation, as the statement that refused them ran after it.
///
/// A domain view with no UNCHANGEDSINCE is one UPDATE. Otherwise the rows
/// the range addresses are read first and the UPDATE takes them by id (see
/// `set_flags_query`); it re-checks the box, the range and the guard, so a
/// row that changed in between is left alone.
#[allow(clippy::too_many_arguments)]
pub fn set_mail_flags<S: AsRef<str>>(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: f64,
    end: f64,
    flags: &[S],
    use_uid: bool,
    operation: StoreOperationType,
    unchanged_since: Option<f64>,
    domains: Option<&[String]>,
) -> BoxFuture<'static, SetMailFlagsResult> {
    let set_clause = build_flag_set_clause(operation, flags);
    let (user_id, mailbox) = (user_id.to_string(), mailbox.map(str::to_string));
    let domains: Option<Vec<String>> = domains.map(<[String]>::to_vec);

    async move {
        let store = async {
            let queries = || {
                let mailbox = mailbox.as_deref();
                let window = Window::of(start, end, use_uid)?;
                let window = if mapped_box(mailbox).is_none() { window.on_domain_uids()? } else { window };
                let (start, end) = store_ends(window);
                let domains = domains.as_deref();
                Ok::<_, DbError>(build_set_mail_flags_queries(&user_id, mailbox, sent, start, end, use_uid, &set_clause, domains))
            };

            if set_clause.is_empty() {
                let result = run(queries()?.select).await?;
                let rows: Vec<UpdatedMailFlags> = result.rows.iter().map(to_updated_mail_flags).collect();
                let Some(ceiling) = unchanged_since else {
                    return Ok(SetMailFlagsResult { updated: rows, failed: Vec::new() });
                };
                // A no-op still has to answer the UNCHANGEDSINCE question: a
                // row the client believes is older than it is belongs in
                // MODIFIED, not among the applied.
                let failed = rows.iter().filter(|row| row.modseq as f64 > ceiling).map(|row| row.uid).collect();
                let updated = rows.into_iter().filter(|row| row.modseq as f64 <= ceiling).collect();
                return Ok(SetMailFlagsResult { updated, failed });
            }

            let modseq = get_next_modseq(&user_id).await?;
            let queries = queries()?;

            if unchanged_since.is_none() {
                if let Some(update) = queries.update(modseq) {
                    let result = run(update).await?;
                    return Ok(SetMailFlagsResult {
                        updated: result.rows.iter().map(to_updated_mail_flags).collect(),
                        failed: Vec::new(),
                    });
                }
            }

            // MODIFIED names what the range matched and the guarded UPDATE
            // left alone, so the matched rows are read first.
            let matched = run(queries.matched_uid.clone()).await?;
            let ceiling = unchanged_since.map(whole_number).transpose()?;
            if matched.rows.is_empty() {
                return Ok(SetMailFlagsResult::default());
            }
            let mail_ids: Vec<String> = matched.rows.iter().map(|row| text(row, MAIL_ID)).collect();
            let result = run(queries.update_matched(&mail_ids, modseq, ceiling)).await?;
            let updated: Vec<UpdatedMailFlags> = result.rows.iter().map(to_updated_mail_flags).collect();
            if ceiling.is_none() {
                // A row that left the box in between is not the guard's to
                // report.
                return Ok(SetMailFlagsResult { updated, failed: Vec::new() });
            }
            let updated_uids: HashSet<i64> = updated.iter().map(|row| row.uid).collect();
            let failed = matched
                .rows
                .iter()
                .map(|row| integer(row, "uid").unwrap_or(0))
                .filter(|uid| !updated_uids.contains(uid))
                .collect();
            Ok::<_, DbError>(SetMailFlagsResult { updated, failed })
        };
        store.await.unwrap_or_else(|error| {
            logger::error_with("Failed to set mail flags", json!({}), &error);
            SetMailFlagsResult::default()
        })
    }
    .boxed()
}

// ---------------------------------------------------------------------------
// SEARCH and UID lists
// ---------------------------------------------------------------------------

/// The UIDs of the mailbox's messages that match every criterion, ascending.
/// A database fault, or a criterion the database cannot be asked, reads as
/// no match.
pub async fn search_mails_by_uid(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    criteria: &[SimplifiedCriterion],
    domains: Option<&[String]>,
) -> Vec<i64> {
    let search = async {
        let query = build_search_mails_by_uid_query(user_id, mailbox, sent, criteria, domains)?;
        let result = run(query).await?;
        anyhow::Ok(result.rows.iter().filter_map(|row| integer(row, "uid")).filter(|uid| *uid > 0).collect())
    };
    search.await.unwrap_or_else(|error| {
        logger::error_with("Failed to search mails by UID", json!({}), &error);
        Vec::new()
    })
}

/// Every UID the mailbox shows, ascending: the sequence-number map of an
/// IMAP session. A database fault reads as an empty mailbox.
pub async fn get_all_uids(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Vec<i64> {
    match run(build_all_uids_query(user_id, mailbox, sent, domains)).await {
        Ok(result) => result.rows.iter().map(|row| integer(row, "uid").unwrap_or(0)).collect(),
        Err(error) => {
            logger::error_with("Failed to get all UIDs", json!({}), &error);
            Vec::new()
        }
    }
}

/// A mail's UID in a mailbox and its flags, for an untagged `FETCH (FLAGS …)`
/// pushed to IDLE sessions after a flag changed outside IMAP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailFlagUpdate {
    pub mail_id: String,
    pub uid: i64,
    pub read: bool,
    pub saved: bool,
    pub deleted: bool,
    pub draft: bool,
    pub answered: bool,
}

/// The UID and flags of the named mails as the mailbox shows them. A mail the
/// mailbox does not hold is left out. A database fault reads as none.
pub async fn get_mail_flag_updates<S: AsRef<str>>(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    mail_ids: &[S],
    domains: Option<&[String]>,
) -> Vec<MailFlagUpdate> {
    if mail_ids.is_empty() {
        return Vec::new();
    }
    let query = build_mail_flag_updates_query(user_id, mailbox, sent, mail_ids, domains);
    match run(query).await {
        Ok(result) => result
            .rows
            .iter()
            .map(|row| MailFlagUpdate {
                mail_id: text(row, MAIL_ID),
                uid: integer(row, "uid").unwrap_or(0),
                read: truthy(row.get(READ)),
                saved: truthy(row.get(SAVED)),
                deleted: truthy(row.get(DELETED)),
                draft: truthy(row.get(DRAFT)),
                answered: truthy(row.get(ANSWERED)),
            })
            .collect(),
        Err(error) => {
            logger::error_with("Failed to get mail flag updates", json!({}), &error);
            Vec::new()
        }
    }
}

/// The UID of the mailbox's lowest-UID unread message, or `None` when every
/// message is read. The SELECT response code `[UNSEEN <seq>]` carries that
/// message's sequence number, never the unread count. A database fault reads
/// as `None`.
pub async fn get_first_unseen_uid(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Option<i64> {
    match run(build_first_unseen_uid_query(user_id, mailbox, sent, domains)).await {
        Ok(result) => result.rows.first().and_then(|row| integer(row, "uid")),
        Err(error) => {
            logger::error_with("Failed to get first unseen UID", json!({}), &error);
            None
        }
    }
}

// ---------------------------------------------------------------------------
// EXPUNGE
// ---------------------------------------------------------------------------

/// What an expunge writes: the soft-delete mark, the database clock, and a
/// fresh mod-sequence so the removal advances HIGHESTMODSEQ (RFC 7162) and a
/// resyncing client detects it.
async fn expunged_data(user_id: &str) -> DbResult<[(&'static str, SetValue); 3]> {
    Ok([
        (EXPUNGED, SetValue::from(true)),
        (UPDATED, SetValue::DbNow),
        (MODSEQ, SetValue::from(get_next_modseq(user_id).await?)),
    ])
}

/// Which of the mails a lookup found an expunge may still mark.
#[derive(Clone, Copy)]
enum ExpungeGuard {
    /// Every one: MOVE removes its source whatever the flags.
    Found,
    /// Those still `\Deleted` and not yet expunged when the UPDATE runs.
    StillDeleted,
    /// Those not yet expunged: a scoped domain-view expunge, whose lookup
    /// already applied the `\Deleted` test (`expungeSelected`).
    NotExpunged,
}

/// Marks the mails `lookup` finds expunged, and returns the UID each held in
/// the box. Nothing is reserved or written when it finds none.
async fn expunge_mapped(user_id: &str, lookup: Query, guard: ExpungeGuard) -> DbResult<Vec<i64>> {
    let selected = run(lookup).await?;
    if selected.rows.is_empty() {
        return Ok(Vec::new());
    }
    let mail_ids: Vec<String> = selected.rows.iter().map(|row| text(row, MAIL_ID)).collect();
    let uids_by_mail_id: HashMap<&str, Option<i64>> =
        mail_ids.iter().map(String::as_str).zip(selected.rows.iter().map(|row| integer(row, "uid"))).collect();

    let filters: Vec<(&str, Filter)> = match guard {
        ExpungeGuard::Found => vec![(MAIL_ID, Filter::any_of(&mail_ids))],
        ExpungeGuard::StillDeleted => vec![
            (USER_ID, Filter::from(user_id)),
            (MAIL_ID, Filter::any_of(&mail_ids)),
            (DELETED, Filter::from(true)),
            (EXPUNGED, Filter::from(false)),
        ],
        ExpungeGuard::NotExpunged => vec![
            (USER_ID, Filter::from(user_id)),
            (MAIL_ID, Filter::any_of(&mail_ids)),
            (EXPUNGED, Filter::from(false)),
        ],
    };
    let rows = mails_table().update_where(&filters, &expunged_data(user_id).await?, &[MAIL_ID]).await?;
    // The UPDATE returns ids; the UIDs the client knows them by come from
    // the lookup.
    Ok(rows
        .iter()
        .filter_map(|row| uids_by_mail_id.get(row.get(MAIL_ID).and_then(Value::as_str)?).copied().flatten())
        .collect())
}

async fn expunge_domain(user_id: &str, filters: &[(&str, Filter)]) -> DbResult<Vec<i64>> {
    let rows = mails_table().update_where(filters, &expunged_data(user_id).await?, &[UID_DOMAIN]).await?;
    Ok(rows.iter().map(|row| integer(row, UID_DOMAIN).unwrap_or(0)).collect())
}

/// EXPUNGE / CLOSE: marks the mailbox's `\Deleted` messages expunged (the rows
/// stay) and returns their UIDs. Fails on a database fault, so the caller
/// answers `NO` rather than reporting a removal that did not happen.
///
/// Only the unified Sent view takes the single UPDATE. INBOX and the utility
/// views first look up their `\Deleted` mails less those filed somewhere
/// else, which they list but must not destroy
/// (`build_expunge_deleted_inbox_query`); a mapped box joins its own rows.
///
/// A login scoped to some `domains` expunges only their mail; on the unified
/// Sent view the filter bag cannot carry that predicate, so the rows are
/// selected and expunged by id.
pub async fn expunge_deleted_mails(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    domains: Option<&[String]>,
) -> DbResult<Vec<i64>> {
    let expunged = if !uses_domain_uid_space(mailbox) {
        expunge_mapped(
            user_id,
            build_expunge_deleted_select_query(user_id, mailbox, sent, domains),
            ExpungeGuard::StillDeleted,
        )
        .await
    } else if let (true, Some(domains)) = (sent, domains) {
        let scoped = build_scoped_expunge_deleted_select_query(user_id, mailbox, sent, domains);
        expunge_mapped(user_id, scoped, ExpungeGuard::NotExpunged).await
    } else if sent {
        expunge_domain(user_id, &build_expunge_deleted_filters(user_id, mailbox, sent)).await
    } else {
        expunge_mapped(
            user_id,
            build_expunge_deleted_inbox_query(user_id, mailbox, sent, domains),
            ExpungeGuard::StillDeleted,
        )
        .await
    };
    if let Err(error) = &expunged {
        logger::error_with("Failed to expunge deleted mails", json!({}), error);
    }
    expunged
}

/// Marks the named UIDs of one mailbox expunged, whatever their `\Deleted`
/// flag, and returns the UIDs it marked: fewer than asked when some were
/// already gone. This is MOVE's removal of its source. RFC 6851 §3.3 rules
/// out STORE `\Deleted` plus EXPUNGE, which would also remove messages that
/// were already flagged.
///
/// Fails on a database fault, so that a MOVE is not reported done.
pub async fn expunge_mails_by_uid(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    uids: &[i64],
    domains: Option<&[String]>,
) -> DbResult<Vec<i64>> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    // Only the unified Sent view, unscoped, takes the single UPDATE: the
    // received side's views number a sent mail filed into INBOX by its
    // `uid_inbox`, which the filter bag cannot name.
    let expunged = match domains {
        None if sent && uses_domain_uid_space(mailbox) => {
            expunge_domain(user_id, &build_expunge_uids_filters(user_id, mailbox, sent, uids)).await
        }
        _ if uses_domain_uid_space(mailbox) => {
            let lookup = build_domain_expunge_uids_select_query(user_id, mailbox, sent, uids, domains);
            expunge_mapped(user_id, lookup, ExpungeGuard::NotExpunged).await
        }
        _ => {
            let lookup = build_expunge_uids_select_query(user_id, mailbox, sent, uids, domains);
            expunge_mapped(user_id, lookup, ExpungeGuard::Found).await
        }
    };
    if let Err(error) = &expunged {
        logger::error_with("Failed to expunge mails by UID", json!({ "uids": uids }), error);
    }
    expunged
}

/// A switch for tests that answer the pool from a script: the script lives in
/// the calling task, so a range read has to run there too instead of on the
/// task the single flight spawns.
#[cfg(test)]
pub(crate) mod testing {
    use std::future::Future;

    tokio::task_local! {
        static INLINE: ();
    }

    pub(crate) fn reads_inline() -> bool {
        INLINE.try_with(|_| ()).is_ok()
    }

    /// Runs `work` with every range read it makes kept on its own task.
    pub(crate) async fn with_inline_reads<F: Future>(work: F) -> F::Output {
        INLINE.scope((), work).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use futures_util::TryStreamExt;

    use super::super::counters::{build_modseq_query, write_mailbox_uid};
    use super::super::table::script::{fault, rows, with_script};
    use super::testing::with_inline_reads;
    use super::*;
    use crate::imap::types::SequenceRange;
    use crate::imap::util::JsDate;
    use crate::postgres::pool::test_database;
    use crate::postgres::repositories::mails::imap_query::{DateKey, TextKey};
    use crate::postgres::{pool, schema, Executor, Param, Statement};

    const USER: &str = "11111111-1111-4111-8111-111111111111";
    const MAIL: &str = "22222222-2222-4222-8222-222222222222";
    const OTHER_MAIL: &str = "33333333-3333-4333-8333-333333333333";

    /// Whether `statement` is the one `expected` is.
    fn is(statement: &Statement, expected: impl Into<Statement>) -> bool {
        format!("{statement:?}") == format!("{:?}", expected.into())
    }

    // STORE operation types
    //
    // The clause itself is applied to a row of flags.

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Flags {
        read: bool,
        saved: bool,
        deleted: bool,
        draft: bool,
        answered: bool,
    }

    const fn flags(read: bool, saved: bool, deleted: bool, draft: bool, answered: bool) -> Flags {
        Flags { read, saved, deleted, draft, answered }
    }

    fn apply(operation: StoreOperationType, named: &[&str], current: Flags) -> Flags {
        let mut result = current;
        for (column, value) in build_flag_set_clause(operation, named) {
            match column {
                "read" => result.read = value,
                "saved" => result.saved = value,
                "deleted" => result.deleted = value,
                "draft" => result.draft = value,
                "answered" => result.answered = value,
                other => panic!("no flag column {other}"),
            }
        }
        result
    }

    #[test]
    fn flags_replaces_all_flags_with_the_specified_flags() {
        let current = flags(true, true, false, false, true);
        assert_eq!(
            apply(StoreOperationType::Flags, &["\\Seen", "\\Deleted"], current),
            flags(true, false, true, false, false)
        );
    }

    #[test]
    fn flags_clears_all_flags_when_the_flag_list_is_empty() {
        let current = flags(true, true, true, true, true);
        assert_eq!(apply(StoreOperationType::Flags, &[], current), flags(false, false, false, false, false));
    }

    #[test]
    fn add_sets_flags_without_affecting_others() {
        let current = flags(false, true, false, false, false);
        assert_eq!(
            apply(StoreOperationType::Add, &["\\Seen", "\\Deleted"], current),
            flags(true, true, true, false, false)
        );
    }

    #[test]
    fn add_does_not_change_flags_that_are_already_set() {
        let current = flags(true, true, false, false, false);
        assert_eq!(apply(StoreOperationType::Add, &["\\Seen"], current), current);
    }

    #[test]
    fn add_handles_an_empty_flag_list_without_changes() {
        let current = flags(true, false, false, true, false);
        assert_eq!(apply(StoreOperationType::Add, &[], current), current);
    }

    #[test]
    fn remove_clears_flags_without_affecting_others() {
        let current = flags(true, true, true, false, true);
        assert_eq!(
            apply(StoreOperationType::Remove, &["\\Seen", "\\Answered"], current),
            flags(false, true, true, false, false)
        );
    }

    #[test]
    fn remove_does_not_change_flags_that_are_already_unset() {
        let current = flags(false, true, false, false, false);
        assert_eq!(apply(StoreOperationType::Remove, &["\\Seen"], current), current);
    }

    #[test]
    fn remove_handles_an_empty_flag_list_without_changes() {
        let current = flags(true, false, false, true, false);
        assert_eq!(apply(StoreOperationType::Remove, &[], current), current);
    }

    #[test]
    fn marking_as_read_does_not_mark_as_deleted() {
        let result = apply(StoreOperationType::Add, &["\\Seen"], flags(false, false, false, false, false));
        assert!(result.read);
        assert!(!result.deleted);
    }

    #[test]
    fn marking_for_deletion_keeps_the_read_status() {
        let current = flags(true, true, false, false, false);
        assert_eq!(apply(StoreOperationType::Add, &["\\Deleted"], current), flags(true, true, true, false, false));
    }

    #[test]
    fn undeleting_a_message_keeps_the_read_status() {
        let result = apply(StoreOperationType::Remove, &["\\Deleted"], flags(true, false, true, false, false));
        assert!(!result.deleted);
        assert!(result.read);
    }

    // build_flag_set_clause — empty/unknown-only STORE is a no-op

    #[test]
    fn returns_nothing_for_add_or_remove_with_an_empty_flag_list() {
        assert!(build_flag_set_clause::<&str>(StoreOperationType::Add, &[]).is_empty());
        assert!(build_flag_set_clause::<&str>(StoreOperationType::Remove, &[]).is_empty());
    }

    #[test]
    fn returns_nothing_for_add_with_only_unknown_or_custom_keywords() {
        assert!(build_flag_set_clause(StoreOperationType::Add, &["\\CustomKeyword", "Foo"]).is_empty());
        // Flag names are matched as written.
        assert!(build_flag_set_clause(StoreOperationType::Add, &["\\seen", "\\SEEN"]).is_empty());
    }

    #[test]
    fn never_assigns_the_updated_stamp_itself() {
        for operation in [StoreOperationType::Add, StoreOperationType::Remove, StoreOperationType::Flags] {
            for named in [vec![], vec!["Foo"], vec!["\\Seen"]] {
                assert!(!build_flag_set_clause(operation, &named).iter().any(|(column, _)| *column == UPDATED));
            }
        }
    }

    #[test]
    fn still_assigns_real_columns_when_a_flag_is_recognized() {
        assert_eq!(build_flag_set_clause(StoreOperationType::Add, &["\\Seen"]), vec![("read", true)]);
        assert_eq!(
            build_flag_set_clause(StoreOperationType::Add, &["\\Seen", "\\Deleted"]),
            vec![("read", true), ("deleted", true)]
        );
        assert_eq!(build_flag_set_clause(StoreOperationType::Remove, &["\\Flagged"]), vec![("saved", false)]);
        // The assignments come in column order, not in the order named.
        assert_eq!(
            build_flag_set_clause(StoreOperationType::Add, &["\\Answered", "\\Draft", "\\Seen"]),
            vec![("read", true), ("draft", true), ("answered", true)]
        );
    }

    #[test]
    fn flags_replace_mode_is_always_a_full_assignment() {
        assert_eq!(
            build_flag_set_clause::<&str>(StoreOperationType::Flags, &[]),
            vec![("read", false), ("saved", false), ("deleted", false), ("draft", false), ("answered", false)]
        );
        assert_eq!(
            build_flag_set_clause(StoreOperationType::Flags, &["\\Draft"]),
            vec![("read", false), ("saved", false), ("deleted", false), ("draft", true), ("answered", false)]
        );
    }

    #[test]
    fn the_operation_of_a_store_item_drops_its_silent_suffix() {
        for operation in StoreOperation::ALL {
            let base = operation.as_str().replace(".SILENT", "");
            assert_eq!(StoreOperationType::from(operation).as_str(), base);
            assert_eq!(StoreOperationType::parse(&base), Some(StoreOperationType::from(operation)));
        }
        assert_eq!(StoreOperationType::parse("FLAGS.SILENT"), None);
    }

    // set_mail_flags over a scripted pool

    fn flag_row(uid: i64, modseq: i64) -> Value {
        json!({ "mail_id": MAIL, "uid": uid, "read": true, "saved": false, "deleted": false, "draft": false, "answered": true, "modseq": modseq })
    }

    fn matched_row(mail_id: &str, uid: i64) -> Value {
        json!({ "mail_id": mail_id, "uid": uid })
    }

    #[tokio::test]
    async fn a_no_op_store_runs_the_select_and_never_the_update() {
        let (result, trace) = with_script(
            vec![rows(json!([flag_row(4, 7)]))],
            set_mail_flags::<&str>(USER, None, false, 1.0, 9.0, &["Foo"], true, StoreOperationType::Add, None, None),
        )
        .await;
        assert_eq!(trace.len(), 1);
        assert!(is(&trace[0], build_set_mail_flags_queries(USER, None, false, 1, 9, true, &[], None).select));
        assert_eq!(
            result.updated,
            vec![UpdatedMailFlags {
                mail_id: MAIL.to_string(),
                uid: 4,
                read: true,
                saved: false,
                deleted: false,
                draft: false,
                answered: true,
                modseq: 7,
            }]
        );
        assert!(result.failed.is_empty());
    }

    #[tokio::test]
    async fn a_conditional_no_op_still_names_the_rows_that_moved_on() {
        let (result, trace) = with_script(
            vec![rows(json!([flag_row(4, 7), flag_row(5, 8), flag_row(6, 9)]))],
            set_mail_flags::<&str>(USER, Some("Archive"), false, 1.0, 9.0, &[], true, StoreOperationType::Remove, Some(8.0), None),
        )
        .await;
        assert_eq!(trace.len(), 1);
        assert_eq!(result.updated.iter().map(|row| row.uid).collect::<Vec<_>>(), vec![4, 5]);
        assert_eq!(result.failed, vec![6]);
    }

    #[tokio::test]
    async fn an_unconditional_store_reserves_one_mod_sequence_and_updates_once() {
        let (result, trace) = with_script(
            vec![rows(json!([{ "next_uid": 12 }])), rows(json!([flag_row(4, 12), flag_row(5, 12)]))],
            set_mail_flags(USER, None, false, 3.0, 9.0, &["\\Seen"], true, StoreOperationType::Add, None, None),
        )
        .await;
        assert_eq!(trace.len(), 2);
        assert!(is(&trace[0], build_modseq_query(USER)));
        let queries = build_set_mail_flags_queries(USER, None, false, 3, 9, true, &[("read", true)], None);
        assert!(is(&trace[1], queries.update(12).unwrap()));
        assert_eq!(result.updated.len(), 2);
        assert!(result.failed.is_empty());
    }

    #[tokio::test]
    async fn a_mapped_store_reads_what_it_addresses_then_updates_it_by_id() {
        let (result, trace) = with_script(
            vec![
                rows(json!([{ "next_uid": 12 }])),
                rows(json!([matched_row(MAIL, 4), matched_row(OTHER_MAIL, 5)])),
                rows(json!([flag_row(4, 12)])),
            ],
            set_mail_flags(USER, Some("Archive"), false, 1.0, 2.0, &["\\Seen"], false, StoreOperationType::Add, None, None),
        )
        .await;
        assert_eq!(trace.len(), 3);
        let queries = build_set_mail_flags_queries(USER, Some("Archive"), false, 1, 2, false, &[("read", true)], None);
        assert!(is(&trace[1], queries.matched_uid.clone()));
        assert!(is(&trace[2], queries.update_matched(&[MAIL, OTHER_MAIL], 12, None)));
        // A row that left the box in between is neither updated nor failed.
        assert_eq!(result.updated.iter().map(|row| row.uid).collect::<Vec<_>>(), vec![4]);
        assert!(result.failed.is_empty());
    }

    #[tokio::test]
    async fn a_conditional_store_reports_what_it_matched_and_did_not_update() {
        let (result, trace) = with_script(
            vec![
                rows(json!([{ "next_uid": 20 }])),
                rows(json!([matched_row(MAIL, 4), matched_row(OTHER_MAIL, 5), matched_row(USER, 6)])),
                rows(json!([flag_row(5, 20)])),
            ],
            set_mail_flags(
                USER,
                Some("Archive"),
                false,
                4.0,
                6.0,
                &["\\Deleted"],
                true,
                StoreOperationType::Add,
                Some(15.0),
                None,
            ),
        )
        .await;
        assert_eq!(trace.len(), 3);
        let queries = build_set_mail_flags_queries(USER, Some("Archive"), false, 4, 6, true, &[("deleted", true)], None);
        assert!(is(&trace[1], queries.matched_uid.clone()));
        assert!(is(&trace[2], queries.update_matched(&[MAIL, OTHER_MAIL, USER], 20, Some(15))));
        assert_eq!(result.updated.iter().map(|row| row.uid).collect::<Vec<_>>(), vec![5]);
        assert_eq!(result.failed, vec![4, 6]);
    }

    #[tokio::test]
    async fn a_guarded_store_on_a_domain_view_takes_the_matched_rows_by_id() {
        let (result, trace) = with_script(
            vec![rows(json!([{ "next_uid": 20 }])), rows(json!([matched_row(MAIL, 4)])), rows(json!([]))],
            set_mail_flags(USER, None, true, 2.0, 2.0, &["\\Seen"], false, StoreOperationType::Add, Some(3.0), None),
        )
        .await;
        let queries = build_set_mail_flags_queries(USER, None, true, 2, 2, false, &[("read", true)], None);
        assert!(is(&trace[1], queries.matched_uid.clone()));
        assert!(is(&trace[2], queries.update_matched(&[MAIL], 20, Some(3))));
        assert_eq!(result, SetMailFlagsResult { updated: Vec::new(), failed: vec![4] });
    }

    #[tokio::test]
    async fn a_store_that_addresses_nothing_writes_nothing_after_its_reservation() {
        let (result, trace) = with_script(
            vec![rows(json!([{ "next_uid": 20 }])), rows(json!([]))],
            set_mail_flags(USER, Some("Archive"), false, 50.0, 60.0, &["\\Seen"], true, StoreOperationType::Add, Some(9.0), None),
        )
        .await;
        assert_eq!(trace.len(), 2);
        assert_eq!(result, SetMailFlagsResult::default());
    }

    #[tokio::test]
    async fn a_sequence_store_addresses_an_offset_and_a_count() {
        let (_, trace) = with_script(
            vec![rows(json!([]))],
            set_mail_flags::<&str>(USER, None, true, 3.0, 9.0, &[], false, StoreOperationType::Add, None, None),
        )
        .await;
        assert!(is(&trace[0], build_set_mail_flags_queries(USER, None, true, 3, 9, false, &[], None).select));
    }

    #[tokio::test]
    async fn a_store_on_numbers_the_database_cannot_take_fails_after_its_reservation() {
        for (start, end, use_uid) in [(1e21, f64::INFINITY, true), (1.5, 2.0, true), (0.0, 2.0, false), (3.0, 1.0, false)] {
            let (result, trace) = with_script(
                vec![rows(json!([{ "next_uid": 3 }]))],
                set_mail_flags(USER, None, false, start, end, &["\\Seen"], use_uid, StoreOperationType::Add, None, None),
            )
            .await;
            // The mod-sequence is reserved before the numbers are refused.
            assert_eq!(trace.len(), 1);
            assert_eq!(result, SetMailFlagsResult::default());
        }
        // A domain box's UIDs were an INTEGER column, and a UID range past it
        // is refused the same way; a mapped box's were a BIGINT, and take it.
        let star = 9_007_199_254_740_991.0;
        let (result, trace) = with_script(
            vec![rows(json!([{ "next_uid": 3 }]))],
            set_mail_flags(USER, None, false, 1.0, star, &["\\Seen"], true, StoreOperationType::Add, None, None),
        )
        .await;
        assert_eq!((trace.len(), result), (1, SetMailFlagsResult::default()));
        let (_, trace) = with_script(
            vec![rows(json!([{ "next_uid": 3 }])), rows(json!([]))],
            set_mail_flags(USER, Some("Archive"), false, 1.0, star, &["\\Seen"], true, StoreOperationType::Add, None, None),
        )
        .await;
        assert_eq!(trace.len(), 2);
        // A no-op reserves nothing, and asks nothing either.
        let (result, trace) = with_script(
            vec![],
            set_mail_flags::<&str>(USER, None, false, 1.5, 2.0, &[], true, StoreOperationType::Add, None, None),
        )
        .await;
        assert!(trace.is_empty());
        assert_eq!(result, SetMailFlagsResult::default());
        // An UNCHANGEDSINCE that is not a whole number fails the guarded
        // UPDATE, after the matched rows are read.
        let (result, trace) = with_script(
            vec![rows(json!([{ "next_uid": 3 }])), rows(json!([matched_row(MAIL, 4)]))],
            set_mail_flags(USER, None, false, 1.0, 9.0, &["\\Seen"], true, StoreOperationType::Add, Some(2.5), None),
        )
        .await;
        assert_eq!(trace.len(), 2);
        assert_eq!(result, SetMailFlagsResult::default());
    }

    #[tokio::test]
    async fn a_failed_store_reads_as_one_that_addressed_nothing() {
        let (result, _) = with_script(
            vec![fault("57014")],
            set_mail_flags(USER, None, false, 1.0, 2.0, &["\\Seen"], true, StoreOperationType::Flags, None, None),
        )
        .await;
        assert_eq!(result, SetMailFlagsResult::default());
        let (result, _) = with_script(
            vec![rows(json!([{ "next_uid": 3 }])), rows(json!([matched_row(MAIL, 4)])), fault("57014")],
            set_mail_flags(USER, Some("Archive"), false, 1.0, 2.0, &["\\Seen"], true, StoreOperationType::Flags, None, None),
        )
        .await;
        assert_eq!(result, SetMailFlagsResult::default());
    }

    #[test]
    fn a_store_window_round_trips_through_its_ends() {
        for (start, end, use_uid) in [(3.0, 9.0, true), (3.0, 9.0, false), (1.0, 1.0, false), (4.0, 3.0, false), (9e18, 9.2e18, false)] {
            let window = Window::of(start, end, use_uid).unwrap();
            let (start, end) = store_ends(window);
            assert_eq!(Window::of_store(start, end, use_uid), window);
        }
        // An end past the largest integer is cut to it: nothing is out there.
        let window = Window::Positions { offset: i64::MAX as u64 - 1, limit: 5 };
        assert_eq!(store_ends(window), (i64::MAX, i64::MAX));
    }

    // page_by_code_points reassembles the column exactly

    /// `substr(col, offset, take)` over a string: 1-indexed, counting
    /// characters, empty once the offset is past the end.
    async fn drain(stored: &str, chunk_chars: usize) -> (String, Vec<usize>) {
        let offsets = Mutex::new(Vec::new());
        let chunks: Vec<String> = page_by_code_points(
            |offset, take| {
                offsets.lock().unwrap().push(offset);
                let chunk: String = stored.chars().skip(offset.saturating_sub(1)).take(take).collect();
                async move { Ok::<_, DbError>(chunk) }
            },
            chunk_chars,
        )
        .try_collect()
        .await
        .unwrap();
        (chunks.concat(), offsets.into_inner().unwrap())
    }

    #[tokio::test]
    async fn round_trips_a_pure_ascii_column() {
        let body = "abcdefghij".repeat(50);
        let (out, offsets) = drain(&body, 100).await;
        assert_eq!(out, body);
        assert_eq!(offsets[..5], [1, 101, 201, 301, 401]);
    }

    #[tokio::test]
    async fn round_trips_a_column_whose_chunks_contain_astral_characters() {
        let body = "ab🙂cd🙂ef🙂gh🙂".repeat(60);
        let (out, offsets) = drain(&body, 100).await;
        assert_eq!(out, body);
        assert_eq!(out.len(), body.len());
        // Offsets advance by characters, not by UTF-16 units.
        assert_eq!(offsets[..5], [1, 101, 201, 301, 401]);
    }

    #[tokio::test]
    async fn does_not_drop_the_character_sitting_exactly_on_a_chunk_boundary() {
        let body = format!("{}🙂{}🙂{}", "x".repeat(9), "y".repeat(9), "z".repeat(9));
        let (out, _) = drain(&body, 10).await;
        assert_eq!(out, body);
        assert_eq!(out.chars().count(), body.chars().count());
    }

    #[tokio::test]
    async fn terminates_on_a_final_chunk_that_is_short_in_code_points() {
        // 12 characters, 16 UTF-16 units, 24 bytes: only the character count
        // is below the chunk size.
        let body = "ab🙂cd🙂ef🙂gh🙂";
        let (out, offsets) = drain(body, 16).await;
        assert_eq!(out, body);
        assert_eq!(offsets.len(), 1);
    }

    #[tokio::test]
    async fn handles_a_column_that_is_entirely_astral_characters() {
        let body = "🙂".repeat(250);
        let (out, offsets) = drain(&body, 100).await;
        assert_eq!(out, body);
        assert_eq!(out.len(), 1000);
        assert_eq!(offsets[..3], [1, 101, 201]);
    }

    #[tokio::test]
    async fn mixes_multi_byte_bmp_and_astral_characters_without_drift() {
        let body = "café ☕ 日本語 😀 ".repeat(500);
        let (out, _) = drain(&body, PG_TEXT_CHUNK_CHARS).await;
        assert_eq!(out, body);
        assert_eq!(out.len(), body.len());
    }

    #[tokio::test]
    async fn returns_nothing_for_an_absent_column_without_paging_forever() {
        let (out, offsets) = drain("", 100).await;
        assert_eq!(out, "");
        assert_eq!(offsets.len(), 1);
    }

    #[tokio::test]
    async fn stops_after_one_read_when_the_column_is_exactly_one_short_chunk() {
        let (out, offsets) = drain("abc", 100).await;
        assert_eq!(out, "abc");
        assert_eq!(offsets, vec![1]);
    }

    #[tokio::test]
    async fn pages_once_more_when_the_column_ends_on_a_chunk_boundary() {
        let (out, offsets) = drain(&"x".repeat(200), 100).await;
        assert_eq!(out.len(), 200);
        assert_eq!(offsets, vec![1, 101, 201]);
    }

    #[tokio::test]
    async fn a_failed_read_ends_the_stream_with_its_error() {
        let calls = Mutex::new(0);
        let mut chunks = std::pin::pin!(page_by_code_points(
            |_, take| {
                *calls.lock().unwrap() += 1;
                let first = *calls.lock().unwrap() == 1;
                async move {
                    if first {
                        Ok("y".repeat(take))
                    } else {
                        Err(DbError::new("connection lost"))
                    }
                }
            },
            4,
        ));
        assert_eq!(chunks.try_next().await.unwrap().as_deref(), Some("yyyy"));
        assert_eq!(chunks.try_next().await.unwrap_err().message, "connection lost");
        assert!(chunks.try_next().await.unwrap().is_none());
        assert_eq!(*calls.lock().unwrap(), 2);
    }

    // The readers over a scripted pool.

    #[tokio::test]
    async fn the_text_reader_pages_by_characters() {
        let (chunks, trace) = with_script(
            vec![rows(json!([{ "chunk": "ab🙂" }])), rows(json!([{ "chunk": "c" }]))],
            pg_text_chunks(MAIL, USER, TextColumn::Html, 3).try_collect::<Vec<String>>(),
        )
        .await;
        assert_eq!(chunks.unwrap(), vec!["ab🙂", "c"]);
        assert!(is(&trace[0], text_chunk_query(MAIL, USER, TextColumn::Html, 1, 3)));
        assert!(is(&trace[1], text_chunk_query(MAIL, USER, TextColumn::Html, 4, 3)));
    }

    #[tokio::test]
    async fn the_text_reader_reads_a_missing_row_as_an_empty_column() {
        let (chunks, trace) = with_script(
            vec![rows(json!([]))],
            pg_text_chunks(MAIL, USER, TextColumn::Text, PG_TEXT_CHUNK_CHARS).try_collect::<Vec<String>>(),
        )
        .await;
        assert!(chunks.unwrap().is_empty());
        assert!(is(&trace[0], text_chunk_query(MAIL, USER, TextColumn::Text, 1, 12000)));
    }

    #[tokio::test]
    async fn the_byte_reader_seeks_and_pages_by_bytes() {
        let (chunks, trace) = with_script(
            vec![rows(json!([{ "chunk": "616263" }])), rows(json!([{ "chunk": "f09f" }]))],
            pg_byte_chunks(MAIL, USER, TextColumn::Text, 7, 3).try_collect::<Vec<Vec<u8>>>(),
        )
        .await;
        assert_eq!(chunks.unwrap(), vec![b"abc".to_vec(), vec![0xf0, 0x9f]]);
        assert!(is(&trace[0], byte_chunk_query(MAIL, USER, TextColumn::Text, 7, 3)));
        assert!(is(&trace[1], byte_chunk_query(MAIL, USER, TextColumn::Text, 10, 3)));
    }

    #[tokio::test]
    async fn the_byte_reader_stops_on_an_empty_chunk_and_reports_a_fault() {
        let (chunks, trace) = with_script(
            vec![rows(json!([{ "chunk": "" }]))],
            pg_byte_chunks(MAIL, USER, TextColumn::Html, 1, PG_TEXT_CHUNK_BYTES).try_collect::<Vec<Vec<u8>>>(),
        )
        .await;
        assert!(chunks.unwrap().is_empty());
        assert!(is(&trace[0], byte_chunk_query(MAIL, USER, TextColumn::Html, 1, 49152)));

        let (chunks, _) = with_script(
            vec![rows(json!([{ "chunk": null }]))],
            pg_byte_chunks(MAIL, USER, TextColumn::Html, 1, 3).try_collect::<Vec<Vec<u8>>>(),
        )
        .await;
        assert!(chunks.unwrap().is_empty());

        let (chunks, _) = with_script(
            vec![fault("57014")],
            pg_byte_chunks(MAIL, USER, TextColumn::Html, 1, 3).try_collect::<Vec<Vec<u8>>>(),
        )
        .await;
        assert_eq!(chunks.unwrap_err().code.as_deref(), Some("57014"));
    }

    #[test]
    fn the_body_sources_of_a_message_segment_name_the_columns() {
        assert_eq!(TextColumn::from(BodySource::Text).as_str(), "text");
        assert_eq!(TextColumn::from(BodySource::Html).as_str(), "html");
    }

    // Counts, UID lists and flag pushes over a scripted pool.

    #[tokio::test]
    async fn counts_read_numbers_and_absorb_a_fault() {
        let (counts, trace) =
            with_script(vec![rows(json!([{ "total": 7, "unread": 2 }]))], count_messages(USER, None, false, None)).await;
        assert_eq!(counts, MessageCounts { total: 7, unread: 2 });
        assert!(is(&trace[0], build_count_messages_query(USER, None, false, None)));

        let (counts, _) = with_script(vec![rows(json!([{ "total": "12", "unread": null }]))], count_messages(USER, None, false, None)).await;
        assert_eq!(counts, MessageCounts { total: 12, unread: 0 });
        let (counts, _) = with_script(vec![rows(json!([]))], count_messages(USER, Some("Archive"), true, None)).await;
        assert_eq!(counts, MessageCounts::default());
        let (counts, _) = with_script(vec![fault("08006")], count_messages(USER, None, false, None)).await;
        assert_eq!(counts, MessageCounts::default());
    }

    #[tokio::test]
    async fn the_uid_list_absorbs_a_fault_as_an_empty_mailbox() {
        let (uids, trace) = with_script(
            vec![rows(json!([{ "uid": 4 }, { "uid": 8 }, { "uid": 15 }]))],
            get_all_uids(USER, Some("Archive"), false, None),
        )
        .await;
        assert_eq!(uids, vec![4, 8, 15]);
        assert!(is(&trace[0], build_all_uids_query(USER, Some("Archive"), false, None)));
        let (uids, _) = with_script(vec![fault("08006")], get_all_uids(USER, None, false, None)).await;
        assert!(uids.is_empty());
    }

    #[tokio::test]
    async fn the_first_unseen_uid_is_none_when_all_are_read_or_the_read_fails() {
        let (uid, trace) = with_script(vec![rows(json!([{ "uid": 42 }]))], get_first_unseen_uid(USER, None, false, None)).await;
        assert_eq!(uid, Some(42));
        assert!(is(&trace[0], build_first_unseen_uid_query(USER, None, false, None)));
        let (uid, _) = with_script(vec![rows(json!([]))], get_first_unseen_uid(USER, None, false, None)).await;
        assert_eq!(uid, None);
        let (uid, _) = with_script(vec![fault("08006")], get_first_unseen_uid(USER, None, false, None)).await;
        assert_eq!(uid, None);
    }

    #[tokio::test]
    async fn flag_updates_issue_no_statement_for_no_mails() {
        let (updates, trace) = with_script(vec![], get_mail_flag_updates::<&str>(USER, None, false, &[], None)).await;
        assert!(updates.is_empty());
        assert!(trace.is_empty());

        let (updates, trace) = with_script(
            vec![rows(json!([{ "mail_id": MAIL, "uid": 9, "read": true, "saved": false, "deleted": null, "draft": false, "answered": true }]))],
            get_mail_flag_updates(USER, Some("Archive"), false, &[MAIL, OTHER_MAIL], None),
        )
        .await;
        assert_eq!(
            updates,
            vec![MailFlagUpdate {
                mail_id: MAIL.to_string(),
                uid: 9,
                read: true,
                saved: false,
                deleted: false,
                draft: false,
                answered: true,
            }]
        );
        assert!(is(&trace[0], build_mail_flag_updates_query(USER, Some("Archive"), false, &[MAIL, OTHER_MAIL], None)));
        let (updates, _) = with_script(vec![fault("08006")], get_mail_flag_updates(USER, None, false, &[MAIL], None)).await;
        assert!(updates.is_empty());
    }

    // SEARCH over a scripted pool.

    #[tokio::test]
    async fn search_returns_the_positive_uids_and_absorbs_a_fault() {
        let criteria = [SimplifiedCriterion::text(TextKey::Subject, "x")];
        let (uids, trace) = with_script(
            vec![rows(json!([{ "uid": 0 }, { "uid": 3 }, { "uid": 5 }]))],
            search_mails_by_uid(USER, None, false, &criteria, None),
        )
        .await;
        assert_eq!(uids, vec![3, 5]);
        assert!(is(&trace[0], build_search_mails_by_uid_query(USER, None, false, &criteria, None).unwrap()));
        let (uids, _) = with_script(vec![fault("08006")], search_mails_by_uid(USER, None, false, &criteria, None)).await;
        assert!(uids.is_empty());
    }

    #[tokio::test]
    async fn a_search_on_an_invalid_date_matches_nothing_and_asks_nothing() {
        let criteria = [SimplifiedCriterion::Date { key: DateKey::Since, value: JsDate::invalid() }];
        let (uids, trace) = with_script(vec![], search_mails_by_uid(USER, None, false, &criteria, None)).await;
        assert!(uids.is_empty());
        assert!(trace.is_empty());
    }

    // Range reads over a scripted pool.

    #[tokio::test]
    async fn a_range_read_keys_validated_rows_by_mail_id_in_row_order() {
        // The read starts when it is called, so the call is made inside the
        // scopes.
        let (mails, trace) = with_inline_reads(with_script(
            vec![rows(json!([
                { "mail_id": OTHER_MAIL, "read": true, "uid_domain": 3 },
                { "mail_id": MAIL, "read": false, "uid_domain": 5 },
            ]))],
            async { get_mails_by_range(USER, None, false, 1.0, 9.0, true, &["read", "uid_domain"], None, None).await },
        ))
        .await;
        assert_eq!(mails.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>(), vec![OTHER_MAIL, MAIL]);
        assert_eq!(mails[0].1.read(), Some(true));
        assert_eq!(mails[1].1.uid_domain(), Some(5));
        assert_eq!(mails[1].1.subject(), None);
        let expected = build_mails_by_range_query(USER, None, false, 1.0, 9.0, true, &["read", "uid_domain"], None, None);
        assert!(is(&trace[0], expected.unwrap().query));
    }

    #[tokio::test]
    async fn a_range_read_with_a_bad_row_or_a_fault_reads_as_no_messages() {
        let (mails, _) = with_inline_reads(with_script(
            vec![rows(json!([{ "mail_id": MAIL, "read": "yes" }]))],
            async { get_mails_by_range(USER, None, false, 1.0, 9.0, true, &["read"], None, None).await },
        ))
        .await;
        assert!(mails.is_empty());
        let (mails, _) = with_inline_reads(with_script(
            vec![fault("08006")],
            async { get_mails_by_range(USER, Some("Archive"), true, 1.0, 9.0, false, &["*"], Some(4.0), None).await },
        ))
        .await;
        assert!(mails.is_empty());
    }

    #[tokio::test]
    async fn a_range_read_on_numbers_the_database_cannot_take_asks_nothing() {
        for (start, end, use_uid, changed_since) in
            [(1.5, 9.0, true, None), (0.0, 9.0, false, None), (1.0, f64::NAN, true, None), (1.0, 9.0, true, Some(0.5))]
        {
            let (mails, trace) = with_inline_reads(with_script(vec![], async {
                get_mails_by_range(USER, None, false, start, end, use_uid, &["read"], changed_since, None).await
            }))
            .await;
            assert!(mails.is_empty());
            assert!(trace.is_empty());
        }
    }

    #[test]
    fn identical_range_reads_share_a_key_whatever_order_their_fields_come_in() {
        let key = |fields: &[&str], changed_since| {
            let fields: Vec<String> = fields.iter().map(|field| field.to_string()).collect();
            inflight_key("u\"1", Some("Archive"), false, 1.0, 9_007_199_254_740_991.0, true, &fields, changed_since, None)
        };
        assert_eq!(
            key(&["uid_domain", "read", "Z"], None),
            r#"["u\"1","Archive",false,1,9007199254740991,true,["Z","read","uid_domain"],null,null]"#
        );
        // A scoped read is a different read from the whole store's.
        let scoped = inflight_key("u", None, false, 1.0, 2.0, true, &[], None, Some(&["a.test".to_string()]));
        assert_eq!(scoped, r#"["u",null,false,1,2,true,[],null,["a.test"]]"#);
        assert_eq!(key(&["read", "uid_domain"], Some(7.0)), key(&["uid_domain", "read"], Some(7.0)));
        assert_ne!(key(&["read"], None), key(&["read", "uid_domain"], None));
        assert_ne!(key(&["read"], None), key(&["read"], Some(0.0)));
        assert_eq!(
            inflight_key("u", None, true, f64::NAN, f64::INFINITY, false, &[], Some(-0.0), None),
            r#"["u",null,true,null,null,false,[],0,null]"#
        );
    }

    #[tokio::test]
    async fn concurrent_identical_range_reads_share_their_rows() {
        // The range is one the database cannot take, so the read is refused
        // and absorbed without a statement, and needs no pool: what matters
        // is that both callers hold the same result. On this test's one
        // thread the shared run starts only once both callers have joined it.
        let first = get_mails_by_range(USER, Some("coalesced"), false, 1.5, 2.0, true, &["read"], None, None);
        let second = get_mails_by_range(USER, Some("coalesced"), false, 1.5, 2.0, true, &["read"], None, None);
        let (first, second) = tokio::join!(first, second);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(first.is_empty());
    }

    // EXPUNGE over a scripted pool.

    #[tokio::test]
    async fn a_unified_sent_expunge_reserves_a_mod_sequence_then_marks_the_deleted_rows() {
        let (uids, trace) = with_script(
            vec![rows(json!([{ "next_uid": 31 }])), rows(json!([{ "uid_domain": 2 }, { "uid_domain": 7 }]))],
            expunge_deleted_mails(USER, None, true, None),
        )
        .await;
        assert_eq!(uids.unwrap(), vec![2, 7]);
        assert!(is(&trace[0], build_modseq_query(USER)));
        let update = mails_table()
            .prepare_update_where(
                &build_expunge_deleted_filters(USER, None, true),
                &[(EXPUNGED, SetValue::from(true)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(31))],
                &[UID_DOMAIN],
            )
            .unwrap()
            .unwrap();
        assert!(is(&trace[1], update));
    }

    #[tokio::test]
    async fn an_inbox_expunge_looks_up_what_inbox_may_remove_then_marks_it() {
        // A copy filed into Trash is listed in INBOX flagged \Deleted; the
        // lookup leaves it out, so it is never marked.
        for mailbox in [None, Some("Drafts"), Some("Junk")] {
            let (uids, trace) = with_script(
                vec![
                    rows(json!([{ "mail_id": MAIL, "uid": 2 }])),
                    rows(json!([{ "next_uid": 31 }])),
                    rows(json!([{ "mail_id": MAIL }])),
                ],
                expunge_deleted_mails(USER, mailbox, false, None),
            )
            .await;
            assert_eq!(uids.unwrap(), vec![2]);
            assert!(is(&trace[0], build_expunge_deleted_inbox_query(USER, mailbox, false, None)));
            assert_eq!(trace.len(), 3);
        }
    }

    #[tokio::test]
    async fn a_mapped_expunge_with_nothing_deleted_reserves_and_writes_nothing() {
        let (uids, trace) = with_script(vec![rows(json!([]))], expunge_deleted_mails(USER, Some("Archive"), false, None)).await;
        assert!(uids.unwrap().is_empty());
        assert_eq!(trace.len(), 1);
        assert!(is(&trace[0], build_expunge_deleted_select_query(USER, Some("Archive"), false, None)));
    }

    // Another client can clear \Deleted between the lookup and the UPDATE, so
    // the UPDATE asks again and only the rows it returns are reported.
    #[tokio::test]
    async fn a_mapped_expunge_marks_only_rows_still_deleted_and_reports_their_uids() {
        let (uids, trace) = with_script(
            vec![
                rows(json!([{ "mail_id": MAIL, "uid": 4 }, { "mail_id": OTHER_MAIL, "uid": 9 }])),
                rows(json!([{ "next_uid": 31 }])),
                rows(json!([{ "mail_id": OTHER_MAIL }])),
            ],
            expunge_deleted_mails(USER, Some("Archive"), false, None),
        )
        .await;
        assert_eq!(uids.unwrap(), vec![9]);
        let update = mails_table()
            .prepare_update_where(
                &[
                    (USER_ID, Filter::from(USER)),
                    (MAIL_ID, Filter::any_of(&[MAIL, OTHER_MAIL])),
                    (DELETED, Filter::from(true)),
                    (EXPUNGED, Filter::from(false)),
                ],
                &[(EXPUNGED, SetValue::from(true)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(31))],
                &[MAIL_ID],
            )
            .unwrap()
            .unwrap();
        assert!(is(&trace[2], update));
    }

    #[tokio::test]
    async fn a_move_removes_its_source_rows_whatever_their_flags() {
        let (uids, trace) = with_script(
            vec![rows(json!([{ "mail_id": MAIL, "uid": 4 }])), rows(json!([{ "next_uid": 31 }])), rows(json!([{ "mail_id": MAIL }]))],
            expunge_mails_by_uid(USER, Some("Archive"), false, &[4], None),
        )
        .await;
        assert_eq!(uids.unwrap(), vec![4]);
        let update = mails_table()
            .prepare_update_where(
                &[(MAIL_ID, Filter::any_of(&[MAIL]))],
                &[(EXPUNGED, SetValue::from(true)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(31))],
                &[MAIL_ID],
            )
            .unwrap()
            .unwrap();
        assert!(is(&trace[2], update));
    }

    #[tokio::test]
    async fn a_failed_expunge_reports_the_fault() {
        let (uids, _) = with_script(vec![fault("08006")], expunge_deleted_mails(USER, None, false, None)).await;
        assert_eq!(uids.unwrap_err().code.as_deref(), Some("08006"));
        let (uids, _) = with_script(
            vec![rows(json!([{ "mail_id": MAIL, "uid": 4 }])), fault("08006")],
            expunge_deleted_mails(USER, Some("Archive"), false, None),
        )
        .await;
        assert_eq!(uids.unwrap_err().code.as_deref(), Some("08006"));
    }

    #[tokio::test]
    async fn expunging_named_uids_asks_nothing_for_none_and_reports_a_fault() {
        let (uids, trace) = with_script(vec![], expunge_mails_by_uid(USER, None, false, &[], None)).await;
        assert!(uids.unwrap().is_empty());
        assert!(trace.is_empty());

        let (uids, trace) = with_script(
            vec![rows(json!([{ "next_uid": 40 }])), rows(json!([{ "uid_domain": 4 }]))],
            expunge_mails_by_uid(USER, None, true, &[4, 9], None),
        )
        .await;
        assert_eq!(uids.unwrap(), vec![4]);
        let update = mails_table()
            .prepare_update_where(
                &build_expunge_uids_filters(USER, None, true, &[4, 9]),
                &[(EXPUNGED, SetValue::from(true)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(40))],
                &[UID_DOMAIN],
            )
            .unwrap()
            .unwrap();
        assert!(is(&trace[1], update));

        let (uids, trace) = with_script(
            vec![
                rows(json!([{ "mail_id": MAIL, "uid": 4 }, { "mail_id": OTHER_MAIL, "uid": 9 }])),
                rows(json!([{ "next_uid": 41 }])),
                rows(json!([{ "mail_id": MAIL }, { "mail_id": OTHER_MAIL }])),
            ],
            expunge_mails_by_uid(USER, Some("Archive"), false, &[4, 9], None),
        )
        .await;
        assert_eq!(uids.unwrap(), vec![4, 9]);
        assert!(is(&trace[0], build_expunge_uids_select_query(USER, Some("Archive"), false, &[4, 9], None)));

        let (uids, _) = with_script(vec![fault("08006")], expunge_mails_by_uid(USER, None, false, &[4], None)).await;
        assert_eq!(uids.unwrap_err().code.as_deref(), Some("08006"));
        let (uids, trace) =
            with_script(vec![rows(json!([]))], expunge_mails_by_uid(USER, Some("Archive"), false, &[4], None)).await;
        assert!(uids.unwrap().is_empty());
        assert_eq!(trace.len(), 1);
    }

    #[test]
    fn every_future_can_cross_threads() {
        fn sendable<T: Send>(_: T) {}
        let criteria: Vec<SimplifiedCriterion> = Vec::new();
        let ids: Vec<String> = Vec::new();
        // `get_mails_by_range` and `set_mail_flags` declare theirs.
        sendable(count_messages(USER, None, false, None));
        sendable(search_mails_by_uid(USER, None, false, &criteria, None));
        sendable(get_all_uids(USER, None, false, None));
        sendable(get_mail_flag_updates(USER, None, false, &ids, None));
        sendable(get_first_unseen_uid(USER, None, false, None));
        sendable(expunge_deleted_mails(USER, None, false, None));
        sendable(expunge_mails_by_uid(USER, None, false, &[], None));
        sendable(pg_text_chunks(MAIL, USER, TextColumn::Text, PG_TEXT_CHUNK_CHARS));
        sendable(pg_byte_chunks(MAIL, USER, TextColumn::Text, 1, PG_TEXT_CHUNK_BYTES));
    }

    // Against a real database.

    async fn new_user(username: &str) -> String {
        let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
        pool().first(insert).await.unwrap().unwrap().text("user_id")
    }

    /// A mail of `user_id` with this message id and these columns, its
    /// subject keyed as a writer keys it.
    async fn new_mail(user_id: &str, message_id: &str, columns: &[(&str, Param)]) -> String {
        let subject = columns
            .iter()
            .find_map(|(name, value)| match value {
                Param::Text(text) if *name == "subject" => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        let mut data: Vec<(&str, Param)> = vec![
            ("user_id", user_id.into()),
            ("message_id", message_id.into()),
            ("thread_subject_key", schema::thread_subject_key(subject).into()),
        ];
        data.extend(columns.iter().cloned());
        let insert = schema::table("mails").insert(&data).returning(["mail_id"]);
        pool().first(insert).await.unwrap().unwrap().text("mail_id")
    }

    fn addressed(address: &str) -> Param {
        Param::json(&json!([{ "address": address }]))
    }

    /// `(read, saved, deleted, modseq, expunged)` of a stored mail.
    async fn stored(mail_id: &str) -> (bool, bool, bool, i64, bool) {
        let query = Query::table("mails")
            .key(mails().key([mail_id]))
            .columns(["read", "saved", "deleted", "modseq", "expunged"]);
        let row = pool().first(query).await.unwrap().unwrap();
        (row.bool("read"), row.bool("saved"), row.bool("deleted"), row.i64("modseq"), row.bool("expunged"))
    }

    /// The UIDs of the rows a STORE changed, ascending: an UPDATE returns
    /// its rows in no promised order.
    fn uids(rows: &[UpdatedMailFlags]) -> Vec<i64> {
        let mut uids: Vec<i64> = rows.iter().map(|row| row.uid).collect();
        uids.sort_unstable();
        uids
    }

    fn sorted(mut uids: Vec<i64>) -> Vec<i64> {
        uids.sort_unstable();
        uids
    }

    #[test]
    fn the_chunk_readers_page_a_stored_body() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("imap-chunks").await;
            let other = new_user("imap-chunks-other").await;
            // A backslash, multi-byte and astral characters.
            let body = format!("{}\\x ab🙂cd ☕ {}", "a".repeat(10), "z".repeat(7));
            let mail = new_mail(&user, "<chunks@imap.test>", &[("text", body.as_str().into()), ("html", "<p>é</p>".into())]).await;

            let chunks: Vec<String> = pg_text_chunks(&mail, &user, TextColumn::Text, 5).try_collect().await.unwrap();
            assert_eq!(chunks.concat(), body);
            assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 5));
            assert_eq!(chunks[0], "aaaaa");
            let html: Vec<String> = pg_text_chunks(&mail, &user, TextColumn::Html, PG_TEXT_CHUNK_CHARS).try_collect().await.unwrap();
            assert_eq!(html, vec!["<p>é</p>"]);

            let bytes = |start, take| pg_byte_chunks(&mail, &user, TextColumn::Text, start, take).try_collect::<Vec<Vec<u8>>>();
            let whole = bytes(1, 6).await.unwrap();
            assert_eq!(whole.concat(), body.as_bytes());
            assert!(whole.iter().all(|chunk| chunk.len() <= 6));
            assert_eq!(bytes(4, 3).await.unwrap().concat(), &body.as_bytes()[3..]);
            assert_eq!(bytes(1, PG_TEXT_CHUNK_BYTES).await.unwrap(), vec![body.as_bytes().to_vec()]);
            assert!(bytes(body.len() + 1, 3).await.unwrap().is_empty());

            // Another user's mail, or no mail, reads as an empty column.
            let foreign: Vec<String> = pg_text_chunks(&mail, &other, TextColumn::Text, 5).try_collect().await.unwrap();
            assert!(foreign.is_empty());
            let missing = "44444444-4444-4444-8444-444444444444";
            let none: Vec<Vec<u8>> = pg_byte_chunks(missing, &user, TextColumn::Text, 1, 3).try_collect().await.unwrap();
            assert!(none.is_empty());
        })
    }

    #[test]
    fn the_reads_list_what_each_box_shows() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("imap-reads").await;
            let mail = |number: u32, uid: i64, columns: Vec<(&'static str, Param)>| {
                let user = user.clone();
                async move {
                    let mut all: Vec<(&str, Param)> = vec![("uid_domain", uid.into())];
                    all.extend(columns);
                    new_mail(&user, &format!("<{number}@reads.imap.test>"), &all).await
                }
            };
            let report = mail(1, 1, vec![("read", true.into()), ("modseq", 3.into()), ("subject", "Quarterly report".into()), ("to_address", addressed("a@one.test"))]).await;
            let lunch = mail(2, 2, vec![("modseq", 5.into()), ("subject", "Lunch".into()), ("to_address", addressed("b@two.test"))]).await;
            let spam = mail(3, 3, vec![("modseq", 6.into()), ("is_spam", true.into()), ("subject", "Win".into())]).await;
            let gone = mail(4, 4, vec![("expunged", true.into()), ("subject", "Old report".into())]).await;
            let draft = mail(5, 5, vec![("modseq", 9.into()), ("subject", "Report draft".into()), ("text", "hello".into()), ("to_address", addressed("a@one.test"))]).await;
            let sent = mail(6, 1, vec![("sent", true.into()), ("read", true.into())]).await;
            for (mail_id, uid) in [(&lunch, 10), (&draft, 11), (&spam, 12), (&gone, 13)] {
                write_mailbox_uid(&user, "Archive", mail_id, uid).await.unwrap();
            }
            let archive = Some("Archive");
            let one = vec!["one.test".to_string()];

            assert_eq!(count_messages(&user, None, false, None).await, MessageCounts { total: 3, unread: 2 });
            assert_eq!(count_messages(&user, archive, false, None).await, MessageCounts { total: 3, unread: 3 });
            assert_eq!(count_messages(&user, None, false, Some(&one)).await, MessageCounts { total: 2, unread: 1 });
            assert_eq!(count_messages(&user, Some("Junk"), false, None).await, MessageCounts { total: 1, unread: 1 });

            assert_eq!(get_all_uids(&user, None, false, None).await, vec![1, 2, 5]);
            assert_eq!(get_all_uids(&user, archive, false, None).await, vec![10, 11, 12]);
            assert_eq!(get_all_uids(&user, None, true, None).await, vec![1]);
            assert_eq!(get_first_unseen_uid(&user, None, false, None).await, Some(2));
            assert_eq!(get_first_unseen_uid(&user, archive, false, None).await, Some(10));
            assert_eq!(get_first_unseen_uid(&user, None, true, None).await, None);

            let search = |mailbox, criteria: Vec<SimplifiedCriterion>| {
                let user = user.clone();
                async move { search_mails_by_uid(&user, mailbox, false, &criteria, None).await }
            };
            let subject = |text| SimplifiedCriterion::text(TextKey::Subject, text);
            assert_eq!(search(None, vec![subject("REPORT")]).await, vec![1, 5]);
            assert_eq!(search(None, vec![SimplifiedCriterion::not(subject("report"))]).await, vec![2]);
            assert_eq!(
                search(None, vec![SimplifiedCriterion::or(subject("lunch"), SimplifiedCriterion::UidSet(vec![SequenceRange::single(5.0)]))]).await,
                vec![2, 5]
            );
            assert_eq!(search(None, vec![SimplifiedCriterion::UidSet(vec![SequenceRange::range(2.0, 9.0)])]).await, vec![2, 5]);
            assert_eq!(search(None, vec![SimplifiedCriterion::text(TextKey::Text, "hello")]).await, vec![5]);
            assert_eq!(search(None, vec![SimplifiedCriterion::bare("UNSEEN"), subject("report")]).await, vec![5]);
            assert_eq!(search(archive, vec![SimplifiedCriterion::UidSet(vec![SequenceRange::range(11.0, 12.0)])]).await, vec![11, 12]);
            assert_eq!(search(archive, vec![subject("report")]).await, vec![11]);
            assert!(search(None, vec![SimplifiedCriterion::bare("KEYWORD")]).await.is_empty());

            let mut updates = get_mail_flag_updates(&user, None, false, &[&report, &spam, &gone, &draft], None).await;
            updates.sort_by_key(|update| update.uid);
            assert_eq!(updates.iter().map(|update| update.uid).collect::<Vec<_>>(), vec![1, 3, 5]);
            assert!(updates[0].read && !updates[1].read);
            let updates = get_mail_flag_updates(&user, archive, false, &[&lunch, &gone, &sent], None).await;
            assert_eq!(updates.iter().map(|update| (update.mail_id.as_str(), update.uid)).collect::<Vec<_>>(), vec![(lunch.as_str(), 10)]);

            let range = |mailbox, start, end, use_uid, changed_since| {
                let user = user.clone();
                async move {
                    let fields = ["read", "uid_mailbox", "text_octets"];
                    let mails = get_mails_by_range(&user, mailbox, false, start, end, use_uid, &fields, changed_since, None).await;
                    mails.iter().map(|(_, mail)| (mail.uid_mailbox().unwrap_or(0), mail.read().unwrap_or(false))).collect::<Vec<_>>()
                }
            };
            assert_eq!(range(None, 1.0, f64::INFINITY, true, None).await, vec![(1, true), (2, false), (5, false)]);
            assert_eq!(range(None, 2.0, 3.0, false, None).await, vec![(2, false), (5, false)]);
            assert_eq!(range(None, 1.0, 9.0, true, Some(4.0)).await, vec![(2, false), (5, false)]);
            assert_eq!(range(None, 2.0, 2.0, false, Some(4.0)).await, vec![(5, false)]);
            assert_eq!(range(archive, 1.0, 9e9, true, None).await, vec![(10, false), (11, false), (12, false)]);
            assert_eq!(range(archive, 11.0, 12.0, true, Some(4.0)).await, vec![(11, false), (12, false)]);
            assert_eq!(range(archive, 3.0, 3.0, false, None).await, vec![(12, false)]);
            assert!(range(None, 1.5, 3.0, true, None).await.is_empty());
            let octets = get_mails_by_range(&user, None, false, 5.0, 5.0, true, &["text_octets", "html_octets"], None, None).await;
            assert_eq!((octets[0].1.text_octets(), octets[0].1.html_octets()), (Some(5), Some(0)));
        })
    }

    #[test]
    fn a_store_changes_the_flags_the_range_addresses() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("imap-store").await;
            let mut ids = Vec::new();
            for (uid, modseq) in [(1i64, 1i64), (2, 1), (3, 4)] {
                let columns = [("uid_domain", Param::from(uid)), ("modseq", Param::from(modseq))];
                ids.push(new_mail(&user, &format!("<{uid}@store.imap.test>"), &columns).await);
            }
            write_mailbox_uid(&user, "Archive", &ids[0], 7).await.unwrap();
            write_mailbox_uid(&user, "Archive", &ids[1], 8).await.unwrap();
            let store = |mailbox, start, end, use_uid, named: &'static [&'static str], operation, ceiling| {
                let user = user.clone();
                async move { set_mail_flags(&user, mailbox, false, start, end, named, use_uid, operation, ceiling, None).await }
            };
            use StoreOperationType::{Add, Flags, Remove};

            // One UPDATE, one fresh mod-sequence, past the highest stored.
            let seen = store(None, 1.0, 2.0, true, &["\\Seen"], Add, None).await;
            assert_eq!(uids(&seen.updated), vec![1, 2]);
            let modseq = seen.updated[0].modseq;
            assert_eq!(modseq, 5);
            assert!(seen.updated.iter().all(|row| row.read && row.modseq == modseq));
            assert_eq!(stored(&ids[0]).await, (true, false, false, 5, false));
            assert_eq!(stored(&ids[2]).await, (false, false, false, 4, false));

            // A no-op answers the current flags and reserves nothing.
            let current = store(None, 1.0, 3.0, true, &["Foo"], Add, None).await;
            assert_eq!(current.updated.iter().map(|row| (row.uid, row.read, row.modseq)).collect::<Vec<_>>(), vec![(1, true, 5), (2, true, 5), (3, false, 4)]);
            let guarded_no_op = store(None, 1.0, 3.0, true, &[], Add, Some(4.0)).await;
            assert_eq!((uids(&guarded_no_op.updated), sorted(guarded_no_op.failed)), (vec![3], vec![1, 2]));

            // UNCHANGEDSINCE leaves the newer rows alone and names them.
            let guarded = store(None, 1.0, 3.0, true, &["\\Flagged"], Add, Some(4.0)).await;
            assert_eq!((uids(&guarded.updated), sorted(guarded.failed)), (vec![3], vec![1, 2]));
            assert_eq!(guarded.updated[0].modseq, 6);
            assert!(guarded.updated[0].saved);
            assert_eq!(stored(&ids[0]).await, (true, false, false, 5, false));
            let none_pass = store(None, 1.0, 3.0, true, &["\\Flagged"], Add, Some(0.0)).await;
            assert_eq!((uids(&none_pass.updated), sorted(none_pass.failed)), (Vec::new(), vec![1, 2, 3]));

            // Sequence numbers count the box's rows.
            let unseen = store(None, 2.0, 3.0, false, &["\\Seen"], Remove, None).await;
            assert_eq!(uids(&unseen.updated), vec![2, 3]);
            assert!(unseen.updated.iter().all(|row| !row.read));

            // A mapped box numbers by its own UIDs.
            let replaced = store(Some("Archive"), 7.0, 8.0, true, &["\\Deleted"], Flags, None).await;
            assert_eq!(uids(&replaced.updated), vec![7, 8]);
            assert!(replaced.updated.iter().all(|row| row.deleted && !row.read && !row.saved));
            assert!(replaced.updated.iter().any(|row| row.uid == 7 && row.mail_id == ids[0]));
            let answered = store(Some("Archive"), 2.0, 2.0, false, &["\\Answered"], Add, None).await;
            assert_eq!(uids(&answered.updated), vec![8]);
            assert!(answered.updated[0].answered && answered.updated[0].deleted);
            let guarded = store(Some("Archive"), 1.0, 9.0, true, &["\\Seen"], Add, Some((answered.updated[0].modseq - 1) as f64)).await;
            assert_eq!((uids(&guarded.updated), guarded.failed), (vec![7], vec![8]));

            // Nothing addressed, or numbers the database cannot take.
            assert_eq!(store(None, 50.0, 60.0, true, &["\\Seen"], Add, None).await, SetMailFlagsResult::default());
            assert_eq!(store(Some("Archive"), 50.0, 60.0, true, &["\\Seen"], Add, None).await, SetMailFlagsResult::default());
            assert_eq!(store(None, 1.5, 3.0, true, &["\\Seen"], Add, None).await, SetMailFlagsResult::default());
            assert_eq!(store(None, 0.0, 3.0, false, &["\\Seen"], Add, None).await, SetMailFlagsResult::default());
            assert!(!stored(&ids[1]).await.0);
        })
    }

    #[test]
    fn an_expunge_marks_what_the_box_may_remove() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("imap-expunge").await;
            let mail = |number: u32, uid: i64, columns: Vec<(&'static str, Param)>| {
                let user = user.clone();
                async move {
                    let mut all: Vec<(&str, Param)> = vec![("uid_domain", uid.into())];
                    all.extend(columns);
                    new_mail(&user, &format!("<{number}@expunge.imap.test>"), &all).await
                }
            };
            let deleted = || ("deleted", Param::from(true));
            let lone = mail(1, 1, vec![deleted()]).await;
            let filed = mail(2, 2, vec![deleted()]).await;
            let kept = mail(3, 3, vec![]).await;
            write_mailbox_uid(&user, "Archive", &filed, 20).await.unwrap();
            let moved = mail(4, 4, vec![]).await;
            write_mailbox_uid(&user, "Archive", &moved, 21).await.unwrap();

            // INBOX leaves the mail filed elsewhere; the box it is filed in
            // removes it.
            assert_eq!(expunge_deleted_mails(&user, None, false, None).await.unwrap(), vec![1]);
            assert!(stored(&lone).await.4);
            assert!(!stored(&filed).await.4);
            assert!(stored(&lone).await.3 > 1);
            assert_eq!(expunge_deleted_mails(&user, Some("Archive"), false, None).await.unwrap(), vec![20]);
            assert!(stored(&filed).await.4);
            assert!(expunge_deleted_mails(&user, Some("Archive"), false, None).await.unwrap().is_empty());

            // MOVE removes named UIDs whatever their flags.
            assert_eq!(expunge_mails_by_uid(&user, None, false, &[3, 99], None).await.unwrap(), vec![3]);
            assert!(stored(&kept).await.4);
            assert_eq!(expunge_mails_by_uid(&user, Some("Archive"), false, &[21, 21], None).await.unwrap(), vec![21]);
            assert!(stored(&moved).await.4);
            assert!(expunge_mails_by_uid(&user, Some("Archive"), false, &[21], None).await.unwrap().is_empty());

            // The unified Sent view, whole and scoped to a domain.
            let from = |address| ("from_address", addressed(address));
            mail(5, 1, vec![("sent", true.into()), deleted(), from("a@one.test")]).await;
            mail(6, 2, vec![("sent", true.into()), from("a@one.test")]).await;
            mail(7, 3, vec![("sent", true.into()), deleted(), from("a@one.test")]).await;
            mail(8, 4, vec![("sent", true.into()), deleted(), from("b@two.test")]).await;
            let one = vec!["one.test".to_string()];
            assert_eq!(sorted(expunge_deleted_mails(&user, None, true, Some(&one)).await.unwrap()), vec![1, 3]);
            assert_eq!(expunge_deleted_mails(&user, None, true, None).await.unwrap(), vec![4]);
            assert!(expunge_deleted_mails(&user, None, true, None).await.unwrap().is_empty());
            assert_eq!(expunge_mails_by_uid(&user, None, true, &[2], Some(&one)).await.unwrap(), vec![2]);
            assert!(expunge_mails_by_uid(&user, None, true, &[2], None).await.unwrap().is_empty());
        })
    }
}
