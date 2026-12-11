//! `mail-server user …`, `mail-server migrate` and
//! `mail-server file-sent-to-self`, run as the built binary:
//! the exit code, what it answers, and what it leaves in a real database.
//!
//! The usage checks always run. The rest run when `TEST_DATABASE_URL` names
//! the database server's administrator, and report themselves skipped
//! otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test user_command
//! ```
//!
//! A database named `mail_user_command_<pid>_<random>` is created empty,
//! the binary creates its tables, and it is dropped when the test process
//! exits.

mod common;

use std::future::Future;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, OnceLock};

use tokio::runtime::Runtime;

use common::database::{TestDatabase, SKIPPED};
use hoie_database_client::{col, Db, KeyRange, Query};
use mail_server::postgres::schema::{self, INDEX_DOMAINS_NAME, INDEX_SESSIONS_USER, INDEX_USERS_USERNAME};
use mail_server::postgres::{Executor, Pool};
use mail_server::verify_password::verify_password;

const DOMAIN: &str = "mail.test";

const COMMANDS: &str = "  mail-server user create <username> [--email <address>] [--domain <name>]...
  mail-server user set-password <username>
  mail-server user add-domain <username> <domain>
  mail-server user disable <username>
";

/// One runtime for every test: a pool keeps connections that belong to the
/// runtime they were opened on.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("a runtime")
});

/// What one run of the binary did.
#[derive(Debug)]
struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Runs the binary with `args`, `stdin` piped in, and nothing in its
/// environment but `DATABASE_URL` (unless it is empty) and `EMAIL_DOMAIN`.
fn run(database_url: &str, args: &[&str], stdin: &str) -> Outcome {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mail-server"));
    command.args(args).env_clear();
    if !database_url.is_empty() {
        command.env("DATABASE_URL", database_url);
    }
    let mut child = command
        .env("EMAIL_DOMAIN", DOMAIN)
        .env("LOG_LEVEL", "error")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the binary starts");
    child.stdin.take().expect("a stdin").write_all(stdin.as_bytes()).expect("stdin is written");
    let output = child.wait_with_output().expect("the binary ends");
    Outcome {
        code: output.status.code().expect("an exit code"),
        stdout: String::from_utf8(output.stdout).expect("UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("UTF-8"),
    }
}

/// The database the tests run on (its URL) and a pool on it, set up once;
/// `None` when they are not enabled. The first command runs here, on the
/// empty database, so no two tests create the tables at once.
fn database() -> Option<&'static (String, Pool)> {
    static DATABASE: OnceLock<Option<(String, Pool)>> = OnceLock::new();
    DATABASE
        .get_or_init(|| {
            let database = RUNTIME.block_on(TestDatabase::create("mail_user_command"))?;
            database.drop_at_exit();
            let first = run(&database.url, &["user", "disable", "nobody"], "");
            assert_eq!((first.code, first.stderr.as_str()), (1, "There is no account named nobody.\n"), "{first:?}");
            let pool = database.pool();
            Some((database.url, pool))
        })
        .as_ref()
}

/// Runs a test against the database, or reports it skipped.
fn with_database<F: Future<Output = ()>>(test: impl FnOnce(&'static str, &'static Pool) -> F) {
    let Some((url, pool)) = database() else {
        eprintln!("{SKIPPED}");
        return;
    };
    RUNTIME.block_on(test(url, pool));
}

/// A username no other test uses.
fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// `(user_id, email, password, password_version)` of the account.
async fn account(pool: &Pool, username: &str) -> (String, String, String, i64) {
    let row = pool
        .first(
            Query::table("users")
                .index(INDEX_USERS_USERNAME, KeyRange::eq([username]))
                .columns(["user_id", "email", "password", "password_version"]),
        )
        .await
        .expect("the row is read")
        .expect("the account exists");
    (row.text("user_id"), row.text("email"), row.text("password"), row.i64("password_version"))
}

async fn owner_of(pool: &Pool, name: &str) -> Option<String> {
    let row = pool
        .first(
            Query::table("domains")
                .alias("d")
                .index(INDEX_DOMAINS_NAME, KeyRange::eq([name]))
                .join(Query::table("users").alias("u").key([col("d.user_id")]))
                .select("username", col("u.username")),
        )
        .await
        .expect("the row is read");
    row.map(|row| row.text("username"))
}

async fn add_session(pool: &Pool, session_id: &str, user_id: &str) {
    let insert = schema::table("sessions").insert(&[
        ("session_id", session_id.into()),
        ("session_user_id", user_id.into()),
        ("session_username", "u".into()),
        ("session_email", "u@example.com".into()),
    ]);
    pool.insert(insert).await.expect("the session is stored");
}

async fn sessions_of(pool: &Pool, user_id: &str) -> Vec<String> {
    let sessions = schema::table("sessions");
    let rows = pool
        .rows(
            Query::table("sessions")
                .index(INDEX_SESSIONS_USER, KeyRange::eq([sessions.val("session_user_id", user_id)]))
                .columns(["session_id"])
                .order_by(col("session_id")),
        )
        .await
        .expect("the rows are read");
    rows.iter().map(|row| row.text("session_id")).collect()
}

/// Creates `username` with `password` and returns its id.
async fn created(database: &str, pool: &Pool, username: &str, password: &str) -> String {
    let outcome = run(database, &["user", "create", username], &format!("{password}\n"));
    assert_eq!(outcome.code, 0, "{outcome:?}");
    account(pool, username).await.0
}

#[test]
fn without_a_command_or_with_an_unknown_one_the_usage_is_the_answer() {
    // No database is needed: the arguments are checked before it is reached.
    let unreachable = "database://mail_user_command_no_such_database:x@127.0.0.1:1";
    for args in [&["user"][..], &["user", "frobnicate", "alice"], &["user", "add-domain", "alice"]] {
        let outcome = run(unreachable, args, "");
        assert_eq!((outcome.code, outcome.stdout.as_str()), (1, ""), "{args:?}");
        assert_eq!(outcome.stderr, format!("Usage:\n{COMMANDS}"), "{args:?}");
    }
    let unknown = run(unreachable, &["user", "create", "alice", "--bogus"], "");
    assert_eq!((unknown.code, unknown.stderr), (1, format!("Unknown option --bogus\nUsage:\n{COMMANDS}")));

    let not_user = run(unreachable, &["frobnicate"], "");
    let usage = format!("Usage:\n  mail-server\n  mail-server migrate\n  mail-server file-sent-to-self\n{COMMANDS}");
    assert_eq!((not_user.code, not_user.stderr), (1, usage.clone()));
    let with_an_argument = run(unreachable, &["file-sent-to-self", "alice"], "");
    assert_eq!((with_an_argument.code, with_an_argument.stderr), (1, usage));
}

#[test]
fn migrate_and_the_user_commands_refuse_to_run_without_a_database_url() {
    for args in [&["migrate"][..], &["file-sent-to-self"], &["user", "disable", "nobody"]] {
        let outcome = run("", args, "");
        assert_eq!((outcome.code, outcome.stdout.as_str()), (1, ""), "{args:?}");
        assert!(
            outcome.stderr.starts_with("The database is misconfigured:\n  - DATABASE_URL is not set"),
            "{args:?}: {outcome:?}"
        );
    }
    let postgres = run("postgres://postgres@127.0.0.1:5432/mail", &["migrate"], "");
    assert_eq!(postgres.code, 1);
    assert!(postgres.stderr.contains("DATABASE_URL must be a database:// URL"), "{postgres:?}");
}

#[test]
fn migrate_creates_the_schema_once_and_then_finds_it_up_to_date() {
    let Some(database) = RUNTIME.block_on(TestDatabase::create("mail_migrate_command")) else {
        eprintln!("{SKIPPED}");
        return;
    };
    database.drop_at_exit();
    // Nothing in the environment but DATABASE_URL.
    let migrate = || {
        let output = Command::new(env!("CARGO_BIN_EXE_mail-server"))
            .arg("migrate")
            .env_clear()
            .env("DATABASE_URL", &database.url)
            .output()
            .expect("the binary runs");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8");
        (output.status.code(), stdout, String::from_utf8(output.stderr).expect("UTF-8"))
    };
    let (code, stdout, stderr) = migrate();
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    let tables = schema::tables().len();
    assert_eq!(lines.len(), tables + 1, "{stdout}");
    assert_eq!(lines[0], "table users created");
    assert_eq!(lines[tables], "the schema is up to date");
    assert_eq!(stderr, "");
    let (code, stdout, _) = migrate();
    assert_eq!((code, stdout.as_str()), (Some(0), "the schema is up to date\n"));
}

#[test]
fn file_sent_to_self_files_nothing_in_a_database_without_such_mail() {
    let Some(database) = RUNTIME.block_on(TestDatabase::create("mail_file_sent_to_self")) else {
        eprintln!("{SKIPPED}");
        return;
    };
    database.drop_at_exit();
    assert_eq!(run(&database.url, &["migrate"], "").code, 0);
    let outcome = run(&database.url, &["file-sent-to-self"], "");
    assert_eq!(
        (outcome.code, outcome.stdout.as_str(), outcome.stderr.as_str()),
        (0, "filed 0 mail(s) sent to oneself into INBOX\n", "")
    );
}

#[test]
fn the_first_command_on_an_empty_database_creates_the_schema_the_server_expects() {
    with_database(|database, pool| async move {
        let tables = pool.raw().expect("a pool").describe().await.expect("the tables are described");
        let mut names: Vec<String> = tables.into_iter().map(|table| table.name).collect();
        names.sort();
        let mut expected: Vec<String> = schema::tables().iter().map(|table| table.name().to_string()).collect();
        expected.sort();
        assert_eq!(names, expected);
        let username = unique("first");
        let outcome = run(database, &["user", "create", &username], "long-enough\n");
        assert_eq!(outcome.code, 0, "{outcome:?}");
    });
}

#[test]
fn create_stores_a_password_account_that_owns_its_own_name_and_the_domains_asked_for() {
    with_database(|database, pool| async move {
        let username = unique("alice");
        let own = format!("{username}.{DOMAIN}");
        let extra = format!("{}.example", unique("extra"));

        let outcome = run(
            database,
            &["user", "create", &username, "--domain", &extra.to_uppercase(), "--email", "alice@example.org"],
            "long-enough\r\nignored second line\n",
        );

        assert_eq!(
            (outcome.code, outcome.stdout, outcome.stderr),
            (0, format!("Created {username} (alice@example.org), receiving mail for {own}, {extra}.\n"), String::new())
        );
        let (_, email, password, version) = account(pool, &username).await;
        assert_eq!((email.as_str(), version), ("alice@example.org", 1));
        assert!(password.starts_with("$2b$10$"));
        assert!(verify_password(Some("long-enough"), Some(&password)).await);
        assert_eq!(owner_of(pool, &own).await, Some(username.clone()));
        assert_eq!(owner_of(pool, &extra).await, Some(username));
    });
}

#[test]
fn create_refuses_a_taken_username_and_reports_a_taken_domain_after_creating_the_account() {
    with_database(|database, pool| async move {
        let alice = unique("alice");
        created(database, pool, &alice, "long-enough").await;

        let again = run(database, &["user", "create", &alice], "long-enough\n");
        assert_eq!(
            (again.code, again.stdout, again.stderr),
            (1, String::new(), format!("An account named {alice} already exists.\n"))
        );

        let bob = unique("bob");
        let taken = format!("{alice}.{DOMAIN}");
        let outcome = run(database, &["user", "create", &bob, "--domain", &taken], "long-enough\n");
        assert_eq!(
            (outcome.code, outcome.stderr),
            (1, format!("{bob} was created, but {taken} already belong to another account.\n"))
        );
        assert_eq!(owner_of(pool, &taken).await, Some(alice));
        assert_eq!(owner_of(pool, &format!("{bob}.{DOMAIN}")).await, Some(bob));
    });
}

#[test]
fn create_refuses_a_short_password_from_an_empty_input() {
    with_database(|database, _| async move {
        let outcome = run(database, &["user", "create", &unique("empty")], "");
        assert_eq!((outcome.code, outcome.stderr.as_str()), (1, "The password must be at least 8 characters.\n"));
    });
}

#[test]
fn set_password_ends_the_sessions_and_moves_the_credential_generation() {
    with_database(|database, pool| async move {
        let alice = unique("alice");
        let bob = unique("bob");
        let alice_id = created(database, pool, &alice, "long-enough").await;
        let bob_id = created(database, pool, &bob, "long-enough").await;
        add_session(pool, &format!("{alice}-1"), &alice_id).await;
        add_session(pool, &format!("{alice}-2"), &alice_id).await;
        add_session(pool, &format!("{bob}-1"), &bob_id).await;

        let outcome = run(database, &["user", "set-password", &alice], "another-one\n");

        assert_eq!((outcome.code, outcome.stdout), (0, format!("Set a new password for {alice}.\n")));
        let (_, _, password, version) = account(pool, &alice).await;
        assert_eq!(version, 2);
        assert!(verify_password(Some("another-one"), Some(&password)).await);
        assert!(!verify_password(Some("long-enough"), Some(&password)).await);
        assert_eq!(sessions_of(pool, &alice_id).await, Vec::<String>::new());
        assert_eq!(sessions_of(pool, &bob_id).await, [format!("{bob}-1")]);
    });
}

#[test]
fn set_password_refuses_a_missing_account_and_a_short_password() {
    with_database(|database, pool| async move {
        let missing = run(database, &["user", "set-password", "nobody"], "long-enough\n");
        assert_eq!((missing.code, missing.stderr.as_str()), (1, "There is no account named nobody.\n"));

        let alice = unique("alice");
        created(database, pool, &alice, "long-enough").await;
        let short = run(database, &["user", "set-password", &alice], "short\n");
        assert_eq!((short.code, short.stderr.as_str()), (1, "The password must be at least 8 characters.\n"));
        assert_eq!(account(pool, &alice).await.3, 1);
    });
}

#[test]
fn disable_ends_the_password_sign_in_and_the_sessions() {
    with_database(|database, pool| async move {
        let alice = unique("alice");
        let alice_id = created(database, pool, &alice, "long-enough").await;
        add_session(pool, &format!("{alice}-1"), &alice_id).await;

        let outcome = run(database, &["user", "disable", &alice], "");

        assert_eq!(
            (outcome.code, outcome.stdout),
            (0, format!("{alice} can no longer sign in with a password; its sessions ended.\n"))
        );
        let (_, _, password, version) = account(pool, &alice).await;
        assert_eq!(version, 2);
        assert!(password.starts_with("$2b$10$"));
        assert!(!verify_password(Some("long-enough"), Some(&password)).await);
        assert_eq!(sessions_of(pool, &alice_id).await, Vec::<String>::new());
    });
}

#[test]
fn add_domain_gives_an_account_a_free_domain_and_refuses_a_taken_one() {
    with_database(|database, pool| async move {
        let alice = unique("alice");
        let bob = unique("bob");
        created(database, pool, &alice, "long-enough").await;
        created(database, pool, &bob, "long-enough").await;
        let name = format!("{}.example", unique("shared"));

        let outcome = run(database, &["user", "add-domain", &alice, &format!(" {}. ", name.to_uppercase())], "");
        assert_eq!((outcome.code, outcome.stdout), (0, format!("{alice} now owns {name}.\n")));
        assert_eq!(owner_of(pool, &name).await, Some(alice.clone()));

        let taken = run(database, &["user", "add-domain", &bob, &name], "");
        assert_eq!((taken.code, taken.stderr), (1, format!("{name} already belongs to another account.\n")));
        assert_eq!(owner_of(pool, &name).await, Some(alice));

        let not_a_name = run(database, &["user", "add-domain", &bob, "localhost"], "");
        assert_eq!((not_a_name.code, not_a_name.stderr.as_str()), (1, "localhost is not a domain name.\n"));
    });
}
