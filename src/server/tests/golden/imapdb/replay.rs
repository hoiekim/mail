//! Golden tests: what the IMAP data layer (the statement builders, the mail
//! repository and the store) computes and returns, against the fixtures
//! beside this file, which are edited by hand.
//!
//! `builders.json` holds what the pure functions compute: the filter bags of
//! an expunge, the fields a range read projects, how a criterion reduces,
//! the flags a STORE assigns and the criteria a SEARCH line parses to.
//! `traces.json` holds, for each repository function and store method, the
//! responses a scripted pool gives it in order and what it returns.
//!
//! The fixtures were recorded when this layer sent SQL to PostgreSQL. The SQL
//! and the statement lists are gone from them: what a statement reads is
//! checked by the builders' own tests and against a real database (the
//! repository's tests and `tests/imap_store_differential.rs`).
//!
//! This file is a test module of `src/imap/store.rs`, included with
//! `#[path]`.

use futures_util::StreamExt;
use hoie_database_client::{col, Expr};
use serde_json::{json, Map, Value};

use super::*;
use crate::imap::parsers::command_parser::parse_command;
use crate::imap::types::{js_number_string, ImapRequest, SearchCriterion, SequenceRange};
use crate::imap::util::JsDate;
use crate::models::SignedUser;
use crate::database::repositories::mails::imap::testing::with_inline_reads;
use crate::database::repositories::mails::imap::{
    self as repository, build_flag_set_clause, pg_byte_chunks, pg_text_chunks, TextColumn, PG_TEXT_CHUNK_BYTES,
    PG_TEXT_CHUNK_CHARS,
};
use crate::database::repositories::mails::imap_query::{self as query, DateKey, SizeKey, TextKey, Unsearchable, MATCH_NONE};
use crate::database::repositories::mails::table::script::with_script;
use crate::database::repositories::mails::table::{Filter, Record, Rows};
use crate::database::{DbError, DbResult, Param};

const BUILDERS: &str = include_str!("builders.json");
const TRACES: &str = include_str!("traces.json");

const USER: &str = "11111111-1111-4111-8111-111111111111";

fn fixture(text: &str) -> Value {
    serde_json::from_str(text).expect("the fixture is JSON")
}

fn list<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value[key].as_array().unwrap_or_else(|| panic!("{key} is a list"))
}

// ---------------------------------------------------------------------------
// Values as the fixtures spell them
// ---------------------------------------------------------------------------

/// A number: JSON, or `{ $n }` for one JSON cannot carry.
fn number(value: &Value) -> f64 {
    match value {
        Value::Number(number) => number.as_f64().expect("a number"),
        Value::Object(object) => match object.get("$n").and_then(Value::as_str) {
            Some("Infinity") => f64::INFINITY,
            Some("-Infinity") => f64::NEG_INFINITY,
            Some("NaN") => f64::NAN,
            Some(text) => text.parse().unwrap_or_else(|_| panic!("{text} is a number")),
            None => panic!("{value} is not a number"),
        },
        other => panic!("{other} is not a number"),
    }
}

/// An optional argument: absent and `null` are JavaScript's `undefined`.
fn opt_number(args: &Value, key: &str) -> Option<f64> {
    args.get(key).filter(|value| !value.is_null()).map(number)
}

fn opt_text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn text<'a>(args: &'a Value, key: &str) -> &'a str {
    opt_text(args, key).unwrap_or_else(|| panic!("{key} is a string in {args}"))
}

fn flag(args: &Value, key: &str) -> bool {
    args[key].as_bool().unwrap_or_else(|| panic!("{key} is a boolean in {args}"))
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().expect("a list").iter().map(|item| item.as_str().expect("a string").to_string()).collect()
}

fn integers(value: &Value) -> Vec<i64> {
    value.as_array().expect("a list").iter().map(|item| item.as_i64().expect("an integer")).collect()
}

/// `{ $date: <ms or null> }`.
fn date(value: &Value) -> JsDate {
    match value["$date"].as_i64() {
        Some(ms) => JsDate::from_ms(ms),
        None => JsDate::invalid(),
    }
}

/// A number as `enc` writes it: JSON when finite, `{ $n }` otherwise.
fn enc_number(value: f64) -> Value {
    if value.is_finite() {
        serde_json::from_str(&js_number_string(value)).expect("a JavaScript number is JSON")
    } else {
        json!({ "$n": js_number_string(value) })
    }
}

fn enc_date(value: &JsDate) -> Value {
    json!({ "$date": value.timestamp_millis() })
}

fn list_of(value: &Value) -> &Vec<Value> {
    value.as_array().unwrap_or_else(|| panic!("{value} is a list"))
}

/// A scripted response from its fixture form. A BYTEA value comes back from
/// the pool as hexadecimal.
#[allow(clippy::result_large_err)] // Scripted answers: `DbError` is as large as it is.
fn response(value: &Value) -> DbResult<Rows> {
    fn decode(value: &Value) -> Value {
        match value {
            Value::Object(object) if object.contains_key("$hex") => object["$hex"].clone(),
            Value::Object(object) => {
                Value::Object(object.iter().map(|(key, entry)| (key.clone(), decode(entry))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(decode).collect()),
            other => other.clone(),
        }
    }
    if let Some(error) = value.get("error") {
        let code = text(error, "code");
        return Err(DbError { code: Some(code.to_string()), ..DbError::new(text(error, "message").to_string()) });
    }
    let rows: Vec<Record> =
        list(value, "rows").iter().map(|row| decode(row).as_object().expect("a row is an object").clone()).collect();
    Ok(Rows { row_count: Some(rows.len() as u64), rows })
}

fn script(case: &Value) -> Vec<DbResult<Rows>> {
    list(case, "script").iter().map(response).collect()
}

/// What a JavaScript caller sees of a failure: the SQLSTATE, or nothing.
fn threw(error: &DbError) -> Value {
    json!({ "threw": { "code": error.code } })
}

fn returned(value: Value) -> Value {
    json!({ "returned": value })
}

fn outcome_of(case: &Value) -> Value {
    match case.get("threw") {
        Some(thrown) => json!({ "threw": thrown }),
        None => json!({ "returned": case.get("returned").cloned().unwrap_or(Value::Null) }),
    }
}

fn mailbox_arg(args: &Value) -> Option<&str> {
    opt_text(args, "mailbox")
}

// ---------------------------------------------------------------------------
// Criteria
// ---------------------------------------------------------------------------

fn text_key(kind: &str) -> Option<TextKey> {
    Some(match kind {
        "SUBJECT" => TextKey::Subject,
        "FROM" => TextKey::From,
        "TO" => TextKey::To,
        "CC" => TextKey::Cc,
        "BCC" => TextKey::Bcc,
        "BODY" => TextKey::Body,
        "TEXT" => TextKey::Text,
        "SUBJECT_TEXT" => TextKey::SubjectText,
        _ => return None,
    })
}

fn date_key(kind: &str) -> Option<DateKey> {
    Some(match kind {
        "BEFORE" => DateKey::Before,
        "ON" => DateKey::On,
        "SINCE" => DateKey::Since,
        "SENTBEFORE" => DateKey::SentBefore,
        "SENTON" => DateKey::SentOn,
        "SENTSINCE" => DateKey::SentSince,
        _ => return None,
    })
}

fn ranges_of(value: &Value) -> Vec<SequenceRange> {
    list_of(value)
        .iter()
        .map(|range| SequenceRange { start: number(&range["start"]), end: opt_number(range, "end") })
        .collect()
}

/// A `{ type, value }` criterion. The builder upper-cases the type, so a
/// lower-case operator is still that operator.
fn criterion_of(value: &Value) -> SimplifiedCriterion {
    let kind = text(value, "type");
    let upper = kind.to_uppercase();
    let operand = value.get("value").filter(|operand| !operand.is_null());
    match (upper.as_str(), operand) {
        ("NOT", Some(inner)) => SimplifiedCriterion::not(criterion_of(inner)),
        ("OR", Some(sides)) => SimplifiedCriterion::or(criterion_of(&sides["left"]), criterion_of(&sides["right"])),
        ("HEADER", Some(header)) => SimplifiedCriterion::Header {
            field: text(header, "field").to_string(),
            text: text(header, "text").to_string(),
        },
        ("UID_SET", Some(ranges)) => SimplifiedCriterion::UidSet(ranges_of(ranges)),
        ("LARGER", Some(size)) => SimplifiedCriterion::Size { key: SizeKey::Larger, value: number(size) },
        ("SMALLER", Some(size)) => SimplifiedCriterion::Size { key: SizeKey::Smaller, value: number(size) },
        (kind_upper, Some(operand)) if text_key(kind_upper).is_some() => SimplifiedCriterion::Text {
            key: text_key(kind_upper).unwrap(),
            value: operand.as_str().expect("a text operand").to_string(),
        },
        (kind_upper, Some(operand)) if date_key(kind_upper).is_some() => {
            SimplifiedCriterion::Date { key: date_key(kind_upper).unwrap(), value: date(operand) }
        }
        _ => SimplifiedCriterion::Bare(kind.to_string()),
    }
}

/// A criterion as the fixtures write it (`enc`).
fn enc_criterion(criterion: &SimplifiedCriterion) -> Value {
    match criterion {
        SimplifiedCriterion::Bare(kind) => json!({ "type": kind }),
        SimplifiedCriterion::Text { key, value } => json!({ "type": key.as_str(), "value": value }),
        SimplifiedCriterion::Header { field, text } => {
            json!({ "type": "HEADER", "value": { "field": field, "text": text } })
        }
        SimplifiedCriterion::Date { key, value } => json!({ "type": key.as_str(), "value": enc_date(value) }),
        SimplifiedCriterion::Size { key, value } => json!({ "type": key.as_str(), "value": enc_number(*value) }),
        SimplifiedCriterion::UidSet(ranges) => json!({
            "type": "UID_SET",
            "value": ranges
                .iter()
                .map(|range| {
                    let mut entry = Map::new();
                    entry.insert("start".to_string(), enc_number(range.start));
                    if let Some(end) = range.end {
                        entry.insert("end".to_string(), enc_number(end));
                    }
                    Value::Object(entry)
                })
                .collect::<Vec<_>>(),
        }),
        SimplifiedCriterion::Not(inner) => json!({ "type": "NOT", "value": enc_criterion(inner) }),
        SimplifiedCriterion::Or(left, right) => {
            json!({ "type": "OR", "value": { "left": enc_criterion(left), "right": enc_criterion(right) } })
        }
    }
}

/// The criteria of a `SEARCH` or `UID SEARCH` line, as the parser reads it.
fn search_criteria(line: &str) -> Vec<SearchCriterion> {
    let parsed = parse_command(line, None).into_result().unwrap_or_else(|error| panic!("{line}: {error}"));
    let request = match parsed.request {
        ImapRequest::Uid(uid) => uid.into_parts().1,
        other => other,
    };
    match request {
        ImapRequest::Search(search) => search.criteria,
        other => panic!("{line} is not a SEARCH: {}", other.type_name()),
    }
}

// ---------------------------------------------------------------------------
// builders.json
// ---------------------------------------------------------------------------

/// A filter bag as the fixture writes it: `[column, String(value)]`, and
/// `{ op, value }` for an IN, each value as the text it was bound as.
fn enc_filters(filters: &[(&str, Filter)]) -> Value {
    let param_text = |param: &Param| match param {
        Param::Text(text) => json!(text),
        Param::Int(number) => json!(number.to_string()),
        Param::Bool(flag) => json!(flag.to_string()),
        other => panic!("{other:?} is not a filter value the expunge builders bind"),
    };
    Value::Array(
        filters
            .iter()
            .map(|(column, filter)| {
                let value = match filter {
                    Filter::Equals(param) => param_text(param),
                    Filter::In { values: Some(values), not_null: false } => {
                        json!({ "op": "IN", "value": values.iter().map(param_text).collect::<Vec<_>>() })
                    }
                    other => panic!("{other:?} is not a filter the expunge builders produce"),
                };
                json!([column, value])
            })
            .collect(),
    )
}

#[test]
fn the_expunge_builders_emit_the_same_filters() {
    let fixture = fixture(BUILDERS);
    assert_eq!(list(&fixture, "expungeDeletedFilters").len(), 20);
    for case in list(&fixture, "expungeDeletedFilters") {
        let args = &case["args"];
        let filters = query::build_expunge_deleted_filters(USER, mailbox_arg(args), flag(args, "sent"));
        assert_eq!(enc_filters(&filters), case["filters"], "expungeDeletedFilters {args}");
    }
    assert_eq!(list(&fixture, "expungeUidsFilters").len(), 80);
    for case in list(&fixture, "expungeUidsFilters") {
        let args = &case["args"];
        let filters =
            query::build_expunge_uids_filters(USER, mailbox_arg(args), flag(args, "sent"), &integers(&args["uids"]));
        assert_eq!(enc_filters(&filters), case["filters"], "expungeUidsFilters {args}");
    }
}

#[test]
fn the_range_builder_projects_the_recorded_fields() {
    let fixture = fixture(BUILDERS);
    let cases = list(&fixture, "mailsByRange");
    assert_eq!(cases.len(), 1500);
    for case in cases {
        let args = &case["args"];
        let label = format!("mailsByRange {args}");
        let fields = query::range_fields(&strings(&args["fields"]));
        assert_eq!(json!(fields), case["selectedFields"], "{label}: selectedFields");
        // A range the database could not be asked for is refused before a
        // statement exists; one it could be projects those fields.
        let built = query::build_mails_by_range_query(
            USER,
            mailbox_arg(args),
            flag(args, "sent"),
            number(&args["start"]),
            number(&args["end"]),
            flag(args, "useUid"),
            &strings(&args["fields"]),
            opt_number(args, "changedSince"),
            None,
        );
        if let Ok(built) = built {
            assert_eq!(built.selected_fields, fields, "{label}: selectedFields");
        }
    }
}

/// How a criterion reduces, as `builders.json` records it: to no condition,
/// to one no row meets, to some other condition, or to a refusal.
fn reduction(built: &Result<Option<Expr>, Unsearchable>) -> &'static str {
    match built {
        Ok(None) => "none",
        Ok(Some(clause)) if *clause == MATCH_NONE => "matchNone",
        Ok(Some(_)) => "condition",
        Err(Unsearchable::InvalidDate) => "invalidDate",
        Err(Unsearchable::InvalidUid) => "invalidUid",
        Err(Unsearchable::TooDeep) => "tooDeep",
    }
}

#[test]
fn criterion_clauses_reduce_as_recorded() {
    let fixture = fixture(BUILDERS);
    let cases = list(&fixture, "criterionClause");
    assert_eq!(cases.len(), 1844);
    let mut differences = Vec::new();
    for case in cases {
        let criterion = criterion_of(&case["criterion"]);
        let uid = match text(case, "uidField") {
            "uid_domain" => col("m.uid_domain"),
            "x.uid" => col("x.uid"),
            other => panic!("no UID column {other}"),
        };
        let built = query::build_criterion_clause(&criterion, &uid);
        if reduction(&built) != text(case, "reduces") {
            differences.push(format!("{} on {uid:?}: {} for {}", case["criterion"], reduction(&built), case["reduces"]));
        }
    }
    assert!(differences.is_empty(), "{} differ:\n{}", differences.len(), differences.join("\n"));
}

#[test]
fn a_search_is_built_or_refused_as_recorded() {
    let fixture = fixture(BUILDERS);
    let cases = list(&fixture, "searchMailsByUid");
    assert_eq!(cases.len(), 130);
    for case in cases {
        let args = &case["args"];
        let criteria: Vec<SimplifiedCriterion> = list(args, "criteria").iter().map(criterion_of).collect();
        let built = query::build_search_mails_by_uid_query(USER, mailbox_arg(args), flag(args, "sent"), &criteria, None);
        let refused = built.err().map(|refusal| reduction(&Err(refusal)));
        assert_eq!(refused, opt_text(case, "refused"), "searchMailsByUid {args}");
    }
}

#[test]
fn flag_set_clauses_match_for_every_operation_and_flag_list() {
    let fixture = fixture(BUILDERS);
    let cases = list(&fixture, "flagSetClause");
    assert_eq!(cases.len(), 111);
    for case in cases {
        let operation = StoreOperationType::parse(text(case, "operation")).expect("a STORE operation");
        let clause = build_flag_set_clause(operation, &strings(&case["flags"]));
        let assignments: Vec<Value> = clause.iter().map(|(column, value)| json!([column, value])).collect();
        assert_eq!(Value::Array(assignments), case["assignments"], "flagSetClause {} {}", case["operation"], case["flags"]);
    }
}

#[test]
fn parsed_search_keys_simplify_as_recorded() {
    let fixture = fixture(BUILDERS);
    let cases = list(&fixture, "simplifyCriterion");
    assert_eq!(cases.len(), 156);
    for case in cases {
        let line = text(case, "line");
        let simplified: Vec<Value> =
            search_criteria(line).iter().map(|criterion| enc_criterion(&simplify_criterion(criterion))).collect();
        assert_eq!(Value::Array(simplified), case["simplified"], "{line}");
    }
}

// ---------------------------------------------------------------------------
// traces.json: the repository
// ---------------------------------------------------------------------------

fn flag_rows(rows: &[UpdatedMailFlags]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                json!({
                    "mail_id": row.mail_id, "uid": row.uid, "read": row.read, "saved": row.saved,
                    "deleted": row.deleted, "draft": row.draft, "answered": row.answered, "modseq": row.modseq,
                })
            })
            .collect(),
    )
}

fn flag_updates(rows: &[MailFlagUpdate]) -> Value {
    Value::Array(
        rows.iter()
            .map(|row| {
                json!({
                    "mail_id": row.mail_id, "uid": row.uid, "read": row.read, "saved": row.saved,
                    "deleted": row.deleted, "draft": row.draft, "answered": row.answered,
                })
            })
            .collect(),
    )
}

fn counts(counts: &MessageCounts) -> Value {
    json!({ "total": counts.total, "unread": counts.unread })
}

fn source_column(args: &Value) -> TextColumn {
    match text(args, "source") {
        "text" => TextColumn::Text,
        "html" => TextColumn::Html,
        other => panic!("no column {other}"),
    }
}

/// A drained stream: its chunks, and the failure that ended it if one did.
fn drained<T>(chunks: Vec<DbResult<T>>, enc: impl Fn(T) -> Value) -> Value {
    let mut out = Vec::new();
    for chunk in chunks {
        match chunk {
            Ok(chunk) => out.push(enc(chunk)),
            Err(error) => return json!({ "chunks": out, "failed": error.code }),
        }
    }
    json!({ "chunks": out })
}

async fn run_repository(name: &str, args: &Value) -> Value {
    let mailbox = mailbox_arg(args);
    let sent = || flag(args, "sent");
    match name {
        "countMessages" => returned(counts(&repository::count_messages(USER, mailbox, sent(), None).await)),
        "getAllUids" => returned(json!(repository::get_all_uids(USER, mailbox, sent(), None).await)),
        "getFirstUnseenUid" => returned(json!(repository::get_first_unseen_uid(USER, mailbox, sent(), None).await)),
        "getMailFlagUpdates" => returned(flag_updates(
            &repository::get_mail_flag_updates(USER, mailbox, sent(), &strings(&args["mail_ids"]), None).await,
        )),
        "getMailsByRange" => {
            let mails = repository::get_mails_by_range(
                USER,
                mailbox,
                sent(),
                number(&args["start"]),
                number(&args["end"]),
                flag(args, "useUid"),
                &strings(&args["fields"]),
                opt_number(args, "changedSince"),
                None,
            )
            .await;
            returned(Value::Array(
                mails
                    .iter()
                    .map(|(mail_id, model)| {
                        let fields: Map<String, Value> = model
                            .selected_fields()
                            .iter()
                            .filter_map(|field| Some((field.to_string(), model.get(field)?.clone())))
                            .collect();
                        json!([mail_id, fields])
                    })
                    .collect(),
            ))
        }
        "setMailFlags" => {
            let operation = opt_text(args, "operation").map_or(StoreOperationType::Flags, |operation| {
                StoreOperationType::parse(operation).expect("a STORE operation")
            });
            match repository::set_mail_flags(
                USER,
                mailbox,
                sent(),
                number(&args["start"]),
                number(&args["end"]),
                &strings(&args["flags"]),
                args["useUid"].as_bool().unwrap_or(false),
                operation,
                opt_number(args, "unchangedSince"),
                None,
            )
            .await
            {
                Ok(result) => returned(json!({ "updated": flag_rows(&result.updated), "failed": result.failed })),
                Err(error) => threw(&error),
            }
        }
        "searchMailsByUid" => {
            let criteria: Vec<SimplifiedCriterion> = list(args, "criteria").iter().map(criterion_of).collect();
            returned(json!(repository::search_mails_by_uid(USER, mailbox, sent(), &criteria, None).await))
        }
        "expungeDeletedMails" => {
            match repository::expunge_deleted_mails(USER, mailbox, sent(), None).await {
                Ok(uids) => returned(json!(uids)),
                Err(error) => threw(&error),
            }
        }
        "expungeMailsByUid" => {
            match repository::expunge_mails_by_uid(USER, mailbox, sent(), &integers(&args["uids"]), None).await {
                Ok(uids) => returned(json!(uids)),
                Err(error) => threw(&error),
            }
        }
        "pgTextChunks" => {
            let chunk_chars = opt_number(args, "chunkChars").map_or(PG_TEXT_CHUNK_CHARS, |chars| chars as usize);
            let chunks = pg_text_chunks(text(args, "mail_id"), text(args, "user_id"), source_column(args), chunk_chars);
            returned(drained(chunks.collect::<Vec<_>>().await, Value::String))
        }
        "pgByteChunks" => {
            let start = opt_number(args, "startByte").map_or(1, |start| start as usize);
            let chunk_bytes = opt_number(args, "chunkBytes").map_or(PG_TEXT_CHUNK_BYTES, |bytes| bytes as usize);
            let chunks =
                pg_byte_chunks(text(args, "mail_id"), text(args, "user_id"), source_column(args), start, chunk_bytes);
            returned(drained(chunks.collect::<Vec<_>>().await, |bytes| json!({ "$hex": hex::encode(bytes) })))
        }
        other => panic!("no Rust repository function for {other}"),
    }
}

/// Replays every case of `group` against its script and compares what it
/// returns. A statement the script holds no response for fails the case, so
/// no case takes more round trips than were recorded; some take fewer, where
/// a number the database could not take is refused before a statement is
/// sent, or a STORE whose range matched nothing writes nothing.
async fn replay(group: &str, recorded: usize) {
    let fixture = fixture(TRACES);
    let cases = list(&fixture, group);
    assert_eq!(cases.len(), recorded, "{group}");
    let mut differences = Vec::new();
    for case in cases {
        let name = text(case, "fn");
        let args = &case["args"];
        let label = format!("{group} {name} {args}");
        let (outcome, statements) = with_script(
            script(case),
            with_inline_reads(async {
                match group {
                    "repository" => run_repository(name, args).await,
                    _ => run_store(name, args).await,
                }
            }),
        )
        .await;
        assert!(statements.len() <= list(case, "script").len(), "{label}: {} statements", statements.len());
        if outcome != outcome_of(case) {
            differences.push(format!("{label}:\n  returned {outcome}\n  recorded {}", outcome_of(case)));
        }
    }
    assert!(differences.is_empty(), "{} of {recorded} differ:\n{}", differences.len(), differences.join("\n"));
}

#[tokio::test]
async fn every_repository_function_returns_what_is_recorded() {
    replay("repository", 587).await;
}

// ---------------------------------------------------------------------------
// traces.json: the store
// ---------------------------------------------------------------------------

fn store_for(args: &Value) -> Store {
    let (username, email) = match opt_text(args, "user").unwrap_or("alice") {
        "alice" => ("alice", "alice@alice.mydomain"),
        "admin" => ("admin", "admin@mydomain"),
        other => panic!("no user {other}"),
    };
    // A plain login on the user's own domain, as the session opens one.
    let own_domain = &email[email.find('@').unwrap() + 1..];
    Store::new(
        SignedUser::new(Some(USER.to_string()), Some(username.to_string()), Some(email.to_string())),
        StoreScope::whole_store(own_domain),
    )
}

async fn run_store(name: &str, args: &Value) -> Value {
    let store = store_for(args);
    let mailbox = || text(args, "box");
    let nullable = |value: Option<Value>| returned(value.unwrap_or(Value::Null));
    match name {
        "listMailboxes" => returned(json!(store.list_mailboxes().await)),
        "listMailboxEntries" => returned(Value::Array(
            store
                .list_mailbox_entries()
                .await
                .iter()
                .map(|entry| json!({ "name": entry.name, "subscribed": entry.subscribed }))
                .collect(),
        )),
        "mailboxExists" => match store.mailbox_exists(mailbox()).await {
            Ok(exists) => returned(json!(exists)),
            // A row that fails validation is a JavaScript error, with no code.
            Err(error) => match error.downcast_ref::<DbError>() {
                Some(error) => threw(error),
                None => json!({ "threw": { "code": null } }),
            },
        },
        "countMessages" => nullable(store.count_messages(mailbox()).await.as_ref().map(counts)),
        "getUidNext" => match store.get_uid_next(mailbox()).await {
            Ok(uid_next) => returned(json!(uid_next)),
            Err(error) => threw(&error),
        },
        "getAllUids" => nullable(store.get_all_uids(mailbox()).await.map(|uids| json!(uids))),
        "getFirstUnseenUid" => returned(json!(store.get_first_unseen_uid(mailbox()).await)),
        "getHighestModseq" => returned(json!(store.get_highest_modseq(mailbox()).await)),
        "getMailFlagUpdates" => nullable(
            store.get_mail_flag_updates(mailbox(), &strings(&args["mailIds"])).await.as_deref().map(flag_updates),
        ),
        "expungeUids" => match store.expunge_uids(mailbox(), &integers(&args["uids"])).await {
            Ok(uids) => returned(json!(uids)),
            Err(error) => threw(&error),
        },
        "expunge" => match store.expunge(mailbox()).await {
            Ok(uids) => returned(json!(uids)),
            Err(error) => threw(&error),
        },
        "getMessages" => {
            let mails = store
                .get_messages(
                    mailbox(),
                    number(&args["start"]),
                    number(&args["end"]),
                    &strings(&args["fields"]),
                    args["useUid"].as_bool().unwrap_or(false),
                    opt_number(args, "changedSince"),
                )
                .await;
            returned(Value::Array(mails.iter().map(|(mail_id, mail)| json!([mail_id, mail.to_json()])).collect()))
        }
        "setFlags" => {
            let operation = opt_text(args, "operation").map_or(StoreOperationType::Flags, |operation| {
                StoreOperationType::parse(operation).expect("a STORE operation")
            });
            match store
                .set_flags(
                    mailbox(),
                    number(&args["start"]),
                    number(&args["end"]),
                    &strings(&args["flags"]),
                    args["useUid"].as_bool().unwrap_or(false),
                    operation,
                    opt_number(args, "unchangedSince"),
                )
                .await
            {
                Ok(result) => returned(json!({ "updated": flag_rows(&result.updated), "failed": result.failed })),
                Err(error) => threw(&error),
            }
        }
        "search" => returned(json!(store.search(mailbox(), &search_criteria(text(args, "line"))).await)),
        other => panic!("no Rust store method for {other}"),
    }
}

// `storeMail` is not replayed: it runs `save_mail`, whose statements are the
// core repository's and its tests'. Its store-side choices (the box a mail
// is filed into, the UIDs it takes) are covered by the store's own tests and
// the differential scenario.
#[tokio::test]
async fn every_store_method_returns_what_is_recorded() {
    replay("store", 1474).await;
}
