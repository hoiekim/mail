//! The "All accounts" folders against a real PostgreSQL: each unified folder
//! lists the mail of its side and flags across the addresses it is given,
//! and its delta evicts what left it.
//!
//! Runs when `MAIL_TEST_POSTGRES=1` and reports itself skipped otherwise:
//!
//! ```bash
//! MAIL_TEST_POSTGRES=1 cargo test --manifest-path src/server/Cargo.toml --test unified_folders_database
//! ```
//!
//! The server is `MAIL_TEST_POSTGRES_HOST`, `_PORT`, `_USER`, `_PASSWORD`
//! (default `postgres:postgres@127.0.0.1:5432`). The database
//! `unified_folders_rs_<pid>` is created from `schema.json` and dropped at
//! the end.

use std::panic::{resume_unwind, AssertUnwindSafe};
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::json;

use mail_server::params;
use mail_server::postgres::repositories::mails::http::{
    get_unified_mail_header_ids, get_unified_mail_headers_delta, MailHeaderResult, UnifiedMailHeadersOptions,
};
use mail_server::postgres::schema::schema;
use mail_server::postgres::{pool, Param, Pool, PoolOptions, Row};

fn setting(name: &str, default: &str) -> String {
    std::env::var(format!("MAIL_TEST_POSTGRES_{name}")).unwrap_or_else(|_| default.to_string())
}

fn admin_pool() -> Pool {
    Pool::new(PoolOptions {
        host: setting("HOST", "127.0.0.1"),
        port: setting("PORT", "5432").parse().expect("a port"),
        user: setting("USER", "postgres"),
        password: Some(setting("PASSWORD", "postgres")),
        database: "postgres".to_string(),
        max: 1,
        connection_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(30),
        query_timeout: Duration::from_secs(30),
    })
}

async fn admin(sql: &str) {
    let pool = admin_pool();
    pool.query(sql, &[]).await.expect("the admin statement runs");
    pool.end();
}

async fn rows(sql: &str, values: Vec<Param>) -> Vec<Row> {
    pool().query(sql, &values).await.expect("the query runs").rows
}

async fn new_user(username: &str) -> String {
    rows("INSERT INTO users (username, password) VALUES ($1, 'not-a-digest') RETURNING user_id", params![username]).await[0].text("user_id")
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

async fn store(user_id: &str, mail: Stored<'_>) -> String {
    let from = Param::json(&json!([{ "address": mail.from }]));
    let to = Param::json(&json!([{ "address": mail.to }]));
    rows(
        "INSERT INTO mails (user_id, message_id, from_address, to_address, sent, saved, is_spam, draft, read, updated)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $5, now() - interval '1 hour') RETURNING mail_id",
        vec![
            Param::from(user_id),
            Param::from(mail.message_id),
            from,
            to,
            Param::from(mail.sent),
            Param::from(mail.saved),
            Param::from(mail.spam),
            Param::from(mail.draft),
        ],
    )
    .await[0]
        .text("mail_id")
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

    let to_a = store(&bob, Stored { message_id: "<1>", from: remote, to: a, ..PLAIN }).await;
    let to_b_saved = store(&bob, Stored { message_id: "<2>", from: remote, to: b, saved: true, ..PLAIN }).await;
    let from_b = store(&bob, Stored { message_id: "<3>", from: b, to: remote, sent: true, ..PLAIN }).await;
    let from_b_saved =
        store(&bob, Stored { message_id: "<4>", from: b, to: remote, sent: true, saved: true, ..PLAIN }).await;
    let spam_to_s = store(&bob, Stored { message_id: "<5>", from: remote, to: s, spam: true, ..PLAIN }).await;
    // Saved but spam: in Spam only, as for one account.
    let spam_to_a_saved =
        store(&bob, Stored { message_id: "<6>", from: remote, to: a, spam: true, saved: true, ..PLAIN }).await;
    // Neither side is one of the addresses, and a draft is never listed.
    store(&bob, Stored { message_id: "<7>", from: remote, to: "y@elsewhere.example", ..PLAIN }).await;
    store(&bob, Stored { message_id: "<8>", from: remote, to: a, draft: true, ..PLAIN }).await;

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
    let since = rows("SELECT (now() - interval '1 minute')::text AS since", vec![]).await[0].text("since");
    let touch = |set: &'static str, id: String| async move {
        rows(&format!("UPDATE mails SET {set}, updated = now() WHERE mail_id = $1"), params![id.as_str()]).await;
    };
    touch("is_spam = TRUE", to_a.clone()).await;
    touch("is_spam = FALSE", spam_to_s.clone()).await;
    touch("saved = FALSE", to_b_saved.clone()).await;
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
    if std::env::var("MAIL_TEST_POSTGRES").as_deref() != Ok("1") {
        eprintln!("skipped: set MAIL_TEST_POSTGRES=1 to run against PostgreSQL");
        return;
    }
    let database = format!("unified_folders_rs_{}", std::process::id());
    admin(&format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)")).await;
    admin(&format!("CREATE DATABASE \"{database}\"")).await;
    // The pool reads these on first use.
    std::env::set_var("POSTGRES_HOST", setting("HOST", "127.0.0.1"));
    std::env::set_var("POSTGRES_PORT", setting("PORT", "5432"));
    std::env::set_var("POSTGRES_USER", setting("USER", "postgres"));
    std::env::set_var("POSTGRES_PASSWORD", setting("PASSWORD", "postgres"));
    std::env::set_var("POSTGRES_DATABASE", &database);
    std::env::set_var("LOG_LEVEL", "error");

    let outcome = AssertUnwindSafe(async {
        let schema = schema();
        for table in &schema.tables {
            pool().query(&table.create_sql, &[]).await.expect("the table is created");
        }
        for sql in &schema.search_vector_ddl {
            pool().query(sql, &[]).await.expect("the search trigger is installed");
        }
        for index in &schema.indexes {
            pool().query(&index.sql, &[]).await.expect("the index is created");
        }
        scenario().await
    })
    .catch_unwind()
    .await;

    pool().end();
    admin(&format!("DROP DATABASE IF EXISTS \"{database}\" WITH (FORCE)")).await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}
