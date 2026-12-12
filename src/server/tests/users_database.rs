//! The sign-up token flow and the credential-generation lookup against a real
//! database: a sign-up still in progress (a row with no password) keeps no
//! username of its own, so completing it takes the name the person chose, and
//! a deleted account reads as revoked.
//!
//! These run when `TEST_DATABASE_URL` names the database server's
//! administrator, and report themselves skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test users_database
//! ```
//!
//! A database named `mail_users_<pid>_<random>` is created with the server's
//! schema and dropped when the test process exits.

mod common;

use std::future::Future;
use std::sync::{LazyLock, OnceLock};

use tokio::runtime::Runtime;

use mail_server::imap::credential_version::get_credential_password_version;
use common::database::{TestDatabase, SKIPPED};
use hoie_database_client::{col, Delete, KeyRange, Query, Update};
use mail_server::postgres::schema::{self, INDEX_USERS_EMAIL_LOWER, INDEX_USERS_USERNAME};
use mail_server::postgres::{pool, Executor};
use mail_server::users::{create_token, set_user_info, SetUserInfoOutcome, SetUserInfoRejection};

/// One runtime for every test: the process-wide pool keeps connections that
/// belong to the runtime they were opened on.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("a runtime")
});

/// The database the tests run on, set up once; `None` when they are not enabled.
fn database() -> Option<&'static str> {
    static DATABASE: OnceLock<Option<String>> = OnceLock::new();
    DATABASE
        .get_or_init(|| {
            RUNTIME.block_on(async {
                let database = TestDatabase::create("mail_users").await?;
                database.drop_at_exit();
                database.install();
                std::env::set_var("LOG_LEVEL", "error");
                common::database::migrate().await;
                Some(database.name)
            })
        })
        .as_deref()
}

/// Runs a test against the database, or reports it skipped.
fn with_database<F: Future<Output = ()>>(test: impl FnOnce() -> F) {
    if database().is_none() {
        eprintln!("{SKIPPED}");
        return;
    }
    RUNTIME.block_on(test());
}

/// A name no other test uses.
fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// `(username, password IS NULL, token)` of the row with this address.
async fn row_by_email(email: &str) -> Option<(String, bool, Option<String>)> {
    let users = schema::table("users");
    let row = pool()
        .first(
            Query::table("users")
                .index(INDEX_USERS_EMAIL_LOWER, KeyRange::eq([email.to_lowercase()]))
                .filter(users.eq("email", email))
                .select("username", col("username"))
                .select("pending", col("password").is_null())
                .select("token", col("token")),
        )
        .await
        .expect("the row is read");
    row.map(|row| (row.text("username"), row.bool("pending"), row.opt_text("token")))
}

/// A sign-up as the token route leaves it, and its token.
async fn sign_up(email: &str) -> (String, String) {
    let created = create_token(email).await.expect("a token is issued");
    (created.id, created.token)
}

/// A registered account: a row with a password, and a reset token on it.
async fn registered(username: &str, email: &str, token: &str) {
    let insert = schema::table("users").insert(&[
        ("username", username.into()),
        ("password", "stored-hash".into()),
        ("email", email.into()),
        ("token", token.into()),
    ]);
    pool().insert(insert).await.expect("the account is created");
}

#[test]
fn a_new_address_gets_a_placeholder_row_and_a_link_without_a_username() {
    with_database(|| async {
        let email = format!("{}@elsewhere.example", unique("first"));
        let created = create_token(&email).await.unwrap();
        assert_eq!(created.username, None);
        let (username, pending, _) = row_by_email(&email).await.unwrap();
        assert_eq!(username, format!("user_{}", &created.id[..8]));
        assert!(pending);
    });
}

#[test]
fn asking_again_for_a_sign_up_in_progress_names_no_username_either() {
    with_database(|| async {
        let email = format!("{}@elsewhere.example", unique("again"));
        let (id, first) = sign_up(&email).await;
        let again = create_token(&email).await.unwrap();
        assert_eq!(again.id, id);
        assert_ne!(again.token, first);
        // The placeholder is nobody's chosen name: the link leaves it out.
        assert_eq!(again.username, None);
    });
}

#[test]
fn a_registered_address_is_named_in_its_reset_link() {
    with_database(|| async {
        let name = unique("reset");
        let email = format!("{name}@elsewhere.example");
        registered(&name, &email, "old-token").await;
        assert_eq!(create_token(&email).await.unwrap().username, Some(name));
    });
}

fn unwrap_updated(outcome: SetUserInfoOutcome) -> mail_server::models::SignedUser {
    match outcome {
        SetUserInfoOutcome::Updated(user) => user,
        SetUserInfoOutcome::Rejected(reason) => panic!("expected Updated, got Rejected({reason:?})"),
    }
}

fn unwrap_rejected(outcome: SetUserInfoOutcome) -> SetUserInfoRejection {
    match outcome {
        SetUserInfoOutcome::Rejected(reason) => reason,
        SetUserInfoOutcome::Updated(user) => panic!("expected Rejected, got Updated({user:?})"),
    }
}

#[test]
fn completing_a_sign_up_takes_the_chosen_username() {
    with_database(|| async {
        let email = format!("{}@elsewhere.example", unique("chooser"));
        let (id, token) = sign_up(&email).await;
        let chosen = unique("chosen");

        let signed = unwrap_updated(set_user_info(&email, &chosen, "a-first-password", Some(&token)).await.unwrap());

        assert_eq!(signed.id, id);
        assert_eq!(signed.username, chosen);
        assert_eq!(signed.password_version, Some(2));
        let (username, pending, token) = row_by_email(&email).await.unwrap();
        assert_eq!((username, pending, token), (chosen, false, None));
    });
}

#[test]
fn a_sign_up_may_keep_its_placeholder_name_if_that_is_the_one_asked_for() {
    with_database(|| async {
        let email = format!("{}@elsewhere.example", unique("keeper"));
        let (id, token) = sign_up(&email).await;
        let placeholder = format!("user_{}", &id[..8]);
        let signed = unwrap_updated(set_user_info(&email, &placeholder, "a-first-password", Some(&token)).await.unwrap());
        assert_eq!(signed.username, placeholder);
    });
}

#[test]
fn a_name_another_account_has_is_refused_and_the_sign_up_stays_pending() {
    with_database(|| async {
        let taken = unique("taken");
        registered(&taken, &format!("{taken}@elsewhere.example"), "unrelated").await;
        let email = format!("{}@elsewhere.example", unique("late"));
        let (id, token) = sign_up(&email).await;

        let refused = set_user_info(&email, &taken, "a-first-password", Some(&token)).await.unwrap();

        assert_eq!(unwrap_rejected(refused), SetUserInfoRejection::UsernameTaken);
        let row = row_by_email(&email).await.unwrap();
        assert_eq!(row, (format!("user_{}", &id[..8]), true, Some(token)));
    });
}

#[test]
fn set_user_info_rejects_invalid_input_unknown_user_wrong_token_and_expired_token() {
    with_database(|| async {
        assert_eq!(
            unwrap_rejected(set_user_info("", "u", "p", Some("t")).await.unwrap()),
            SetUserInfoRejection::InvalidInput,
        );
        assert_eq!(
            unwrap_rejected(set_user_info("a@b.co", "", "p", Some("t")).await.unwrap()),
            SetUserInfoRejection::InvalidInput,
        );
        assert_eq!(
            unwrap_rejected(set_user_info("a@b.co", "u", "", Some("t")).await.unwrap()),
            SetUserInfoRejection::InvalidInput,
        );

        let missing = format!("{}@elsewhere.example", unique("nobody"));
        assert_eq!(
            unwrap_rejected(set_user_info(&missing, "u", "p", Some("t")).await.unwrap()),
            SetUserInfoRejection::UnknownUser,
        );

        let name = unique("mismatch");
        let email = format!("{name}@elsewhere.example");
        registered(&name, &email, "real-token").await;
        assert_eq!(
            unwrap_rejected(set_user_info(&email, &name, "p", Some("wrong-token")).await.unwrap()),
            SetUserInfoRejection::TokenMismatch,
        );
        assert_eq!(
            unwrap_rejected(set_user_info(&email, &name, "p", None).await.unwrap()),
            SetUserInfoRejection::TokenMismatch,
        );

        let users = schema::table("users");
        let expired = mail_server::js::iso_from_ms(mail_server::js::now_ms() - 1000);

        let exp_name = unique("expired");
        let exp_email = format!("{exp_name}@elsewhere.example");
        registered(&exp_name, &exp_email, "old-token").await;
        pool()
            .update(
                Update::table("users")
                    .index(INDEX_USERS_EMAIL_LOWER, KeyRange::eq([exp_email.to_lowercase()]))
                    .filter(users.eq("email", exp_email.as_str()))
                    .set("expiry", users.val("expiry", expired.as_str())),
            )
            .await
            .unwrap();
        assert_eq!(
            unwrap_rejected(set_user_info(&exp_email, &exp_name, "p", Some("old-token")).await.unwrap()),
            SetUserInfoRejection::TokenExpired,
        );
        assert_eq!(row_by_email(&exp_email).await.unwrap(), (exp_name, false, None));

        let pending_email = format!("{}@elsewhere.example", unique("expired-pending"));
        let (pending_id, pending_token) = sign_up(&pending_email).await;
        pool()
            .update(
                Update::table("users")
                    .key(users.key([pending_id.as_str()]))
                    .set("expiry", users.val("expiry", expired.as_str())),
            )
            .await
            .unwrap();
        assert_eq!(
            unwrap_rejected(set_user_info(&pending_email, "late", "p", Some(&pending_token)).await.unwrap()),
            SetUserInfoRejection::TokenExpired,
        );
        assert_eq!(row_by_email(&pending_email).await, None);
    });
}

#[test]
fn a_completed_sign_up_owns_its_own_name_under_the_served_zone() {
    with_database(|| async {
        let email = format!("{}@elsewhere.example", unique("owner"));
        let (id, token) = sign_up(&email).await;
        let chosen = unique("owner");
        unwrap_updated(set_user_info(&email, &chosen, "a-first-password", Some(&token)).await.unwrap());
        let owned = mail_server::domains::owned_domain_names(&id).await.unwrap();
        assert_eq!(owned, vec![mail_server::domains::account_domain(&chosen)]);
    });
}

#[test]
fn an_account_single_sign_on_creates_owns_its_own_name_under_the_served_zone() {
    use mail_server::sso::accounts::{AccountDirectory, PostgresAccountDirectory};
    with_database(|| async {
        let name = unique("sso");
        let account = PostgresAccountDirectory
            .create(&name, &format!("{name}@elsewhere.example"), &format!("usr_{name}"))
            .await
            .unwrap()
            .expect("the account is created");
        let owned = mail_server::domains::owned_domain_names(&account.user_id).await.unwrap();
        assert_eq!(owned, vec![mail_server::domains::account_domain(&name)]);
    });
}

#[test]
fn no_name_is_reserved_any_more() {
    with_database(|| async {
        // `admin` is an account name like any other: it owns no domain of
        // its own beyond `admin.<zone>`.
        let email = format!("{}@elsewhere.example", unique("grabber"));
        let (_, token) = sign_up(&email).await;
        let signed = unwrap_updated(set_user_info(&email, "admin", "a-first-password", Some(&token)).await.unwrap());
        assert_eq!(signed.username, "admin");
        assert!(!row_by_email(&email).await.unwrap().1);
    });
}

#[test]
fn a_password_reset_keeps_the_stored_username() {
    with_database(|| async {
        let name = unique("kept");
        let email = format!("{name}@elsewhere.example");
        registered(&name, &email, "reset-token").await;
        let signed = unwrap_updated(set_user_info(&email, "a-new-name", "a-new-password", Some("reset-token")).await.unwrap());
        assert_eq!(signed.username, name);
        assert_eq!(row_by_email(&email).await.unwrap().0, name);
    });
}

#[test]
fn the_credential_generation_of_a_deleted_or_soft_deleted_account_is_none() {
    with_database(|| async {
        let name = unique("gone");
        registered(&name, &format!("{name}@elsewhere.example"), "t").await;
        let by_name = KeyRange::eq([name.as_str()]);
        pool().update(Update::table("users").index(INDEX_USERS_USERNAME, by_name.clone()).set("password_version", 3)).await.unwrap();
        assert_eq!(get_credential_password_version(&name).await.unwrap(), Some(3));

        pool().update(Update::table("users").index(INDEX_USERS_USERNAME, by_name.clone()).set("is_deleted", true)).await.unwrap();
        assert_eq!(get_credential_password_version(&name).await.unwrap(), None);

        pool().delete(Delete::from("users").index(INDEX_USERS_USERNAME, by_name)).await.unwrap();
        assert_eq!(get_credential_password_version(&name).await.unwrap(), None);
    });
}
