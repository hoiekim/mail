//! The connection pool, transactions and named locks.
//!
//! `DATABASE_URL` says where the database is:
//! `database://mail:<password>@<host>:5454`, with optional settings after a
//! `?`: `pool` (connections kept, 10 unless set, at least 2),
//! `connect_timeout` (seconds, 2 unless set), `statement_timeout` (seconds
//! the server may spend on one statement, 30 unless set), `lock_wait`
//! (seconds a transaction waits to begin while another writes, 30 unless
//! set; a single statement waits the server's 30 seconds) and `tls=on`. A
//! statement the server never answers fails once its statement timeout,
//! its lock wait and a few seconds more have passed.
//!
//! Statements are built with the client's builders (`Query`, `Insert`,
//! `Update`, `Delete`) and run through an [`Executor`]: the pool, where each
//! statement is its own transaction, or a [`Tx`].
//!
//! ```ignore
//! let users = schema::table("users");
//! let result = pool().query(Query::table("users").index(schema::INDEX_USERS_USERNAME, KeyRange::eq([users.val("username", name)]))).await?;
//! let id = result.into_first().map(|row| row.text("user_id"));
//! ```

use std::fmt;
use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use futures_util::future::BoxFuture;
use hoie_database_client as hoie;
use hoie_database_client::{
    Access, Bound, Config, Db, Delete, ErrorCode, Expr, Insert, InsertSource, KeyRange, OnConflict, Query, Update,
};

use super::error::{DbError, DbResult};
use super::values::QueryResult;
use crate::env;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Connections the pool keeps when `DATABASE_URL` does not say (`?pool=N`).
pub const DEFAULT_POOL_SIZE: usize = 10;

/// A transaction or a held lock occupies a connection until it ends, and
/// the work around it may still read through the pool: one is not enough.
pub const MIN_POOL_SIZE: usize = 2;

/// How long opening a connection may take, unless `?connect_timeout=` says.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long the server may spend on one statement, unless
/// `?statement_timeout=` says.
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);

/// `DATABASE_URL` is missing or unusable: the start is refused, every
/// problem named.
#[derive(Debug, Clone)]
pub struct DatabaseConfigError {
    pub problems: Vec<String>,
}

impl fmt::Display for DatabaseConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("The database is misconfigured:")?;
        for problem in &self.problems {
            write!(f, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DatabaseConfigError {}

/// Whether the URL's query string sets `name`.
fn has_setting(url: &str, name: &str) -> bool {
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    query.split('&').any(|pair| pair.split('=').next() == Some(name))
}

/// The client configuration `url` (the value of `DATABASE_URL`) describes.
pub fn config_from_url(url: Option<&str>) -> Result<Config, DatabaseConfigError> {
    let refuse = |problem: String| DatabaseConfigError { problems: vec![problem] };
    let Some(url) = url.map(str::trim).filter(|url| !url.is_empty()) else {
        return Err(refuse(
            "DATABASE_URL is not set: give the database's URL, database://mail:<password>@<host>:5454".to_string(),
        ));
    };
    if !url.starts_with("database://") {
        return Err(refuse("DATABASE_URL must be a database:// URL (database://mail:<password>@<host>:5454)".to_string()));
    }
    let mut config = Config::from_url(url).map_err(|error| refuse(format!("DATABASE_URL is not usable: {}", error.message)))?;
    let mut problems = Vec::new();
    if config.database.is_empty() {
        problems.push(
            "DATABASE_URL must name a database (database://mail:<password>@<host>:5454), not the server's administrator"
                .to_string(),
        );
    }
    if !has_setting(url, "pool") {
        config.pool_size = DEFAULT_POOL_SIZE;
    }
    if config.pool_size < MIN_POOL_SIZE {
        problems.push(format!(
            "DATABASE_URL's pool must be at least {MIN_POOL_SIZE}: a transaction or a lock holds one connection while the work around it reads through another"
        ));
    }
    if !problems.is_empty() {
        return Err(DatabaseConfigError { problems });
    }
    if !has_setting(url, "connect_timeout") {
        config.connect_timeout = DEFAULT_CONNECT_TIMEOUT;
    }
    if !has_setting(url, "statement_timeout") {
        config.statement_timeout = DEFAULT_STATEMENT_TIMEOUT;
    }
    if config.name.is_empty() {
        config.name = "mail".to_string();
    }
    Ok(config)
}

/// The configuration `DATABASE_URL` describes.
pub fn database_config() -> Result<Config, DatabaseConfigError> {
    config_from_url(env::var("DATABASE_URL").as_deref())
}

static CLIENT: OnceLock<hoie::Client> = OnceLock::new();

/// Sets up the process-wide pool from `DATABASE_URL`, without connecting.
/// The server and the commands call this first, so a misconfiguration stops
/// them before anything else; calling it again changes nothing.
pub fn configure_pool() -> Result<(), DatabaseConfigError> {
    if CLIENT.get().is_none() {
        let _ = CLIENT.set(hoie::Client::lazy(database_config()?));
    }
    Ok(())
}

/// Sets up the process-wide pool with `config`, for a test pointing it at a
/// database of its own. Refused once the pool is set up.
pub fn use_config(config: Config) -> DbResult<()> {
    CLIENT.set(hoie::Client::lazy(config)).map_err(|_| DbError::new("the database pool is already set up"))
}

/// The process-wide client, set up from `DATABASE_URL` on first use.
fn global_client() -> DbResult<&'static hoie::Client> {
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    configure_pool().map_err(|error| DbError { kind: Some(ErrorCode::Connection), ..DbError::new(error.to_string()) })?;
    CLIENT.get().ok_or_else(|| DbError::new("the database pool is not set up"))
}

// ---------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------

/// One statement built with the client's builders. A test's fake can
/// record these (`Debug`, `Clone`) and answer them.
#[derive(Debug, Clone)]
pub enum Statement {
    Query(Query),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
}

impl From<Query> for Statement {
    fn from(query: Query) -> Statement {
        Statement::Query(query)
    }
}

impl From<Insert> for Statement {
    fn from(insert: Insert) -> Statement {
        Statement::Insert(insert)
    }
}

impl From<Update> for Statement {
    fn from(update: Update) -> Statement {
        Statement::Update(update)
    }
}

impl From<Delete> for Statement {
    fn from(delete: Delete) -> Statement {
        Statement::Delete(delete)
    }
}

fn check_expr(expr: &Expr, allow_unindexed: bool) -> DbResult<()> {
    match expr {
        Expr::Value(_)
        | Expr::Column(_, _)
        | Expr::Excluded(_)
        | Expr::Old(_)
        | Expr::Depth
        | Expr::Rank
        | Expr::Param(_) => Ok(()),
        Expr::Not(inner) | Expr::Neg(inner) | Expr::IsNull(inner, _) | Expr::Cast(inner, _, _) => {
            check_expr(inner, allow_unindexed)
        }
        Expr::And(items) | Expr::Or(items) | Expr::Call(_, items) | Expr::List(items) => {
            for item in items {
                check_expr(item, allow_unindexed)?;
            }
            Ok(())
        }
        Expr::Cmp(_, left, right)
        | Expr::In(left, right, _)
        | Expr::Arith(_, left, right)
        | Expr::Like { expr: left, pattern: right, .. } => {
            check_expr(left, allow_unindexed)?;
            check_expr(right, allow_unindexed)
        }
        Expr::Case(branches, default) => {
            for (cond, then) in branches {
                check_expr(cond, allow_unindexed)?;
                check_expr(then, allow_unindexed)?;
            }
            if let Some(default) = default {
                check_expr(default, allow_unindexed)?;
            }
            Ok(())
        }
        Expr::Agg { arg, filter, .. } => {
            if let Some(arg) = arg {
                check_expr(arg, allow_unindexed)?;
            }
            if let Some(filter) = filter {
                check_expr(filter, allow_unindexed)?;
            }
            Ok(())
        }
        Expr::Subquery(sub, _) => check_query(sub, allow_unindexed),
    }
}

fn is_unbounded_bound(bound: &Bound) -> bool {
    match bound {
        Bound::Unbounded => true,
        Bound::Included(values) | Bound::Excluded(values) => values.is_empty(),
    }
}

fn is_unbounded_range(range: &KeyRange) -> bool {
    is_unbounded_bound(&range.lower) && is_unbounded_bound(&range.upper)
}

fn is_unindexed_access(access: &Access) -> bool {
    match access {
        Access::Whole => true,
        Access::Primary { ranges, .. } | Access::Index { ranges, .. } => {
            ranges.iter().any(is_unbounded_range)
        }
        Access::Walk { .. } | Access::Search { .. } => false,
    }
}

fn check_bound(bound: &Bound, allow_unindexed: bool) -> DbResult<()> {
    match bound {
        Bound::Unbounded => Ok(()),
        Bound::Included(values) | Bound::Excluded(values) => {
            for expr in values {
                check_expr(expr, allow_unindexed)?;
            }
            Ok(())
        }
    }
}

fn check_access_exprs(access: &Access, allow_unindexed: bool) -> DbResult<()> {
    match access {
        Access::Whole => Ok(()),
        Access::Primary { ranges, .. } | Access::Index { ranges, .. } => {
            for range in ranges {
                check_bound(&range.lower, allow_unindexed)?;
                check_bound(&range.upper, allow_unindexed)?;
            }
            Ok(())
        }
        Access::Walk { start, prune, stop, .. } => {
            for key in start {
                for expr in key {
                    check_expr(expr, allow_unindexed)?;
                }
            }
            if let Some(prune) = prune {
                check_expr(prune, allow_unindexed)?;
            }
            if let Some(stop) = stop {
                check_expr(stop, allow_unindexed)?;
            }
            Ok(())
        }
        Access::Search { prefix, query, .. } => {
            for expr in prefix {
                check_expr(expr, allow_unindexed)?;
            }
            check_expr(query, allow_unindexed)
        }
    }
}

fn check_query(query: &Query, allow_unindexed: bool) -> DbResult<()> {
    if !query.table.is_empty() && is_unindexed_access(&query.access) {
        if query.table == "mails" {
            return Err(DbError::with_code(
                "42601",
                "unindexed full-table scan on \"mails\" is not allowed; use an index, primary key, or full-text search",
            ));
        }
        if !allow_unindexed {
            return Err(DbError::with_code(
                "42601",
                format!(
                    "unindexed full-table scan on {:?} requires explicit opt-in (run_unindexed / rows_unindexed / first_unindexed / delete_unindexed)",
                    query.table
                ),
            ));
        }
    }
    check_access_exprs(&query.access, allow_unindexed)?;
    for join in &query.joins {
        check_query(&join.query, allow_unindexed)?;
    }
    if let Some(unnest) = &query.unnest {
        check_expr(&unnest.expr, allow_unindexed)?;
    }
    if let Some(filter) = &query.filter {
        check_expr(filter, allow_unindexed)?;
    }
    if let Some(having) = &query.having {
        check_expr(having, allow_unindexed)?;
    }
    for expr in &query.group_by {
        check_expr(expr, allow_unindexed)?;
    }
    for order in &query.order_by {
        check_expr(&order.expr, allow_unindexed)?;
    }
    for select in &query.select {
        check_expr(&select.expr, allow_unindexed)?;
    }
    Ok(())
}

/// Refuses unindexed full-table scans (`Access::Whole`, unnamed `Query::table`,
/// or unbounded `Primary`/`Index` ranges) unless explicitly opted in, and never
/// allows them on `mails` (where full-text `.search(...)`, bounded indexes, or
/// primary keys must be used instead).
#[inline(never)]
pub fn check_indexed_statement(statement: &Statement, allow_unindexed: bool) -> DbResult<()> {
    match statement {
        Statement::Query(query) => check_query(query, allow_unindexed),
        Statement::Insert(insert) => {
            match &insert.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        for expr in row {
                            check_expr(expr, allow_unindexed)?;
                        }
                    }
                }
                InsertSource::Query(query) => check_query(query, allow_unindexed)?,
            }
            match &insert.on_conflict {
                OnConflict::Error | OnConflict::DoNothing { .. } => {}
                OnConflict::DoUpdate { set, filter, .. } => {
                    for assign in set {
                        check_expr(&assign.value, allow_unindexed)?;
                    }
                    if let Some(filter) = filter {
                        check_expr(filter, allow_unindexed)?;
                    }
                }
            }
            for select in &insert.returning {
                check_expr(&select.expr, allow_unindexed)?;
            }
            Ok(())
        }
        Statement::Update(update) => {
            check_query(&update.rows, allow_unindexed)?;
            for assign in &update.set {
                check_expr(&assign.value, allow_unindexed)?;
            }
            for select in &update.returning {
                check_expr(&select.expr, allow_unindexed)?;
            }
            Ok(())
        }
        Statement::Delete(delete) => {
            check_query(&delete.rows, allow_unindexed)?;
            for select in &delete.returning {
                check_expr(&select.expr, allow_unindexed)?;
            }
            Ok(())
        }
    }
}

async fn run_on<D: Db>(db: &D, statement: Statement, allow_unindexed: bool) -> DbResult<QueryResult> {
    check_indexed_statement(&statement, allow_unindexed)?;
    let result = match statement {
        Statement::Query(query) => db.query(query).await.map(|rows| QueryResult::of(rows, false)),
        Statement::Insert(insert) => db.insert(insert).await.map(|rows| QueryResult::of(rows, true)),
        Statement::Update(update) => db.update(update).await.map(|rows| QueryResult::of(rows, true)),
        Statement::Delete(delete) => db.delete(delete).await.map(|rows| QueryResult::of(rows, true)),
    };
    result.map_err(DbError::from)
}

/// Where a statement runs: the pool ([`pool`], [`Pool`]), a transaction
/// ([`Tx`]), or either (`Option<&Tx>`: the pool when `None`).
///
/// A transaction is the database's only writer until it ends: a write
/// through the pool while one is open waits for it, so work inside a
/// transaction writes through the transaction only (a pool write there
/// waits for the transaction, which waits for the work, until the write
/// fails after 30 seconds with `55P03`). Reads through the pool are fine;
/// they do not see the transaction's writes.
pub trait Executor: Sync {
    fn run(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send;

    /// Opt-in execution for statements that intentionally scan a whole table
    /// (still refused on `mails`).
    fn run_unindexed(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send;

    fn query(&self, query: Query) -> impl Future<Output = DbResult<QueryResult>> + Send {
        self.run(Statement::Query(query))
    }

    fn insert(&self, insert: Insert) -> impl Future<Output = DbResult<QueryResult>> + Send {
        self.run(Statement::Insert(insert))
    }

    fn update(&self, update: Update) -> impl Future<Output = DbResult<QueryResult>> + Send {
        self.run(Statement::Update(update))
    }

    fn delete(&self, delete: Delete) -> impl Future<Output = DbResult<QueryResult>> + Send {
        self.run(Statement::Delete(delete))
    }

    fn delete_unindexed(&self, delete: Delete) -> impl Future<Output = DbResult<QueryResult>> + Send {
        self.run_unindexed(Statement::Delete(delete))
    }

    /// A statement's rows.
    fn rows(&self, statement: impl Into<Statement> + Send) -> impl Future<Output = DbResult<Vec<super::Row>>> + Send {
        let statement = statement.into();
        async move { Ok(self.run(statement).await?.rows) }
    }

    /// A statement's rows, opting into an unindexed scan (refused on `mails`).
    fn rows_unindexed(&self, statement: impl Into<Statement> + Send) -> impl Future<Output = DbResult<Vec<super::Row>>> + Send {
        let statement = statement.into();
        async move { Ok(self.run_unindexed(statement).await?.rows) }
    }

    /// A statement's first row, if any.
    fn first(&self, statement: impl Into<Statement> + Send) -> impl Future<Output = DbResult<Option<super::Row>>> + Send {
        let statement = statement.into();
        async move { Ok(self.run(statement).await?.into_first()) }
    }

    /// A statement's first row, opting into an unindexed scan (refused on `mails`).
    fn first_unindexed(&self, statement: impl Into<Statement> + Send) -> impl Future<Output = DbResult<Option<super::Row>>> + Send {
        let statement = statement.into();
        async move { Ok(self.run_unindexed(statement).await?.into_first()) }
    }
}

// ---------------------------------------------------------------------------
// The pool
// ---------------------------------------------------------------------------

/// A pool of connections: each statement runs on whichever is free, as its
/// own transaction. [`pool`] is the process's, set up from `DATABASE_URL`;
/// [`Pool::new`] makes another, for a test that reads a database the
/// process under test writes.
pub struct Pool {
    own: Option<hoie::Client>,
}

static GLOBAL: Pool = Pool { own: None };

/// The process-wide pool.
pub fn pool() -> &'static Pool {
    &GLOBAL
}

impl Pool {
    /// A pool of its own on `config`'s database, connecting on first use.
    pub fn new(config: Config) -> Pool {
        Pool { own: Some(hoie::Client::lazy(config)) }
    }

    /// The client underneath, for what the executor does not cover: schema
    /// changes, `batch`, `explain`, prepared statements.
    pub fn raw(&self) -> DbResult<&hoie::Client> {
        match &self.own {
            Some(client) => Ok(client),
            None => global_client(),
        }
    }

    /// Whether the database answers.
    pub async fn ping(&self) -> DbResult<()> {
        self.raw()?.ping().await.map_err(DbError::from)
    }

    /// Starts an exclusive transaction: it waits for any other writer, and
    /// is then the database's only writer until it commits or rolls back,
    /// so the work in it needs no row locks. Dropping it unfinished rolls
    /// it back. See [`with_transaction`].
    pub async fn begin(&self) -> DbResult<Tx> {
        let transaction = self.raw()?.begin().await.map_err(DbError::from)?;
        Ok(Tx { transaction })
    }

    /// Takes the named lock, waiting while another connection holds it. It
    /// holds one of the pool's connections until unlocked or dropped.
    pub async fn lock(&self, name: &str) -> DbResult<Lock> {
        Ok(Lock(self.raw()?.lock(name).await.map_err(DbError::from)?))
    }

    /// Takes the named lock if nobody holds it.
    pub async fn try_lock(&self, name: &str) -> DbResult<Option<Lock>> {
        Ok(self.raw()?.try_lock(name).await.map_err(DbError::from)?.map(Lock))
    }

    /// Closes the idle connections. The pool still works afterwards, and
    /// opens new ones as they are needed.
    pub fn end(&self) {
        match &self.own {
            Some(client) => client.close(),
            None => {
                if let Some(client) = CLIENT.get() {
                    client.close();
                }
            }
        }
    }
}

// `run_on`'s future holds the client's, which is large: boxed here, it is a
// pointer in every future that awaits a statement, so the IMAP session's
// future stays small enough for a test thread's stack in a debug build.
impl Executor for Pool {
    fn run(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        Box::pin(async move { run_on(self.raw()?, statement, false).await })
    }

    fn run_unindexed(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        Box::pin(async move { run_on(self.raw()?, statement, true).await })
    }
}

/// A named lock held on the server. Dropping it gives it up too, by
/// closing its connection.
pub struct Lock(hoie::LockGuard);

impl Lock {
    pub fn name(&self) -> &str {
        self.0.name()
    }

    pub async fn unlock(self) -> DbResult<()> {
        self.0.unlock().await.map_err(DbError::from)
    }
}

// ---------------------------------------------------------------------------
// Transactions
// ---------------------------------------------------------------------------

/// An exclusive transaction. See [`Pool::begin`] and [`with_transaction`].
pub struct Tx {
    transaction: hoie::Transaction,
}

impl Executor for Tx {
    fn run(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        Box::pin(run_on(&self.transaction, statement, false))
    }

    fn run_unindexed(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        Box::pin(run_on(&self.transaction, statement, true))
    }
}

impl Tx {
    /// Makes the transaction's writes permanent; when this returns `Ok`
    /// they are on disk. An error means it was rolled back.
    pub async fn commit(self) -> DbResult<()> {
        self.transaction.commit().await.map_err(DbError::from)
    }

    pub async fn rollback(self) -> DbResult<()> {
        self.transaction.rollback().await.map_err(DbError::from)
    }

    /// The client's transaction, for savepoints and schema changes.
    pub fn raw(&self) -> &hoie::Transaction {
        &self.transaction
    }
}

impl Executor for Option<&Tx> {
    fn run(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        let fut: BoxFuture<'_, DbResult<QueryResult>> = match *self {
            Some(tx) => Box::pin(tx.run(statement)),
            None => Box::pin(pool().run(statement)),
        };
        fut
    }

    fn run_unindexed(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        let fut: BoxFuture<'_, DbResult<QueryResult>> = match *self {
            Some(tx) => Box::pin(tx.run_unindexed(statement)),
            None => Box::pin(pool().run_unindexed(statement)),
        };
        fut
    }
}

impl<E: Executor> Executor for &E {
    fn run(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        (**self).run(statement)
    }

    fn run_unindexed(&self, statement: Statement) -> impl Future<Output = DbResult<QueryResult>> + Send {
        (**self).run_unindexed(statement)
    }
}

/// Runs `work` in an exclusive transaction on the process-wide pool:
/// commits when it succeeds, rolls back when it fails, and returns the
/// work's error. Nothing else writes meanwhile, so `work` needs no locks of
/// its own (no `FOR UPDATE`, no advisory lock) and must write through the
/// transaction it is given only.
///
/// ```ignore
/// let promoted = with_transaction(|tx| Box::pin(async move {
///     let claim = tx.first(Query::table("domain_claims").index(schema::INDEX_DOMAIN_CLAIMS_NAME_USER, KeyRange::eq([claims.val("name", name)]))).await?;
///     // … writes through `tx` …
///     Ok::<_, DbError>(claim.is_some())
/// })).await?;
/// ```
pub async fn with_transaction<T, E, F>(work: F) -> Result<T, E>
where
    E: From<DbError>,
    F: for<'c> FnOnce(&'c Tx) -> BoxFuture<'c, Result<T, E>>,
{
    let tx = pool().begin().await?;
    match work(&tx).await {
        Ok(value) => {
            tx.commit().await?;
            Ok(value)
        }
        Err(error) => {
            if let Err(rollback) = tx.rollback().await {
                crate::logger::warn_with("Rolling back a failed transaction failed", serde_json::json!({}), &rollback);
            }
            Err(error)
        }
    }
}

#[cfg(test)]
pub(crate) mod test_database {
    //! A database of the test process's own on the server
    //! `TEST_DATABASE_URL` names (an administrator's URL,
    //! `database://:<password>@<host>:5454`), installed as the process-wide
    //! pool with the schema up to date. Tests that need it run on [`run`]'s
    //! runtime and pass without doing anything when the variable is not set:
    //!
    //! ```ignore
    //! #[test]
    //! fn reads_back() {
    //!     test_database::run(async {
    //!         if !test_database::ready().await {
    //!             return;
    //!         }
    //!         // … through pool() …
    //!     })
    //! }
    //! ```

    use std::future::Future;
    use std::sync::LazyLock;

    use tokio::sync::OnceCell;

    static READY: OnceCell<bool> = OnceCell::const_new();

    /// The pool's connections belong to the runtime that opened them: every
    /// database test runs on this one.
    static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("a test runtime")
    });

    pub fn run<F: Future>(test: F) -> F::Output {
        RUNTIME.block_on(test)
    }

    /// The URL of a new, empty database on the test server; `None` without
    /// `TEST_DATABASE_URL`.
    pub async fn new_database_url(prefix: &str) -> Option<String> {
        let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("TEST_DATABASE_URL is not set: skipping a database test");
            return None;
        };
        let admin = hoie_database_client::Client::connect_url(&admin_url).await.expect("TEST_DATABASE_URL connects");
        let name = format!("{prefix}_{}_{}", std::process::id(), uuid::Uuid::new_v4().simple());
        admin.admin().create_database(&name, "test").await.expect("the test database is created");
        admin.close();
        drop_at_exit(&name);
        let server = admin_url.split_once('@').map(|(_, rest)| rest).unwrap_or(&admin_url);
        let server = server.split('?').next().unwrap_or(server);
        Some(format!("database://{name}:test@{server}?pool=8"))
    }

    /// The databases this process made, dropped when it exits.
    static CREATED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    extern "C" {
        fn atexit(callback: extern "C" fn()) -> std::os::raw::c_int;
    }

    fn drop_at_exit(name: &str) {
        let mut created = CREATED.lock().expect("the list of test databases");
        if created.is_empty() {
            // SAFETY: registers a plain function with the C runtime.
            unsafe { atexit(drop_created_databases) };
        }
        created.push(name.to_string());
    }

    /// Drops the databases this process made, on a thread and runtime of its
    /// own: the test runtime may be winding down.
    extern "C" fn drop_created_databases() {
        let names = std::mem::take(&mut *CREATED.lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
        let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
            runtime.block_on(async {
                let admin = hoie_database_client::Client::connect_url(&admin_url).await?;
                for name in &names {
                    admin.admin().drop_database_if_exists(name).await?;
                }
                admin.close();
                Ok::<(), hoie_database_client::DbError>(())
            })
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("could not drop the test databases; drop them by hand");
        }
    }

    /// Whether the process-wide pool points at a fresh database whose schema
    /// is up to date.
    pub async fn ready() -> bool {
        *READY
            .get_or_init(|| async {
                let Some(url) = new_database_url("mail_unit").await else {
                    return false;
                };
                super::use_config(super::config_from_url(Some(&url)).expect("a usable URL")).expect("the pool is set up once");
                crate::postgres::migration::migrate().await.expect("the schema is created");
                true
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(url: Option<&str>) -> String {
        config_from_url(url).unwrap_err().to_string()
    }

    #[test]
    fn refuses_a_missing_or_unusable_url() {
        assert!(refusal(None).starts_with("The database is misconfigured:\n  - DATABASE_URL is not set"));
        assert!(refusal(Some("  ")).contains("DATABASE_URL is not set"));
        assert!(refusal(Some("postgres://postgres@localhost:5432/mail")).contains("must be a database:// URL"));
        assert!(refusal(Some("database://:admin@db:5454")).contains("must name a database"));
        assert!(refusal(Some("database://mail:pw@db:5454?pool=1")).contains("pool must be at least 2"));
        assert!(refusal(Some("database://mail:pw@db:5454?pool=0")).contains("DATABASE_URL is not usable"));
        assert!(refusal(Some("database://mail:pw@db:5454?nope=1")).contains("an unknown setting"));
        let both = refusal(Some("database://:pw@db:5454?pool=1"));
        assert!(both.contains("must name a database") && both.contains("pool must be at least 2"), "{both}");
    }

    #[test]
    fn keeps_the_old_pool_and_timeouts_unless_the_url_says() {
        let config = config_from_url(Some("database://mail:pw@db:5454")).unwrap();
        assert_eq!((config.database.as_str(), config.password.as_str()), ("mail", "pw"));
        assert_eq!((config.host.as_str(), config.port, config.pool_size), ("db", 5454, 10));
        assert_eq!((config.connect_timeout, config.statement_timeout), (Duration::from_secs(2), Duration::from_secs(30)));
        assert_eq!(config.name, "mail");
        let tuned = config_from_url(Some("database://mail:pw@db:5454?pool=4&statement_timeout=5&connect_timeout=1")).unwrap();
        assert_eq!(
            (tuned.pool_size, tuned.statement_timeout, tuned.connect_timeout),
            (4, Duration::from_secs(5), Duration::from_secs(1))
        );
    }

    #[test]
    fn a_transaction_commits_its_work_or_none_of_it() {
        use hoie_database_client::{KeyRange, Query};

        use crate::postgres::schema;

        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let users = schema::table("users");
            let named = |name: &str| {
                Query::table("users")
                    .index(schema::INDEX_USERS_USERNAME, KeyRange::eq([users.val("username", name)]))
            };
            let failed: Result<(), DbError> = with_transaction(|tx| {
                Box::pin(async move {
                    tx.insert(users.insert(&[("username", "rolled-back".into())])).await?;
                    Err(DbError::new("the work failed"))
                })
            })
            .await;
            assert_eq!(failed.unwrap_err().message, "the work failed");
            assert!(pool().first(named("rolled-back")).await.unwrap().is_none());

            let written = with_transaction(|tx| {
                Box::pin(async move {
                    let either: Option<&Tx> = Some(tx);
                    either.insert(users.insert(&[("username", "committed".into())])).await?;
                    // Read back inside: the transaction sees its own write.
                    tx.first(named("committed")).await
                })
            })
            .await
            .unwrap();
            assert!(written.is_some());
            assert!(None::<&Tx>.first(named("committed")).await.unwrap().is_some());
        })
    }

    #[test]
    fn check_indexed_statement_enforces_opt_in_and_forbids_unindexed_mails() {
        use hoie_database_client::{col, exists, scalar, val, Bound, KeyRange};

        // Unnamed, explicit .whole(), .reverse(), and unbounded index ranges are refused by default.
        assert!(check_indexed_statement(&Statement::Query(Query::table("users").planned()), false).is_err());
        assert!(check_indexed_statement(&Statement::Query(Query::table("users").whole()), false).is_err());
        assert!(check_indexed_statement(&Statement::Query(Query::table("users").planned().reverse()), false).is_err());
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("users").index("users_username_key", KeyRange::all())),
                false,
            )
            .is_err()
        );
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("users").index("users_username_key", KeyRange::eq::<Expr>([]))),
                false,
            )
            .is_err()
        );
        let mut multi_range = Query::table("users").planned();
        multi_range.access = Access::Primary { ranges: vec![KeyRange::eq([val("u1")]), KeyRange::all()], reverse: false };
        assert!(check_indexed_statement(&Statement::Query(multi_range), false).is_err());
        // Opting in allows non-mails tables.
        assert!(check_indexed_statement(&Statement::Query(Query::table("users").whole()), true).is_ok());

        // Single-sided bounded range (e.g. sessions expiry sweep) and empty ranges (0-row reads) stay allowed.
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("sessions").index(
                    "sessions_cookie_expires",
                    KeyRange { lower: Bound::Unbounded, upper: Bound::Included(vec![val(100)]), nulls: false },
                )),
                false,
            )
            .is_ok()
        );
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("mails").index_ranges("mails_user_date", [])),
                false,
            )
            .is_ok()
        );

        // Scalar Query::row() is allowed, while an unindexed subquery inside it is refused.
        assert!(check_indexed_statement(&Statement::Query(Query::row().select("n", val(1))), false).is_ok());
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::row().select("n", scalar(Query::table("mails").planned().select("id", col("mail_id"))))),
                true,
            )
            .is_err()
        );

        // `mails` never allows unindexed scans, even with opt-in, including in joins, subqueries, updates, deletes, and inserts.
        assert!(check_indexed_statement(&Statement::Query(Query::table("mails").planned()), true).is_err());
        assert!(check_indexed_statement(&Statement::Query(Query::table("mails").whole()), true).is_err());
        assert!(check_indexed_statement(&Statement::Query(Query::table("mails").planned().reverse()), true).is_err());
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("mails").index("mails_user_date", KeyRange::all())),
                true,
            )
            .is_err()
        );
        let bad_join = Query::table("users").key([val("u1")]).join(Query::table("mails").planned());
        assert!(check_indexed_statement(&Statement::Query(bad_join), true).is_err());
        let bad_subquery = Query::table("users")
            .key([val("u1")])
            .filter(exists(Query::table("mails").planned().filter(col("user_id").eq(val("u1")))));
        assert!(check_indexed_statement(&Statement::Query(bad_subquery), true).is_err());
        let bad_access_expr = Query::table("users").key([scalar(Query::table("mails").planned().select("id", col("mail_id")))]);
        assert!(check_indexed_statement(&Statement::Query(bad_access_expr), true).is_err());
        assert!(check_indexed_statement(&Statement::Update(Update::table("mails").planned().set("read", true)), true).is_err());
        assert!(check_indexed_statement(&Statement::Delete(Delete::from("mails").planned()), true).is_err());
        assert!(
            check_indexed_statement(
                &Statement::Insert(Insert::into("audit").from_query(Query::table("mails").planned().columns(["mail_id"]))),
                true,
            )
            .is_err()
        );
        assert!(
            check_indexed_statement(
                &Statement::Insert(
                    Insert::into("audit")
                        .columns(["x"])
                        .values([scalar(Query::table("mails").planned().select("id", col("mail_id")))])
                ),
                true,
            )
            .is_err()
        );
        assert!(
            check_indexed_statement(
                &Statement::Insert(
                    Insert::into("audit")
                        .columns(["x"])
                        .values([val(1)])
                        .on_conflict_update("x")
                        .update("x", scalar(Query::table("mails").planned().select("id", col("mail_id"))))
                ),
                true,
            )
            .is_err()
        );

        // Indexed, primary-key, ranged, and full-text search queries on `mails` are allowed.
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("mails").index("mails_user_date", KeyRange::eq([val("u1")]))),
                false,
            )
            .is_ok()
        );
        assert!(check_indexed_statement(&Statement::Query(Query::table("mails").key([val("m1")])), false).is_ok());
        assert!(
            check_indexed_statement(
                &Statement::Query(Query::table("mails").search("mails_search", [val("u1")], val("hello"))),
                false,
            )
            .is_ok()
        );
    }
}
