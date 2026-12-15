//! How a domain sends (`domains.sends_via`) against a real database: only
//! the domain's owner changes it, and it goes back to Mailgun when the domain
//! moves to a new owner.
//!
//! Runs when `TEST_DATABASE_URL` names a database server's administrator,
//! and reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test domain_sends_via_database
//! ```
//!
//! The database `domain_sends_via_<pid>_<random>` is created with the
//! server's schema and dropped at the end.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};

use futures_util::FutureExt;

use common::database::{TestDatabase, SKIPPED};
use mail_server::postgres::repositories::domains::{
    add_claim, assign_domain, find_domain, get_domain_access, promote_claim, sends_via_of, set_sends_via,
    AddClaimResult, PromoteClaimResult, SendsVia,
};
use mail_server::postgres::schema;
use mail_server::postgres::{pool, Executor};

const NAME: &str = "moving.example.org";

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
    pool().first(insert).await.expect("the user is stored").expect("its id").text("user_id")
}

async fn scenario() {
    let (alice, bob) = (new_user("alice").await, new_user("bob").await);
    assert!(assign_domain(&alice, NAME).await.unwrap());
    let domain_id = find_domain(NAME).await.unwrap().expect("the domain is stored").domain_id;

    // A domain sends through Mailgun until its owner chooses otherwise.
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Mailgun);
    assert_eq!(sends_via_of("nobody.example.org").await.unwrap(), SendsVia::Mailgun);

    assert!(set_sends_via(&domain_id, &alice, SendsVia::Smtp).await.unwrap());
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Smtp);
    // Names are matched as they are stored, in lower case.
    assert_eq!(sends_via_of("Moving.Example.org").await.unwrap(), SendsVia::Smtp);
    let access = get_domain_access(&alice, NAME).await.unwrap().expect("alice owns it");
    assert_eq!(access.sends_via, SendsVia::Smtp);

    // Someone who doesn't own it changes nothing.
    assert!(!set_sends_via(&domain_id, &bob, SendsVia::Mailgun).await.unwrap());
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Smtp);

    // Proved by a new owner, the domain goes back to Mailgun: the choice was
    // the previous owner's.
    let token = "moving-token";
    assert!(matches!(add_claim(&bob, NAME, token).await.unwrap(), AddClaimResult::Created(_)));
    assert_eq!(
        promote_claim(&bob, NAME, token).await.unwrap(),
        PromoteClaimResult::Verified { previous_owner_id: Some(alice.clone()) }
    );
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Mailgun);
    // The previous owner's write, read before the move, lands nowhere.
    assert!(!set_sends_via(&domain_id, &alice, SendsVia::Smtp).await.unwrap());
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Mailgun);

    // The new owner chooses, and back again.
    assert!(set_sends_via(&domain_id, &bob, SendsVia::Smtp).await.unwrap());
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Smtp);
    assert!(set_sends_via(&domain_id, &bob, SendsVia::Mailgun).await.unwrap());
    assert_eq!(sends_via_of(NAME).await.unwrap(), SendsVia::Mailgun);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_owner_chooses_how_a_domain_sends_and_a_new_owner_starts_from_mailgun() {
    let Some(database) = TestDatabase::create("domain_sends_via").await else {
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
