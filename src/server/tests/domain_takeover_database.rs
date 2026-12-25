//! A domain changing owner against a real database: `promote_claim` moving a
//! verified name to its claimant, and what that does to viewer roles granted
//! by the former owner, before, during and after the move.
//!
//! Runs when `TEST_DATABASE_URL` names a database server's administrator, and
//! reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test domain_takeover_database
//! ```
//!
//! The database `domain_takeover_<pid>_<random>` is created with the server's
//! schema and dropped at the end.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};
use std::time::Duration;

use futures_util::FutureExt;
use hoie_database_client::{Delete, KeyRange, Update};

use common::database::{TestDatabase, SKIPPED};
use mail_server::postgres::repositories::domains::{
    add_claim, assign_domain, find_domain, get_domain_access, grant_viewer, list_domain_viewers, list_former_domains,
    promote_claim, DomainRole, GrantViewerResult, PromoteClaimResult,
};
use mail_server::postgres::schema;
use mail_server::postgres::{pool, Executor};

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
    pool().first(insert).await.expect("the user is stored").expect("its id").text("user_id")
}

async fn take_over(claimant: &str, name: &str) -> Option<String> {
    add_claim(claimant, name, "tok").await.expect("the claim is added");
    match promote_claim(claimant, name, "tok").await.expect("the claim is promoted") {
        PromoteClaimResult::Verified { previous_owner_id } => previous_owner_id,
        PromoteClaimResult::Missing => panic!("the claim was not found"),
    }
}

async fn role_of(user_id: &str, name: &str) -> Option<DomainRole> {
    get_domain_access(user_id, name).await.expect("access is read").map(|access| access.role)
}

async fn scenario() {
    let (former, claimant) = (new_user("former").await, new_user("claimant").await);
    let (early, late) = (new_user("early").await, new_user("late").await);

    assert!(assign_domain(&former, "x.org").await.unwrap());
    let domain_id = find_domain("x.org").await.unwrap().expect("the domain exists").domain_id;
    assert_eq!(grant_viewer(&domain_id, &former, &early).await.unwrap(), GrantViewerResult::Granted);
    assert_eq!(role_of(&early, "x.org").await, Some(DomainRole::Viewer));

    assert_eq!(take_over(&claimant, "x.org").await, Some(former.clone()));

    // The move keeps the domain id, drops the former owner's grants and
    // remembers the name as one of theirs.
    assert_eq!(find_domain("x.org").await.unwrap().unwrap().domain_id, domain_id);
    assert_eq!(role_of(&claimant, "x.org").await, Some(DomainRole::Owner));
    assert_eq!(role_of(&early, "x.org").await, None);
    assert_eq!(list_former_domains(&former).await.unwrap(), vec!["x.org".to_string()]);

    // A grant whose ownership check ran before the move lands after it.
    assert_eq!(grant_viewer(&domain_id, &former, &late).await.unwrap(), GrantViewerResult::NotOwner);
    assert_eq!(role_of(&late, "x.org").await, None);

    assert_eq!(grant_viewer(&domain_id, &claimant, &late).await.unwrap(), GrantViewerResult::Granted);
    assert_eq!(grant_viewer(&domain_id, &claimant, &late).await.unwrap(), GrantViewerResult::Exists);
    assert_eq!(role_of(&late, "x.org").await, Some(DomainRole::Viewer));

    // A grant arriving while a takeover transaction is open blocks behind the
    // exclusive transaction, then sees the new owner after commit and refuses.
    let second_claimant = new_user("second").await;
    let racing = new_user("racing").await;
    let domains = schema::table("domains");
    let roles = schema::table("domain_roles");
    let tx = pool().begin().await.expect("the takeover transaction begins");
    tx.delete(Delete::from("domain_roles").range(KeyRange::eq([roles.val("domain_id", domain_id.as_str())])))
        .await
        .expect("existing roles are dropped");
    tx.update(domains.assign(
        Update::table("domains").key(domains.key([domain_id.as_str()])),
        &[("user_id", second_claimant.as_str().into())],
    ))
    .await
    .expect("ownership moves in the open transaction");
    let (id_for_task, claimant_for_task, racing_for_task) = (domain_id.clone(), claimant.clone(), racing.clone());
    let handle = tokio::spawn(async move { grant_viewer(&id_for_task, &claimant_for_task, &racing_for_task).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!handle.is_finished(), "grant_viewer must wait for the open takeover transaction");
    tx.commit().await.expect("the takeover transaction commits");
    assert_eq!(handle.await.expect("the task completes").unwrap(), GrantViewerResult::NotOwner);
    assert_eq!(role_of(&racing, "x.org").await, None);

    // Granting the owner a viewer role writes no domain_roles row.
    assert_eq!(
        grant_viewer(&domain_id, &second_claimant, &second_claimant).await.unwrap(),
        GrantViewerResult::AtLimit
    );
    assert!(list_domain_viewers(&domain_id).await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_drops_old_grants_and_refuses_late_ones() {
    let Some(database) = TestDatabase::create("domain_takeover").await else {
        eprintln!("{SKIPPED}");
        return;
    };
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
