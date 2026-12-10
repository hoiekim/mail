//! The account list against a real PostgreSQL: the addresses statement IMAP
//! lists its account folders from names the accounts the account stats
//! statement does, with the same latest mail and newest first, for every
//! side, domain filter and scope. Addresses that share a latest mail, as the
//! parties of one mail do, are in no particular order in either.
//!
//! Runs when `MAIL_TEST_POSTGRES=1` and reports itself skipped otherwise:
//!
//! ```bash
//! MAIL_TEST_POSTGRES=1 cargo test --manifest-path src/server/Cargo.toml --test account_list_database
//! ```
//!
//! The server is `MAIL_TEST_POSTGRES_HOST`, `_PORT`, `_USER`, `_PASSWORD`
//! (default `postgres:postgres@127.0.0.1:5432`). The database
//! `account_list_rs_<pid>` is created from `schema.json` and dropped at the
//! end.

use std::panic::{resume_unwind, AssertUnwindSafe};
use std::time::Duration;

use futures_util::FutureExt;
use serde_json::Value;

use mail_server::params;
use mail_server::postgres::repositories::mails::http_query::{build_account_addresses_query, build_account_stats_query};
use mail_server::postgres::repositories::mails::table::PreparedQuery;
use mail_server::postgres::schema::schema;
use mail_server::postgres::{pool, Param, Pool, PoolOptions, Row};

const ONE: &str = "one.mail.test";
const TWO: &str = "two.mail.test";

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
    let sql = "INSERT INTO users (username, password) VALUES ($1, 'not-a-digest') RETURNING user_id";
    rows(sql, params![username]).await[0].text("user_id")
}

/// One stored mail: its address columns as JSON (`None` for NULL), its flags,
/// and the hour after the epoch below it is dated.
struct Stored<'a> {
    hour: u32,
    from: Option<&'a str>,
    to: Option<&'a str>,
    cc: Option<&'a str>,
    bcc: Option<&'a str>,
    envelope_to: Option<&'a str>,
    sent: bool,
    spam: bool,
    draft: bool,
    expunged: bool,
}

const PLAIN: Stored = Stored {
    hour: 0,
    from: None,
    to: None,
    cc: None,
    bcc: None,
    envelope_to: None,
    sent: false,
    spam: false,
    draft: false,
    expunged: false,
};

fn json_column(value: Option<&str>) -> Param {
    match value {
        Some(text) => {
            serde_json::from_str::<Value>(text).expect("the column is JSON");
            Param::from(text)
        }
        None => Param::Null,
    }
}

async fn store(user_id: &str, mail: Stored<'_>) {
    rows(
        "INSERT INTO mails (user_id, message_id, from_address, to_address, cc_address, bcc_address, envelope_to,
                            sent, is_spam, draft, expunged, date)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11,
                 timestamptz '2026-01-01T00:00:00Z' + $12::int * interval '1 hour')",
        vec![
            Param::from(user_id),
            Param::from(format!("<{}@{user_id}>", mail.hour)),
            json_column(mail.from),
            json_column(mail.to),
            json_column(mail.cc),
            json_column(mail.bcc),
            json_column(mail.envelope_to),
            Param::from(mail.sent),
            Param::from(mail.spam),
            Param::from(mail.draft),
            Param::from(mail.expunged),
            Param::from(mail.hour),
        ],
    )
    .await;
}

/// Each listed address with its latest mail, in the order the statement
/// lists them.
async fn listed(query: PreparedQuery) -> Vec<(String, String)> {
    rows(&query.sql, query.values).await.into_iter().map(|row| (row.text("address"), row.text("latest"))).collect()
}

/// Whether the addresses are listed newest first. The times are ISO 8601 in
/// UTC, so they compare as text.
fn newest_first(listing: &[(String, String)]) -> bool {
    listing.windows(2).all(|pair| pair[0].1 >= pair[1].1)
}

fn sorted(mut listing: Vec<(String, String)>) -> Vec<(String, String)> {
    listing.sort();
    listing
}

async fn seed(owner: &str, other: &str) {
    let mails = [
        Stored { hour: 1, to: Some(r#"[{"address":"a@one.mail.test"}]"#), ..PLAIN },
        // The same address twice in one mail, and a domain in capitals.
        Stored {
            hour: 2,
            to: Some(r#"[{"address":"a@one.mail.test"},{"address":"a@one.mail.test"}]"#),
            cc: Some(r#"[{"address":"b@ONE.MAIL.TEST"}]"#),
            ..PLAIN
        },
        // Delivered to the second domain, addressed to someone outside.
        Stored {
            hour: 3,
            to: Some(r#"[{"address":"x@remote.example"}]"#),
            envelope_to: Some(r#"[{"address":"c@two.mail.test"}]"#),
            ..PLAIN
        },
        // An address with two `@`: its domain is what follows the last.
        Stored { hour: 4, bcc: Some(r#"[{"address":"odd@x@one.mail.test"}]"#), ..PLAIN },
        // A party with no address, and an address with no `@`.
        Stored { hour: 9, to: Some(r#"[{"name":"No Address"},{"address":"noat"}]"#), ..PLAIN },
        // A local part in capitals, listed apart from the lower-case one.
        Stored { hour: 5, to: Some(r#"[{"address":"A@one.mail.test"}]"#), ..PLAIN },
        // A single party stored as an object rather than a list.
        Stored { hour: 6, to: Some(r#"{"address":"obj@two.mail.test"}"#), ..PLAIN },
        // Received, but from one of the owner's own addresses.
        Stored {
            hour: 7,
            from: Some(r#"[{"address":"a@one.mail.test"}]"#),
            to: Some(r#"[{"address":"e@two.mail.test"}]"#),
            ..PLAIN
        },
        Stored { hour: 8, to: Some(r#"[{"address":"a@one.mail.test"}]"#), ..PLAIN },
        // Spam, a draft and an expunged mail name no account, however new.
        Stored { hour: 30, to: Some(r#"[{"address":"spam@one.mail.test"}]"#), spam: true, ..PLAIN },
        Stored {
            hour: 31,
            from: Some(r#"[{"address":"draft@one.mail.test"}]"#),
            to: Some(r#"[{"address":"draft@one.mail.test"}]"#),
            draft: true,
            sent: true,
            ..PLAIN
        },
        Stored { hour: 32, to: Some(r#"[{"address":"gone@one.mail.test"}]"#), expunged: true, ..PLAIN },
        Stored {
            hour: 12,
            from: Some(r#"[{"address":"a@one.mail.test"}]"#),
            to: Some(r#"[{"address":"x@remote.example"}]"#),
            sent: true,
            ..PLAIN
        },
        Stored {
            hour: 13,
            from: Some(r#"[{"address":"s@two.mail.test"}]"#),
            to: Some(r#"[{"address":"y@remote.example"}]"#),
            sent: true,
            ..PLAIN
        },
        // Sent from outside the domains, to one of the owner's addresses.
        Stored {
            hour: 14,
            from: Some(r#"[{"address":"r@remote.example"}]"#),
            to: Some(r#"[{"address":"a@one.mail.test"}]"#),
            sent: true,
            ..PLAIN
        },
    ];
    for mail in mails {
        store(owner, mail).await;
    }
    // Another user's newer mail moves none of the owner's accounts.
    store(
        other,
        Stored {
            hour: 40,
            from: Some(r#"[{"address":"a@one.mail.test"}]"#),
            to: Some(r#"[{"address":"a@one.mail.test"},{"address":"new@two.mail.test"}]"#),
            ..PLAIN
        },
    )
    .await;
}

fn addresses(listing: &[(String, String)]) -> Vec<&str> {
    listing.iter().map(|(address, _)| address.as_str()).collect()
}

async fn scenario() {
    let owner = new_user("owner").await;
    let other = new_user("other").await;
    seed(&owner, &other).await;

    let both = [ONE.to_string(), TWO.to_string()];
    let one = [ONE.to_string()];
    let two = [TWO.to_string()];
    let none: [String; 0] = [];
    let domain_filters: [Option<&[String]>; 4] = [None, Some(&both), Some(&one), Some(&none)];
    let scopes: [Option<&[String]>; 4] = [None, Some(&one), Some(&two), Some(&none)];

    for sent in [false, true] {
        for domain_filter in domain_filters {
            for scope in scopes {
                let case = format!("sent {sent}, domains {domain_filter:?}, scope {scope:?}");
                let stats = listed(build_account_stats_query(&owner, sent, domain_filter, false, scope)).await;
                let list = listed(build_account_addresses_query(&owner, sent, domain_filter, scope)).await;
                assert!(newest_first(&list), "{case}: {list:?}");
                assert!(newest_first(&stats), "{case}: {stats:?}");
                assert_eq!(sorted(list), sorted(stats), "{case}");
            }
        }
    }

    // The comparison above is between lists that hold something. These name
    // no two addresses of one latest mail, so their order is the whole order.
    let received = listed(build_account_addresses_query(&owner, false, Some(&both), None)).await;
    assert_eq!(
        addresses(&received),
        [
            "a@one.mail.test",
            "e@two.mail.test",
            "obj@two.mail.test",
            "A@one.mail.test",
            "odd@x@one.mail.test",
            "c@two.mail.test",
            "b@ONE.MAIL.TEST",
        ]
    );
    let sent = listed(build_account_addresses_query(&owner, true, Some(&both), None)).await;
    assert_eq!(addresses(&sent), ["s@two.mail.test", "a@one.mail.test"]);
    let unfiltered = listed(build_account_addresses_query(&owner, false, None, None)).await;
    assert!(addresses(&unfiltered).contains(&"noat"), "{unfiltered:?}");
    assert!(addresses(&unfiltered).contains(&"x@remote.example"), "{unfiltered:?}");
    // A mail stored before envelopes belongs to the domains its listed parties
    // name, so the one party stored as an object scopes to none.
    let scoped = listed(build_account_addresses_query(&owner, false, Some(&both), Some(&two))).await;
    assert_eq!(addresses(&scoped), ["e@two.mail.test", "c@two.mail.test"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_account_list_names_the_accounts_the_account_stats_do() {
    if std::env::var("MAIL_TEST_POSTGRES").as_deref() != Ok("1") {
        eprintln!("skipped: set MAIL_TEST_POSTGRES=1 to run against PostgreSQL");
        return;
    }
    let database = format!("account_list_rs_{}", std::process::id());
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
