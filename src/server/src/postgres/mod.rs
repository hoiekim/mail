//! The database layer: the pool and transactions, the values that cross to
//! and from the database, the declared schema and its migration, and the
//! repositories every other module reads and writes through.
//!
//! The database is hoie-database, reached at `DATABASE_URL`. The module
//! keeps the name it had when the database was PostgreSQL, as do the
//! SQLSTATEs errors carry ([`error`]).

pub mod error;
pub mod initialize;
pub mod migration;
pub mod pool;
pub mod repositories;
pub mod schema;
pub mod values;

use hoie_database_client::{col, Expr};

pub use error::{DbError, DbResult};
pub use pool::{pool, with_transaction, Executor, Lock, Pool, Statement, Tx};
pub use values::{Param, QueryResult, Row};

/// Matches users that are not soft-deleted: `is_deleted` FALSE, or NULL in
/// rows from before the flag had a default.
pub fn not_deleted() -> Expr {
    col("is_deleted").is_not_true()
}
