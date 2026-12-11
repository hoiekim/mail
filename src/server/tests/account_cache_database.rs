//! The account statements' kept rows against a real database: given again
//! while the user's mail is as it was, read again after every kind of change,
//! and always the rows the statement itself returns at that moment.
//!
//! Runs when `TEST_DATABASE_URL` names a database server's administrator,
//! and reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test account_cache_database
//! ```
//!
//! One test in its own process: the count of mail writes it reads is the
//! process's, so no other test writes meanwhile.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};
use std::sync::Arc;

use futures_util::FutureExt;
use hoie_database_client::{Db, Query, Update, Uuid};
use serde_json::Value;

use common::database::{TestDatabase, SKIPPED};
use mail_server::postgres::pool::mail_writes;
use mail_server::postgres::repositories::mails::account_cache::{self, build_newest_row_query};
use mail_server::postgres::repositories::mails::http_query::{
    build_account_addresses_query, build_account_stats_query,
};
use mail_server::postgres::repositories::mails::table::{run, Record};
use mail_server::postgres::repositories::mails::{delete_mail, mark_mail_read, mark_mail_spam};
use mail_server::postgres::schema;
use mail_server::postgres::{pool, Executor, Param};

const DOMAIN: &str = "one.mail.test";

/// 2026-01-01T00:00:00Z, in microseconds.
const EPOCH_MICROS: i64 = 1_767_225_600_000_000;
const HOUR_MICROS: i64 = 3_600_000_000;

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
    pool().first(insert).await.expect("the user is stored").expect("its id").text("user_id")
}

/// A received mail to `to`, dated `hour` hours after the epoch above: the
/// insert, with the id it returns.
fn received(user_id: &str, hour: i64, to: &str) -> hoie_database_client::Insert {
    let party = serde_json::json!([{ "address": to }]);
    schema::table("mails")
        .insert(&[
            ("user_id", Param::from(user_id)),
            ("message_id", Param::from(format!("<{hour}@{user_id}>"))),
            ("thread_subject_key", Param::from(schema::thread_subject_key(""))),
            ("from_address", Param::Json(serde_json::json!([{ "address": "x@remote.example" }]))),
            ("to_address", Param::Json(party.clone())),
            ("envelope_to", Param::Json(party)),
            ("date", Param::Timestamp(EPOCH_MICROS + hour * HOUR_MICROS)),
        ])
        .returning(["mail_id"])
}

/// Stores a mail the way the server does, through the pool.
async fn store(user_id: &str, hour: i64, to: &str) -> String {
    pool().first(received(user_id, hour, to)).await.expect("the mail is stored").expect("its id").text("mail_id")
}

/// Stores a mail the way another process does, around the server's pool.
async fn store_elsewhere(user_id: &str, hour: i64, to: &str) -> String {
    let rows = pool().raw().unwrap().insert(received(user_id, hour, to)).await.expect("the mail is stored");
    rows.one().expect("one row").get::<Uuid>("mail_id").expect("its id").to_string()
}

/// The statement's rows read now, without the shelf.
async fn read_now(query: Query) -> Vec<Record> {
    run(query).await.expect("the statement runs").rows
}

/// `(address, count, unread)` of each row.
fn counts(rows: &[Record]) -> Vec<(String, i64, i64)> {
    let number = |row: &Record, key: &str| row.get(key).and_then(Value::as_i64).unwrap_or(-1);
    rows.iter()
        .map(|row| (row["address"].as_str().unwrap().to_string(), number(row, "count"), number(row, "unread")))
        .collect()
}

fn at(local: &str) -> String {
    format!("{local}@{DOMAIN}")
}

async fn scenario() {
    let owner = new_user("owner").await;
    let own = [DOMAIN.to_string()];
    let stats = || build_account_stats_query(&owner, false, Some(&own), false, None);
    let spam = || build_account_stats_query(&owner, false, Some(&own), true, None);

    let older = store(&owner, 1, &at("b")).await;
    let newer = store(&owner, 2, &at("a")).await;
    let first = account_cache::rows(&owner, stats()).await.unwrap();
    assert_eq!(counts(&first), [(at("a"), 1, 1), (at("b"), 1, 1)]);
    assert_eq!(*first, read_now(stats()).await);

    // Nothing changed: the same rows, and what was read to tell is the
    // user's newest row alone.
    let again = account_cache::rows(&owner, stats()).await.unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    let check = pool().raw().unwrap().explain(build_newest_row_query(&owner)).await.unwrap();
    assert_eq!((check.index_entries, check.rows_read, check.rows_returned), (1, 1, 1));
    let newest = pool().first(build_newest_row_query(&owner)).await.unwrap().unwrap().text("mail_id");
    assert_eq!(newest, newer);

    // Another statement over the same mail is kept apart.
    let list =
        account_cache::rows(&owner, build_account_addresses_query(&owner, false, Some(&own), None)).await.unwrap();
    assert_eq!(*list, read_now(build_account_addresses_query(&owner, false, Some(&own), None)).await);
    assert_ne!(*list, *first);
    assert!(Arc::ptr_eq(&first, &account_cache::rows(&owner, stats()).await.unwrap()));

    // A mail another process stores is seen by the newest row it leaves.
    let writes = mail_writes();
    let elsewhere = store_elsewhere(&owner, 3, &at("c")).await;
    assert_eq!(mail_writes(), writes);
    let inserted = account_cache::rows(&owner, stats()).await.unwrap();
    assert_eq!(counts(&inserted), [(at("c"), 1, 1), (at("a"), 1, 1), (at("b"), 1, 1)]);
    assert_eq!(*inserted, read_now(stats()).await);

    // The server deletes the older mail: the newest row stays as it was, and
    // the server's own count of writes tells.
    assert!(delete_mail(&owner, &older).await.unwrap());
    let newest_after = pool().first(build_newest_row_query(&owner)).await.unwrap().unwrap().text("mail_id");
    assert_eq!(newest_after, elsewhere);
    let deleted = account_cache::rows(&owner, stats()).await.unwrap();
    assert_eq!(counts(&deleted), [(at("c"), 1, 1), (at("a"), 1, 1)]);
    assert_eq!(*deleted, read_now(stats()).await);

    // A flag the server changes.
    assert!(mark_mail_read(&owner, &newer).await.unwrap());
    let read = account_cache::rows(&owner, stats()).await.unwrap();
    assert_eq!(counts(&read), [(at("c"), 1, 1), (at("a"), 1, 0)]);
    assert_eq!(*read, read_now(stats()).await);

    // Marked spam: out of the received accounts, into the spam ones, each
    // statement read again.
    assert!(account_cache::rows(&owner, spam()).await.unwrap().is_empty());
    assert!(mark_mail_spam(&owner, &elsewhere, true).await.unwrap().found);
    let received_now = account_cache::rows(&owner, stats()).await.unwrap();
    assert_eq!(counts(&received_now), [(at("a"), 1, 0)]);
    assert_eq!(counts(&account_cache::rows(&owner, spam()).await.unwrap()), [(at("c"), 1, 1)]);
    assert_eq!(*account_cache::rows(&owner, spam()).await.unwrap(), read_now(spam()).await);

    // A transaction's write counts once it commits, not before.
    let mails = schema::table("mails");
    let expunge = mails.assign(Update::table("mails").key(mails.key([newer.as_str()])), &[("expunged", true.into())]);
    let writes = mail_writes();
    let tx = pool().begin().await.unwrap();
    tx.update(expunge).await.unwrap();
    assert_eq!(mail_writes(), writes);
    assert!(Arc::ptr_eq(&received_now, &account_cache::rows(&owner, stats()).await.unwrap()));
    tx.commit().await.unwrap();
    assert_eq!(mail_writes(), writes + 1);
    assert!(account_cache::rows(&owner, stats()).await.unwrap().is_empty());
    assert!(read_now(stats()).await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kept_account_rows_follow_every_change_to_the_mail() {
    let Some(database) = TestDatabase::create("account_cache").await else {
        eprintln!("{SKIPPED}");
        return;
    };
    // The pool reads these on first use.
    database.install();
    std::env::set_var("LOG_LEVEL", "error");

    let outcome = AssertUnwindSafe(async {
        common::database::migrate().await;
        scenario().await
    })
    .catch_unwind()
    .await;

    pool().end();
    database.drop_now().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}
