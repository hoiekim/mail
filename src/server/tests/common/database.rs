//! Databases of a test binary's own, on the server `TEST_DATABASE_URL`
//! names: an administrator's URL, `database://:<password>@<host>:5454`.
//! Tests that need one report themselves skipped, and pass, when it is not
//! set:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test spam_database
//! ```
//!
//! ```ignore
//! let Some(database) = TestDatabase::create("mail_spam").await else {
//!     eprintln!("{SKIPPED}");
//!     return;
//! };
//! database.install();
//! database::migrate().await;
//! ```

use std::sync::Mutex;

use mail_server::postgres::pool::config_from_url;
use mail_server::postgres::Pool;

/// What a test says when it does not run.
pub const SKIPPED: &str =
    "skipped: set TEST_DATABASE_URL to the database server's administrator URL (database://:<password>@<host>:5454)";

/// The administrator's URL, if the tests are to run.
pub fn admin_url() -> Option<String> {
    std::env::var("TEST_DATABASE_URL").ok().filter(|url| !url.trim().is_empty())
}

/// The server's part of an administrator's URL: `<host>:<port>`, no settings.
fn server_of(admin_url: &str) -> &str {
    let server = admin_url.split_once('@').map(|(_, rest)| rest).unwrap_or(admin_url);
    server.split('?').next().unwrap_or(server)
}

/// A database a test created.
pub struct TestDatabase {
    pub name: String,
    /// The URL the server and its commands take, as `DATABASE_URL`.
    pub url: String,
}

impl TestDatabase {
    /// A new, empty database named `<prefix>_<pid>_<random>`; `None`
    /// without `TEST_DATABASE_URL`.
    pub async fn create(prefix: &str) -> Option<TestDatabase> {
        let admin_url = admin_url()?;
        let admin = hoie_database_client::Client::connect_url(&admin_url).await.expect("TEST_DATABASE_URL connects");
        let name = format!("{prefix}_{}_{}", std::process::id(), &uuid::Uuid::new_v4().simple().to_string()[..12]);
        admin.admin().create_database(&name, "test").await.expect("the test database is created");
        admin.close();
        let url = format!("database://{name}:test@{}", server_of(&admin_url));
        Some(TestDatabase { name, url })
    }

    /// A pool of its own on the database, for reading what a process under
    /// test wrote.
    pub fn pool(&self) -> Pool {
        Pool::new(config_from_url(Some(&self.url)).expect("a usable URL"))
    }

    /// Points the process-wide pool at the database: it reads `DATABASE_URL`
    /// when it is first used.
    pub fn install(&self) {
        std::env::set_var("DATABASE_URL", &self.url);
    }

    /// Drops the database now.
    pub async fn drop_now(&self) {
        let Some(admin_url) = admin_url() else { return };
        let admin = hoie_database_client::Client::connect_url(&admin_url).await.expect("TEST_DATABASE_URL connects");
        if let Err(error) = admin.admin().drop_database_if_exists(&self.name).await {
            eprintln!("could not drop the test database {}: {}; drop it by hand", self.name, error.message);
        }
        admin.close();
    }

    /// Drops the database when the process exits.
    pub fn drop_at_exit(&self) {
        let mut created = CREATED.lock().expect("the list of test databases");
        if created.is_empty() {
            // SAFETY: registers a plain function with the C runtime.
            unsafe { atexit(drop_created_databases) };
        }
        created.push(self.name.clone());
    }
}

/// Brings the process-wide pool's database to the schema the server
/// expects, as the server's start does.
pub async fn migrate() {
    mail_server::postgres::migration::migrate().await.expect("the schema is brought up to date");
}

/// The databases to drop when the process exits.
static CREATED: Mutex<Vec<String>> = Mutex::new(Vec::new());

extern "C" {
    fn atexit(callback: extern "C" fn()) -> std::os::raw::c_int;
}

/// Drops the databases this process created, on a thread and runtime of
/// its own: the test runtime's are winding down.
extern "C" fn drop_created_databases() {
    let names = std::mem::take(&mut *CREATED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    let dropped = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            for name in names {
                TestDatabase { name, url: String::new() }.drop_now().await;
            }
        })
    })
    .join();
    if dropped.is_err() {
        eprintln!("could not drop the test databases; drop them by hand");
    }
}
