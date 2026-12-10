//! The "All accounts" folders against a real database: each unified folder
//! lists the mail of its side and flags across the addresses it is given,
//! and its delta evicts what left it.
//!
//! Runs when `TEST_DATABASE_URL` names a database server's administrator,
//! and reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test unified_folders_database
//! ```
//!
//! The database `unified_folders_<pid>_<random>` is created with the
//! server's schema and dropped at the end.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};

use futures_util::FutureExt;
use hoie_database_client::{now, seconds, Query, Update};
use serde_json::json;

use common::database::{TestDatabase, SKIPPED};
use mail_server::postgres::repositories::mails::http::{
    get_unified_mail_header_ids, get_unified_mail_headers_delta, MailHeaderResult, UnifiedMailHeadersOptions,
};
use mail_server::postgres::schema;
use mail_server::postgres::{pool, Executor, Param};

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
    pool().first(insert).await.expect("the user is stored").expect("its id").text("user_id")
}

/// The database's clock, `seconds` from now, as a timestamp column reads.
async fn database_time(seconds_from_now: i64) -> String {
    let time = Query::row().select("time", now().add(seconds(seconds_from_now)));
    pool().first(time).await.expect("the clock reads").expect("a row").text("time")
}

/// One stored mail and the flags that place it in folders.
struct Stored<'a> {
    message_id: &'a str,
    from: &'a str,
    to: &'a str,
    sent: bool,
    saved: bool,
    spam: bool,
    draft: bool,
}

const PLAIN: Stored = Stored { message_id: "", from: "", to: "", sent: false, saved: false, spam: false, draft: false };

/// Stores the mail, changed an hour ago; its id.
async fn store(user_id: &str, mail: Stored<'_>, an_hour_ago: &str) -> String {
    let mails = schema::table("mails");
    let insert = mails
        .insert(&[
            ("user_id", Param::from(user_id)),
            ("message_id", Param::from(mail.message_id)),
            ("thread_subject_key", Param::from(schema::thread_subject_key(""))),
            ("from_address", Param::json(&json!([{ "address": mail.from }]))),
            ("to_address", Param::json(&json!([{ "address": mail.to }]))),
            ("sent", Param::from(mail.sent)),
            ("saved", Param::from(mail.saved)),
            ("is_spam", Param::from(mail.spam)),
            ("draft", Param::from(mail.draft)),
            ("read", Param::from(mail.sent)),
            ("updated", Param::from(an_hour_ago)),
        ])
        .returning(["mail_id"]);
    pool().first(insert).await.expect("the mail is stored").expect("its id").text("mail_id")
}

fn addresses(list: &[&str]) -> Vec<String> {
    list.iter().map(|address| address.to_string()).collect()
}

async fn listed(user_id: &str, list: &[&str], options: UnifiedMailHeadersOptions) -> Vec<String> {
    let options = UnifiedMailHeadersOptions { from: Some(0), size: Some(10_000), ..options };
    let mut ids = get_unified_mail_header_ids(user_id, &addresses(list), &options).await.expect("the list reads");
    ids.sort();
    ids
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

async fn scenario() {
    let bob = new_user("bob").await;
    let (a, b, s) = ("a@bob.mail.test", "b@bob.mail.test", "s@bob.mail.test");
    let remote = "x@remote.example";
    let hour = database_time(-3600).await;

    let to_a = store(&bob, Stored { message_id: "<1>", from: remote, to: a, ..PLAIN }, &hour).await;
    let to_b_saved = store(&bob, Stored { message_id: "<2>", from: remote, to: b, saved: true, ..PLAIN }, &hour).await;
    let from_b = store(&bob, Stored { message_id: "<3>", from: b, to: remote, sent: true, ..PLAIN }, &hour).await;
    let from_b_saved =
        store(&bob, Stored { message_id: "<4>", from: b, to: remote, sent: true, saved: true, ..PLAIN }, &hour).await;
    let spam_to_s = store(&bob, Stored { message_id: "<5>", from: remote, to: s, spam: true, ..PLAIN }, &hour).await;
    // Saved but spam: in Spam only, as for one account.
    let spam_to_a_saved =
        store(&bob, Stored { message_id: "<6>", from: remote, to: a, spam: true, saved: true, ..PLAIN }, &hour).await;
    // Neither side is one of the addresses, and a draft is never listed.
    store(&bob, Stored { message_id: "<7>", from: remote, to: "y@elsewhere.example", ..PLAIN }, &hour).await;
    store(&bob, Stored { message_id: "<8>", from: remote, to: a, draft: true, ..PLAIN }, &hour).await;

    let received = UnifiedMailHeadersOptions::default();
    let sent = UnifiedMailHeadersOptions { sent: true, ..Default::default() };
    let saved = UnifiedMailHeadersOptions { saved: true, ..Default::default() };
    let spam = UnifiedMailHeadersOptions { spam: true, ..Default::default() };

    assert_eq!(listed(&bob, &[a, b], received.clone()).await, sorted(vec![to_a.clone(), to_b_saved.clone()]));
    assert_eq!(listed(&bob, &[b], sent.clone()).await, sorted(vec![from_b.clone(), from_b_saved.clone()]));
    assert_eq!(listed(&bob, &[a, b], saved.clone()).await, sorted(vec![to_b_saved.clone(), from_b_saved.clone()]));
    assert_eq!(listed(&bob, &[s, a], spam.clone()).await, sorted(vec![spam_to_s.clone(), spam_to_a_saved.clone()]));
    // The addresses bound are the ones read: Sent across `a` alone is empty.
    assert!(listed(&bob, &[a], sent.clone()).await.is_empty());

    // Each folder's delta names what left it, whichever way it left: `a`'s
    // mail is marked spam, `s`'s only spam mail is marked Not spam (so `s` is
    // no longer a spam account), and `b`'s saved mail is unsaved.
    let since = database_time(-60).await;
    let touch = |column: &'static str, value: bool, id: String| async move {
        let mails = schema::table("mails");
        let update = Update::table("mails").key(mails.key([id.as_str()])).set(column, value).set("updated", now());
        pool().update(update).await.expect("the mail is changed");
    };
    touch("is_spam", true, to_a.clone()).await;
    touch("is_spam", false, spam_to_s.clone()).await;
    touch("saved", false, to_b_saved.clone()).await;
    let ids = |rows: &[MailHeaderResult]| {
        sorted(rows.iter().map(|row| row["mail_id"].as_str().unwrap_or("").to_string()).collect())
    };

    // The addresses each folder spans now, as the accounts payload lists them.
    let all_delta = get_unified_mail_headers_delta(&bob, &addresses(&[b, s]), &received, &since).await;
    assert_eq!(ids(&all_delta.headers), sorted(vec![to_b_saved.clone(), spam_to_s.clone()]));
    assert_eq!(all_delta.expunged_ids, vec![to_a.clone()]);

    let spam_delta = get_unified_mail_headers_delta(&bob, &addresses(&[a]), &spam, &since).await;
    assert_eq!(ids(&spam_delta.headers), vec![to_a.clone()]);
    // `s` is not bound, and its mail is still named.
    assert_eq!(sorted(spam_delta.expunged_ids), sorted(vec![spam_to_s.clone(), to_b_saved.clone()]));

    let saved_delta = get_unified_mail_headers_delta(&bob, &addresses(&[b, s]), &saved, &since).await;
    assert!(saved_delta.headers.is_empty());
    assert_eq!(sorted(saved_delta.expunged_ids), sorted(vec![to_a.clone(), spam_to_s.clone(), to_b_saved.clone()]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_unified_folder_lists_its_mail_across_the_accounts() {
    let Some(database) = TestDatabase::create("unified_folders").await else {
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
