//! The statements the HTTP mail reads issue, built with no database involved.
//!
//! A list is read in the order of an index, newest first, so a page stops
//! the read where it ends:
//!
//! - a received list reads `mails_recipient` at its address, a sent list
//!   `mails_sender`, and the saved list (either side) `mails_user_date` with
//!   the address as a filter;
//! - a delta (`since`) reads `mails_user_updated` from that time on, the
//!   few rows changed, and sorts them;
//! - the next page starts strictly after the `(date, mail_id)` of the row
//!   the last one ended on ([`ListCursor`]);
//! - a `since` and a cursor's date are read as Postgres read a `timestamptz`
//!   ([`postgres_time`]), and passed as microseconds.
//!
//! ```ignore
//! let rows = run(build_mail_headers_query(user_id, address, &options, None)).await?.rows;
//! ```

use chrono::{DateTime, Datelike, TimeZone, Utc};
use hoie_database_client::{
    any, call, col, count, list, max, now, seconds, val, when, Bound, Expr, Func, KeyRange, Query, Timestamp, Type,
};
use serde_json::json;

use super::core::fit_address;
use super::domain_scope::{address_on, mail_in_domains};
use super::highlight::marked;
use crate::postgres::Param;
use crate::postgres::schema::{
    self, counted_for_accounts, recipient_addresses, sender_addresses, INDEX_MAILS_RECEIVED_ACCOUNTS,
    INDEX_MAILS_RECIPIENT, INDEX_MAILS_SEARCH, INDEX_MAILS_SENDER, INDEX_MAILS_SENT_ACCOUNTS, INDEX_MAILS_SPAM_ACCOUNTS,
    INDEX_MAILS_USER_DATE, INDEX_MAILS_USER_UPDATED,
};

/// Which per-account list a query reads, and how.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GetMailHeadersOptions {
    pub sent: bool,
    pub saved: bool,
    /// Spam-flagged received mail only.
    pub spam: bool,
    /// Only the mail of these of the owner's domains (`mail_in_domains`).
    pub domains: Option<Vec<String>>,
    pub from: Option<i64>,
    pub size: Option<i64>,
    /// Rows changed after this time (`updated > since`).
    pub since: Option<String>,
    pub after: Option<ListCursor>,
}

/// The sort keys of the row a page ended on, in newest-first order. The next
/// page starts strictly after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListCursor {
    /// The row's `date` as Postgres printed `timestamptz::text` in UTC
    /// ([`cursor_date_text`]), with its microseconds.
    pub date: String,
    pub id: String,
}

/// Which folder of the unified list a query reads, and its paging and
/// cursor options. With no folder flag set it is received mail.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UnifiedMailHeadersOptions {
    /// Mail sent from one of the addresses.
    pub sent: bool,
    /// Saved mail sent to or from one of the addresses.
    pub saved: bool,
    /// Spam-flagged received mail only.
    pub spam: bool,
    pub from: Option<i64>,
    pub size: Option<i64>,
    pub since: Option<String>,
    /// Newest first instead of unread first, as a paged list needs.
    pub newest_first: bool,
    /// Only with `newest_first`: start after this position.
    pub after: Option<ListCursor>,
}

/// Selected by a paged list query: the id, and the row's `date` in whole
/// microseconds since the epoch, which the next cursor is built from
/// ([`cursor_date_text`]). The `date` column itself reads in milliseconds.
pub const LIST_CURSOR_COLUMNS: [&str; 2] = ["mail_id", "cursor_date"];

/// Seconds the delta cursor lags real time.
const DELTA_CURSOR_SAFETY_MARGIN_SECONDS: i64 = 2;

/// The columns of a list row, in order, shared by the per-account list, the
/// unified list and search ([`select_header_columns`]). The body is read as
/// a 400-character prefix, `text_prefix`, for the snippet; References keeps
/// its first and last two entries.
pub const HEADER_COLUMNS: [&str; 22] = [
    "mail_id",
    "user_id",
    "subject",
    "date",
    "from_address",
    "from_text",
    "to_address",
    "to_text",
    "cc_address",
    "cc_text",
    "bcc_address",
    "bcc_text",
    "envelope_to",
    "read",
    "saved",
    "sent",
    "is_spam",
    "insight",
    "text_prefix",
    "message_id",
    "in_reply_to",
    "reference_ids",
];

fn header_column(name: &str) -> Expr {
    match name {
        "text_prefix" => col("text").left(400),
        "reference_ids" => {
            let references = || col("reference_ids");
            when(
                references().json_len().gt(val(3)),
                call(
                    Func::JsonArray,
                    [references().json([val(0)]), references().json([val(-2)]), references().json([val(-1)])],
                ),
                references(),
            )
        }
        column => col(column),
    }
}

/// `query` returning the [`HEADER_COLUMNS`] of its rows.
pub fn select_header_columns(query: Query) -> Query {
    HEADER_COLUMNS.iter().fold(query, |query, name| query.select(name, header_column(name)))
}

/// `query` returning `columns`, or the [`HEADER_COLUMNS`] for `None`.
fn with_columns(query: Query, columns: Option<&[&str]>) -> Query {
    match columns {
        Some(columns) => query.columns(columns),
        None => select_header_columns(query),
    }
}

/// A row's `date` in microseconds as `timestamptz::text` printed it in UTC:
/// `2026-11-15 02:55:04.123456+00`, the fraction without its trailing zeros
/// and left out when zero. The form a [`ListCursor`] carries.
pub fn cursor_date_text(micros: i64) -> Option<String> {
    let time = Utc.timestamp_micros(micros).single()?;
    let mut text = time.format("%Y-%m-%d %H:%M:%S").to_string();
    let fraction = micros.rem_euclid(1_000_000);
    if fraction != 0 {
        text.push('.');
        text.push_str(format!("{fraction:06}").trim_end_matches('0'));
    }
    text.push_str("+00");
    Some(text)
}

/// A time as Postgres read a `timestamptz` parameter, in microseconds since
/// the epoch: the database's own spellings (RFC 3339, Postgres'
/// `2026-05-01 10:00:00.5+00`, `March 5, 2026`), a zone offset with seconds
/// (`+05:30:15`), and RFC 2822's `Mon, 01 Jun 2026 00:00:00 GMT`. `None` for
/// anything else, for a day that does not exist, and for year 0, which
/// Postgres does not have.
pub fn postgres_time(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.starts_with("0000") {
        return None;
    }
    if let Some(time) = time_with_zone_seconds(text) {
        return time;
    }
    if let Some(time) = Timestamp::parse(text) {
        return Some(time.0);
    }
    let time = DateTime::parse_from_rfc2822(text).ok()?;
    (time.year() >= 1).then(|| time.timestamp_micros())
}

/// A time ending in a zone offset with seconds (`+05:30:15`), which the
/// database reads only to the minute: `None` when the text does not end in
/// one, `Some(None)` when the rest is no time or the seconds are past 59.
fn time_with_zone_seconds(text: &str) -> Option<Option<i64>> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let zone = bytes.get(n.checked_sub(9)?..)?;
    let shaped = matches!(zone[0], b'+' | b'-')
        && zone[3] == b':'
        && zone[6] == b':'
        && [1, 2, 4, 5, 7, 8].iter().all(|&i| zone[i].is_ascii_digit());
    if !shaped {
        return None;
    }
    let seconds = i64::from(zone[7] - b'0') * 10 + i64::from(zone[8] - b'0');
    let east = if zone[0] == b'-' { -seconds } else { seconds };
    let to_the_minute = Timestamp::parse(&text[..n - 3]).filter(|_| seconds <= 59);
    Some(to_the_minute.map(|time| time.0 - east * 1_000_000))
}

/// `text` for a timestamp column: its microseconds when [`postgres_time`]
/// reads it, else the text as it is, for the database to read or refuse.
fn time_param(text: &str) -> Param {
    postgres_time(text).map_or_else(|| Param::Text(text.to_string()), Param::Timestamp)
}

/// Whether the party list in `column` names `address`: Postgres's
/// `column @> '[{"address": address}]'`.
fn names(column: &str, address: &str) -> Expr {
    col(column).json_contains(json!([{ "address": address }]))
}

/// Whether the mail is from `address` (`sent`), to it, or, for the saved
/// list of received mail, either. Sent wins over saved.
pub fn build_header_address_condition(sent: bool, saved: bool, address: &str) -> Expr {
    let address = fit_address(address);
    let from = names("from_address", &address);
    let received = any(["to_address", "cc_address", "bcc_address", "envelope_to"].map(|column| names(column, &address)));
    if sent {
        from
    } else if saved {
        from.or(received)
    } else {
        received
    }
}

/// The cursor's sort keys, typed by the columns.
fn cursor_keys(after: &ListCursor) -> [Expr; 2] {
    let mails = schema::table("mails");
    [mails.val("date", time_param(&after.date)), mails.val("mail_id", after.id.as_str())]
}

/// `(date, mail_id) < (cursor)`, for a read that is not in the order of
/// `mails_user_date`.
fn before_cursor(after: &ListCursor) -> Expr {
    let [date, id] = cursor_keys(after);
    col("date").lt(date.clone()).or(col("date").eq(date).and(col("mail_id").lt(id)))
}

/// The keys of an index in newest-first order under `prefix`: all of them,
/// or those after the cursor.
fn newest_first(prefix: Vec<Expr>, after: Option<&ListCursor>) -> KeyRange {
    match after {
        Some(after) => KeyRange::within(prefix, Bound::excluded(cursor_keys(after)), Bound::Unbounded),
        None => KeyRange::eq(prefix),
    }
}

/// The user's rows changed after `since`, in `updated` order.
fn changed_since(user_id: &str, since: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails").index(
        INDEX_MAILS_USER_UPDATED,
        KeyRange::within(
            [mails.val("user_id", user_id)],
            Bound::excluded([mails.val("updated", time_param(since))]),
            Bound::Unbounded,
        ),
    )
}

fn by_date_newest_first(query: Query) -> Query {
    query.order_by(col("date").desc()).order_by(col("mail_id").desc())
}

/// OFFSET `from`, LIMIT `size`.
fn paged(query: Query, from: Option<i64>, size: Option<i64>) -> Query {
    let query = match from {
        Some(from) => query.offset(u64::try_from(from).unwrap_or(0)),
        None => query,
    };
    match size {
        Some(size) => query.limit(u64::try_from(size).unwrap_or(0)),
        None => query,
    }
}

/// Header rows for `ids`, in no particular order.
pub fn build_mail_headers_by_ids_query(user_id: &str, ids: &[String]) -> Query {
    let mails = schema::table("mails");
    let rows = Query::table("mails")
        .keys(ids.iter().map(|id| mails.key([id.as_str()])))
        .filter(mails.eq("user_id", user_id))
        .filter(col("expunged").eq(false));
    select_header_columns(rows)
}

/// A per-account list, newest first: `columns` of its rows, or the
/// [`HEADER_COLUMNS`] for `None`.
pub fn build_mail_headers_query(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
    columns: Option<&[&str]>,
) -> Query {
    let mails = schema::table("mails");
    let user = mails.val("user_id", user_id);
    let addressed = build_header_address_condition(options.sent, options.saved, address);
    let rows = match &options.since {
        Some(since) => {
            let rows = changed_since(user_id, since).filter(addressed);
            let rows = match &options.after {
                Some(after) => rows.filter(before_cursor(after)),
                None => rows,
            };
            by_date_newest_first(rows)
        }
        None => {
            let after = options.after.as_ref();
            if options.sent {
                Query::table("mails").index(INDEX_MAILS_SENDER, newest_first(vec![user, val(fit_address(address))], after))
            } else if options.saved {
                Query::table("mails").index(INDEX_MAILS_USER_DATE, newest_first(vec![user], after)).filter(addressed)
            } else {
                Query::table("mails")
                    .index(INDEX_MAILS_RECIPIENT, newest_first(vec![user, val(fit_address(address))], after))
            }
        }
    };
    let mut rows = rows.filter(col("expunged").eq(false)).filter(col("draft").eq(false));
    if options.saved {
        rows = rows.filter(col("saved").eq(true));
    }
    rows = if options.spam {
        rows.filter(col("is_spam").eq(true)).filter(col("sent").eq(false))
    } else {
        rows.filter(col("is_spam").eq(false))
    };
    if let Some(domains) = &options.domains {
        rows = rows.filter(mail_in_domains(domains));
    }
    with_columns(paged(rows, options.from, options.size), columns)
}

/// The `date` in microseconds, for the next cursor.
fn cursor_date() -> Expr {
    col("date").cast(Type::Int)
}

/// One page of a folder's ids: `limit` rows after `options.after`, plus one
/// more so the caller can tell whether another page follows. Returns the
/// [`LIST_CURSOR_COLUMNS`].
pub fn build_mail_header_id_page_query(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
    limit: i64,
) -> Query {
    let options = GetMailHeadersOptions { from: None, size: Some(limit + 1), ..options.clone() };
    build_mail_headers_query(user_id, address, &options, Some(&["mail_id"])).select("cursor_date", cursor_date())
}

/// The time a delta answers as of, a little behind the clock so a write
/// committing now is read by the next delta: `as_of`.
pub fn build_delta_as_of_query() -> Query {
    Query::row().select("as_of", now().sub(seconds(DELTA_CURSOR_SAFETY_MARGIN_SECONDS)))
}

/// The ids of the list's mails changed since `since` that left the view:
/// expunged, or moved out of (or, for the spam view, into) spam.
pub fn build_delta_eviction_query(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
    since: &str,
) -> Query {
    let left = if options.spam {
        col("expunged").eq(true).or(col("is_spam").eq(false))
    } else {
        col("expunged").eq(true).or(col("is_spam").eq(true))
    };
    let mut rows =
        changed_since(user_id, since).filter(build_header_address_condition(options.sent, options.saved, address)).filter(left);
    if let Some(domains) = &options.domains {
        rows = rows.filter(mail_in_domains(domains));
    }
    rows.columns(["mail_id"])
}

/// The addresses, as the address indexes hold them.
fn fitted(addresses: &[String]) -> Expr {
    list(addresses.iter().map(|address| val(fit_address(address))))
}

/// A mail belongs to the unified view when a recipient column names one of
/// the user's receiving addresses.
pub fn build_unified_address_condition(addresses: &[String]) -> Expr {
    recipient_addresses().list_overlaps(fitted(addresses))
}

/// The unified Sent list's condition: the sender is one of the addresses.
pub fn build_unified_sender_condition(addresses: &[String]) -> Expr {
    sender_addresses().list_overlaps(fitted(addresses))
}

/// The addresses a unified folder matches, as the per-account list's
/// [`build_header_address_condition`]: the sender for Sent, either side for
/// Saved, the recipients otherwise. Spam is received mail whatever else is
/// asked, as its flags are.
fn build_unified_folder_condition(options: &UnifiedMailHeadersOptions, addresses: &[String]) -> Expr {
    let received = build_unified_address_condition(addresses);
    if options.spam {
        received
    } else if options.saved && !options.sent {
        build_unified_sender_condition(addresses).or(received)
    } else if options.sent {
        build_unified_sender_condition(addresses)
    } else {
        received
    }
}

/// `rows` kept to the folder's flags, as the per-account list's.
fn unified_folder_flags(rows: Query, options: &UnifiedMailHeadersOptions) -> Query {
    match (options.saved, options.spam) {
        (_, true) => rows.filter(col("is_spam").eq(true)).filter(col("sent").eq(false)),
        (true, false) => rows.filter(col("saved").eq(true)).filter(col("is_spam").eq(false)),
        (false, false) => rows.filter(col("is_spam").eq(false)),
    }
}

/// The unified list: unread first, or newest first for a paged list.
pub fn build_unified_mail_headers_query(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
    columns: Option<&[&str]>,
) -> Query {
    let mails = schema::table("mails");
    let after = options.after.as_ref().filter(|_| options.newest_first);
    let rows = match &options.since {
        Some(since) => {
            let rows = changed_since(user_id, since);
            match after {
                Some(after) => rows.filter(before_cursor(after)),
                None => rows,
            }
        }
        None => Query::table("mails").index(INDEX_MAILS_USER_DATE, newest_first(vec![mails.val("user_id", user_id)], after)),
    };
    let rows = rows
        .filter(build_unified_folder_condition(options, addresses))
        .filter(col("expunged").eq(false))
        .filter(col("draft").eq(false));
    let rows = unified_folder_flags(rows, options);
    let rows = if !options.newest_first {
        rows.order_by(col("read").asc()).order_by(col("date").desc())
    } else if options.since.is_some() {
        by_date_newest_first(rows)
    } else {
        // `mails_user_date` order already.
        rows
    };
    with_columns(paged(rows, options.from, options.size), columns)
}

/// The unified list's [`build_mail_header_id_page_query`], newest first.
pub fn build_unified_mail_header_id_page_query(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
    limit: i64,
) -> Query {
    let options = UnifiedMailHeadersOptions { newest_first: true, from: None, size: Some(limit + 1), ..options.clone() };
    build_unified_mail_headers_query(user_id, addresses, &options, Some(&["mail_id"])).select("cursor_date", cursor_date())
}

/// What a unified folder's delta reports as gone: the folder's flags
/// negated, so a row that left the folder is named whichever way it left —
/// expunged, flagged spam (or no longer spam, for Spam) or, for Saved,
/// unsaved.
fn unified_eviction_condition(options: &UnifiedMailHeadersOptions) -> Expr {
    let expunged = col("expunged").eq(true);
    match (options.saved, options.spam) {
        (_, true) => expunged.or(col("is_spam").eq(false)),
        (true, false) => any([expunged, col("is_spam").eq(true), col("saved").eq(false)]),
        (false, false) => expunged.or(col("is_spam").eq(true)),
    }
}

/// The ids of the user's rows changed after `since` that the folder no longer
/// lists. Not bound to the folder's addresses: a row leaving a folder can take
/// its account out of the folder's list with it (an address whose only spam
/// mail is marked Not spam is no longer a spam account), and a tombstone for a
/// row the client never listed removes nothing.
pub fn build_unified_delta_eviction_query(user_id: &str, options: &UnifiedMailHeadersOptions, since: &str) -> Query {
    changed_since(user_id, since).filter(unified_eviction_condition(options)).columns(["mail_id"])
}

/// Full-text search through `mails_search`, best match first: the header
/// columns and `rank` of at most 1,000 hits. Their highlights are read
/// apart, a batch of hits at a time ([`build_search_marks_query`]).
pub fn build_search_mails_query(user_id: &str, search_term: &str) -> Query {
    let mails = schema::table("mails");
    let hits = Query::table("mails")
        .search(INDEX_MAILS_SEARCH, [mails.val("user_id", user_id)], val(search_term))
        .filter(col("expunged").eq(false))
        .filter(col("draft").eq(false));
    select_header_columns(hits)
        .select("rank", Expr::Rank)
        .order_by(Expr::Rank.desc())
        .order_by(col("date").desc())
        .limit(1000)
}

/// The subject and text of `user_id`'s mails among `ids` (a batch of search
/// hits), with the words of `search_term` marked, for
/// [`highlight`](super::highlight::highlight): `mail_id`, `subject_marked`
/// and `text_marked`, in no particular order. Another user's id reads
/// nothing. `None` when the term has no word to mark.
pub fn build_search_marks_query(user_id: &str, ids: &[String], search_term: &str) -> Option<Query> {
    let mails = schema::table("mails");
    let marks = [("subject_marked", "subject"), ("text_marked", "text")]
        .into_iter()
        .filter_map(|(name, column)| Some((name, marked(column, search_term)?)))
        .collect::<Vec<_>>();
    if marks.is_empty() {
        return None;
    }
    let rows = Query::table("mails")
        .keys(ids.iter().map(|id| mails.key([id.as_str()])))
        .filter(mails.eq("user_id", user_id))
        .columns(["mail_id"]);
    Some(marks.into_iter().fold(rows, |rows, (name, marked)| rows.select(name, marked)))
}

/// `rows`, each with an `address`, kept to those that have one and, with
/// `domain_filter`, to the addresses on those domains.
fn on_domains(rows: Query, domain_filter: Option<&[String]>) -> Query {
    let mut rows = rows.filter(col("address").is_not_null());
    if let Some(domains) = domain_filter {
        // Postgres compared `lower(<after the last @>)` with each name, so a
        // name with an upper-case letter matched nothing.
        let names = domains.iter().filter(|name| **name == name.to_lowercase());
        rows = rows.filter(any(names.map(|name| address_on(col("address"), name))));
    }
    rows
}

/// `rows` seen once per distinct address of `expansion` (a mail counts once
/// per address it names), kept to the addresses on `domain_filter`, grouped
/// by address.
fn by_address(rows: Query, expansion: Expr, domain_filter: Option<&[String]>) -> Query {
    on_domains(rows.each("address", expansion), domain_filter).group_by([col("address")])
}

/// [`by_address`] with the counts: `address`, `count`, `unread`,
/// `saved_count` and `latest`, the newest mail's date, newest first, and
/// addresses whose newest mails share a date in address order, as the
/// summary gives them.
fn grouped_by_address(rows: Query, expansion: Expr, domain_filter: Option<&[String]>) -> Query {
    by_address(rows, expansion, domain_filter)
        .select("address", col("address"))
        .select("count", count())
        .select("unread", count().filter(col("read").eq(false)))
        .select("saved_count", count().filter(col("saved").eq(true)))
        .select("latest", max(col("date")))
        .order_by(max(col("date")).desc())
        .order_by(col("address"))
}

/// Which mails an account statement reads, and the addresses it reads them
/// under, shared by the account stats and the account list so the two always
/// name the same accounts. [`account_summary`] keeps the same over every
/// mail of the user's.
fn account_rows(user_id: &str, sent: bool, spam_only: bool, scope_domains: Option<&[String]>) -> (Query, Expr) {
    let mails = schema::table("mails");
    let mut rows = Query::table("mails")
        .index(INDEX_MAILS_USER_DATE, KeyRange::eq([mails.val("user_id", user_id)]))
        .filter(counted_for_accounts(spam_only));
    if let Some(domains) = scope_domains {
        rows = rows.filter(mail_in_domains(domains));
    }
    let expansion = if sent && !spam_only { sender_addresses() } else { recipient_addresses() };
    (rows, expansion)
}

/// The account statement of [`account_rows`] over every mail of the user's,
/// as the database keeps it: one row per address, with the columns
/// `user_id`, `address`, `count`, `unread`, `saved_count` and `latest`,
/// kept to the addresses on `domain_filter`. A read costs the user's
/// accounts, not their mails.
fn account_summary(user_id: &str, sent: bool, spam_only: bool, domain_filter: Option<&[String]>) -> Query {
    let mails = schema::table("mails");
    let index = if spam_only {
        INDEX_MAILS_SPAM_ACCOUNTS
    } else if sent {
        INDEX_MAILS_SENT_ACCOUNTS
    } else {
        INDEX_MAILS_RECEIVED_ACCOUNTS
    };
    let accounts = Query::table("mails").index(index, KeyRange::eq([mails.val("user_id", user_id)]));
    on_domains(accounts, domain_filter)
}

/// The accounts (addresses) a store holds mail for, with their counts:
/// `address`, `count`, `unread`, `saved_count` and `latest`, newest mail
/// first, then by address.
///
/// `domain_filter` keeps the addresses on those domains, so the external
/// correspondents a mail names are not listed as accounts. `scope_domains`
/// keeps only the mail of those domains, for a viewer reading one domain of
/// the owner's: that read counts the rows
/// ([`build_account_stats_over_rows_query`]), and every other reads the
/// summary the database keeps.
pub fn build_account_stats_query(
    user_id: &str,
    sent: bool,
    domain_filter: Option<&[String]>,
    spam_only: bool,
    scope_domains: Option<&[String]>,
) -> Query {
    if scope_domains.is_some() {
        return build_account_stats_over_rows_query(user_id, sent, domain_filter, spam_only, scope_domains);
    }
    account_summary(user_id, sent, spam_only, domain_filter)
        .columns(["address", "count", "unread", "saved_count", "latest"])
        .order_by(col("latest").desc())
        .order_by(col("address"))
}

/// [`build_account_stats_query`] counted over the rows: what a scoped read
/// gives, and what the summary is held to (`tests/account_list_database.rs`).
pub fn build_account_stats_over_rows_query(
    user_id: &str,
    sent: bool,
    domain_filter: Option<&[String]>,
    spam_only: bool,
    scope_domains: Option<&[String]>,
) -> Query {
    let (rows, expansion) = account_rows(user_id, sent, spam_only, scope_domains);
    grouped_by_address(rows, expansion, domain_filter)
}

/// The addresses of [`build_account_stats_query`] (not the spam view), in
/// its order, without the counts: `address` and `latest`. The account list
/// IMAP derives its account folders from, read on every LIST and on every
/// existence check that has no recent listing to go by.
pub fn build_account_addresses_query(
    user_id: &str,
    sent: bool,
    domain_filter: Option<&[String]>,
    scope_domains: Option<&[String]>,
) -> Query {
    if scope_domains.is_none() {
        return account_summary(user_id, sent, false, domain_filter)
            .columns(["address", "latest"])
            .order_by(col("latest").desc())
            .order_by(col("address"));
    }
    let (rows, expansion) = account_rows(user_id, sent, false, scope_domains);
    by_address(rows, expansion, domain_filter)
        .select("address", col("address"))
        .select("latest", max(col("date")))
        .order_by(max(col("date")).desc())
        .order_by(col("address"))
}

/// The received accounts of the mails matching `search_term`, as
/// [`build_account_stats_query`] counts them.
pub fn build_search_account_stats_query(user_id: &str, search_term: &str, domain_filter: Option<&[String]>) -> Query {
    let mails = schema::table("mails");
    let hits = Query::table("mails")
        .search(INDEX_MAILS_SEARCH, [mails.val("user_id", user_id)], val(search_term))
        .filter(col("expunged").eq(false))
        .filter(col("draft").eq(false));
    grouped_by_address(hits, recipient_addresses(), domain_filter)
}

#[cfg(test)]
mod tests {
    use hoie_database_client::Access;

    use super::*;

    #[test]
    fn a_cursor_date_reads_as_postgres_printed_it() {
        assert_eq!(cursor_date_text(1_794_711_304_123_456).as_deref(), Some("2026-11-15 02:55:04.123456+00"));
        assert_eq!(cursor_date_text(1_794_711_304_120_000).as_deref(), Some("2026-11-15 02:55:04.12+00"));
        assert_eq!(cursor_date_text(1_794_711_304_000_000).as_deref(), Some("2026-11-15 02:55:04+00"));
        assert_eq!(cursor_date_text(-1).as_deref(), Some("1969-12-31 23:59:59.999999+00"));
        assert_eq!(cursor_date_text(i64::MAX), None);
    }

    #[test]
    fn a_time_reads_as_postgres_read_a_timestamptz() {
        let june = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap().timestamp_micros();
        for spelling in [
            "2026-06-01T00:00:00Z",
            "2026-06-01T00:00:00.000Z",
            "2026-06-01T09:00:00+09:00",
            "2026-05-31T16:00:00-08:00",
            "2026-06-01T00:00:00",
            "2026-06-01T00:00Z",
            "2026-06-01",
            "2026-06-01 00:00:00",
            "2026-06-01t00:00:00z",
            " 2026-06-01T00:00:00Z ",
            "2026-05-31 24:00:00+00",
            "June 1, 2026",
            // A zone to the second, which the database does not read.
            "2026-06-01 05:30:15+05:30:15",
            "2026-05-31 18:29:45-05:30:15",
            // RFC 2822, as an HTTP date is written.
            "Mon, 01 Jun 2026 00:00:00 GMT",
            "01 Jun 2026 09:00:00 +0900",
        ] {
            assert_eq!(postgres_time(spelling), Some(june), "{spelling}");
        }
        assert_eq!(postgres_time("2026-06-01T00:00:00.123456Z"), Some(june + 123_456));
        assert_eq!(postgres_time("2026-06-01 00:00:00.5+00"), Some(june + 500_000));
        assert_eq!(postgres_time("9999-12-31 23:59:59+00"), Some(253_402_300_799_000_000));
        assert_eq!(postgres_time("0001-01-01 00:00:00+00"), Some(-62_135_596_800_000_000));
        for refused in [
            "",
            "abc",
            "2020",
            "2026-02-30",
            "2026-02-30T00:00:00Z",
            "2026-13-01 00:00:00+00",
            "2026-01-01 25:00:00+00",
            "2026-01-01 00:61:00+00",
            "2026-01-01 00:00:00+99",
            "2026-01-01 00:00:00+05:30:60",
            "2026-01-01 99:00:00+05:30:15",
            // Postgres has no year 0.
            "0000-01-01 00:00:00+00",
            "Mon, 01 Jun 0000 00:00:00 GMT",
        ] {
            assert_eq!(postgres_time(refused), None, "{refused}");
        }
    }

    /// The index `query` reads, which must be the user's own range of it,
    /// and whether it groups rows.
    fn reads(query: &Query, user_id: &str) -> (String, bool) {
        let Access::Index { index, ranges, reverse: false } = &query.access else {
            panic!("an unexpected way in: {:?}", query.access);
        };
        assert_eq!(ranges, &[KeyRange::eq([schema::table("mails").val("user_id", user_id)])], "{index}");
        (index.clone(), !query.group_by.is_empty())
    }

    #[test]
    fn an_unscoped_account_list_reads_its_summary_and_a_scoped_one_the_rows() {
        let user = "11111111-1111-1111-1111-111111111111";
        let domains = ["one.mail.test".to_string()];
        for domain_filter in [None, Some(&domains[..])] {
            for (sent, spam_only, summary) in [
                (false, false, INDEX_MAILS_RECEIVED_ACCOUNTS),
                (true, false, INDEX_MAILS_SENT_ACCOUNTS),
                (false, true, INDEX_MAILS_SPAM_ACCOUNTS),
                (true, true, INDEX_MAILS_SPAM_ACCOUNTS),
            ] {
                let stats = |scope| build_account_stats_query(user, sent, domain_filter, spam_only, scope);
                assert_eq!(reads(&stats(None), user), (summary.to_string(), false), "{sent} {spam_only}");
                assert_eq!(reads(&stats(Some(&domains)), user), (INDEX_MAILS_USER_DATE.to_string(), true));
                assert_eq!(
                    stats(Some(&domains)),
                    build_account_stats_over_rows_query(user, sent, domain_filter, spam_only, Some(&domains))
                );
                if spam_only {
                    continue;
                }
                let addresses = |scope| build_account_addresses_query(user, sent, domain_filter, scope);
                assert_eq!(reads(&addresses(None), user), (summary.to_string(), false), "{sent}");
                assert_eq!(reads(&addresses(Some(&domains)), user), (INDEX_MAILS_USER_DATE.to_string(), true));
            }
        }
    }

    #[test]
    fn sent_wins_over_saved_in_the_address_condition() {
        let from = names("from_address", "a@x.test");
        assert_eq!(build_header_address_condition(true, false, "a@x.test"), from);
        assert_eq!(build_header_address_condition(true, true, "a@x.test"), from);
        let received = build_header_address_condition(false, false, "a@x.test");
        assert_eq!(build_header_address_condition(false, true, "a@x.test"), from.or(received));
    }

    #[test]
    fn each_unified_folder_reads_its_side() {
        let addresses = vec!["a@x.test".to_string()];
        let condition = |sent, saved, spam| {
            let options = UnifiedMailHeadersOptions { sent, saved, spam, ..Default::default() };
            build_unified_folder_condition(&options, &addresses)
        };
        let received = build_unified_address_condition(&addresses);
        let sender = build_unified_sender_condition(&addresses);
        assert_eq!(condition(false, false, false), received);
        assert_eq!(condition(true, false, false), sender);
        assert_eq!(condition(false, true, false), sender.clone().or(received.clone()));
        // Sent wins over saved, as for one account; spam over both.
        assert_eq!(condition(true, true, false), sender);
        assert_eq!(condition(false, false, true), received);
        assert_eq!(condition(true, true, true), received);
    }

    #[test]
    fn spam_wins_over_the_other_unified_folder_flags() {
        let addresses = vec!["a@x.test".to_string()];
        let spam = UnifiedMailHeadersOptions { spam: true, ..Default::default() };
        let every = UnifiedMailHeadersOptions { sent: true, saved: true, spam: true, ..Default::default() };
        let list = |options: &UnifiedMailHeadersOptions| {
            build_unified_mail_headers_query("u", &addresses, options, Some(&["mail_id"]))
        };
        assert_eq!(list(&every), list(&spam));
        let eviction = |options: &UnifiedMailHeadersOptions| {
            build_unified_delta_eviction_query("u", options, "2026-01-01T00:00:00Z")
        };
        assert_eq!(eviction(&every), eviction(&spam));
        // Sent mail leaves its folder as received mail does.
        let sent = UnifiedMailHeadersOptions { sent: true, ..Default::default() };
        assert_eq!(eviction(&sent), eviction(&UnifiedMailHeadersOptions::default()));
    }
}
