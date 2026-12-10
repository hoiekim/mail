//! The account list against a real database: the addresses statement IMAP
//! lists its account folders from names the accounts the account stats
//! statement does, with the same latest mail and newest first, for every
//! side, domain filter and scope. Addresses that share a latest mail, as the
//! parties of one mail do, are in no particular order in either.
//!
//! Runs when `TEST_DATABASE_URL` names a database server's administrator,
//! and reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test account_list_database
//! ```
//!
//! The database `account_list_<pid>_<random>` is created with the server's
//! schema and dropped at the end.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};

use futures_util::FutureExt;
use hoie_database_client::Query;
use serde_json::Value;

use common::database::{TestDatabase, SKIPPED};
use mail_server::postgres::repositories::mails::http_query::{build_account_addresses_query, build_account_stats_query};
use mail_server::postgres::schema;
use mail_server::postgres::{pool, Executor, Param};

const ONE: &str = "one.mail.test";
const TWO: &str = "two.mail.test";

/// 2026-01-01T00:00:00Z, in microseconds.
const EPOCH_MICROS: i64 = 1_767_225_600_000_000;
const HOUR_MICROS: i64 = 3_600_000_000;

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
    pool().first(insert).await.expect("the user is stored").expect("its id").text("user_id")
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
        Some(text) => Param::Json(serde_json::from_str::<Value>(text).expect("the column is JSON")),
        None => Param::Null,
    }
}

async fn store(user_id: &str, mail: Stored<'_>) {
    let insert = schema::table("mails").insert(&[
        ("user_id", Param::from(user_id)),
        ("message_id", Param::from(format!("<{}@{user_id}>", mail.hour))),
        ("thread_subject_key", Param::from(schema::thread_subject_key(""))),
        ("from_address", json_column(mail.from)),
        ("to_address", json_column(mail.to)),
        ("cc_address", json_column(mail.cc)),
        ("bcc_address", json_column(mail.bcc)),
        ("envelope_to", json_column(mail.envelope_to)),
        ("sent", Param::from(mail.sent)),
        ("is_spam", Param::from(mail.spam)),
        ("draft", Param::from(mail.draft)),
        ("expunged", Param::from(mail.expunged)),
        ("date", Param::Timestamp(EPOCH_MICROS + i64::from(mail.hour) * HOUR_MICROS)),
    ]);
    pool().insert(insert).await.expect("the mail is stored");
}

/// Each listed address with its latest mail, in the order the statement
/// lists them.
async fn listed(query: Query) -> Vec<(String, String)> {
    let rows = pool().rows(query).await.expect("the query runs");
    rows.into_iter().map(|row| (row.text("address"), row.text("latest"))).collect()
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
        // A single party stored as an object rather than a list. Postgres
        // read it as a one-party list; the database reads the parties of
        // lists only, so it names no account, in the stats and the list alike.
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
    assert!(!addresses(&unfiltered).contains(&"obj@two.mail.test"), "{unfiltered:?}");
    let scoped = listed(build_account_addresses_query(&owner, false, Some(&both), Some(&two))).await;
    assert_eq!(addresses(&scoped), ["e@two.mail.test", "c@two.mail.test"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_account_list_names_the_accounts_the_account_stats_do() {
    let Some(database) = TestDatabase::create("account_list").await else {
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
