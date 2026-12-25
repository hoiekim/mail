//! The account list against a real database: the addresses statement IMAP
//! lists its account folders from names the accounts the account stats
//! statement does, with the same latest mail, newest first and then by
//! address, for every side, domain filter and scope. And the account
//! summaries the database keeps (`mails_received_accounts`,
//! `mails_sent_accounts`, `mails_spam_accounts`), which every read without a
//! scope takes, give the counts the statement over the rows does, before
//! and after mail is read, saved, marked spam and not spam, deleted,
//! re-addressed and read in bulk.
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
use hoie_database_client::{col, val, KeyRange, Query, Update};
use serde_json::{json, Value};

use common::database::{TestDatabase, SKIPPED};
use mail_server::database::repositories::mails::http_query::{
    build_account_addresses_query, build_account_stats_over_rows_query, build_account_stats_query,
};
use mail_server::database::repositories::mails::{delete_mail, mark_mail_read, mark_mail_saved, mark_mail_spam};
use mail_server::database::schema::{self, INDEX_MAILS_USER_DATE};
use mail_server::database::{pool, Executor, Param};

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

/// Stores `mail` for `user_id`, and gives its id.
async fn store(user_id: &str, mail: Stored<'_>) -> String {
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
    let stored = pool().first(insert.returning(["mail_id"])).await.expect("the mail is stored");
    stored.expect("its id").text("mail_id")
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

/// Each account of an account stats statement: its address, count, unread
/// and saved counts and latest mail, in the order the statement gives them.
async fn counted(query: Query) -> Vec<(String, i64, i64, i64, String)> {
    let rows = pool().rows(query).await.expect("the query runs");
    rows.into_iter()
        .map(|row| {
            let address = row.text("address");
            (address, row.i64("count"), row.i64("unread"), row.i64("saved_count"), row.text("latest"))
        })
        .collect()
}

/// The owner's mails by the hour they are dated.
struct Seeded(Vec<(u32, String)>);

impl Seeded {
    fn at(&self, hour: u32) -> &str {
        &self.0.iter().find(|(at, _)| *at == hour).expect("a mail of that hour").1
    }
}

async fn seed(owner: &str, other: &str) -> Seeded {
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
        // Sent mail marked spam is in no spam account: the spam view is of
        // received mail.
        Stored {
            hour: 33,
            from: Some(r#"[{"address":"a@one.mail.test"}]"#),
            to: Some(r#"[{"address":"sentspam@one.mail.test"}]"#),
            sent: true,
            spam: true,
            ..PLAIN
        },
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
        // Sent from two of the owner's addresses at once: they share their
        // latest mail, and are listed in address order, not the mail's.
        Stored {
            hour: 10,
            from: Some(r#"[{"address":"u@two.mail.test"},{"address":"t@one.mail.test"}]"#),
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
    let mut stored = Vec::new();
    for mail in mails {
        let hour = mail.hour;
        stored.push((hour, store(owner, mail).await));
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
    Seeded(stored)
}

fn addresses(listing: &[(String, String)]) -> Vec<&str> {
    listing.iter().map(|(address, _)| address.as_str()).collect()
}

/// Every account statement of `owner`'s against every other that must agree:
/// the list against the stats, and the summary against the rows.
async fn agree(owner: &str, moment: &str) {
    let both = [ONE.to_string(), TWO.to_string()];
    let one = [ONE.to_string()];
    let two = [TWO.to_string()];
    let none: [String; 0] = [];
    let domain_filters: [Option<&[String]>; 4] = [None, Some(&both), Some(&one), Some(&none)];
    let scopes: [Option<&[String]>; 4] = [None, Some(&one), Some(&two), Some(&none)];

    for sent in [false, true] {
        for domain_filter in domain_filters {
            for scope in scopes {
                let case = format!("{moment}: sent {sent}, domains {domain_filter:?}, scope {scope:?}");
                let stats = listed(build_account_stats_query(owner, sent, domain_filter, false, scope)).await;
                let list = listed(build_account_addresses_query(owner, sent, domain_filter, scope)).await;
                assert!(newest_first(&list), "{case}: {list:?}");
                assert!(newest_first(&stats), "{case}: {stats:?}");
                assert_eq!(list, stats, "{case}");
            }
        }
    }
    for (sent, spam_only) in [(false, false), (true, false), (false, true), (true, true)] {
        for domain_filter in domain_filters {
            let case = format!("{moment}: sent {sent}, spam {spam_only}, domains {domain_filter:?}");
            let summary = counted(build_account_stats_query(owner, sent, domain_filter, spam_only, None)).await;
            let rows = counted(build_account_stats_over_rows_query(owner, sent, domain_filter, spam_only, None)).await;
            assert_eq!(summary, rows, "{case}");
        }
    }
}

/// Changes the owner's mails through the writes the server makes, and one
/// of its own: a mail re-addressed, and mails read in one statement.
async fn change(owner: &str, mails: &Seeded) {
    assert!(mark_mail_read(owner, mails.at(2)).await.expect("the mail is read"));
    assert!(mark_mail_saved(owner, mails.at(8), true).await.expect("the mail is saved"));
    assert!(mark_mail_spam(owner, mails.at(1), true).await.expect("the mail is spam").changed);
    assert!(mark_mail_spam(owner, mails.at(30), false).await.expect("the mail is not spam").changed);
    assert!(delete_mail(owner, mails.at(5)).await.expect("the mail is deleted"));
    let table = schema::table("mails");
    let readdressed = Update::table("mails")
        .key(table.key([mails.at(7)]))
        .set("to_address", table.val("to_address", Param::Json(json!([{ "address": "f@one.mail.test" }]))));
    pool().update(readdressed).await.expect("the mail is re-addressed");
    let early = Update::table("mails")
        .index(INDEX_MAILS_USER_DATE, KeyRange::eq([table.val("user_id", owner)]))
        .filter(col("date").lt(val(hoie_database_client::Value::Timestamp(EPOCH_MICROS + 4 * HOUR_MICROS))))
        .set("read", true);
    pool().update(early).await.expect("the early mails are read");
}

async fn scenario() {
    let owner = new_user("owner").await;
    let other = new_user("other").await;
    let mails = seed(&owner, &other).await;
    let both = [ONE.to_string(), TWO.to_string()];
    let two = [TWO.to_string()];

    agree(&owner, "as stored").await;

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
    assert_eq!(addresses(&sent), ["s@two.mail.test", "a@one.mail.test", "t@one.mail.test", "u@two.mail.test"]);
    let sent = listed(build_account_addresses_query(&owner, true, Some(&both), Some(&both))).await;
    assert_eq!(addresses(&sent), ["s@two.mail.test", "a@one.mail.test", "t@one.mail.test", "u@two.mail.test"]);
    let unfiltered = listed(build_account_addresses_query(&owner, false, None, None)).await;
    assert!(addresses(&unfiltered).contains(&"noat"), "{unfiltered:?}");
    assert!(addresses(&unfiltered).contains(&"x@remote.example"), "{unfiltered:?}");
    // A mail stored before envelopes belongs to the domains its listed parties
    // name, so the one party stored as an object scopes to none.
    assert!(!addresses(&unfiltered).contains(&"obj@two.mail.test"), "{unfiltered:?}");
    let scoped = listed(build_account_addresses_query(&owner, false, Some(&both), Some(&two))).await;
    assert_eq!(addresses(&scoped), ["e@two.mail.test", "c@two.mail.test"]);

    change(&owner, &mails).await;
    agree(&owner, "after the changes").await;
    let received = counted(build_account_stats_query(&owner, false, Some(&both), false, None)).await;
    let a = received.iter().find(|account| account.0 == "a@one.mail.test").expect("a is listed");
    // a's mails at hours 2, 8 and 14 (the one at 1 is spam now): 2 read,
    // 8 saved. The mail at 7 names f in e's place.
    assert_eq!((a.1, a.2, a.3), (3, 2, 1), "{received:?}");
    assert!(received.iter().any(|account| account.0 == "f@one.mail.test"), "{received:?}");
    assert!(!received.iter().any(|account| account.0 == "e@two.mail.test"), "{received:?}");
    let spam = counted(build_account_stats_query(&owner, false, Some(&both), true, None)).await;
    let spam: Vec<_> = spam.iter().map(|account| account.0.as_str()).collect();
    assert_eq!(spam, ["a@one.mail.test"]);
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
