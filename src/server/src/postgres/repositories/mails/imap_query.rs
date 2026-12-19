//! Statements behind the IMAP mail reads, built with no pool involved so a
//! test can look at what a read asks for.
//!
//! A mailbox is the raw IMAP box path for a mapped box (`INBOX/accounts/sales`,
//! `Archive`), the view's name for a utility view (`Drafts`), and `None` for
//! the two views with no name of their own, `INBOX` and the unified
//! `Sent Messages`. Which branch a box takes is `uses_domain_uid_space`.
//!
//! Every read names its way in, and lists its rows in the box's UID order by
//! reading them in that order:
//!
//! - a domain view of the sent side (the unified `Sent Messages`) reads
//!   `mails` (aliased `m`) through `mails_user_sent_uid`,
//!   `(user_id, sent, uid_domain)`;
//! - a domain view of the received side (`INBOX`, `Drafts`, `Junk`) reads
//!   `mails` through `mails_user_inbox_uid`, `(user_id, <inbox UID>)`, which
//!   holds the received mail under its `uid_domain` and the sent mail filed
//!   into INBOX (a mail its owner sent to their own address) under its
//!   `uid_inbox` ([`inbox_uid`]);
//! - a mapped box reads its mapping rows (aliased `x`) through
//!   `INDEX_MAIL_MAILBOX_UID_BOX_UID`, `(user_id, mailbox, uid)`, each joined
//!   to its mail `m` by primary key, on the box's side ([`on_side`]);
//! - CHANGEDSINCE reads the side's mod-sequence index (`mails_user_sent_modseq`
//!   or `mails_user_inbox_modseq`) from the given mod-sequence on, and sorts
//!   what it finds by UID.
//!
//! One mail sent to its owner's own address is one row, on both sides: in
//! the sent views under its `uid_domain`, in the received views under its
//! `uid_inbox`. Its flags are the row's, so a STORE in one view shows in the
//! other.
//!
//! ```ignore
//! let query = build_mails_by_range_query(user_id, None, false, 1.0, 50.0, true, &["mail_id", "read"], None, None)?;
//! let rows = run(query.query).await?;
//! ```

// `DbError`, the crate's error type, is 152 bytes; the synchronous builders
// here return it as the async repositories do. Boxing it is `error.rs`'s call.
#![allow(clippy::result_large_err)]

use std::collections::HashSet;
use std::fmt;

use hoie_database_client::{all, any, col, count, exists, min, sum, val, when, Bound, Expr, KeyRange, Query, Value as DbValue};
use serde_json::json;

use super::domain_scope::mail_in_domains_on_side;
use super::model::{
    PartialMailModel, DELETED, EXPUNGED, MAILBOX, MAIL_ID, SENT, UID_DOMAIN, UID_INBOX, USER_ID,
};
use super::pivot_decisions::{STARRED_MAILBOX, TRASH_MAILBOX};
use super::table::Filter;
use super::thread::COPY_MESSAGE_ID_SUFFIX;
use super::views::{membership_expr, membership_filter, uses_domain_uid_space, INBOX_ACCOUNTS_PREFIX, INBOX_VIEW};
use crate::imap::types::SequenceRange;
use crate::imap::util::JsDate;
use crate::logger;
use crate::postgres::schema::{
    self, TableSchema, INDEX_MAILS_INBOX_SUMMARY, INDEX_MAILS_SENT_SUMMARY, INDEX_MAILS_USER_INBOX_MODSEQ,
    INDEX_MAILS_USER_INBOX_UID, INDEX_MAILS_USER_SENT_MODSEQ, INDEX_MAILS_USER_SENT_UID,
    INDEX_MAIL_MAILBOX_UID_BOX_UID, INDEX_MAIL_MAILBOX_UID_MAIL,
};
use crate::postgres::{DbError, DbResult, Param};

// ---------------------------------------------------------------------------
// The rows a mailbox reads
// ---------------------------------------------------------------------------

/// The five IMAP flags, as columns of the mail aliased `m`.
pub(super) const FLAG_COLUMNS: [&str; 5] = ["m.read", "m.saved", "m.deleted", "m.draft", "m.answered"];

pub(super) fn mails() -> &'static TableSchema {
    schema::table("mails")
}

fn mappings() -> &'static TableSchema {
    schema::table("mail_mailbox_uid")
}

/// The mapped box a statement joins `mail_mailbox_uid` for, or `None` for a
/// box that enumerates `mails.uid_domain`.
pub(super) fn mapped_box(mailbox: Option<&str>) -> Option<&str> {
    mailbox.filter(|name| !uses_domain_uid_space(Some(name)))
}

/// `m.<column> = value`, the value typed as the `mails` column holds it.
pub(super) fn mail_is(column: &str, value: impl Into<Param>) -> Expr {
    col(&format!("m.{column}")).eq(mails().val(column, value))
}

/// The key prefix of one side (`sent`) of an owner's domain UID space, on
/// the side's indexes: `(user_id, true)` on the sent side's
/// (`mails_user_sent_uid`, `mails_user_sent_modseq`), `(user_id)` on the
/// received side's (`mails_user_inbox_uid`, `mails_user_inbox_modseq`), which
/// hold that side's rows only.
pub(super) fn domain_key(user_id: &str, sent: bool) -> Vec<Expr> {
    let user = mails().val(USER_ID, user_id);
    if sent {
        vec![user, mails().val(SENT, true)]
    } else {
        vec![user]
    }
}

/// The index one side's domain views read in UID order.
pub(super) fn domain_uid_index(sent: bool) -> &'static str {
    if sent {
        INDEX_MAILS_USER_SENT_UID
    } else {
        INDEX_MAILS_USER_INBOX_UID
    }
}

/// The index one side's domain views read in mod-sequence order.
pub(super) fn domain_modseq_index(sent: bool) -> &'static str {
    if sent {
        INDEX_MAILS_USER_SENT_MODSEQ
    } else {
        INDEX_MAILS_USER_INBOX_MODSEQ
    }
}

/// The UID the received side shows the mail `m` under: a sent mail's
/// `uid_inbox`, a received mail's `uid_domain`. The key of
/// `mails_user_inbox_uid`, qualified.
pub fn inbox_uid() -> Expr {
    when(col("m.sent"), col(&format!("m.{UID_INBOX}")), col("m.uid_domain"))
}

/// Whether the mail `m` is on one side: on the sent side a sent mail, on the
/// received side a received mail or a sent one filed into INBOX (one its
/// owner sent to their own address, which holds a `uid_inbox`). The filter of
/// the received side's indexes, qualified.
pub fn on_side(sent: bool) -> Expr {
    let is_sent = col("m.sent").eq(mails().val(SENT, sent));
    if sent {
        is_sent
    } else {
        is_sent.or(col(&format!("m.{UID_INBOX}")).gt(val(0)))
    }
}

/// The mails of one side of an owner's domain UID space, aliased `m`, in
/// UID order: every mail a domain view can show.
pub(super) fn domain_rows(user_id: &str, sent: bool) -> Query {
    Query::table("mails").alias("m").index(domain_uid_index(sent), KeyRange::eq(domain_key(user_id, sent)))
}

/// Those of them with UIDs `low..=high`.
pub(super) fn domain_uid_rows(user_id: &str, sent: bool, low: i64, high: i64) -> Query {
    Query::table("mails").alias("m").index(domain_uid_index(sent), domain_uid_range(user_id, sent, low, high))
}

/// The range of the side's UID index that holds UIDs `low..=high`.
fn domain_uid_range(user_id: &str, sent: bool, low: i64, high: i64) -> KeyRange {
    KeyRange::within(domain_key(user_id, sent), Bound::included([val(low)]), Bound::included([val(high)]))
}

/// The mails of one side of an owner's domain whose mod-sequence exceeds
/// `changed_since` (RFC 7162 CHANGEDSINCE), aliased `m`, in mod-sequence
/// order.
fn changed_rows(user_id: &str, sent: bool, changed_since: i64) -> Query {
    Query::table("mails").alias("m").index(
        domain_modseq_index(sent),
        KeyRange::within(domain_key(user_id, sent), Bound::excluded([val(changed_since)]), Bound::Unbounded),
    )
}

/// The key prefix of a mapped box's mapping rows. A `None` box binds NULL,
/// which finds nothing.
fn mapped_key(user_id: &str, mailbox: impl Into<Param>) -> [Expr; 2] {
    [mappings().val(USER_ID, user_id), mappings().val(MAILBOX, mailbox)]
}

/// The mail a mapping row (`x`) points at, aliased `m`: one of the row
/// owner's, on the `sent` side ([`on_side`]).
pub(super) fn mail_of_mapping(sent: bool) -> Query {
    Query::table("mails")
        .alias("m")
        .key([col("x.mail_id")])
        .filter(col("m.user_id").eq(col("x.user_id")).and(on_side(sent)))
}

/// The mapping row (`x`) of the mail `m` in `mailbox`, by its primary key.
pub(super) fn mapping_of_mail(mailbox: &str) -> Query {
    Query::table("mail_mailbox_uid")
        .alias("x")
        .key([col("m.user_id"), mappings().val(MAILBOX, mailbox), col("m.mail_id")])
}

/// A mapped box's mapping rows, aliased `x`, in UID order, each joined to its
/// mail: the box's messages, expunged or not.
pub(super) fn mapped_rows(user_id: &str, sent: bool, mailbox: impl Into<Param>) -> Query {
    Query::table("mail_mailbox_uid")
        .alias("x")
        .index(INDEX_MAIL_MAILBOX_UID_BOX_UID, KeyRange::eq(mapped_key(user_id, mailbox)))
        .join(mail_of_mapping(sent))
}

/// Those of them with UIDs `low..=high`.
pub(super) fn mapped_uid_rows(user_id: &str, sent: bool, mailbox: &str, low: i64, high: i64) -> Query {
    Query::table("mail_mailbox_uid")
        .alias("x")
        .index(
            INDEX_MAIL_MAILBOX_UID_BOX_UID,
            KeyRange::within(mapped_key(user_id, mailbox), Bound::included([val(low)]), Bound::included([val(high)])),
        )
        .join(mail_of_mapping(sent))
}

/// What a mailbox shows of the rows it reads: a mail not expunged that
/// passes the box's membership rule and, for a login scoped to some
/// `domains`, belongs to one of them.
pub(super) fn shown(mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Expr {
    col("m.expunged").eq(false).and(membership_expr(mailbox, sent, domains))
}

/// The UID a box shows its mail `m` under: `uid_domain` on a domain view of
/// the sent side, [`inbox_uid`] on one of the received side, the mapping
/// row's `uid` in a mapped box.
pub(super) fn uid_of(mapped: Option<&str>, sent: bool) -> Expr {
    match (mapped, sent) {
        (Some(_), _) => col("x.uid"),
        (None, true) => col("m.uid_domain"),
        (None, false) => inbox_uid(),
    }
}

/// A wire number as a `bigint`. Postgres was handed such a number as
/// JavaScript prints it, and refused anything but a whole number in range;
/// so is it here, before a statement is sent.
pub fn whole_number(number: f64) -> DbResult<i64> {
    if number.fract() == 0.0 && (i64::MIN as f64) < number && number < i64::MAX as f64 {
        Ok(number as i64)
    } else {
        Err(DbError::with_code("22P02", format!("invalid input syntax for type bigint: \"{number}\"")))
    }
}

/// A UID as `mails.uid_domain` compares it. PostgreSQL held that column as
/// an INTEGER and refused a bound past its range (22003), so a SEARCH whose
/// `UID` key, or a UID STORE whose range, ran past 2^31 - 1 on a domain box
/// found nothing and changed nothing (an unresolved `*` is 2^53 - 1); so it
/// is here. `mail_mailbox_uid.uid` was a BIGINT, as [`whole_number`] reads.
/// A range read clamps its end below the limit, and needs no such check.
pub fn domain_uid(number: f64) -> DbResult<i64> {
    integer_uid(whole_number(number)?)
}

fn integer_uid(uid: i64) -> DbResult<i64> {
    match i32::try_from(uid) {
        Ok(_) => Ok(uid),
        Err(_) => Err(DbError::with_code("22003", format!("value \"{uid}\" is out of range for type integer"))),
    }
}

/// Which messages of a mailbox a range addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Window {
    /// The UIDs `low..=high`.
    Uids { low: i64, high: i64 },
    /// The `limit` messages after the first `offset`, in UID order: the
    /// sequence numbers `offset + 1..=offset + limit`.
    Positions { offset: u64, limit: u64 },
}

impl Window {
    /// The messages `start..=end`: UIDs when `use_uid`, 1-based sequence
    /// numbers otherwise. Postgres refused a wire number that is not a whole
    /// `bigint` (22P02), and a negative OFFSET or LIMIT (2201X, 2201W); so
    /// does this.
    pub fn of(start: f64, end: f64, use_uid: bool) -> DbResult<Window> {
        if use_uid {
            return Ok(Window::Uids { low: whole_number(start)?, high: whole_number(end)? });
        }
        let offset = whole_number(start - 1.0)?;
        let limit = whole_number(end - start + 1.0)?;
        let offset = u64::try_from(offset).map_err(|_| DbError::with_code("2201X", "OFFSET must not be negative"))?;
        let limit = u64::try_from(limit).map_err(|_| DbError::with_code("2201W", "LIMIT must not be negative"))?;
        Ok(Window::Positions { offset, limit })
    }

    /// The window as a domain box's `mails.uid_domain` compares it: UIDs
    /// past its range are refused ([`domain_uid`]).
    pub fn on_domain_uids(self) -> DbResult<Window> {
        if let Window::Uids { low, high } = self {
            integer_uid(low)?;
            integer_uid(high)?;
        }
        Ok(self)
    }

    /// The messages `start..=end` of a STORE, whose ends are whole numbers
    /// already. A negative OFFSET or LIMIT failed the STORE, which then
    /// answered as one that addressed nothing: so is an empty window.
    pub fn of_store(start: i64, end: i64, use_uid: bool) -> Window {
        if use_uid {
            return Window::Uids { low: start, high: end };
        }
        let offset = start.checked_sub(1).and_then(|offset| u64::try_from(offset).ok());
        let limit = end.checked_sub(start).and_then(|span| span.checked_add(1)).and_then(|limit| u64::try_from(limit).ok());
        match (offset, limit) {
            (Some(offset), Some(limit)) => Window::Positions { offset, limit },
            _ => Window::Positions { offset: 0, limit: 0 },
        }
    }

    /// The rows of the box the window addresses, before the box's own
    /// filter: an index range for UIDs, the whole box for positions (the
    /// caller applies them after its filter, with [`Window::positioned`]).
    pub(super) fn rows(self, user_id: &str, sent: bool, mapped: Option<&str>) -> Query {
        match (self, mapped) {
            (Window::Uids { low, high }, None) => domain_uid_rows(user_id, sent, low, high),
            (Window::Uids { low, high }, Some(mailbox)) => mapped_uid_rows(user_id, sent, mailbox, low, high),
            (Window::Positions { .. }, None) => domain_rows(user_id, sent),
            (Window::Positions { .. }, Some(mailbox)) => mapped_rows(user_id, sent, mailbox),
        }
    }

    /// `query` cut to the window's positions; as it is for UIDs.
    pub(super) fn positioned(self, query: Query) -> Query {
        match self {
            Window::Uids { .. } => query,
            Window::Positions { offset, limit } => query.offset(offset).limit(limit),
        }
    }
}

// ---------------------------------------------------------------------------
// Counts
// ---------------------------------------------------------------------------

/// The summary entries for an unscoped IMAP domain view (`INBOX`, `Drafts`,
/// `Junk`, or unified `Sent Messages`): at most four groups per user, zero
/// table rows read.
fn domain_summary_rows(user_id: &str, mailbox: Option<&str>, sent: bool) -> Query {
    let index = if sent { INDEX_MAILS_SENT_SUMMARY } else { INDEX_MAILS_INBOX_SUMMARY };
    let uid = mails().val(USER_ID, user_id);
    let filter = membership_filter(mailbox, sent);
    let mut is_spam = None;
    let mut draft = None;
    for (column, value) in filter {
        if column == "is_spam" {
            is_spam = Some(value);
        } else if column == "draft" {
            draft = Some(value);
        }
    }
    match (is_spam, draft) {
        (Some(s), Some(d)) => Query::table("mails").index(index, KeyRange::eq([uid, val(s), val(d)])),
        (Some(s), None) => Query::table("mails").index(index, KeyRange::eq([uid, val(s)])),
        (None, Some(d)) => Query::table("mails").index(index, KeyRange::eq([uid])).filter(col("draft").eq(d)),
        (None, None) => Query::table("mails").index(index, KeyRange::eq([uid])),
    }
}

/// The statement behind a mailbox's message and unread counts: one row,
/// `total` and `unread`.
///
/// `total` and `unread` describe what the mailbox contains, so they honour
/// its membership rule. UIDNEXT is not computed here: it comes from
/// `get_uid_next`, which reads the counter that assigns UIDs.
pub fn build_count_messages_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    if mapped_box(mailbox).is_none() && domains.is_none() {
        return domain_summary_rows(user_id, mailbox, sent)
            .select("total", sum(col("total")))
            .select("unread", sum(col("unread")));
    }
    // In a mapped box the mapping row is the membership: a row exists exactly
    // when the mail is in this mailbox, so the join encodes it.
    let rows = match mapped_box(mailbox) {
        None => domain_rows(user_id, sent),
        Some(mapped) => mapped_rows(user_id, sent, mapped),
    };
    let members = membership_expr(mailbox, sent, domains);
    rows.filter(col("m.expunged").eq(false))
        .select("total", count().filter(members.clone()))
        .select("unread", count().filter(col("m.read").eq(false).and(members)))
}

// ---------------------------------------------------------------------------
// Range reads
// ---------------------------------------------------------------------------

/// A range read: the statement, and the fields its rows carry.
#[derive(Debug, Clone, PartialEq)]
pub struct MailsByRangeQuery {
    pub query: Query,
    /// The projection the rows come back under: the `PartialMailModel` key set.
    pub selected_fields: Vec<String>,
}

/// The largest UID a range read asks for.
const UID_RANGE_CEILING: f64 = 999_999_999.0;

/// `Math.min(end, 999999999)`, which is NaN for a NaN.
fn clamp_uid_end(end: f64) -> f64 {
    if end.is_nan() {
        end
    } else {
        end.min(UID_RANGE_CEILING)
    }
}

/// The fields a range read projects for `fields`: `["*"]` is every field a
/// partial row may carry, unknown names are dropped (with a warning), and
/// `mail_id` is always there, first unless named elsewhere: it is the key
/// the result is built on.
pub fn range_fields<S: AsRef<str>>(fields: &[S]) -> Vec<String> {
    let is_select_all = fields.len() == 1 && fields[0].as_ref() == "*";
    let resolved_fields: Vec<String> = if is_select_all {
        PartialMailModel::valid_fields().into_iter().map(str::to_string).collect()
    } else {
        fields.iter().map(|field| field.as_ref().to_string()).collect()
    };
    let unknown_fields: Vec<&String> =
        resolved_fields.iter().filter(|field| !PartialMailModel::is_valid_field(field)).collect();
    if !unknown_fields.is_empty() {
        logger::warn("getMailsByRange: unknown fields requested", json!({ "unknownFields": unknown_fields }));
    }
    let mut safe_fields: Vec<String> =
        resolved_fields.iter().filter(|field| PartialMailModel::is_valid_field(field)).cloned().collect();
    // Without `mail_id` every row would collapse onto one key.
    if !safe_fields.iter().any(|field| field == MAIL_ID) {
        safe_fields.insert(0, MAIL_ID.to_string());
    }
    safe_fields
}

/// The widest UID range a CHANGEDSINCE read takes through the box's UIDs,
/// keeping the rows changed since; a wider range, or a range of sequence
/// numbers, reads the rows changed since off the mod-sequence index. A client
/// that syncs a box in chunks or names its UIDs one by one asks for many
/// narrow ranges, and each then reads its own rows only, however many have
/// changed elsewhere in the box.
const CHANGED_UID_SPAN: i64 = 1_000;

/// The statement behind an IMAP range read over `start..=end`: UIDs when
/// `use_uid`, 1-based sequence numbers otherwise. The rows come in the
/// box's UID order.
///
/// `fields` names what to project ([`range_fields`]). `uid_mailbox`,
/// `text_octets` and `html_octets` are not columns: the first is the UID the
/// box shows the mail under, the others are the byte lengths of the body
/// columns, so a caller can size a `BODY[]` literal without loading the body.
///
/// With `changed_since` only rows whose mod-sequence exceeds it are read
/// (RFC 4551 CHANGEDSINCE), and sequence numbers count those rows only.
///
/// Fails, sending nothing, where the old statement failed on its numbers
/// ([`Window::of`]).
#[allow(clippy::too_many_arguments)]
pub fn build_mails_by_range_query<S: AsRef<str>>(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: f64,
    end: f64,
    use_uid: bool,
    fields: &[S],
    changed_since: Option<f64>,
    domains: Option<&[String]>,
) -> DbResult<MailsByRangeQuery> {
    let safe_fields = range_fields(fields);
    let end = if use_uid { clamp_uid_end(end) } else { end };
    let window = Window::of(start, end, use_uid)?;
    let changed_since = changed_since.map(whole_number).transpose()?;

    let mapped = mapped_box(mailbox);
    let uid = uid_of(mapped, sent);
    let rows = match (changed_since, window) {
        (None, _) => window.rows(user_id, sent, mapped),
        (Some(changed_since), Window::Uids { low, high }) if high.saturating_sub(low) < CHANGED_UID_SPAN => {
            window.rows(user_id, sent, mapped).filter(col("m.modseq").gt(val(changed_since)))
        }
        // Few rows change between two syncs: they are read off the
        // mod-sequence index and sorted into UID order.
        (Some(changed_since), _) => {
            let changed = changed_rows(user_id, sent, changed_since);
            let changed = match mapped {
                None => changed,
                Some(mapped) => changed.join(mapping_of_mail(mapped)),
            };
            let changed = match window {
                Window::Uids { low, high } => changed.filter(uid.clone().between(val(low), val(high))),
                Window::Positions { .. } => changed,
            };
            changed.order_by(uid.clone())
        }
    };

    let mut query = window.positioned(rows.filter(shown(mailbox, sent, domains)));
    // A domain view of the received side shows a sent mail under its
    // `uid_inbox`: the session reads a domain view's UIDs off `uid_domain`,
    // so that is the number projected under the name.
    let inbox_view = mapped.is_none() && !sent;
    let synthetic = ["uid_mailbox", "text_octets", "html_octets"];
    let is_column = |field: &str| !synthetic.contains(&field) && !(inbox_view && field == UID_DOMAIN);
    query = query.columns(safe_fields.iter().filter(|field| is_column(field)).map(|field| format!("m.{field}")));
    let wants = |name: &str| safe_fields.iter().any(|field| field == name);
    if inbox_view && wants(UID_DOMAIN) {
        query = query.select(UID_DOMAIN, uid.clone());
    }
    if wants("uid_mailbox") {
        query = query.select("uid_mailbox", uid);
    }
    if wants("text_octets") {
        query = query.select("text_octets", col("m.text").octet_length());
    }
    if wants("html_octets") {
        query = query.select("html_octets", col("m.html").octet_length());
    }
    Ok(MailsByRangeQuery { query, selected_fields: safe_fields })
}

// ---------------------------------------------------------------------------
// SEARCH
// ---------------------------------------------------------------------------

/// The condition of a criterion the backend cannot express as a predicate
/// but which, by RFC 3501 §6.4.4, matches no message (KEYWORD, when no custom
/// keywords are stored). A literal `false` fails the search closed; dropping
/// the criterion would leave it out of the filter and match every message.
pub const MATCH_NONE: Expr = Expr::Value(DbValue::Bool(false));

/// A SEARCH key that matches text as a substring, without case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKey {
    Subject,
    From,
    To,
    Cc,
    Bcc,
    Body,
    Text,
    /// An alias of `Text` no parser produces.
    SubjectText,
}

impl TextKey {
    /// The criterion's `type` tag.
    pub fn as_str(self) -> &'static str {
        match self {
            TextKey::Subject => "SUBJECT",
            TextKey::From => "FROM",
            TextKey::To => "TO",
            TextKey::Cc => "CC",
            TextKey::Bcc => "BCC",
            TextKey::Body => "BODY",
            TextKey::Text => "TEXT",
            TextKey::SubjectText => "SUBJECT_TEXT",
        }
    }
}

/// A SEARCH key that compares the mail's date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateKey {
    Before,
    On,
    Since,
    SentBefore,
    SentOn,
    SentSince,
}

impl DateKey {
    /// The criterion's `type` tag.
    pub fn as_str(self) -> &'static str {
        match self {
            DateKey::Before => "BEFORE",
            DateKey::On => "ON",
            DateKey::Since => "SINCE",
            DateKey::SentBefore => "SENTBEFORE",
            DateKey::SentOn => "SENTON",
            DateKey::SentSince => "SENTSINCE",
        }
    }
}

/// A SEARCH key that compares the message size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeKey {
    Larger,
    Smaller,
}

impl SizeKey {
    /// The criterion's `type` tag.
    pub fn as_str(self) -> &'static str {
        match self {
            SizeKey::Larger => "LARGER",
            SizeKey::Smaller => "SMALLER",
        }
    }
}

/// One SEARCH criterion in the shape the statement builder reads,
/// `{ type, value }`, which `imap::store::simplify_criterion`
/// produces from a parsed [`crate::imap::types::SearchCriterion`].
///
/// `Not` and `Or` nest as deep as the client's command did. Building a
/// statement from a criterion and dropping one never recurse; cloning,
/// comparing and printing do, and are for tests.
#[derive(Debug, Clone, PartialEq)]
pub enum SimplifiedCriterion {
    /// `{ type }`: a key with no operand, such as `ALL`, `SEEN` or `KEYWORD`,
    /// or a type the builder does not know, which matches nothing.
    Bare(String),
    /// `{ type, value }` for a text key.
    Text { key: TextKey, value: String },
    /// `{ type: "HEADER", value: { field, text } }`.
    Header { field: String, text: String },
    /// `{ type, value }` for a date key.
    Date { key: DateKey, value: JsDate },
    /// `{ type, value }` for a size key.
    Size { key: SizeKey, value: f64 },
    /// `{ type: "UID_SET", value: ranges }`: the UIDs of a `UID <set>` key.
    UidSet(Vec<SequenceRange>),
    /// `{ type: "NOT", value }`.
    Not(Operand),
    /// `{ type: "OR", value: { left, right } }`.
    Or(Operand, Operand),
}

impl SimplifiedCriterion {
    /// A key with no operand.
    pub fn bare(kind: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::Bare(kind.to_string())
    }

    pub fn text(key: TextKey, value: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::Text { key, value: value.to_string() }
    }

    /// `NOT <criterion>`.
    #[allow(clippy::should_implement_trait)]
    pub fn not(criterion: SimplifiedCriterion) -> SimplifiedCriterion {
        SimplifiedCriterion::Not(Operand::new(criterion))
    }

    /// `OR <left> <right>`.
    pub fn or(left: SimplifiedCriterion, right: SimplifiedCriterion) -> SimplifiedCriterion {
        SimplifiedCriterion::Or(Operand::new(left), Operand::new(right))
    }
}

/// The operand of a `Not` or an `Or`. Dropping one walks the tree with a heap
/// stack, so a criterion nested tens of thousands of levels deep cannot run
/// the thread out of stack on its way out.
#[derive(Debug, Clone, PartialEq)]
pub struct Operand(Box<SimplifiedCriterion>);

impl Operand {
    pub fn new(criterion: SimplifiedCriterion) -> Operand {
        Operand(Box::new(criterion))
    }
}

impl std::ops::Deref for Operand {
    type Target = SimplifiedCriterion;

    fn deref(&self) -> &SimplifiedCriterion {
        &self.0
    }
}

/// Moves the operands of `node` onto `pending`, leaving childless keys behind.
fn detach_operands(node: &mut SimplifiedCriterion, pending: &mut Vec<SimplifiedCriterion>) {
    let mut detach =
        |operand: &mut Operand| pending.push(std::mem::replace(&mut *operand.0, SimplifiedCriterion::Bare(String::new())));
    match node {
        SimplifiedCriterion::Not(inner) => detach(inner),
        SimplifiedCriterion::Or(left, right) => {
            detach(left);
            detach(right);
        }
        _ => {}
    }
}

impl Drop for Operand {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        detach_operands(&mut self.0, &mut pending);
        while let Some(mut node) = pending.pop() {
            detach_operands(&mut node, &mut pending);
        }
    }
}

/// Why a search cannot be asked: the statement would fail, so it is not sent.
/// A side an operator discards fails nothing (`OR UID 1e30 ALL` matches
/// everything).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsearchable {
    /// A date criterion whose date, or whose day after, JavaScript cannot
    /// represent: an Invalid Date, which Postgres could not be handed.
    InvalidDate,
    /// A UID that is not a whole `bigint`, which Postgres refused (22P02).
    InvalidUid,
    /// Criteria nested deeper than a statement may: the database refuses an
    /// expression nested more than 100 levels, and the client would recurse
    /// as deep to send one. Postgres refused one past its own stack limit.
    TooDeep,
}

impl fmt::Display for Unsearchable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Unsearchable::InvalidDate => "Invalid Date",
            Unsearchable::InvalidUid => "invalid input syntax for type bigint",
            Unsearchable::TooDeep => "search criteria nested too deeply",
        })
    }
}

impl std::error::Error for Unsearchable {}

/// How deep a criterion's condition may nest, leaving room under the
/// database's limit of 100 for the statement around it.
const MAX_CRITERION_DEPTH: usize = 64;

/// The day after `date`, as `setDate(getDate() + 1)` moves it.
fn next_day(date: &JsDate) -> JsDate {
    const DAY_MS: i64 = 86_400_000;
    match date.timestamp_millis().and_then(|ms| ms.checked_add(DAY_MS)) {
        Some(ms) => JsDate::from_ms(ms),
        None => JsDate::invalid(),
    }
}

/// How many levels an expression nests: a value or a column is one. For the
/// conditions of single keys, which nest a few levels.
fn depth(expr: &Expr) -> usize {
    1 + match expr {
        Expr::Not(inner) | Expr::IsNull(inner, _) => depth(inner),
        Expr::And(parts) | Expr::Or(parts) | Expr::List(parts) | Expr::Call(_, parts) => {
            parts.iter().map(depth).max().unwrap_or(0)
        }
        Expr::Cmp(_, a, b) | Expr::In(a, b, _) | Expr::Arith(_, a, b) => depth(a).max(depth(b)),
        Expr::Like { expr, pattern, .. } => depth(expr).max(depth(pattern)),
        _ => 0,
    }
}

/// The condition of a criterion that constrains something, as far as the
/// reduction has built it.
struct Fragment {
    /// `None` once it nests deeper than [`MAX_CRITERION_DEPTH`]: then only
    /// whether an operator discards it matters.
    expr: Option<Expr>,
    depth: usize,
    /// What fails the search if this side is kept.
    fault: Option<Unsearchable>,
}

impl Fragment {
    fn of(expr: Expr) -> Fragment {
        Fragment { depth: depth(&expr), expr: Some(expr), fault: None }
    }

    fn faulty(expr: Expr, fault: Option<Unsearchable>) -> Fragment {
        Fragment { fault, ..Fragment::of(expr) }
    }

    fn match_none() -> Fragment {
        Fragment::of(MATCH_NONE)
    }

    fn is_match_none(&self) -> bool {
        self.fault.is_none() && self.expr.as_ref() == Some(&MATCH_NONE)
    }

    /// Gives up the condition once it nests too deep to be sent.
    fn capped(mut self) -> Fragment {
        if self.depth > MAX_CRITERION_DEPTH {
            self.expr = None;
            self.fault = self.fault.or(Some(Unsearchable::TooDeep));
        }
        self
    }

    /// `NOT self`. A double negation cancels: `NOT NOT x` is `x` in SQL's
    /// three-valued logic too, NULL included.
    fn negated(self) -> Fragment {
        let (expr, depth) = match self.expr {
            Some(Expr::Not(inner)) => (Some(*inner), self.depth - 1),
            Some(expr) => (Some(expr.not()), self.depth + 1),
            None => (None, self.depth + 1),
        };
        Fragment { expr, depth, fault: self.fault }.capped()
    }

    /// `self OR other`, one `OR` however many sides it gathers.
    fn or(self, other: Fragment) -> Fragment {
        let fault = self.fault.or(other.fault);
        // The depth of an OR's sides.
        let inner = |fragment: &Fragment| match fragment.expr {
            Some(Expr::Or(_)) => fragment.depth - 1,
            _ => fragment.depth,
        };
        let depth = 1 + inner(&self).max(inner(&other));
        let expr = match (self.expr, other.expr) {
            (Some(left), Some(right)) => {
                let mut sides = match left {
                    Expr::Or(sides) => sides,
                    left => vec![left],
                };
                match right {
                    Expr::Or(more) => sides.extend(more),
                    right => sides.push(right),
                }
                Some(Expr::Or(sides))
            }
            _ => None,
        };
        Fragment { expr, depth, fault }.capped()
    }
}

/// `column` contains `text`, without case. The text is matched as the
/// client wrote it: its `%` and `_` are wildcards, as they were in `ILIKE`.
fn contains(column: &str, text: &str) -> Expr {
    col(column).ilike(val(format!("%{text}%")))
}

/// A date criterion's bound: the date as the `date` column holds it, or a
/// NULL that stands for an Invalid Date and faults the side it is on.
fn date_bound(date: &JsDate, fault: &mut Option<Unsearchable>) -> Expr {
    match date.to_iso_string() {
        Some(iso) => mails().val("date", iso),
        None => {
            *fault = Some(Unsearchable::InvalidDate);
            val(DbValue::Null)
        }
    }
}

/// A UID set's bound, or a NULL that stands for a number Postgres refused
/// and faults the side it is on.
/// A bound of a `UID <set>` key, as the column `uid` names reads it:
/// [`domain_uid`] for a domain UID, [`whole_number`] for `x.uid`.
fn uid_bound(number: f64, domain: bool, fault: &mut Option<Unsearchable>) -> Expr {
    let bound = if domain { domain_uid(number) } else { whole_number(number) };
    match bound {
        Ok(uid) => val(uid),
        Err(_) => {
            *fault = Some(Unsearchable::InvalidUid);
            val(DbValue::Null)
        }
    }
}

/// The condition of a key that is not an operator: `None` for one that
/// imposes no constraint, [`MATCH_NONE`] for one that matches nothing.
fn key_clause(criterion: &SimplifiedCriterion, uid: &Expr) -> Option<Fragment> {
    let flag = |column: &str, value: bool| Some(Fragment::of(col(&format!("m.{column}")).eq(val(value))));
    let match_none = || Some(Fragment::match_none());
    match criterion {
        SimplifiedCriterion::Bare(kind) => match kind.to_uppercase().as_str() {
            "ALL" => None,
            "UNSEEN" => flag("read", false),
            "SEEN" => flag("read", true),
            "FLAGGED" => flag("saved", true),
            "UNFLAGGED" => flag("saved", false),
            "ANSWERED" => flag("answered", true),
            "UNANSWERED" => flag("answered", false),
            "DELETED" => flag("deleted", true),
            "UNDELETED" => flag("deleted", false),
            "DRAFT" => flag("draft", true),
            "UNDRAFT" => flag("draft", false),
            // NEW is RECENT and UNSEEN; \Recent is not tracked, so RECENT
            // and OLD match everything.
            "NEW" => flag("read", false),
            "OLD" | "RECENT" => None,
            // No custom keywords are stored: none can match, and every
            // message lacks any given one.
            "KEYWORD" => match_none(),
            "UNKEYWORD" => None,
            _ => match_none(),
        },
        SimplifiedCriterion::Text { key, value } => Some(Fragment::of(match key {
            TextKey::Subject => contains("m.subject", value),
            TextKey::From => contains("m.from_text", value),
            TextKey::To => contains("m.to_text", value),
            TextKey::Cc => contains("m.cc_text", value),
            TextKey::Bcc => contains("m.bcc_text", value),
            // RFC 3501 §6.4.4: BODY matches the body, TEXT the header and
            // the body.
            TextKey::Body => contains("m.text", value),
            TextKey::Text | TextKey::SubjectText => any(
                ["m.subject", "m.from_text", "m.to_text", "m.text"].map(|column| contains(column, value)),
            ),
        })),
        SimplifiedCriterion::Header { field, text } => {
            let column = match field.to_lowercase().as_str() {
                "subject" => "m.subject",
                "from" => "m.from_text",
                "to" => "m.to_text",
                "message-id" => "m.message_id",
                _ => return match_none(),
            };
            Some(Fragment::of(contains(column, text)))
        }
        // The SENT* keys read the same column: there is only one date.
        SimplifiedCriterion::Date { key, value } => {
            let mut fault = None;
            let date = col("m.date");
            let expr = match key {
                DateKey::Before | DateKey::SentBefore => date.lt(date_bound(value, &mut fault)),
                DateKey::On | DateKey::SentOn => {
                    let (day, next) = (date_bound(value, &mut fault), date_bound(&next_day(value), &mut fault));
                    date.clone().ge(day).and(date.lt(next))
                }
                DateKey::Since | DateKey::SentSince => date.ge(date_bound(value, &mut fault)),
            };
            Some(Fragment::faulty(expr, fault))
        }
        // RFC822.SIZE is not searchable.
        SimplifiedCriterion::Size { .. } => match_none(),
        SimplifiedCriterion::UidSet(ranges) => {
            let domain = *uid != col("x.uid");
            let mut fault = None;
            let mut parts: Vec<Expr> = ranges
                .iter()
                .map(|range| match range.end {
                    None => uid.clone().eq(uid_bound(range.start, domain, &mut fault)),
                    Some(end) => {
                        uid.clone().between(uid_bound(range.start, domain, &mut fault), uid_bound(end, domain, &mut fault))
                    }
                })
                .collect();
            match parts.len() {
                0 => None,
                1 => Some(Fragment::faulty(parts.remove(0), fault)),
                _ => Some(Fragment::faulty(any(parts), fault)),
            }
        }
        // Operators are reduced by the caller.
        SimplifiedCriterion::Not(_) | SimplifiedCriterion::Or(_, _) => None,
    }
}

/// The condition for one criterion: `None` when it imposes no constraint,
/// [`MATCH_NONE`] when it matches nothing. `uid` is the UID a `UidSet`
/// compares: a domain UID (`col("m.uid_domain")`, [`inbox_uid`]) or
/// `col("x.uid")`.
///
/// `NOT` of a match-all is match-none and the reverse, `OR` with a match-all
/// side matches everything, and `X OR none` is `X`; each discards the other
/// side. Fails when a side that is kept cannot be asked ([`Unsearchable`]);
/// a discarded one fails nothing, as a discarded side bound no parameter
/// before.
pub fn build_criterion_clause(criterion: &SimplifiedCriterion, uid: &Expr) -> Result<Option<Expr>, Unsearchable> {
    enum Step<'a> {
        Visit(&'a SimplifiedCriterion),
        Not,
        Or,
    }
    let mut work = vec![Step::Visit(criterion)];
    let mut built: Vec<Option<Fragment>> = Vec::new();
    while let Some(step) = work.pop() {
        match step {
            Step::Visit(SimplifiedCriterion::Not(inner)) => {
                work.push(Step::Not);
                work.push(Step::Visit(inner));
            }
            Step::Visit(SimplifiedCriterion::Or(left, right)) => {
                work.push(Step::Or);
                work.push(Step::Visit(right));
                work.push(Step::Visit(left));
            }
            Step::Visit(key) => built.push(key_clause(key, uid).map(Fragment::capped)),
            Step::Not => {
                let reduced = match built.pop().flatten() {
                    None => Some(Fragment::match_none()),
                    Some(inner) if inner.is_match_none() => None,
                    Some(inner) => Some(inner.negated()),
                };
                built.push(reduced);
            }
            Step::Or => {
                let right = built.pop().flatten();
                let left = built.pop().flatten();
                let reduced = match (left, right) {
                    // A side that matches everything makes the whole OR match
                    // everything.
                    (None, _) | (_, None) => None,
                    (Some(left), Some(right)) if left.is_match_none() && right.is_match_none() => Some(left),
                    (Some(left), Some(right)) if left.is_match_none() => Some(right),
                    (Some(left), Some(right)) if right.is_match_none() => Some(left),
                    (Some(left), Some(right)) => Some(left.or(right)),
                };
                built.push(reduced);
            }
        }
    }
    match built.pop().flatten() {
        None => Ok(None),
        Some(Fragment { fault: Some(fault), .. }) => Err(fault),
        Some(Fragment { expr, .. }) => Ok(expr),
    }
}

/// The UID ranges of a `UID <set>` key as index ranges: in order, without
/// overlaps, so that reading them one after another gives each row once and
/// in UID order. `None` when a number cannot be asked (of `uid_domain` when
/// `domain`) or no range holds a UID; the key's condition answers for those.
fn uid_set_ranges(ranges: &[SequenceRange], domain: bool) -> Option<Vec<(i64, i64)>> {
    let number = |number: f64| if domain { domain_uid(number) } else { whole_number(number) };
    let mut spans: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let low = number(range.start).ok()?;
        let high = match range.end {
            None => low,
            Some(end) => number(end).ok()?,
        };
        if low <= high {
            spans.push((low, high));
        }
    }
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (low, high) in spans {
        match merged.last_mut() {
            Some(last) if low <= last.1.saturating_add(1) => last.1 = last.1.max(high),
            _ => merged.push((low, high)),
        }
    }
    (!merged.is_empty()).then_some(merged)
}

/// The statement behind a SEARCH: the UIDs (`uid`) of the mailbox's
/// messages that match every criterion, ascending. It carries no limit:
/// RFC 3501 §6.4.4 has SEARCH return every match.
///
/// A `UID <set>` among the top-level criteria narrows the read to its ranges
/// of the UID index; the other keys are conditions on each row (text keys
/// are substrings, which no index serves).
pub fn build_search_mails_by_uid_query(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    criteria: &[SimplifiedCriterion],
    domains: Option<&[String]>,
) -> Result<Query, Unsearchable> {
    let mapped = mapped_box(mailbox);
    let uid = uid_of(mapped, sent);

    // Expunged messages and anything the mailbox does not show are always
    // excluded: SEARCH must not return a UID the client cannot FETCH.
    let mut conditions = vec![shown(mailbox, sent, domains)];
    for criterion in criteria {
        if let Some(condition) = build_criterion_clause(criterion, &uid)? {
            conditions.push(condition);
        }
    }

    let uid_ranges = criteria.iter().find_map(|criterion| match criterion {
        SimplifiedCriterion::UidSet(ranges) => uid_set_ranges(ranges, mapped.is_none()),
        _ => None,
    });
    let rows = match (mapped, uid_ranges) {
        (None, None) => domain_rows(user_id, sent),
        (Some(mapped), None) => mapped_rows(user_id, sent, mapped),
        (None, Some(spans)) => Query::table("mails").alias("m").index_ranges(
            domain_uid_index(sent),
            spans.into_iter().map(|(low, high)| domain_uid_range(user_id, sent, low, high)),
        ),
        (Some(mapped), Some(spans)) => Query::table("mail_mailbox_uid")
            .alias("x")
            .index_ranges(
                INDEX_MAIL_MAILBOX_UID_BOX_UID,
                spans.into_iter().map(|(low, high)| {
                    KeyRange::within(
                        mapped_key(user_id, mapped),
                        Bound::included([val(low)]),
                        Bound::included([val(high)]),
                    )
                }),
            )
            .join(mail_of_mapping(sent)),
    };
    Ok(rows.filter(all(conditions)).select("uid", uid))
}

// ---------------------------------------------------------------------------
// UID lists
// ---------------------------------------------------------------------------

/// The rows a mailbox shows, in UID order, and the UID each is shown under.
fn shown_rows(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> (Query, Expr) {
    let mapped = mapped_box(mailbox);
    let rows = match mapped {
        None => domain_rows(user_id, sent),
        Some(mapped) => mapped_rows(user_id, sent, mapped),
    };
    (rows.filter(shown(mailbox, sent, domains)), uid_of(mapped, sent))
}

/// The statement behind the sequence-number map: every UID (`uid`) the
/// mailbox shows, ascending.
pub fn build_all_uids_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    let (rows, uid) = shown_rows(user_id, mailbox, sent, domains);
    rows.select("uid", uid)
}

/// The statement behind `[UNSEEN <seq>]`: the lowest UID (`uid`) among the
/// mailbox's unread messages.
pub fn build_first_unseen_uid_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    if mapped_box(mailbox).is_none() && domains.is_none() {
        return domain_summary_rows(user_id, mailbox, sent).select("uid", min(col("first_unseen_uid")));
    }
    let (rows, uid) = shown_rows(user_id, mailbox, sent, domains);
    rows.filter(col("m.read").eq(false)).select("uid", uid).limit(1)
}

// ---------------------------------------------------------------------------
// EXPUNGE and MOVE
// ---------------------------------------------------------------------------

fn with_membership(
    mut filters: Vec<(&'static str, Filter)>,
    mailbox: Option<&str>,
    sent: bool,
) -> Vec<(&'static str, Filter)> {
    for (column, required) in membership_filter(mailbox, sent) {
        match filters.iter_mut().find(|(name, _)| *name == column) {
            Some(entry) => entry.1 = Filter::from(required),
            None => filters.push((column, Filter::from(required))),
        }
    }
    filters
}

/// The rows an EXPUNGE addresses on a domain view of the sent lane, the
/// unified `Sent Messages` (the received lane's views take
/// `build_expunge_deleted_inbox_query`). EXPUNGE removes `\Deleted` messages
/// from the selected mailbox, so a mail the box does not show is out of reach.
pub fn build_expunge_deleted_filters(user_id: &str, mailbox: Option<&str>, sent: bool) -> Vec<(&'static str, Filter)> {
    with_membership(
        vec![
            (USER_ID, Filter::from(user_id)),
            (SENT, Filter::from(sent)),
            (DELETED, Filter::from(true)),
            (EXPUNGED, Filter::from(false)),
        ],
        mailbox,
        sent,
    )
}

/// `mail_id` and `uid` of each row of an expunge lookup.
fn expunge_lookup(rows: Query, uid: Expr) -> Query {
    rows.columns(["m.mail_id"]).select("uid", uid)
}

/// The domain-view EXPUNGE for a login scoped to some domains: the filter bag
/// above cannot carry the domain predicate, so the rows are selected here and
/// expunged by id, like the mapped boxes.
pub fn build_scoped_expunge_deleted_select_query(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    domains: &[String],
) -> Query {
    let rows = domain_rows(user_id, sent)
        .filter(col("m.deleted").eq(true).and(shown(mailbox, sent, Some(domains))));
    expunge_lookup(rows, uid_of(None, sent))
}

/// Each UID once, in the order first named: a repeated one would read its
/// rows twice where `= ANY` matched them once.
fn distinct_uids(uids: &[i64]) -> Vec<i64> {
    let mut seen = HashSet::new();
    uids.iter().copied().filter(|uid| seen.insert(*uid)).collect()
}

/// The lookup twin of `build_expunge_uids_filters`: the named UIDs a domain
/// view shows, and the mail holding each. Taken by a login scoped to some
/// domains, whose predicate the filter bag cannot carry, and by every view
/// of the received side, whose UIDs are not one column ([`inbox_uid`]).
pub fn build_domain_expunge_uids_select_query(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    uids: &[i64],
    domains: Option<&[String]>,
) -> Query {
    let rows = Query::table("mails")
        .alias("m")
        .index_ranges(
            domain_uid_index(sent),
            distinct_uids(uids).into_iter().map(|uid| {
                let mut key = domain_key(user_id, sent);
                key.push(val(uid));
                KeyRange::eq(key)
            }),
        )
        .filter(shown(mailbox, sent, domains));
    expunge_lookup(rows, uid_of(None, sent))
}

/// The mapping rows of the mail `m` that satisfy `condition` on `x`, read
/// through the mail's index.
fn mappings_of_mail_where(condition: Expr) -> Query {
    Query::table("mail_mailbox_uid")
        .alias("x")
        .index(INDEX_MAIL_MAILBOX_UID_MAIL, KeyRange::eq([col("m.mail_id")]))
        .filter(col("x.user_id").eq(col("m.user_id")).and(condition))
}

/// The rows an EXPUNGE addresses on INBOX or a utility view of the received
/// lane, with the UID the view numbers them by (a received mail's
/// `uid_domain`, a filed sent mail's `uid_inbox`): its `\Deleted` mails,
/// less those filed somewhere else.
///
/// INBOX shows every received mail, so a copy filed into Trash (`\Deleted` by
/// being there) or into a user mailbox is listed in INBOX too, and the view's
/// predicate alone let an INBOX EXPUNGE destroy everything the user had moved
/// to Trash. A mail is the view's to expunge when
///
/// - it holds a row in the INBOX tree: `INBOX`, or a per-address box when the
///   INBOX row was skipped on a `uid_domain` collision; or
/// - it is not a copy and holds no row but the Starred / Trash pivots its own
///   flags add. That is mail stored before the mapping rows were written: the
///   STORE that flags it `\Deleted` files it into Trash like any other mail;
///   or
/// - it is a sent mail, which this side shows only once it is filed into
///   INBOX, and no COPY / MOVE makes (a copy is stored on its destination's
///   side, as a received mail here).
///
/// Left out is a COPY / MOVE copy (`COPY_MESSAGE_ID_SUFFIX`) or a mail filed
/// into a user mailbox, with no row in the INBOX tree. A mail APPENDed into
/// Trash or Starred holds only that row, like old mail flagged in INBOX, and
/// the two cannot be told apart, so it stays in reach.
pub fn build_expunge_deleted_inbox_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    let in_inbox_tree = exists(mappings_of_mail_where(
        col("x.mailbox").eq(val(INBOX_VIEW)).or(col("x.mailbox").like(val(format!("{INBOX_ACCOUNTS_PREFIX}%")))),
    ));
    let filed_elsewhere = exists(mappings_of_mail_where(
        col("x.mailbox").not_in_list(val(DbValue::List(vec![STARRED_MAILBOX.into(), TRASH_MAILBOX.into()]))),
    ));
    let not_a_copy = col("m.message_id").not_like(val(format!("%{COPY_MESSAGE_ID_SUFFIX}")));
    let rows = domain_rows(user_id, sent).filter(all([
        col("m.deleted").eq(true),
        shown(mailbox, sent, domains),
        any([col("m.sent").eq(true), in_inbox_tree, not_a_copy.and(filed_elsewhere.not())]),
    ]));
    expunge_lookup(rows, uid_of(None, sent))
}

/// The mapped-box twin: the `\Deleted` mails of the box and the UID each
/// holds there.
pub fn build_expunge_deleted_select_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    let rows = mapped_rows(user_id, sent, mailbox).filter(col("m.deleted").eq(true).and(shown(mailbox, sent, domains)));
    expunge_lookup(rows, col("x.uid"))
}

/// The rows a MOVE removes from its source on a domain view of the sent side,
/// the unified `Sent Messages`: the named UIDs the box shows, whatever their
/// `\Deleted` flag (RFC 6851 §3.3). The received side's views look the rows
/// up ([`build_domain_expunge_uids_select_query`]).
pub fn build_expunge_uids_filters(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    uids: &[i64],
) -> Vec<(&'static str, Filter)> {
    with_membership(
        vec![
            (USER_ID, Filter::from(user_id)),
            (SENT, Filter::from(sent)),
            (EXPUNGED, Filter::from(false)),
            (UID_DOMAIN, Filter::any_of(uids)),
        ],
        mailbox,
        sent,
    )
}

/// The mapped-box twin: the mails holding the named UIDs in the box.
pub fn build_expunge_uids_select_query(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    uids: &[i64],
    domains: Option<&[String]>,
) -> Query {
    let rows = Query::table("mail_mailbox_uid")
        .alias("x")
        .index_ranges(
            INDEX_MAIL_MAILBOX_UID_BOX_UID,
            distinct_uids(uids).into_iter().map(|uid| {
                let [user_id, mailbox] = mapped_key(user_id, mailbox);
                KeyRange::eq([user_id, mailbox, val(uid)])
            }),
        )
        .join(mail_of_mapping(sent))
        .filter(shown(mailbox, sent, domains));
    expunge_lookup(rows, col("x.uid"))
}

// ---------------------------------------------------------------------------
// Flag pushes
// ---------------------------------------------------------------------------

/// The statement behind an untagged `FETCH (FLAGS …)` push: `mail_id`, `uid`
/// and the five flags of the named mails, as the mailbox shows them. On a
/// domain view the domain UID is authoritative and there is no join; a mail
/// outside the view is dropped by the session, which finds no sequence
/// number for it.
pub fn build_mail_flag_updates_query<S: AsRef<str>>(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    mail_ids: &[S],
    domains: Option<&[String]>,
) -> Query {
    // Each id once, as `= ANY` matched it once.
    let mut seen = HashSet::new();
    let ids: Vec<&str> = mail_ids.iter().map(AsRef::as_ref).filter(|id| seen.insert(*id)).collect();
    let mut live = col("m.expunged").eq(false);
    if let Some(domains) = domains {
        live = live.and(mail_in_domains_on_side(sent, domains));
    }
    let mapped = mapped_box(mailbox);
    let rows = match mapped {
        None => Query::table("mails")
            .alias("m")
            .keys(ids.iter().map(|id| mails().key([*id])))
            .filter(all([mail_is(USER_ID, user_id), on_side(sent), live])),
        Some(mapped) => Query::table("mail_mailbox_uid")
            .alias("x")
            .keys(ids.iter().map(|id| mappings().key([user_id, mapped, *id])))
            .join(mail_of_mapping(sent))
            .filter(live),
    };
    rows.columns(["m.mail_id"]).select("uid", uid_of(mapped, sent)).columns(FLAG_COLUMNS)
}

#[cfg(test)]
mod tests {
    use hoie_database_client::Access;

    use super::*;

    const USER: &str = "11111111-1111-1111-1111-111111111111";
    const ACCOUNT_BOX: &str = "INBOX/accounts/a";
    const USER_BOX: &str = "Archive";
    const BOXES: [Option<&str>; 5] = [None, Some("Drafts"), Some("Junk"), Some(ACCOUNT_BOX), Some(USER_BOX)];

    /// The index a query reads (`PRIMARY` for the primary key) and its ranges.
    fn way_in(query: &Query) -> (&str, &[KeyRange]) {
        match &query.access {
            Access::Index { index, ranges, reverse: false } => (index.as_str(), ranges.as_slice()),
            Access::Primary { ranges, reverse: false } => ("PRIMARY", ranges.as_slice()),
            other => panic!("an unexpected way in: {other:?}"),
        }
    }

    /// Asserts that `query` reads the received box's UID index in its order,
    /// a mapped box joined to its mails by primary key.
    fn reads_the_uid_space(query: &Query, mailbox: Option<&str>) {
        reads_the_uid_space_of(query, mailbox, false)
    }

    /// [`reads_the_uid_space`] for a box of either side: a domain view reads
    /// its side's UID index.
    fn reads_the_uid_space_of(query: &Query, mailbox: Option<&str>, sent: bool) {
        let (index, ranges) = way_in(query);
        assert_eq!(ranges.len(), 1, "{mailbox:?}");
        assert!(query.order_by.is_empty(), "read in index order: {mailbox:?}");
        if uses_domain_uid_space(mailbox) {
            let expected = if sent { INDEX_MAILS_USER_SENT_UID } else { INDEX_MAILS_USER_INBOX_UID };
            assert_eq!((query.table.as_str(), index), ("mails", expected), "{mailbox:?}");
            assert!(query.joins.is_empty(), "{mailbox:?}");
        } else {
            assert_eq!((query.table.as_str(), index), ("mail_mailbox_uid", INDEX_MAIL_MAILBOX_UID_BOX_UID), "{mailbox:?}");
            let mail = &query.joins[0].query;
            assert_eq!((mail.table.as_str(), mail.alias.as_deref(), way_in(mail).0), ("mails", Some("m"), "PRIMARY"));
        }
    }

    fn range(mailbox: Option<&str>, start: f64, end: f64, use_uid: bool, changed_since: Option<f64>) -> DbResult<MailsByRangeQuery> {
        build_mails_by_range_query(USER, mailbox, false, start, end, use_uid, &["*"], changed_since, None)
    }

    // the way each read goes in

    #[test]
    fn every_mailbox_read_goes_through_the_uid_index_of_its_box() {
        let scoped = ["example.test".to_string()];
        for mailbox in BOXES {
            if uses_domain_uid_space(mailbox) {
                let expected = INDEX_MAILS_INBOX_SUMMARY;
                assert_eq!(way_in(&build_count_messages_query(USER, mailbox, false, None)).0, expected, "{mailbox:?}");
                assert_eq!(way_in(&build_first_unseen_uid_query(USER, mailbox, false, None)).0, expected, "{mailbox:?}");
                reads_the_uid_space(&build_count_messages_query(USER, mailbox, false, Some(&scoped)), mailbox);
                reads_the_uid_space(&build_first_unseen_uid_query(USER, mailbox, false, Some(&scoped)), mailbox);
            } else {
                reads_the_uid_space(&build_count_messages_query(USER, mailbox, false, None), mailbox);
                reads_the_uid_space(&build_first_unseen_uid_query(USER, mailbox, false, None), mailbox);
            }
            reads_the_uid_space(&build_all_uids_query(USER, mailbox, false, None), mailbox);
            reads_the_uid_space(&build_search_mails_by_uid_query(USER, mailbox, false, &[], None).unwrap(), mailbox);
            for use_uid in [true, false] {
                reads_the_uid_space(&range(mailbox, 3.0, 9.0, use_uid, None).unwrap().query, mailbox);
            }
        }
        assert_eq!(way_in(&build_count_messages_query(USER, None, true, None)).0, INDEX_MAILS_SENT_SUMMARY);
        assert_eq!(way_in(&build_first_unseen_uid_query(USER, None, true, None)).0, INDEX_MAILS_SENT_SUMMARY);
    }

    #[test]
    fn domain_summary_queries_match_each_domain_views_key_range_and_filter() {
        let uid = mails().val(USER_ID, USER);
        for build in [build_count_messages_query, build_first_unseen_uid_query] {
            let inbox = build(USER, None, false, None);
            assert_eq!(way_in(&inbox), (INDEX_MAILS_INBOX_SUMMARY, [KeyRange::eq([uid.clone(), val(false), val(false)])].as_slice()));
            assert_eq!(inbox.filter, None);

            let junk = build(USER, Some("Junk"), false, None);
            assert_eq!(way_in(&junk), (INDEX_MAILS_INBOX_SUMMARY, [KeyRange::eq([uid.clone(), val(true)])].as_slice()));
            assert_eq!(junk.filter, None);

            let drafts = build(USER, Some("Drafts"), false, None);
            assert_eq!(way_in(&drafts), (INDEX_MAILS_INBOX_SUMMARY, [KeyRange::eq([uid.clone()])].as_slice()));
            assert_eq!(drafts.filter, Some(col("draft").eq(true)));

            let sent = build(USER, None, true, None);
            assert_eq!(way_in(&sent), (INDEX_MAILS_SENT_SUMMARY, [KeyRange::eq([uid.clone()])].as_slice()));
            assert_eq!(sent.filter, None);
        }

        let mails_def = schema::definitions().into_iter().find(|t| t.name == "mails").unwrap();
        let inbox_idx = mails_def.indexes.iter().find(|i| i.name == INDEX_MAILS_INBOX_SUMMARY).unwrap();
        let sent_idx = mails_def.indexes.iter().find(|i| i.name == INDEX_MAILS_SENT_SUMMARY).unwrap();
        assert_eq!(
            inbox_idx,
            &hoie_database_client::IndexDef::new(INDEX_MAILS_INBOX_SUMMARY)
                .on(["user_id", "is_spam", "draft"])
                .filter(col("expunged").eq(false).and(schema::on_received_side()))
                .summary(
                    ["user_id", "is_spam", "draft"],
                    [
                        ("total", count()),
                        ("unread", count().filter(col("read").eq(false))),
                        ("first_unseen_uid", min(schema::inbox_uid()).filter(col("read").eq(false))),
                    ],
                )
        );
        assert_eq!(
            sent_idx,
            &hoie_database_client::IndexDef::new(INDEX_MAILS_SENT_SUMMARY)
                .on(["user_id", "is_spam", "draft"])
                .filter(col("expunged").eq(false).and(col("sent").eq(true)))
                .summary(
                    ["user_id", "is_spam", "draft"],
                    [
                        ("total", count()),
                        ("unread", count().filter(col("read").eq(false))),
                        ("first_unseen_uid", min(col("uid_domain")).filter(col("read").eq(false))),
                    ],
                )
        );
    }

    #[test]
    fn a_uid_range_is_a_range_of_the_uid_index_and_ends_at_the_ceiling() {
        let query = range(None, 3.0, f64::INFINITY, true, None).unwrap().query;
        let user_id = mails().val(USER_ID, USER);
        assert_eq!(
            way_in(&query),
            (
                INDEX_MAILS_USER_INBOX_UID,
                [KeyRange::within([user_id.clone()], Bound::included([val(3)]), Bound::included([val(999_999_999)]))]
                    .as_slice()
            )
        );
        assert_eq!((query.offset, query.limit), (0, None));

        let sent = build_mails_by_range_query(USER, None, true, 3.0, f64::INFINITY, true, &["*"], None, None).unwrap();
        let key = [user_id, mails().val(SENT, true)];
        assert_eq!(
            way_in(&sent.query),
            (
                INDEX_MAILS_USER_SENT_UID,
                [KeyRange::within(key, Bound::included([val(3)]), Bound::included([val(999_999_999)]))].as_slice()
            )
        );
    }

    #[test]
    fn the_received_side_shows_a_sent_mail_filed_into_inbox_under_its_inbox_uid() {
        // `mails_user_inbox_uid` holds the received side: received mail and
        // the sent mail with a `uid_inbox`, keyed by the UID INBOX shows
        // (what it finds is checked in `schema`).
        assert_eq!(inbox_uid(), when(col("m.sent"), col("m.uid_inbox"), col("m.uid_domain")));
        assert_eq!(uid_of(None, false), inbox_uid());
        assert_eq!(uid_of(None, true), col("m.uid_domain"));
        assert_eq!(uid_of(Some(ACCOUNT_BOX), false), col("x.uid"));
        assert_eq!(on_side(true), col("m.sent").eq(mails().val(SENT, true)));
        assert_eq!(on_side(false), col("m.sent").eq(mails().val(SENT, false)).or(col("m.uid_inbox").gt(val(0))));

        // A session reads a domain view's UIDs off `uid_domain`: INBOX
        // projects its own UID under that name, Sent the column.
        let fields = ["uid_domain", "uid_mailbox"];
        let projected = |sent: bool| {
            let built = build_mails_by_range_query(USER, None, sent, 1.0, 2.0, true, &fields, None, None).unwrap();
            built.query.select.iter().map(|s| (s.name.clone(), s.expr.clone())).collect::<Vec<_>>()
        };
        assert_eq!(
            projected(false),
            [
                ("mail_id".to_string(), col("m.mail_id")),
                ("uid_domain".to_string(), inbox_uid()),
                ("uid_mailbox".to_string(), inbox_uid())
            ]
        );
        assert_eq!(
            projected(true),
            [
                ("mail_id".to_string(), col("m.mail_id")),
                ("uid_domain".to_string(), col("m.uid_domain")),
                ("uid_mailbox".to_string(), col("m.uid_domain"))
            ]
        );

        // A mapped box of the received side takes the sent mail filed there.
        for query in [
            build_all_uids_query(USER, Some(ACCOUNT_BOX), false, None),
            build_count_messages_query(USER, Some(USER_BOX), false, None),
        ] {
            assert_eq!(query.joins[0].query, mail_of_mapping(false));
        }
        let mail = mail_of_mapping(false);
        assert_eq!(mail.filter, Some(col("m.user_id").eq(col("x.user_id")).and(on_side(false))));
    }

    #[test]
    fn a_sequence_range_is_an_offset_and_a_count_over_the_box_in_uid_order() {
        for mailbox in BOXES {
            let query = range(mailbox, 3.0, 9.0, false, None).unwrap().query;
            assert_eq!((query.offset, query.limit), (2, Some(7)), "{mailbox:?}");
            assert_eq!(way_in(&query).1.len(), 1);
        }
    }

    #[test]
    fn changed_since_reads_the_modseq_index_from_past_the_given_value_and_sorts_by_uid() {
        for mailbox in BOXES {
            // Sequence numbers, and a UID range wider than CHANGED_UID_SPAN.
        // A box of the received side reads that side's index, which holds
        // the sent mail filed into INBOX too.
            for (end, use_uid) in [(9.0, false), (f64::INFINITY, true), (1_003.0, true)] {
                let query = range(mailbox, 3.0, end, use_uid, Some(5.0)).unwrap().query;
                let (index, ranges) = way_in(&query);
                assert_eq!((query.table.as_str(), index), ("mails", INDEX_MAILS_USER_INBOX_MODSEQ));
                let user_id = mails().val(USER_ID, USER);
                assert_eq!(ranges, [KeyRange::within([user_id], Bound::excluded([val(5)]), Bound::Unbounded)]);
                assert_eq!(query.order_by, [uid_of(mapped_box(mailbox), false).into()], "{mailbox:?}");
                assert_eq!(query.joins.len(), usize::from(mapped_box(mailbox).is_some()));
            }
        }
    }

    #[test]
    fn changed_since_over_a_narrow_uid_range_reads_the_range_and_keeps_what_changed() {
        for mailbox in BOXES {
            for (start, end) in [(3.0, 9.0), (7.0, 7.0), (3.0, 1_002.0)] {
                let query = range(mailbox, start, end, true, Some(5.0)).unwrap().query;
                reads_the_uid_space(&query, mailbox);
                let filter = format!("{:?}", query.filter);
                assert!(filter.contains("modseq"), "{mailbox:?} {start}:{end}: {filter}");
            }
        }
    }

    #[test]
    fn the_wire_numbers_of_a_range_are_whole_bigints_as_postgres_required() {
        assert_eq!(Window::of(3.0, 9.0, true).unwrap(), Window::Uids { low: 3, high: 9 });
        assert_eq!(Window::of(3.0, 9.0, false).unwrap(), Window::Positions { offset: 2, limit: 7 });
        assert_eq!(Window::of(1.0, 9_007_199_254_740_991.0, false).unwrap(), Window::Positions { offset: 0, limit: 9_007_199_254_740_991 });
        for (start, end, use_uid, code) in [
            (1.5, 9.0, true, "22P02"),
            (1.0, f64::NAN, true, "22P02"),
            (1e21, 1e21, true, "22P02"),
            (1.0, f64::INFINITY, false, "22P02"),
            (0.0, 3.0, false, "2201X"),
            (5.0, 3.0, false, "2201W"),
        ] {
            let error = Window::of(start, end, use_uid).unwrap_err();
            assert_eq!(error.code.as_deref(), Some(code), "{start} {end} {use_uid}");
        }
        // A sequence range one short of empty addresses nothing.
        assert_eq!(Window::of(5.0, 4.0, false).unwrap(), Window::Positions { offset: 4, limit: 0 });
        assert!(range(None, 1.0, 1.5, true, None).is_err());
        assert!(range(None, 1.0, 9.0, true, Some(0.5)).is_err());
    }

    #[test]
    fn a_store_window_that_postgres_refused_addresses_nothing() {
        assert_eq!(Window::of_store(3, 9, false), Window::Positions { offset: 2, limit: 7 });
        assert_eq!(Window::of_store(0, 9, false), Window::Positions { offset: 0, limit: 0 });
        assert_eq!(Window::of_store(9, 3, false), Window::Positions { offset: 0, limit: 0 });
        assert_eq!(Window::of_store(9, 3, true), Window::Uids { low: 9, high: 3 });
        // Extreme ends don't overflow: an impossible window addresses nothing.
        assert_eq!(Window::of_store(i64::MIN, i64::MIN, false), Window::Positions { offset: 0, limit: 0 });
        assert_eq!(Window::of_store(i64::MIN, i64::MAX, false), Window::Positions { offset: 0, limit: 0 });
        assert_eq!(Window::of_store(1, i64::MAX, false), Window::Positions { offset: 0, limit: i64::MAX as u64 });
    }

    // the projection of a range read

    #[test]
    fn always_projects_mail_id_the_key_the_result_map_is_built_on() {
        assert_eq!(range_fields(&["read"]), ["mail_id", "read"]);
        assert_eq!(range_fields(&["read", "mail_id"]), ["read", "mail_id"]);
    }

    #[test]
    fn drops_unknown_fields_rather_than_selecting_them() {
        assert_eq!(range_fields(&["read", "1; DROP TABLE mails", "nope"]), ["mail_id", "read"]);
    }

    #[test]
    fn a_star_expands_to_every_field_a_partial_row_may_carry() {
        assert_eq!(range_fields(&["*"]), PartialMailModel::valid_fields());
    }

    #[test]
    fn projects_the_synthetic_fields_as_expressions_and_the_rest_as_mail_columns() {
        for mailbox in [None, Some(USER_BOX)] {
            let built = build_mails_by_range_query(
                USER,
                mailbox,
                false,
                1.0,
                2.0,
                true,
                &["read", "uid_mailbox", "text_octets", "html_octets"],
                None,
                None,
            )
            .unwrap();
            assert_eq!(built.selected_fields, ["mail_id", "read", "uid_mailbox", "text_octets", "html_octets"]);
            let select: Vec<(&str, &Expr)> = built.query.select.iter().map(|s| (s.name.as_str(), &s.expr)).collect();
            assert_eq!(
                select,
                [
                    ("mail_id", &col("m.mail_id")),
                    ("read", &col("m.read")),
                    ("uid_mailbox", &uid_of(mapped_box(mailbox), false)),
                    ("text_octets", &col("m.text").octet_length()),
                    ("html_octets", &col("m.html").octet_length()),
                ]
            );
        }
    }

    // SEARCH

    fn uid() -> Expr {
        col("m.uid_domain")
    }

    fn clause(criterion: &SimplifiedCriterion) -> Option<Expr> {
        build_criterion_clause(criterion, &uid()).unwrap()
    }

    fn clause_for(kind: &str) -> Option<Expr> {
        clause(&SimplifiedCriterion::bare(kind))
    }

    fn is(column: &str, value: bool) -> Option<Expr> {
        Some(col(column).eq(val(value)))
    }

    fn like(column: &str, text: &str) -> Expr {
        col(column).ilike(val(format!("%{text}%")))
    }

    fn text(key: TextKey, value: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::text(key, value)
    }

    fn bare(kind: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::bare(kind)
    }

    fn uid_set(ranges: &[(f64, Option<f64>)]) -> SimplifiedCriterion {
        SimplifiedCriterion::UidSet(ranges.iter().map(|(start, end)| SequenceRange { start: *start, end: *end }).collect())
    }

    fn header(field: &str, text: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::Header { field: field.to_string(), text: text.to_string() }
    }

    fn date(key: DateKey, when: &str) -> SimplifiedCriterion {
        SimplifiedCriterion::Date { key, value: JsDate::parse(when) }
    }

    fn at(iso: &str) -> Expr {
        mails().val("date", iso)
    }

    #[test]
    fn flag_criteria_map_to_their_schema_columns() {
        assert_eq!(clause_for("ANSWERED"), is("m.answered", true));
        assert_eq!(clause_for("UNANSWERED"), is("m.answered", false));
        assert_eq!(clause_for("DELETED"), is("m.deleted", true));
        assert_eq!(clause_for("UNDELETED"), is("m.deleted", false));
        assert_eq!(clause_for("DRAFT"), is("m.draft", true));
        assert_eq!(clause_for("UNDRAFT"), is("m.draft", false));
        assert_eq!(clause_for("UNSEEN"), is("m.read", false));
        assert_eq!(clause_for("FLAGGED"), is("m.saved", true));
        assert_eq!(clause_for("UNFLAGGED"), is("m.saved", false));
        assert_eq!(clause_for("NEW"), is("m.read", false));
        assert_eq!(clause_for("OLD"), None);
        assert_eq!(clause_for("RECENT"), None);
        assert_eq!(clause_for("ALL"), None);
        // The type is matched in any case.
        assert_eq!(clause_for("seen"), is("m.read", true));
    }

    #[test]
    fn not_wraps_the_inner_clause_instead_of_dropping_it() {
        assert_eq!(clause(&SimplifiedCriterion::not(bare("SEEN"))), Some(col("m.read").eq(val(true)).not()));
        let not_from = SimplifiedCriterion::not(text(TextKey::From, "spam@x"));
        assert_eq!(clause(&not_from), Some(like("m.from_text", "spam@x").not()));
    }

    #[test]
    fn a_double_negation_cancels() {
        let twice = SimplifiedCriterion::not(SimplifiedCriterion::not(text(TextKey::Subject, "x")));
        assert_eq!(clause(&twice), Some(like("m.subject", "x")));
    }

    #[test]
    fn or_joins_both_sides_and_nested_ors_into_one() {
        let criterion = SimplifiedCriterion::or(text(TextKey::From, "alice"), text(TextKey::From, "bob"));
        assert_eq!(clause(&criterion), Some(any([like("m.from_text", "alice"), like("m.from_text", "bob")])));
        let three = SimplifiedCriterion::or(criterion, bare("SEEN"));
        assert_eq!(
            clause(&three),
            Some(any([like("m.from_text", "alice"), like("m.from_text", "bob"), col("m.read").eq(val(true))]))
        );
    }

    #[test]
    fn drops_an_or_whose_side_imposes_no_constraint_rather_than_over_narrowing() {
        for side in ["ALL", "UNKEYWORD"] {
            assert_eq!(clause(&SimplifiedCriterion::or(text(TextKey::From, "alice"), bare(side))), None);
            assert_eq!(clause(&SimplifiedCriterion::or(bare(side), text(TextKey::Subject, "x"))), None);
        }
        assert_eq!(clause(&SimplifiedCriterion::or(bare("SEEN"), bare("ALL"))), None);
    }

    #[test]
    fn date_keys_compare_the_one_date_column_half_open() {
        let day = "2026-01-31T00:00:00.000Z";
        for key in [DateKey::Before, DateKey::SentBefore] {
            assert_eq!(clause(&date(key, day)), Some(col("m.date").lt(at(day))));
        }
        for key in [DateKey::Since, DateKey::SentSince] {
            assert_eq!(clause(&date(key, day)), Some(col("m.date").ge(at(day))));
        }
        for key in [DateKey::On, DateKey::SentOn] {
            assert_eq!(
                clause(&date(key, day)),
                Some(col("m.date").ge(at(day)).and(col("m.date").lt(at("2026-02-01T00:00:00.000Z"))))
            );
        }
        let not_before = SimplifiedCriterion::not(date(DateKey::Before, "2026-01-01T00:00:00Z"));
        assert_eq!(clause(&not_before), Some(col("m.date").lt(at("2026-01-01T00:00:00.000Z")).not()));
    }

    #[test]
    fn a_uid_set_ors_its_ranges() {
        assert_eq!(clause(&uid_set(&[(5.0, None)])), Some(uid().eq(val(5))));
        assert_eq!(clause(&uid_set(&[(1.0, None), (3.0, None)])), Some(any([uid().eq(val(1)), uid().eq(val(3))])));
        assert_eq!(
            clause(&uid_set(&[(2.0, Some(3.0)), (5.0, Some(7.0))])),
            Some(any([uid().between(val(2), val(3)), uid().between(val(5), val(7))]))
        );
        assert_eq!(clause(&uid_set(&[(1.0, Some(3.0))])), Some(uid().between(val(1), val(3))));
        // The set compares the UID column the caller names.
        let mapped = build_criterion_clause(&uid_set(&[(5.0, None)]), &col("x.uid")).unwrap();
        assert_eq!(mapped, Some(col("x.uid").eq(val(5))));
    }

    #[test]
    fn imposes_no_constraint_for_an_empty_uid_set() {
        assert_eq!(clause(&uid_set(&[])), None);
    }

    #[test]
    fn body_matches_the_body_column_and_text_the_headers_too() {
        assert_eq!(clause(&text(TextKey::Body, "needle")), Some(like("m.text", "needle")));
        let headers_and_body =
            Some(any(["m.subject", "m.from_text", "m.to_text", "m.text"].map(|column| like(column, "needle"))));
        assert_eq!(clause(&text(TextKey::Text, "needle")), headers_and_body);
        assert_eq!(clause(&text(TextKey::SubjectText, "needle")), headers_and_body);
    }

    #[test]
    fn the_other_text_keys_match_their_own_column() {
        for (key, column) in [
            (TextKey::Subject, "m.subject"),
            (TextKey::From, "m.from_text"),
            (TextKey::To, "m.to_text"),
            (TextKey::Cc, "m.cc_text"),
            (TextKey::Bcc, "m.bcc_text"),
        ] {
            assert_eq!(clause(&text(key, "x")), Some(like(column, "x")));
        }
    }

    #[test]
    fn a_text_key_keeps_the_users_wildcards() {
        assert_eq!(clause(&text(TextKey::Subject, "50%_off")), Some(col("m.subject").ilike(val("%50%_off%"))));
    }

    // unexpressible criteria fail closed

    #[test]
    fn match_none_is_a_condition_the_search_keeps_in_the_and() {
        assert_eq!(MATCH_NONE, val(false));
        let query = build_search_mails_by_uid_query(USER, None, false, &[bare("SEEN"), bare("KEYWORD")], None).unwrap();
        assert_eq!(query.filter, Some(all([shown(None, false, None), col("m.read").eq(val(true)), MATCH_NONE])));
    }

    #[test]
    fn keys_that_cannot_match_match_none() {
        assert_eq!(clause_for("KEYWORD"), Some(MATCH_NONE));
        assert_eq!(clause_for("SOMETHING-UNSUPPORTED"), Some(MATCH_NONE));
        assert_eq!(clause_for("SEQ"), Some(MATCH_NONE));
        assert_eq!(clause_for("UNKEYWORD"), None);
        for key in [SizeKey::Larger, SizeKey::Smaller] {
            assert_eq!(clause(&SimplifiedCriterion::Size { key, value: 999_999_999.0 }), Some(MATCH_NONE));
        }
        for kind in ["ANSWERED", "UNANSWERED", "DELETED", "UNDELETED", "DRAFT", "UNDRAFT"] {
            assert_ne!(clause_for(kind), Some(MATCH_NONE));
        }
    }

    #[test]
    fn a_header_key_matches_its_column_or_nothing() {
        assert_eq!(clause(&header("X-Mailer", "z")), Some(MATCH_NONE));
        assert_eq!(clause(&header("Subject", "hi")), Some(like("m.subject", "hi")));
        for (field, column) in [("FROM", "m.from_text"), ("to", "m.to_text"), ("Message-ID", "m.message_id")] {
            assert_eq!(clause(&header(field, "v")), Some(like(column, "v")));
        }
    }

    #[test]
    fn operators_reduce_match_all_and_match_none() {
        let or = SimplifiedCriterion::or;
        let not = SimplifiedCriterion::not;
        assert_eq!(clause(&or(bare("SEEN"), bare("KEYWORD"))), is("m.read", true));
        assert_eq!(clause(&or(bare("KEYWORD"), bare("SEEN"))), is("m.read", true));
        assert_eq!(clause(&or(bare("KEYWORD"), bare("KEYWORD"))), Some(MATCH_NONE));
        assert_eq!(clause(&or(text(TextKey::Subject, "x"), bare("KEYWORD"))), Some(like("m.subject", "x")));
        assert_eq!(clause(&not(bare("KEYWORD"))), None);
        assert_eq!(clause(&not(bare("ALL"))), Some(MATCH_NONE));
        assert_eq!(clause(&not(or(text(TextKey::Subject, "x"), bare("ALL")))), Some(MATCH_NONE));
    }

    #[test]
    fn a_side_that_cannot_be_asked_fails_the_search_unless_an_operator_discards_it() {
        let invalid = || date(DateKey::Before, "not a date");
        let huge = || uid_set(&[(1e30, None)]);
        assert_eq!(build_criterion_clause(&invalid(), &uid()), Err(Unsearchable::InvalidDate));
        assert_eq!(build_criterion_clause(&SimplifiedCriterion::not(invalid()), &uid()), Err(Unsearchable::InvalidDate));
        assert_eq!(build_criterion_clause(&huge(), &uid()), Err(Unsearchable::InvalidUid));
        assert_eq!(build_criterion_clause(&uid_set(&[(1.0, Some(2.5))]), &uid()), Err(Unsearchable::InvalidUid));
        // The day after the last day JavaScript can represent is invalid too.
        let last = SimplifiedCriterion::Date { key: DateKey::On, value: JsDate::from_ms(8_640_000_000_000_000) };
        assert_eq!(build_criterion_clause(&last, &uid()), Err(Unsearchable::InvalidDate));
        for discarded in [
            SimplifiedCriterion::or(invalid(), bare("ALL")),
            SimplifiedCriterion::or(bare("UNKEYWORD"), huge()),
            SimplifiedCriterion::not(SimplifiedCriterion::or(huge(), bare("ALL"))),
        ] {
            assert!(build_criterion_clause(&discarded, &uid()).is_ok(), "{discarded:?}");
        }
        let built = build_search_mails_by_uid_query(USER, None, false, &[bare("SEEN"), invalid()], None);
        assert_eq!(built, Err(Unsearchable::InvalidDate));
    }

    #[test]
    fn a_domain_uid_past_the_integer_range_is_refused_as_postgres_refused_it() {
        // `UID 5:*` with `*` unresolved, as the store may be handed it.
        let star = uid_set(&[(5.0, Some(9_007_199_254_740_991.0))]);
        assert_eq!(build_criterion_clause(&star, &col("m.uid_domain")), Err(Unsearchable::InvalidUid));
        assert!(build_criterion_clause(&star, &col("x.uid")).is_ok());
        let refused = build_search_mails_by_uid_query(USER, None, false, std::slice::from_ref(&star), None);
        assert_eq!(refused, Err(Unsearchable::InvalidUid));
        assert!(build_search_mails_by_uid_query(USER, Some(USER_BOX), false, &[star], None).is_ok());

        assert_eq!(domain_uid(2_147_483_647.0).ok(), Some(2_147_483_647));
        assert_eq!(domain_uid(-2_147_483_648.0).ok(), Some(-2_147_483_648));
        for past in [2_147_483_648.0, -2_147_483_649.0] {
            assert_eq!(domain_uid(past).unwrap_err().code.as_deref(), Some("22003"));
        }
        let window = Window::of(1.0, 2_147_483_648.0, true).unwrap();
        assert_eq!(window.on_domain_uids().unwrap_err().code.as_deref(), Some("22003"));
        let positions = Window::of(1.0, 2_147_483_648.0, false).unwrap();
        assert_eq!(positions.on_domain_uids().ok(), Some(positions));
    }

    #[test]
    fn a_top_level_uid_set_narrows_the_read_to_its_ranges_in_order() {
        assert_eq!(
            uid_set_ranges(&[
                SequenceRange::range(9.0, 12.0),
                SequenceRange::single(3.0),
                SequenceRange::range(4.0, 5.0),
                SequenceRange::range(11.0, 20.0),
                SequenceRange::range(8.0, 7.0),
            ], true),
            Some(vec![(3, 5), (9, 20)])
        );
        assert_eq!(uid_set_ranges(&[SequenceRange::range(8.0, 7.0)], true), None);
        assert_eq!(uid_set_ranges(&[], true), None);
        for mailbox in [None, Some(USER_BOX)] {
            let criteria = [bare("SEEN"), uid_set(&[(7.0, Some(9.0)), (1.0, None)])];
            let query = build_search_mails_by_uid_query(USER, mailbox, false, &criteria, None).unwrap();
            let (_, ranges) = way_in(&query);
            let bound = |n: i64| Bound::included([val(n)]);
            let key = || match mapped_box(mailbox) {
                None => domain_key(USER, false),
                Some(mapped) => mapped_key(USER, mapped).to_vec(),
            };
            assert_eq!(ranges, [KeyRange::within(key(), bound(1), bound(1)), KeyRange::within(key(), bound(7), bound(9))]);
            // A set under an operator narrows nothing.
            let under_not = [SimplifiedCriterion::not(uid_set(&[(1.0, None)]))];
            reads_the_uid_space(&build_search_mails_by_uid_query(USER, mailbox, false, &under_not, None).unwrap(), mailbox);
        }
    }

    // Depth is the client's choice: a deep criterion is reduced and dropped
    // without recursion, and never built deeper than a statement may nest.

    #[test]
    fn a_deep_criterion_is_built_and_dropped_without_recursion() {
        const LEVELS: usize = 200_000;
        let mut criterion = text(TextKey::Subject, "x");
        for _ in 0..LEVELS {
            criterion = SimplifiedCriterion::not(criterion);
        }
        // An even number of negations cancels.
        assert_eq!(clause(&criterion), Some(like("m.subject", "x")));
        criterion = SimplifiedCriterion::not(criterion);
        assert_eq!(clause(&criterion), Some(like("m.subject", "x").not()));
        drop(criterion);

        // An OR chain that collapses level by level, alternating sides: the
        // last level, `NOT (ALL OR …)`, matches nothing, and one more OR
        // with `FROM a` leaves that key alone.
        let mut criterion = bare("KEYWORD");
        for level in 0..LEVELS {
            criterion = if level % 2 == 0 {
                SimplifiedCriterion::or(criterion, text(TextKey::From, "a"))
            } else {
                SimplifiedCriterion::not(SimplifiedCriterion::or(bare("ALL"), criterion))
            };
        }
        assert_eq!(clause(&criterion), Some(MATCH_NONE));
        criterion = SimplifiedCriterion::or(criterion, text(TextKey::From, "a"));
        assert_eq!(clause(&criterion), Some(like("m.from_text", "a")));

        // Alternating NOT and OR cannot be flattened: past the limit the
        // search is not asked, unless an operator discards the deep side.
        let mut criterion = text(TextKey::Subject, "x");
        for _ in 0..LEVELS {
            criterion = SimplifiedCriterion::not(SimplifiedCriterion::or(criterion, text(TextKey::From, "a")));
        }
        assert_eq!(build_criterion_clause(&criterion, &uid()), Err(Unsearchable::TooDeep));
        let discarded = SimplifiedCriterion::or(criterion, bare("ALL"));
        assert_eq!(build_criterion_clause(&discarded, &uid()), Ok(None));
        drop(discarded);

        let mut shallow = text(TextKey::Subject, "x");
        for _ in 0..20 {
            shallow = SimplifiedCriterion::not(SimplifiedCriterion::or(shallow, text(TextKey::From, "a")));
        }
        let built = clause(&shallow).unwrap();
        assert!(depth(&built) <= MAX_CRITERION_DEPTH);
    }

    // expunge filters and lookups

    #[test]
    fn restricts_a_domain_expunge_to_deleted_rows_the_box_still_shows() {
        assert_eq!(
            build_expunge_deleted_filters(USER, None, true),
            vec![
                ("user_id", Filter::from(USER)),
                ("sent", Filter::from(true)),
                ("deleted", Filter::from(true)),
                ("expunged", Filter::from(false)),
            ]
        );
        assert_eq!(
            build_expunge_deleted_filters(USER, None, false),
            vec![
                ("user_id", Filter::from(USER)),
                ("sent", Filter::from(false)),
                ("deleted", Filter::from(true)),
                ("expunged", Filter::from(false)),
                ("is_spam", Filter::from(false)),
                ("draft", Filter::from(false)),
            ]
        );
    }

    #[test]
    fn selects_the_utility_views_by_their_own_flag_on_expunge() {
        assert!(build_expunge_deleted_filters(USER, Some("Junk"), false).contains(&("is_spam", Filter::from(true))));
        assert!(build_expunge_deleted_filters(USER, Some("Drafts"), false).contains(&("draft", Filter::from(true))));
    }

    #[test]
    fn restricts_a_domain_move_removal_to_the_named_uids_the_box_shows() {
        let filters = build_expunge_uids_filters(USER, None, false, &[4, 9]);
        assert_eq!(
            filters,
            vec![
                ("user_id", Filter::from(USER)),
                ("sent", Filter::from(false)),
                ("expunged", Filter::from(false)),
                ("uid_domain", Filter::any_of(&[4i64, 9])),
                ("is_spam", Filter::from(false)),
                ("draft", Filter::from(false)),
            ]
        );
        assert!(!filters.iter().any(|(column, _)| *column == "deleted"));
    }

    #[test]
    fn an_expunge_lookup_reads_the_box_and_answers_each_mails_id_and_uid() {
        let lookups = [
            (build_expunge_deleted_select_query(USER, Some(USER_BOX), false, None), Some(USER_BOX), false),
            (build_expunge_deleted_inbox_query(USER, None, false, None), None, false),
            (build_scoped_expunge_deleted_select_query(USER, None, true, &["a.test".to_string()]), None, true),
            (build_scoped_expunge_deleted_select_query(USER, None, false, &["a.test".to_string()]), None, false),
        ];
        for (query, mailbox, sent) in lookups {
            reads_the_uid_space_of(&query, mailbox, sent);
            let select: Vec<(&str, &Expr)> = query.select.iter().map(|s| (s.name.as_str(), &s.expr)).collect();
            assert_eq!(select, [("mail_id", &col("m.mail_id")), ("uid", &uid_of(mapped_box(mailbox), sent))]);
        }
    }

    #[test]
    fn a_move_lookup_reads_each_named_uid_once() {
        let query = build_expunge_uids_select_query(USER, Some(USER_BOX), false, &[4, 9, 4], None);
        let [user_id, mailbox] = mapped_key(USER, USER_BOX);
        let key = |uid: i64| KeyRange::eq([user_id.clone(), mailbox.clone(), val(uid)]);
        assert_eq!(way_in(&query), (INDEX_MAIL_MAILBOX_UID_BOX_UID, [key(4), key(9)].as_slice()));
        let scope = ["a.test".to_string()];
        let scoped = build_domain_expunge_uids_select_query(USER, None, true, &[2, 2], Some(&scope));
        let [user_id, sent] = [mails().val(USER_ID, USER), mails().val(SENT, true)];
        assert_eq!(
            way_in(&scoped),
            (INDEX_MAILS_USER_SENT_UID, [KeyRange::eq([user_id.clone(), sent, val(2)])].as_slice())
        );
        // INBOX looks up its UIDs on the received side's index, under the
        // UID it shows each mail by.
        let inbox = build_domain_expunge_uids_select_query(USER, None, false, &[2, 5, 2], None);
        let key = |uid: i64| KeyRange::eq([user_id.clone(), val(uid)]);
        assert_eq!(way_in(&inbox), (INDEX_MAILS_USER_INBOX_UID, [key(2), key(5)].as_slice()));
        assert_eq!(inbox.select[1].expr, inbox_uid());
    }

    // build_mail_flag_updates_query

    const IDS: [&str; 3] = [
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
        "22222222-2222-4222-8222-222222222222",
    ];

    #[test]
    fn a_flag_push_reads_each_named_mail_once_by_its_key() {
        let domain = build_mail_flag_updates_query(USER, None, false, &IDS, None);
        let key = |id: &str| KeyRange::eq(mails().key([id]));
        assert_eq!(way_in(&domain), ("PRIMARY", [key(IDS[0]), key(IDS[1])].as_slice()));
        assert!(domain.joins.is_empty());

        let mapped = build_mail_flag_updates_query(USER, Some(ACCOUNT_BOX), false, &IDS, None);
        let key = |id: &str| KeyRange::eq(mappings().key([USER, ACCOUNT_BOX, id]));
        assert_eq!((mapped.table.as_str(), way_in(&mapped)), ("mail_mailbox_uid", ("PRIMARY", [key(IDS[0]), key(IDS[1])].as_slice())));
        assert_eq!(mapped.joins[0].query.table, "mails");

        for query in [domain, mapped] {
            let names: Vec<&str> = query.select.iter().map(|s| s.name.as_str()).collect();
            assert_eq!(names, ["mail_id", "uid", "read", "saved", "deleted", "draft", "answered"]);
        }
    }
}
