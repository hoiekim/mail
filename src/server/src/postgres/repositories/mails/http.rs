//! The reads behind the HTTP mail lists, search and the account sidebar.

use std::collections::HashMap;

use serde_json::{json, Map, Value};

use super::account_cache;
use super::http_query::{
    build_account_stats_query, build_delta_as_of_query, build_delta_eviction_query, build_mail_header_id_page_query,
    build_mail_headers_by_ids_query, build_mail_headers_query, build_search_account_stats_query,
    build_search_marks_query, build_search_mails_query, build_unified_delta_eviction_query, build_unified_mail_header_id_page_query,
    build_unified_mail_headers_query, cursor_date_text, postgres_time,
};
use super::highlight::highlight as highlight_of;
pub use super::http_query::{GetMailHeadersOptions, ListCursor, UnifiedMailHeadersOptions};
use super::table::{run, Record};
use crate::logger;
use crate::postgres::{DbError, DbResult, Statement};

/// A list row: the columns of `HEADER_COLUMNS`, by name.
pub type MailHeaderResult = Record;

/// A full list is fetched as its ordered ids, then their headers a batch at
/// a time.
pub const HEADER_BATCH_SIZE: usize = 500;

async fn rows_of(statement: impl Into<Statement>) -> DbResult<Vec<Record>> {
    Ok(run(statement).await?.rows)
}

/// Refuses a `since` or a cursor's date that is no time Postgres read
/// ([`postgres_time`]), as Postgres refused it, before anything is read.
#[allow(clippy::result_large_err)] // the error every read here returns
fn readable_times(since: Option<&str>, after: Option<&ListCursor>) -> DbResult<()> {
    for text in since.into_iter().chain(after.map(|after| after.date.as_str())) {
        if postgres_time(text).is_none() {
            let message = format!("invalid input syntax for type timestamp with time zone: \"{text}\"");
            return Err(DbError::with_code("22007", message));
        }
    }
    Ok(())
}

fn id_of(row: &Record) -> String {
    row.get("mail_id").and_then(Value::as_str).unwrap_or("").to_string()
}

fn ids_of(rows: Vec<Record>) -> Vec<String> {
    rows.iter().map(id_of).collect()
}

pub async fn get_mail_headers(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
) -> DbResult<Vec<MailHeaderResult>> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    rows_of(build_mail_headers_query(user_id, address, options, None)).await
}

pub async fn get_mail_header_ids(user_id: &str, address: &str, options: &GetMailHeadersOptions) -> DbResult<Vec<String>> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    Ok(ids_of(rows_of(build_mail_headers_query(user_id, address, options, Some(&["mail_id"]))).await?))
}

pub async fn get_unified_mail_header_ids(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
) -> DbResult<Vec<String>> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    Ok(ids_of(rows_of(build_unified_mail_headers_query(user_id, addresses, options, Some(&["mail_id"]))).await?))
}

/// One page of a list: its ids in order, and where the next page starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailIdPage {
    pub ids: Vec<String>,
    pub next: Option<ListCursor>,
}

/// A row of a page query: the id and its `date` as a cursor carries it
/// ([`cursor_date_text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorRow {
    pub mail_id: String,
    pub cursor_date: String,
}

/// The page of `limit` ids in `rows`. The page query asks for one row past
/// the page, so the next cursor exists only when that extra row came back.
pub fn to_id_page(rows: &[CursorRow], limit: usize) -> MailIdPage {
    let page = &rows[..rows.len().min(limit)];
    let next = match page.last() {
        Some(last) if rows.len() > limit => Some(ListCursor { date: last.cursor_date.clone(), id: last.mail_id.clone() }),
        _ => None,
    };
    MailIdPage { ids: page.iter().map(|row| row.mail_id.clone()).collect(), next }
}

fn cursor_rows(rows: Vec<Record>) -> Vec<CursorRow> {
    rows.into_iter()
        .map(|row| CursorRow {
            mail_id: row.get("mail_id").and_then(Value::as_str).unwrap_or("").to_string(),
            cursor_date: row.get("cursor_date").and_then(Value::as_i64).and_then(cursor_date_text).unwrap_or_default(),
        })
        .collect()
}

pub async fn get_mail_header_id_page(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
    limit: usize,
) -> DbResult<MailIdPage> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    let rows = rows_of(build_mail_header_id_page_query(user_id, address, options, limit as i64)).await?;
    Ok(to_id_page(&cursor_rows(rows), limit))
}

pub async fn get_unified_mail_header_id_page(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
    limit: usize,
) -> DbResult<MailIdPage> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    let rows = rows_of(build_unified_mail_header_id_page_query(user_id, addresses, options, limit as i64)).await?;
    Ok(to_id_page(&cursor_rows(rows), limit))
}

/// The rows of one batch in the order of `ids`; an id with no row is skipped.
pub fn rows_in_id_order(ids: &[String], rows: Vec<Record>) -> Vec<Record> {
    let mut by_id: HashMap<String, Record> = HashMap::new();
    for row in rows {
        by_id.insert(id_of(&row), row);
    }
    ids.iter().filter_map(|id| by_id.remove(id)).collect()
}

/// The header rows of `ids` in the order given, [`HEADER_BATCH_SIZE`] at a
/// time, each batch handed to `sink`. An id expunged since it was listed is
/// skipped.
pub async fn get_mail_headers_by_ids(
    user_id: &str,
    ids: &[String],
    mut sink: impl FnMut(Vec<MailHeaderResult>),
) -> DbResult<()> {
    for batch in ids.chunks(HEADER_BATCH_SIZE) {
        let rows = rows_of(build_mail_headers_by_ids_query(user_id, batch)).await?;
        sink(rows_in_id_order(batch, rows));
    }
    Ok(())
}

pub async fn get_unified_mail_headers(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
) -> DbResult<Vec<MailHeaderResult>> {
    readable_times(options.since.as_deref(), options.after.as_ref())?;
    rows_of(build_unified_mail_headers_query(user_id, addresses, options, None)).await
}

/// Rows changed since a time, the ids that left the view, and the time to
/// ask from next.
#[derive(Debug, Clone, Default)]
pub struct MailHeadersDeltaResult {
    pub as_of: String,
    pub headers: Vec<MailHeaderResult>,
    pub expunged_ids: Vec<String>,
}

async fn as_of() -> DbResult<String> {
    let rows = rows_of(build_delta_as_of_query()).await?;
    Ok(rows.first().and_then(|row| row.get("as_of")).and_then(Value::as_str).unwrap_or("").to_string())
}

/// The delta of a per-account list. A failure echoes `since` back as
/// `as_of` with nothing changed, so the client's cursor never passes unseen
/// mutations.
pub async fn get_mail_headers_delta(
    user_id: &str,
    address: &str,
    options: &GetMailHeadersOptions,
    since: &str,
) -> MailHeadersDeltaResult {
    let read = async {
        readable_times(Some(since), None)?;
        let as_of = as_of().await?;
        let eviction = build_delta_eviction_query(user_id, address, options, since);
        let list = GetMailHeadersOptions {
            sent: options.sent,
            saved: options.saved,
            spam: options.spam,
            domains: options.domains.clone(),
            since: Some(since.to_string()),
            ..Default::default()
        };
        let (headers, expunged) = tokio::join!(get_mail_headers(user_id, address, &list), rows_of(eviction));
        DbResult::Ok(MailHeadersDeltaResult { as_of, headers: headers?, expunged_ids: ids_of(expunged?) })
    };
    match read.await {
        Ok(delta) => delta,
        Err(error) => {
            logger::error_with("Failed to get mail headers delta", json!({}), &error);
            MailHeadersDeltaResult { as_of: since.to_string(), ..Default::default() }
        }
    }
}

/// The unified list's [`get_mail_headers_delta`].
pub async fn get_unified_mail_headers_delta(
    user_id: &str,
    addresses: &[String],
    options: &UnifiedMailHeadersOptions,
    since: &str,
) -> MailHeadersDeltaResult {
    let read = async {
        readable_times(Some(since), None)?;
        let as_of = as_of().await?;
        let eviction = build_unified_delta_eviction_query(user_id, options, since);
        let list = UnifiedMailHeadersOptions {
            sent: options.sent,
            saved: options.saved,
            spam: options.spam,
            since: Some(since.to_string()),
            ..Default::default()
        };
        let (headers, expunged) =
            tokio::join!(get_unified_mail_headers(user_id, addresses, &list), rows_of(eviction));
        DbResult::Ok(MailHeadersDeltaResult { as_of, headers: headers?, expunged_ids: ids_of(expunged?) })
    };
    match read.await {
        Ok(delta) => delta,
        Err(error) => {
            logger::error_with("Failed to get unified mail headers delta", json!({}), &error);
            MailHeadersDeltaResult { as_of: since.to_string(), ..Default::default() }
        }
    }
}

/// A search hit: its list row and the highlighted fragments.
#[derive(Debug, Clone)]
pub struct SearchMailResult {
    pub row: MailHeaderResult,
    /// `subject` and `text` lists, each present only when it highlights a match.
    pub highlight: Map<String, Value>,
}

/// How many hits of a search have their highlights read and cut at a time.
/// A hit's marked subject and text run to 10,000 words each, so the batch
/// bounds what a search holds: on 1,000 hits of 10,000 words, batches of 50
/// peaked 14 MB over the process's resting size, one read of them all
/// 82 MB, in about the same time.
pub const SEARCH_HIGHLIGHT_BATCH_SIZE: usize = 50;

/// Full-text search over the user's mail. A failure reads as no results.
pub async fn search_mails(user_id: &str, search_term: &str) -> Vec<SearchMailResult> {
    match search_in_batches(user_id, search_term, SEARCH_HIGHLIGHT_BATCH_SIZE).await {
        Ok(hits) => hits,
        Err(error) => {
            logger::error_with("Failed to search mails", json!({}), &error);
            Vec::new()
        }
    }
}

/// The hits, best first, then their highlights `batch_size` hits at a time:
/// each batch's marked fields are cut to fragments as they are read and
/// dropped before the next batch is read.
async fn search_in_batches(user_id: &str, search_term: &str, batch_size: usize) -> DbResult<Vec<SearchMailResult>> {
    let rows = rows_of(build_search_mails_query(user_id, search_term)).await?;
    let mut hits: Vec<SearchMailResult> =
        rows.into_iter().map(|row| SearchMailResult { row, highlight: Map::new() }).collect();
    for batch in hits.chunks_mut(batch_size.max(1)) {
        let ids: Vec<String> = batch.iter().map(|hit| id_of(&hit.row)).collect();
        let Some(query) = build_search_marks_query(user_id, &ids, search_term) else {
            break; // a term of no words: nothing to mark
        };
        let mut marked: HashMap<String, Record> = rows_of(query).await?.into_iter().map(|row| (id_of(&row), row)).collect();
        for (hit, id) in batch.iter_mut().zip(&ids) {
            if let Some(row) = marked.remove(id) {
                hit.highlight = highlights(&row, search_term);
            }
        }
    }
    Ok(hits)
}

/// `subject` and `text`, each a list of its fragment, for the fields of a
/// marks row ([`build_search_marks_query`]) that highlight a match.
fn highlights(row: &Record, search_term: &str) -> Map<String, Value> {
    let mut highlight = Map::new();
    for (key, column) in [("subject", "subject_marked"), ("text", "text_marked")] {
        let marked = row.get(column).and_then(Value::as_str);
        if let Some(fragment) = marked.and_then(|marked| highlight_of(marked, search_term)) {
            highlight.insert(key.to_string(), json!([fragment]));
        }
    }
    highlight
}

/// One address of the account sidebar.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountStat {
    pub address: String,
    pub count: i64,
    pub unread: i64,
    pub saved: i64,
    /// ISO time of the newest mail.
    pub latest: String,
}

fn account_stats(rows: &[Record]) -> Vec<AccountStat> {
    let number = |row: &Record, key: &str| {
        let value = row.get(key).unwrap_or(&Value::Null);
        value.as_i64().or_else(|| value.as_f64().map(|f| f as i64)).unwrap_or(0)
    };
    rows.iter()
        .map(|row| AccountStat {
            address: row.get("address").and_then(Value::as_str).unwrap_or("").to_string(),
            count: number(row, "count"),
            unread: number(row, "unread"),
            saved: number(row, "saved_count"),
            latest: row.get("latest").and_then(Value::as_str).unwrap_or("").to_string(),
        })
        .collect()
}

/// Mail counts grouped by address: received (recipients), sent (From), or
/// spam (recipients of spam). A failure reads as no accounts.
pub async fn get_account_stats(
    user_id: &str,
    sent: bool,
    domain_filter: Option<&[String]>,
    spam_only: bool,
    // Only the mail of these of the owner's domains (a viewer's read).
    scope_domains: Option<&[String]>,
) -> Vec<AccountStat> {
    let query = build_account_stats_query(user_id, sent, domain_filter, spam_only, scope_domains);
    match account_cache::rows(user_id, query).await {
        Ok(rows) => account_stats(&rows),
        Err(error) => {
            logger::error_with("Failed to get account stats", json!({}), &error);
            Vec::new()
        }
    }
}

/// Received accounts that own at least one mail matching a search term.
pub async fn search_account_stats(user_id: &str, search_term: &str, domain_filter: Option<&[String]>) -> Vec<AccountStat> {
    match rows_of(build_search_account_stats_query(user_id, search_term, domain_filter)).await {
        Ok(rows) => account_stats(&rows),
        Err(error) => {
            logger::error_with("Failed to search account stats", json!({}), &error);
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::*;
    use crate::postgres::pool::test_database;
    use crate::postgres::{pool, schema, Executor, Param};

    fn row(id: &str, date: &str) -> CursorRow {
        CursorRow { mail_id: id.into(), cursor_date: date.into() }
    }

    #[test]
    fn a_page_has_a_next_cursor_only_when_the_extra_row_came_back() {
        let rows = vec![row("a", "d1"), row("b", "d2"), row("c", "d3")];
        let page = to_id_page(&rows, 2);
        assert_eq!(page.ids, vec!["a", "b"]);
        assert_eq!(page.next, Some(ListCursor { date: "d2".into(), id: "b".into() }));

        let page = to_id_page(&rows[..2], 2);
        assert_eq!(page.ids, vec!["a", "b"]);
        assert_eq!(page.next, None);

        assert_eq!(to_id_page(&[], 5), MailIdPage { ids: vec![], next: None });
    }

    #[test]
    fn batches_keep_the_order_of_the_ids_and_skip_missing_rows() {
        let record = |id: &str| {
            let mut map = Record::new();
            map.insert("mail_id".into(), json!(id));
            map
        };
        let ids: Vec<String> = ["c", "a", "x", "b"].iter().map(|s| s.to_string()).collect();
        let ordered = rows_in_id_order(&ids, vec![record("a"), record("b"), record("c")]);
        let got: Vec<&str> = ordered.iter().map(|r| r["mail_id"].as_str().unwrap()).collect();
        assert_eq!(got, vec!["c", "a", "b"]);
    }

    #[test]
    fn account_stats_read_counts_of_any_numeric_type() {
        let mut map = Record::new();
        map.insert("address".into(), json!("a@x.test"));
        map.insert("count".into(), json!(3));
        map.insert("unread".into(), json!(2.0));
        map.insert("saved_count".into(), json!(0));
        map.insert("latest".into(), json!("2026-01-01T00:00:00.000Z"));
        assert_eq!(
            account_stats(&[map]),
            vec![AccountStat {
                address: "a@x.test".into(),
                count: 3,
                unread: 2,
                saved: 0,
                latest: "2026-01-01T00:00:00.000Z".into()
            }]
        );
    }

    // -----------------------------------------------------------------
    // The reads against a real database
    // -----------------------------------------------------------------

    async fn new_user(username: &str) -> String {
        let users = schema::table("users");
        let row = pool().first(users.insert(&[("username", username.into())]).returning(["user_id"])).await.unwrap();
        row.unwrap().text("user_id")
    }

    /// A mail of `user_id`'s with these columns set, and the
    /// `thread_subject_key` of its subject, as the writer sets it; its id.
    async fn mail(user_id: &str, message_id: &str, columns: &[(&str, Param)]) -> String {
        let subject = columns.iter().find_map(|(name, value)| match (*name, value) {
            ("subject", Param::Text(subject)) => Some(subject.as_str()),
            _ => None,
        });
        let mut data = vec![
            ("user_id", Param::from(user_id)),
            ("message_id", Param::from(message_id)),
            ("thread_subject_key", Param::from(schema::thread_subject_key(subject.unwrap_or("")))),
        ];
        data.extend(columns.iter().cloned());
        let insert = schema::table("mails").insert(&data).returning(["mail_id"]);
        pool().first(insert).await.unwrap().unwrap().text("mail_id")
    }

    /// A party list as stored.
    fn parties(addresses: &[&str]) -> Param {
        let entries: Vec<Value> = addresses.iter().map(|address| json!({ "address": address })).collect();
        Param::json(&entries)
    }

    fn micros(date: &str) -> i64 {
        DateTime::parse_from_rfc3339(date).unwrap().timestamp_micros()
    }

    fn sorted(mut ids: Vec<String>) -> Vec<String> {
        ids.sort();
        ids
    }

    async fn every_page(user_id: &str, address: &str, options: &GetMailHeadersOptions, limit: usize) -> (Vec<String>, Vec<String>) {
        let (mut ids, mut cursors) = (Vec::new(), Vec::new());
        let mut options = options.clone();
        loop {
            let page = get_mail_header_id_page(user_id, address, &options, limit).await.unwrap();
            ids.extend(page.ids);
            match page.next {
                Some(next) => {
                    cursors.push(next.date.clone());
                    options.after = Some(next);
                }
                None => return (ids, cursors),
            }
        }
    }

    #[test]
    fn a_list_comes_newest_first_and_its_pages_hold_every_row_once() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-list-owner").await;
            let me = "me@x.test";
            // Two dates in one millisecond, and two equal dates, which the id orders.
            let dates = [
                "2026-01-03T00:00:00.000Z",
                "2026-01-02T00:00:00.000200Z",
                "2026-01-02T00:00:00.000100Z",
                "2026-01-01T00:00:00.000Z",
                "2026-01-01T00:00:00.000Z",
            ];
            let columns = ["to_address", "cc_address", "bcc_address", "envelope_to", "to_address"];
            let mut listed = Vec::new();
            for (n, date) in dates.iter().enumerate() {
                let mut data = vec![("date", Param::from(*date)), (columns[n], parties(&[me]))];
                if n == 0 {
                    data.push(("text", "a".repeat(500).into()));
                    data.push(("reference_ids", Param::json(&json!(["<1>", "<2>", "<3>", "<4>", "<5>"]))));
                    data.push(("saved", true.into()));
                }
                if n == 1 {
                    data.push(("reference_ids", Param::json(&json!(["<1>", "<2>", "<3>"]))));
                    // Named twice: listed once.
                    data.push(("to_address", parties(&[me])));
                }
                let id = mail(&user, &format!("<list{n}>"), &data).await;
                listed.push((micros(date), id));
            }
            listed.sort_by(|a, b| b.cmp(a));
            let expected: Vec<String> = listed.into_iter().map(|(_, id)| id).collect();
            // Out of the received list.
            mail(&user, "<draft>", &[("draft", true.into()), ("to_address", parties(&[me]))]).await;
            let gone = mail(&user, "<gone>", &[("expunged", true.into()), ("to_address", parties(&[me]))]).await;
            let spam = mail(&user, "<spam>", &[("is_spam", true.into()), ("to_address", parties(&[me]))]).await;
            mail(&user, "<other>", &[("to_address", parties(&["you@x.test"]))]).await;
            let sent = mail(
                &user,
                "<sent>",
                &[
                    ("sent", true.into()),
                    ("saved", true.into()),
                    ("from_address", parties(&[me])),
                    ("to_address", parties(&["you@x.test"])),
                ],
            )
            .await;

            let received = GetMailHeadersOptions::default();
            assert_eq!(get_mail_header_ids(&user, me, &received).await.unwrap(), expected);
            let window = GetMailHeadersOptions { from: Some(1), size: Some(2), ..Default::default() };
            assert_eq!(get_mail_header_ids(&user, me, &window).await.unwrap(), expected[1..3]);

            // A cursor keeps the microseconds: the page ending on .000200
            // does not skip the row at .000100.
            let (paged, cursors) = every_page(&user, me, &received, 2).await;
            assert_eq!(paged, expected);
            assert_eq!(cursors, ["2026-01-02 00:00:00.0002+00", "2026-01-01 00:00:00+00"]);
            let (paged, cursors) = every_page(&user, me, &received, 5).await;
            assert_eq!((paged, cursors.len()), (expected.clone(), 0));
            // A cursor's date in any zone, to the second, is the same time;
            // one that is no time Postgres read fails the read.
            let after = |date: &str| GetMailHeadersOptions {
                after: Some(ListCursor { date: date.to_string(), id: expected[0].clone() }),
                ..Default::default()
            };
            let page = get_mail_header_id_page(&user, me, &after("2026-01-03 05:30:15+05:30:15"), 10).await.unwrap();
            assert_eq!(page.ids, expected[1..]);
            for date in ["0000-01-01 00:00:00+00", "2026-13-01 00:00:00+00", "2026-01-01 00:00:00+99"] {
                let error = get_mail_header_id_page(&user, me, &after(date), 10).await.unwrap_err();
                assert_eq!(error.code.as_deref(), Some("22007"), "{date}");
            }

            let view = |sent: bool, saved: bool, spam: bool| GetMailHeadersOptions { sent, saved, spam, ..Default::default() };
            assert_eq!(get_mail_header_ids(&user, me, &view(false, false, true)).await.unwrap(), [spam.as_str()]);
            assert_eq!(get_mail_header_ids(&user, me, &view(true, false, false)).await.unwrap(), [sent.as_str()]);
            // The saved list of received mail holds the saved mail from the
            // address too; a sent one holds only that.
            assert_eq!(get_mail_header_ids(&user, me, &view(false, true, false)).await.unwrap(), [sent.clone(), expected[0].clone()]);
            assert_eq!(get_mail_header_ids(&user, me, &view(true, true, false)).await.unwrap(), [sent.as_str()]);
            assert_eq!(every_page(&user, me, &view(false, true, false), 1).await.0, [sent.clone(), expected[0].clone()]);

            let scoped = |domain: &str| GetMailHeadersOptions { domains: Some(vec![domain.to_string()]), ..Default::default() };
            assert_eq!(get_mail_header_ids(&user, me, &scoped("x.test")).await.unwrap(), expected);
            assert!(get_mail_header_ids(&user, me, &scoped("other.test")).await.unwrap().is_empty());

            let rows = get_mail_headers(&user, me, &GetMailHeadersOptions { size: Some(2), ..Default::default() }).await.unwrap();
            let names: Vec<&str> = rows[0].keys().map(String::as_str).collect();
            assert_eq!(names, super::super::http_query::HEADER_COLUMNS);
            assert_eq!(rows[0]["mail_id"], json!(expected[0]));
            assert_eq!(rows[0]["date"], json!("2026-01-03T00:00:00.000Z"));
            assert_eq!(rows[0]["text_prefix"], json!("a".repeat(400)));
            assert_eq!(rows[0]["reference_ids"], json!(["<1>", "<4>", "<5>"]));
            assert_eq!(rows[1]["reference_ids"], json!(["<1>", "<2>", "<3>"]));

            let mut batches = Vec::new();
            let ids = [expected[2].clone(), gone, expected[0].clone()];
            get_mail_headers_by_ids(&user, &ids, |rows| batches.push(ids_of(rows))).await.unwrap();
            assert_eq!(batches, [[expected[2].clone(), expected[0].clone()]]);
            // Another user's id reads as nothing.
            let stranger = new_user("http-list-stranger").await;
            let mut found = Vec::new();
            get_mail_headers_by_ids(&stranger, &expected, |rows| found.extend(ids_of(rows))).await.unwrap();
            assert!(found.is_empty());
        })
    }

    #[test]
    fn a_delta_reads_what_changed_since_and_what_left_the_view() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-delta-owner").await;
            let me = "me@x.test";
            let (before, since, after) = ("2026-01-01T00:00:00.000Z", "2026-02-01T00:00:00.000Z", "2026-03-01T00:00:00.000Z");
            let changed = |updated: &'static str, date: &'static str, flag: Option<&'static str>, to: &'static str| {
                let mut data = vec![("updated", Param::from(updated)), ("date", date.into()), ("to_address", parties(&[to]))];
                if let Some(flag) = flag {
                    data.push((flag, true.into()));
                }
                data
            };
            mail(&user, "<old>", &changed(before, "2026-01-01T00:00:00.000Z", None, me)).await;
            let read = mail(&user, "<read>", &changed(after, "2026-01-05T00:00:00.000Z", Some("read"), me)).await;
            let new = mail(&user, "<new>", &changed(after, "2026-01-06T00:00:00.000Z", None, me)).await;
            let expunged = mail(&user, "<expunged>", &changed(after, "2026-01-07T00:00:00.000Z", Some("expunged"), me)).await;
            let spammed = mail(&user, "<spammed>", &changed(after, "2026-01-08T00:00:00.000Z", Some("is_spam"), me)).await;
            mail(&user, "<old-gone>", &changed(before, "2026-01-02T00:00:00.000Z", Some("expunged"), me)).await;
            mail(&user, "<elsewhere>", &changed(after, "2026-01-09T00:00:00.000Z", Some("expunged"), "you@x.test")).await;

            let started = Utc::now();
            let delta = get_mail_headers_delta(&user, me, &GetMailHeadersOptions::default(), since).await;
            assert_eq!(ids_of(delta.headers), [new.clone(), read.clone()]);
            assert_eq!(sorted(delta.expunged_ids), sorted(vec![expunged.clone(), spammed.clone()]));
            // As of two seconds before the read.
            let as_of = DateTime::parse_from_rfc3339(&delta.as_of).unwrap().with_timezone(&Utc);
            let lag = (started - as_of).num_milliseconds();
            assert!((1_000..=3_000).contains(&lag), "{lag}");

            // The spam view: what stopped being spam leaves it.
            let spam = GetMailHeadersOptions { spam: true, ..Default::default() };
            let delta = get_mail_headers_delta(&user, me, &spam, since).await;
            assert_eq!(ids_of(delta.headers), [spammed]);
            assert_eq!(sorted(delta.expunged_ids), sorted(vec![read.clone(), new.clone(), expunged]));

            // `since` in the other spellings Postgres read.
            for since in ["Sun, 01 Feb 2026 00:00:00 GMT", "2026-02-01 05:30:15+05:30:15", "February 1, 2026"] {
                let delta = get_mail_headers_delta(&user, me, &GetMailHeadersOptions::default(), since).await;
                assert_eq!(ids_of(delta.headers), [new.clone(), read.clone()], "{since}");
                assert!(DateTime::parse_from_rfc3339(&delta.as_of).is_ok(), "{since}: {}", delta.as_of);
            }

            // A read that fails answers as of `since`, with nothing changed:
            // a since Postgres did not read is such a failure.
            for since in ["not a time", "2020", "2026-02-30", "0000-02-01T00:00:00Z"] {
                let delta = get_mail_headers_delta(&user, me, &GetMailHeadersOptions::default(), since).await;
                assert_eq!((delta.as_of.as_str(), delta.headers.len(), delta.expunged_ids.len()), (since, 0, 0));
            }
        })
    }

    #[test]
    fn the_unified_list_is_unread_first_and_pages_newest_first() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-unified-owner").await;
            let addresses = vec!["a@x.test".to_string(), "b@x.test".to_string()];
            let (before, since, after) = ("2026-01-01T00:00:00.000Z", "2026-02-01T00:00:00.000Z", "2026-03-01T00:00:00.000Z");
            let one = mail(&user, "<1>", &[("date", "2026-01-01T00:00:00.000Z".into()), ("to_address", parties(&["a@x.test"])), ("updated", before.into())]).await;
            let two = mail(
                &user,
                "<2>",
                &[("date", "2026-01-03T00:00:00.000Z".into()), ("cc_address", parties(&["b@x.test"])), ("read", true.into()), ("updated", after.into())],
            )
            .await;
            // To both: listed once.
            let three = mail(
                &user,
                "<3>",
                &[
                    ("date", "2026-01-02T00:00:00.000Z".into()),
                    ("to_address", parties(&["a@x.test"])),
                    ("envelope_to", parties(&["b@x.test", "a@x.test"])),
                    ("updated", before.into()),
                ],
            )
            .await;
            mail(&user, "<4>", &[("to_address", parties(&["c@x.test"]))]).await;
            mail(&user, "<5>", &[("to_address", parties(&["a@x.test"])), ("is_spam", true.into()), ("updated", before.into())]).await;
            let gone = mail(&user, "<6>", &[("to_address", parties(&["b@x.test"])), ("expunged", true.into()), ("updated", after.into())]).await;

            let all = UnifiedMailHeadersOptions::default();
            assert_eq!(get_unified_mail_header_ids(&user, &addresses, &all).await.unwrap(), [three.clone(), one.clone(), two.clone()]);
            assert!(get_unified_mail_header_ids(&user, &[], &all).await.unwrap().is_empty());
            let newest = UnifiedMailHeadersOptions { newest_first: true, ..Default::default() };
            assert_eq!(get_unified_mail_header_ids(&user, &addresses, &newest).await.unwrap(), [two.clone(), three.clone(), one.clone()]);

            let mut options = UnifiedMailHeadersOptions::default();
            let mut paged = Vec::new();
            loop {
                let page = get_unified_mail_header_id_page(&user, &addresses, &options, 1).await.unwrap();
                paged.extend(page.ids);
                match page.next {
                    Some(next) => options.after = Some(next),
                    None => break,
                }
            }
            assert_eq!(paged, [two.clone(), three, one]);

            let delta = get_unified_mail_headers_delta(&user, &addresses, &all, since).await;
            assert_eq!((ids_of(delta.headers), delta.expunged_ids), (vec![two], vec![gone]));
        })
    }

    #[test]
    fn search_finds_the_words_best_match_first_with_the_matches_marked() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-search-owner").await;
            let hit = |subject: &'static str, text: &'static str, date: &'static str, to: &'static str| {
                vec![("subject", Param::from(subject)), ("text", text.into()), ("date", date.into()), ("to_address", parties(&[to]))]
            };
            let best = mail(&user, "<s1>", &hit("Invoice overdue", "Please pay the invoice. The invoice is overdue.", "2026-01-01T00:00:00.000Z", "a@x.test")).await;
            let body = mail(&user, "<s2>", &hit("Lunch", "About the invoices", "2026-01-02T00:00:00.000Z", "b@x.test")).await;
            let mut draft = hit("Invoice", "invoice", "2026-01-03T00:00:00.000Z", "a@x.test");
            draft.push(("draft", true.into()));
            mail(&user, "<s3>", &draft).await;
            let mut expunged = hit("Invoice", "invoice", "2026-01-03T00:00:00.000Z", "a@x.test");
            expunged.push(("expunged", true.into()));
            mail(&user, "<s4>", &expunged).await;
            mail(&user, "<s5>", &hit("Holiday", "Nothing to see", "2026-01-03T00:00:00.000Z", "a@x.test")).await;
            let mut spam = hit("Paying", "Nothing to see", "2026-01-04T00:00:00.000Z", "c@other.test");
            spam.push(("is_spam", true.into()));
            let spam = mail(&user, "<s6>", &spam).await;

            let hits = search_mails(&user, "invoice").await;
            let ids: Vec<String> = hits.iter().map(|hit| hit.row["mail_id"].as_str().unwrap().to_string()).collect();
            assert_eq!(ids, [best.clone(), body.clone()]);
            assert_eq!(hits[0].highlight["subject"], json!(["<em>Invoice</em> overdue"]));
            assert!(hits[0].highlight["text"][0].as_str().unwrap().contains("<em>invoice</em>"));
            // A fragment with no match is left out.
            assert!(!hits[1].highlight.contains_key("subject"));
            assert!(hits[1].highlight["text"][0].as_str().unwrap().contains("<em>invoices</em>"));
            assert_eq!(hits[1].row["text_prefix"], json!("About the invoices"));
            // Spam is found; words are stemmed.
            let found: Vec<String> = search_mails(&user, "pay").await.iter().map(|hit| hit.row["mail_id"].as_str().unwrap().to_string()).collect();
            assert_eq!(sorted(found), sorted(vec![best, spam]));
            assert!(search_mails(&user, "the").await.is_empty());
            assert!(search_mails(&user, "").await.is_empty());

            let own = vec!["x.test".to_string()];
            let accounts = search_account_stats(&user, "invoice", Some(&own)).await;
            let addresses: Vec<&str> = accounts.iter().map(|stat| stat.address.as_str()).collect();
            assert_eq!(addresses, ["b@x.test", "a@x.test"]);
            let everyone = search_account_stats(&user, "pay", None).await;
            let addresses: Vec<&str> = everyone.iter().map(|stat| stat.address.as_str()).collect();
            assert_eq!(addresses, ["c@other.test", "a@x.test"]);
        })
    }

    #[test]
    fn search_highlights_are_the_fragments_postgres_cut_with_stored_markup_blanked() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-search-highlights").await;
            let texts = [
                ("Quarterly invoice", "Please find the invoice attached.".to_string()),
                ("Plain", "Hello plain\nSecond line\n".to_string()),
                ("Long", format!("{}needle {}", "filler ".repeat(100), "filler ".repeat(100))),
                ("Many", "papaya ".repeat(200)),
                ("<script>alert(1)</script> lychee", "body with <em>lychee</em> & <b>more</b>".to_string()),
                ("Mango MANGO mangoes", "mango Mangos".to_string()),
                ("Marks", "kumquat \u{FDD0}x\u{FDD1} y\u{FDEF}".to_string()),
            ];
            for (i, (subject, text)) in texts.iter().enumerate() {
                let columns = [("subject", Param::from(*subject)), ("text", Param::from(text.as_str()))];
                mail(&user, &format!("<h{i}>"), &columns).await;
            }
            let mut spread: Vec<String> = (0..80).map(|i| format!("w{i}")).collect();
            spread[5] = "papaw".into();
            spread[30] = "pawpaw".into();
            spread[70] = "paw".into();
            mail(&user, "<spread>", &[("subject", Param::from("Spread")), ("text", Param::from(spread.join(" ")))]).await;

            let only = |value: &'static str| {
                let user = user.clone();
                async move {
                    let hits = search_mails(&user, value).await;
                    assert_eq!(hits.len(), 1, "{value}");
                    Value::Object(hits[0].highlight.clone())
                }
            };
            assert_eq!(
                only("invoice").await,
                json!({ "subject": ["Quarterly <em>invoice</em>"], "text": ["Please find the <em>invoice</em> attached."] })
            );
            // A stop word in the value is not looked for, nor marked.
            assert_eq!(only("the invoice").await, only("invoice").await);
            assert_eq!(only("SECOND").await, json!({ "text": ["Hello plain\n<em>Second</em> line\n"] }));
            assert_eq!(only("needle").await, json!({ "text": [format!("<em>needle</em>{}", " filler".repeat(9))] }));
            let papayas = ["<em>papaya</em>"; 10].join(" ");
            assert_eq!(only("papaya").await, json!({ "text": [papayas] }));
            assert_eq!(
                only("lychee").await,
                json!({ "subject": [" alert(1)  <em>lychee</em>"], "text": ["body with  <em>lychee</em>  &  more "] })
            );
            assert_eq!(
                only("mango").await,
                json!({
                    "subject": ["<em>Mango</em> <em>MANGO</em> <em>mangoes</em>"],
                    "text": ["<em>mango</em> <em>Mangos</em>"]
                })
            );
            // The marks are dropped from what a field stores; a stored pair
            // reads as a match, which is no markup of the sender's.
            assert_eq!(only("kumquat").await, json!({ "text": ["<em>kumquat</em> <em>x</em> y"] }));
            let expected = format!("<em>papaw</em> {} <em>pawpaw</em>", spread[6..30].join(" "));
            assert_eq!(only("papaw pawpaw paw").await, json!({ "text": [expected] }));
        })
    }

    /// The hits and highlights of a search that reads every hit's marked
    /// fields with the hits themselves, in one read.
    async fn search_in_one_read(user_id: &str, search_term: &str) -> Vec<(Record, Map<String, Value>)> {
        let mut query = build_search_mails_query(user_id, search_term);
        for (name, column) in [("subject_marked", "subject"), ("text_marked", "text")] {
            if let Some(marked) = super::super::highlight::marked(column, search_term) {
                query = query.select(name, marked);
            }
        }
        let rows = rows_of(query).await.unwrap();
        rows.into_iter()
            .map(|mut row| {
                let highlight = highlights(&row, search_term);
                row.remove("subject_marked");
                row.remove("text_marked");
                (row, highlight)
            })
            .collect()
    }

    #[test]
    fn search_highlights_read_in_batches_are_those_of_one_read() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-search-batches").await;
            let other = new_user("http-search-batches-other").await;
            let filler = |n: usize| (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
            let around = format!("{} invoice {}", filler(60), filler(60));
            let texts = [
                ("Invoice", around.clone()),
                // As good a match as the first, and newer: before it.
                ("Invoice", around),
                ("Lunch", "invoice invoice invoice".to_string()),
                ("Invoice <b>due</b>", "<p>The invoice</p> is <script>invoice()</script> due".to_string()),
                ("Invoices", filler(10)),
                ("Re: invoice", format!("{} invoices", filler(200))),
                ("Invoice", "invoice".to_string()),
            ];
            let mut ids = Vec::new();
            for (i, (subject, text)) in texts.iter().enumerate() {
                let date = format!("2026-01-{:02}T00:00:00.000Z", i + 1);
                let columns = [("subject", Param::from(*subject)), ("text", Param::from(text.as_str())), ("date", date.into())];
                ids.push(mail(&user, &format!("<b{i}>"), &columns).await);
            }
            mail(&user, "<lunch>", &[("subject", "Lunch".into()), ("text", "nothing".into())]).await;
            let others = mail(&other, "<o>", &[("subject", "Invoice".into()), ("text", "invoice".into())]).await;

            let whole = search_in_one_read(&user, "invoice").await;
            assert_eq!(whole.len(), texts.len());
            assert!(whole.iter().all(|(_, highlight)| highlight.contains_key("text") || highlight.contains_key("subject")));
            let position = |id: &str| whole.iter().position(|(row, _)| row["mail_id"] == json!(id)).unwrap();
            assert!(position(&ids[1]) < position(&ids[0]));
            // Three hits a batch and more: the same hits, in the same order,
            // with the same fragments.
            for size in [1, 2, 3, 6, 7, 8] {
                let hits = search_in_batches(&user, "invoice", size).await.unwrap();
                let hits: Vec<(Record, Map<String, Value>)> = hits.into_iter().map(|hit| (hit.row, hit.highlight)).collect();
                assert_eq!(hits, whole, "{size} hits a batch");
            }
            let hits = search_mails(&user, "invoice").await;
            assert_eq!(hits.into_iter().map(|hit| (hit.row, hit.highlight)).collect::<Vec<_>>(), whole);

            // A batch reads the user's own rows, whatever ids it is given.
            let marks = build_search_marks_query(&user, std::slice::from_ref(&others), "invoice").unwrap();
            assert!(rows_of(marks).await.unwrap().is_empty());
            let theirs = search_in_batches(&other, "invoice", 1).await.unwrap();
            assert_eq!(theirs.iter().map(|hit| id_of(&hit.row)).collect::<Vec<_>>(), std::slice::from_ref(&others));
            assert_eq!(Value::Object(theirs[0].highlight.clone()), json!({ "subject": ["<em>Invoice</em>"], "text": ["<em>invoice</em>"] }));
            // A term of no words marks nothing.
            assert!(build_search_marks_query(&user, &ids, "!!").is_none());
        })
    }

    #[test]
    fn account_stats_count_each_mail_once_per_address_newest_account_first() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("http-stats-owner").await;
            let date = |day: u32| Param::from(format!("2026-01-0{day}T00:00:00.000Z"));
            mail(
                &user,
                "<r1>",
                &[
                    ("date", date(1)),
                    ("from_address", parties(&["ext@other.test"])),
                    ("to_address", parties(&["a@x.test", "ext@other.test"])),
                    ("cc_address", parties(&["a@x.test"])),
                    ("saved", true.into()),
                ],
            )
            .await;
            mail(&user, "<r2>", &[("date", date(3)), ("to_address", parties(&["a@x.test"])), ("read", true.into())]).await;
            mail(&user, "<r3>", &[("date", date(2)), ("to_address", parties(&["c@X.Test"]))]).await;
            mail(&user, "<r4>", &[("date", date(4)), ("to_address", parties(&["a@x.test"])), ("draft", true.into())]).await;
            mail(&user, "<r5>", &[("date", date(4)), ("to_address", parties(&["a@x.test"])), ("expunged", true.into())]).await;
            mail(&user, "<sp>", &[("date", date(5)), ("to_address", parties(&["a@x.test"])), ("is_spam", true.into())]).await;
            mail(
                &user,
                "<se>",
                &[
                    ("date", date(6)),
                    ("sent", true.into()),
                    ("saved", true.into()),
                    ("from_address", parties(&["me@x.test"])),
                    ("to_address", parties(&["ext@other.test"])),
                ],
            )
            .await;
            let own = vec!["x.test".to_string()];
            let stat = |address: &str, count: i64, unread: i64, saved: i64, day: u32| AccountStat {
                address: address.into(),
                count,
                unread,
                saved,
                latest: format!("2026-01-0{day}T00:00:00.000Z"),
            };
            assert_eq!(
                get_account_stats(&user, false, Some(&own), false, None).await,
                [stat("a@x.test", 2, 1, 1, 3), stat("c@X.Test", 1, 1, 0, 2)]
            );
            assert_eq!(get_account_stats(&user, true, Some(&own), false, None).await, [stat("me@x.test", 1, 1, 1, 6)]);
            assert_eq!(get_account_stats(&user, false, Some(&own), true, None).await, [stat("a@x.test", 1, 1, 0, 5)]);
            // Sent with spam_only reads the recipients of spam.
            assert_eq!(get_account_stats(&user, true, Some(&own), true, None).await, [stat("a@x.test", 1, 1, 0, 5)]);
            assert_eq!(
                get_account_stats(&user, false, None, false, None).await,
                [stat("ext@other.test", 2, 2, 2, 6), stat("a@x.test", 2, 1, 1, 3), stat("c@X.Test", 1, 1, 0, 2)]
            );
            // A domain name with a capital matches nothing, as it did.
            assert!(get_account_stats(&user, false, Some(&["X.test".to_string()]), false, None).await.is_empty());
            assert!(get_account_stats(&user, false, Some(&[]), false, None).await.is_empty());
            // A viewer of other.test: the owner's mail of that domain only.
            let other = vec!["other.test".to_string()];
            let mut viewed = get_account_stats(&user, false, None, false, Some(&other)).await;
            viewed.sort_by(|a, b| a.address.cmp(&b.address));
            assert_eq!(viewed, [stat("a@x.test", 1, 1, 1, 1), stat("ext@other.test", 1, 1, 1, 1)]);
        })
    }
}
