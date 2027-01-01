//! Database errors, with the SQLSTATE each one stands for.
//!
//! The rest of the server tests a failure by its Postgres SQLSTATE (`23505`
//! for a duplicate) and its constraint name (`mails_user_message_unique`,
//! `users_pkey`), so the database's own error codes are translated here, in
//! one place:
//!
//! | database code | SQLSTATE |
//! |---|---|
//! | `UniqueViolation` | `23505`; the primary key is named `<table>_pkey` |
//! | `ForeignKeyViolation` | `23503` |
//! | `NotNullViolation` | `23502`; the column is in `column` |
//! | `CheckViolation` | `23514`, or `22001` for a `<table>_<column>_length` check |
//! | `TypeMismatch` | `22P02` |
//! | `OutOfRange` | `22003` |
//! | `Arithmetic` | `22012` |
//! | `KeyTooLong` | `54000` |
//! | `NotFound` | `42P01` |
//! | `AlreadyExists` | `42P07` |
//! | `InvalidRequest` | `42601` |
//! | `LockTimeout` | `55P03` |
//! | `Timeout` | `57014` |
//! | `TransactionAborted` | `25P02` |
//! | `AccessDenied` | `28000` |
//! | `ProtocolMismatch` | `08P01` |
//! | `Connection` | none, as a lost connection had none |
//! | `Io` | `58030` |
//! | `Corrupt` | `XX001` |
//! | `Unavailable` | `57P03` |
//! | `Internal`, `WrongShard`, `SeveralShards` | `XX000` |
//! | `Conflict` | `40001` |
//! | `NotPrepared` | `26000` |
//! | `Unmet` | `P0002` |

use std::fmt;

use hoie_database_client as hoie;
use hoie_database_client::ErrorCode;

use super::schema;

/// A failed statement. `code` is the SQLSTATE the database's error stands
/// for ([`sqlstate_of`]); `kind` is the database's own code.
#[derive(Debug, Clone)]
pub struct DbError {
    pub message: String,
    pub code: Option<String>,
    pub kind: Option<ErrorCode>,
    pub detail: Option<String>,
    /// The unique index, check or foreign key the statement broke.
    pub constraint: Option<String>,
    pub table: Option<String>,
    /// The column a NOT NULL or length limit is on.
    pub column: Option<String>,
}

impl DbError {
    /// An error raised on this side, with no SQLSTATE.
    pub fn new(message: impl Into<String>) -> DbError {
        DbError { message: message.into(), code: None, kind: None, detail: None, constraint: None, table: None, column: None }
    }

    /// An error raised on this side that stands for this SQLSTATE.
    pub fn with_code(code: &str, message: impl Into<String>) -> DbError {
        DbError { code: Some(code.to_string()), ..DbError::new(message) }
    }

    /// A unique index or the primary key already holds the key (`23505`).
    pub fn is_unique_violation(&self) -> bool {
        self.code.as_deref() == Some("23505")
    }

    /// The connection to the database failed or was lost: the statement
    /// may or may not have taken effect.
    pub fn is_connection(&self) -> bool {
        self.kind == Some(ErrorCode::Connection)
    }
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DbError {}

pub type DbResult<T> = Result<T, DbError>;

/// The SQLSTATE a database error code stands for.
pub fn sqlstate_of(code: ErrorCode) -> Option<&'static str> {
    Some(match code {
        ErrorCode::UniqueViolation => "23505",
        ErrorCode::ForeignKeyViolation => "23503",
        ErrorCode::NotNullViolation => "23502",
        ErrorCode::CheckViolation => "23514",
        ErrorCode::TypeMismatch => "22P02",
        ErrorCode::OutOfRange => "22003",
        ErrorCode::Arithmetic => "22012",
        ErrorCode::KeyTooLong => "54000",
        ErrorCode::NotFound => "42P01",
        ErrorCode::AlreadyExists => "42P07",
        ErrorCode::InvalidRequest => "42601",
        ErrorCode::LockTimeout => "55P03",
        ErrorCode::Timeout => "57014",
        ErrorCode::TransactionAborted => "25P02",
        ErrorCode::AccessDenied => "28000",
        ErrorCode::ProtocolMismatch => "08P01",
        ErrorCode::Connection => return None,
        ErrorCode::Io => "58030",
        ErrorCode::Corrupt => "XX001",
        ErrorCode::Unavailable => "57P03",
        // The last two are of a sharded database, which this one is not. A
        // client from before them reads both as `Internal`.
        ErrorCode::Internal | ErrorCode::WrongShard | ErrorCode::SeveralShards => "XX000",
        ErrorCode::Conflict => "40001",
        ErrorCode::NotPrepared => "26000",
        ErrorCode::Unmet => "P0002",
    })
}

impl From<hoie::DbError> for DbError {
    fn from(error: hoie::DbError) -> DbError {
        let table = error.table.clone();
        let mut mapped = DbError {
            message: error.message,
            code: sqlstate_of(error.code).map(str::to_string),
            kind: Some(error.code),
            detail: None,
            constraint: error.constraint,
            table,
            column: None,
        };
        match error.code {
            ErrorCode::UniqueViolation => {
                if let (Some(hoie::PRIMARY), Some(table)) = (mapped.constraint.as_deref(), mapped.table.as_deref()) {
                    mapped.constraint = Some(format!("{table}_pkey"));
                }
            }
            // The database names the column where Postgres named it as the
            // column, not as a constraint.
            ErrorCode::NotNullViolation => mapped.column = mapped.constraint.take(),
            // A VARCHAR(n) limit is a check: Postgres refused the value as
            // too long for its type, naming no constraint.
            ErrorCode::CheckViolation => {
                let limit = mapped.constraint.as_deref().and_then(schema::length_limit);
                if let Some(limit) = limit {
                    mapped.code = Some("22001".to_string());
                    mapped.message = format!("value too long for type character varying({})", limit.max);
                    mapped.column = Some(limit.column.to_string());
                    mapped.constraint = None;
                }
            }
            _ => {}
        }
        mapped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duplicate_is_a_unique_violation_on_the_postgres_name() {
        let primary = DbError::from(hoie::DbError::new(ErrorCode::UniqueViolation, "dup").with_constraint("users", hoie::PRIMARY));
        assert_eq!((primary.code.as_deref(), primary.constraint.as_deref()), (Some("23505"), Some("users_pkey")));
        assert!(primary.is_unique_violation());
        let index = DbError::from(
            hoie::DbError::new(ErrorCode::UniqueViolation, "dup").with_constraint("mails", "mails_user_message_unique"),
        );
        assert_eq!(index.constraint.as_deref(), Some("mails_user_message_unique"));
        assert_eq!(index.table.as_deref(), Some("mails"));
    }

    #[test]
    fn a_length_check_is_a_value_too_long() {
        let error = DbError::from(
            hoie::DbError::new(ErrorCode::CheckViolation, "fails").with_constraint("spam_training", "spam_training_word_length"),
        );
        assert_eq!(error.code.as_deref(), Some("22001"));
        assert_eq!(error.message, "value too long for type character varying(100)");
        assert_eq!((error.column.as_deref(), error.constraint.as_deref()), (Some("word"), None));
        let other = DbError::from(
            hoie::DbError::new(ErrorCode::CheckViolation, "fails").with_constraint("domain_roles", "domain_roles_role_check"),
        );
        assert_eq!((other.code.as_deref(), other.constraint.as_deref()), (Some("23514"), Some("domain_roles_role_check")));
    }

    #[test]
    fn a_lost_connection_has_no_sqlstate() {
        let error = DbError::from(hoie::DbError::new(ErrorCode::Connection, "refused"));
        assert_eq!(error.code, None);
        assert!(error.is_connection());
        assert_eq!(DbError::from(hoie::DbError::new(ErrorCode::Timeout, "slow")).code.as_deref(), Some("57014"));
    }

    #[test]
    fn the_database_reports_violations_as_postgres_did() {
        use hoie_database_client::{Insert, Value};

        use crate::database::pool::{pool, test_database, Executor};

        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let users = schema::table("users");
            let user = pool()
                .first(users.insert(&[("username", "violations".into())]).returning(["user_id"]))
                .await
                .unwrap()
                .unwrap()
                .text("user_id");
            let failure = |insert: Insert| async move { pool().insert(insert).await.unwrap_err() };

            let duplicate = failure(users.insert(&[("username", "violations".into())])).await;
            assert_eq!((duplicate.code.as_deref(), duplicate.constraint.as_deref()), (Some("23505"), Some("users_username_key")));
            let primary = failure(users.insert(&[("user_id", user.as_str().into()), ("username", "other".into())])).await;
            assert_eq!(primary.constraint.as_deref(), Some("users_pkey"));
            let too_long = failure(
                schema::table("spam_training").insert(&[("user_id", user.as_str().into()), ("word", "x".repeat(101).into())]),
            )
            .await;
            assert_eq!((too_long.code.as_deref(), too_long.column.as_deref()), (Some("22001"), Some("word")));
            let orphan = failure(schema::table("mails").insert(&[
                ("user_id", "22222222-2222-4222-8222-222222222222".into()),
                ("message_id", "<orphan@test>".into()),
                ("thread_subject_key", schema::thread_subject_key("").into()),
            ]))
            .await;
            assert_eq!((orphan.code.as_deref(), orphan.constraint.as_deref()), (Some("23503"), Some("mails_user_id_fkey")));
            let missing = failure(Insert::into("users").set("username", Value::Null)).await;
            assert_eq!((missing.code.as_deref(), missing.column.as_deref()), (Some("23502"), Some("username")));
            let not_a_uuid = failure(schema::table("mails").insert(&[
                ("user_id", "nope".into()),
                ("message_id", "<x@test>".into()),
                ("thread_subject_key", schema::thread_subject_key("").into()),
            ]))
            .await;
            assert_eq!(not_a_uuid.code.as_deref(), Some("22P02"));
        })
    }
}
