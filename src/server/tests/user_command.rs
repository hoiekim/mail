//! `mail-server user …`, run as the built binary: the exit code, what it
//! answers, and what it leaves in a real PostgreSQL.
//!
//! The usage checks always run. The rest run when `MAIL_TEST_POSTGRES=1` and
//! report themselves skipped otherwise:
//!
//! ```bash
//! MAIL_TEST_POSTGRES=1 cargo test --manifest-path src/server/Cargo.toml --test user_command
//! ```
//!
//! The server is `MAIL_TEST_POSTGRES_HOST`, `_PORT`, `_USER`, `_PASSWORD`
//! (default `postgres:postgres@127.0.0.1:5432`). A database named
//! `mail_user_command_rs_<pid>_<time>` is created empty, the binary creates
//! its tables, and it is dropped when the test process exits.

use std::future::Future;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{LazyLock, OnceLock};
use std::time::Duration;

use tokio::runtime::Runtime;

use mail_server::params;
use mail_server::postgres::schema::schema;
use mail_server::postgres::{Pool, PoolOptions};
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

fn setting(name: &str, default: &str) -> String {
    std::env::var(format!("MAIL_TEST_POSTGRES_{name}")).unwrap_or_else(|_| default.to_string())
}

fn pool_for(database: &str) -> Pool {
    Pool::new(PoolOptions {
        host: setting("HOST", "127.0.0.1"),
        port: setting("PORT", "5432").parse().expect("a port"),
        user: setting("USER", "postgres"),
        password: Some(setting("PASSWORD", "postgres")),
        database: database.to_string(),
        max: 2,
        connection_timeout: Duration::from_secs(5),
        statement_timeout: Duration::from_secs(30),
        query_timeout: Duration::from_secs(30),
    })
}

/// What one run of the binary did.
#[derive(Debug)]
struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Runs the binary with `args`, `stdin` piped in, and nothing in its
/// environment but the database settings and `EMAIL_DOMAIN`.
fn run(database: &str, args: &[&str], stdin: &str) -> Outcome {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mail-server"))
        .args(args)
        .env_clear()
        .env("POSTGRES_HOST", setting("HOST", "127.0.0.1"))
        .env("POSTGRES_PORT", setting("PORT", "5432"))
        .env("POSTGRES_USER", setting("USER", "postgres"))
        .env("POSTGRES_PASSWORD", setting("PASSWORD", "postgres"))
        .env("POSTGRES_DATABASE", database)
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

/// The database this process created, for the exit handler to drop.
static CREATED: OnceLock<String> = OnceLock::new();

extern "C" {
    fn atexit(callback: extern "C" fn()) -> std::os::raw::c_int;
}

/// Drops the database this process created, on a thread and runtime of its
/// own: the test runtime's are winding down.
extern "C" fn drop_created_database() {
    let Some(name) = CREATED.get() else { return };
    let dropped = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let admin = pool_for("postgres");
            let result = admin.query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"), &[]).await;
            admin.end();
            result.map(|_| ())
        })
    })
    .join();
    if !matches!(dropped, Ok(Ok(()))) {
        eprintln!("could not drop the test database {name}; drop it by hand");
    }
}

/// The database the tests run on and a pool on it, set up once; `None` when
/// they are not enabled. The first command runs here, on the empty database,
/// so no two tests create the tables at once.
fn database() -> Option<&'static (String, Pool)> {
    static DATABASE: OnceLock<Option<(String, Pool)>> = OnceLock::new();
    DATABASE
        .get_or_init(|| {
            if std::env::var("MAIL_TEST_POSTGRES").as_deref() != Ok("1") {
                return None;
            }
            let name = format!("mail_user_command_rs_{}_{}", std::process::id(), mail_server::js::now_ms());
            RUNTIME.block_on(async {
                let admin = pool_for("postgres");
                admin.query(&format!("CREATE DATABASE {name}"), &[]).await.expect("the database is created");
                admin.end();
            });
            CREATED.set(name.clone()).expect("set once");
            // SAFETY: registers a plain function with the C runtime.
            unsafe { atexit(drop_created_database) };

            let first = run(&name, &["user", "disable", "nobody"], "");
            assert_eq!((first.code, first.stderr.as_str()), (1, "There is no account named nobody.\n"), "{first:?}");
            Some((name.clone(), pool_for(&name)))
        })
        .as_ref()
}

/// Runs a test against the database, or reports it skipped.
fn with_database<F: Future<Output = ()>>(test: impl FnOnce(&'static str, &'static Pool) -> F) {
    let Some((name, pool)) = database() else {
        eprintln!("skipped: set MAIL_TEST_POSTGRES=1 to run against PostgreSQL");
        return;
    };
    RUNTIME.block_on(test(name, pool));
}

/// A username no other test uses.
fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", &uuid::Uuid::new_v4().simple().to_string()[..12])
}

/// `(user_id, email, password, password_version)` of the account.
async fn account(pool: &Pool, username: &str) -> (String, String, String, i64) {
    let result = pool
        .query(
            "SELECT user_id, email, password, password_version FROM users WHERE username = $1",
            &params![username],
        )
        .await
        .expect("the row is read");
    let row = result.rows.first().expect("the account exists");
    (row.text("user_id"), row.text("email"), row.text("password"), row.i64("password_version"))
}

async fn owner_of(pool: &Pool, name: &str) -> Option<String> {
    let result = pool
        .query(
            "SELECT u.username FROM domains d JOIN users u ON u.user_id = d.user_id WHERE d.name = $1",
            &params![name],
        )
        .await
        .expect("the row is read");
    result.rows.first().map(|row| row.text("username"))
}

async fn add_session(pool: &Pool, session_id: &str, user_id: &str) {
    pool.query(
        "INSERT INTO sessions (session_id, session_user_id, session_username, session_email)
         VALUES ($1, $2, 'u', 'u@example.com')",
        &params![session_id, user_id],
    )
    .await
    .expect("the session is stored");
}

async fn sessions_of(pool: &Pool, user_id: &str) -> Vec<String> {
    let result = pool
        .query("SELECT session_id FROM sessions WHERE session_user_id = $1 ORDER BY session_id", &params![user_id])
        .await
        .expect("the rows are read");
    result.rows.iter().map(|row| row.text("session_id")).collect()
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
    let unreachable = "mail_user_command_no_such_database";
    for args in [&["user"][..], &["user", "frobnicate", "alice"], &["user", "add-domain", "alice"]] {
        let outcome = run(unreachable, args, "");
        assert_eq!((outcome.code, outcome.stdout.as_str()), (1, ""), "{args:?}");
        assert_eq!(outcome.stderr, format!("Usage:\n{COMMANDS}"), "{args:?}");
    }
    let unknown = run(unreachable, &["user", "create", "alice", "--bogus"], "");
    assert_eq!((unknown.code, unknown.stderr), (1, format!("Unknown option --bogus\nUsage:\n{COMMANDS}")));

    let not_user = run(unreachable, &["frobnicate"], "");
    assert_eq!((not_user.code, not_user.stderr), (1, format!("Usage:\n  mail-server\n{COMMANDS}")));
}

#[test]
fn the_first_command_on_an_empty_database_creates_the_schema_the_server_expects() {
    with_database(|database, pool| async move {
        let marker = pool
            .query("SELECT value FROM schema_meta WHERE key = 'schema_hash'", &[])
            .await
            .expect("the marker is read");
        assert_eq!(marker.rows.first().map(|row| row.text("value")), Some(schema().schema_hash.clone()));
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
