//! Brings the database to the declared schema ([`schema::definitions`]) at
//! every start and with `mail-server migrate`: creates the tables, columns
//! and indexes that are missing, and changes nothing that is there.
//!
//! One process at a time does it, under the named lock [`MIGRATE_LOCK`].
//! An index added to a table that has rows is filled from them while every
//! writer waits (the database has no concurrent index build), so that work
//! happens here, before the server listens, not behind live traffic; on a
//! large `mails` it is worth running `mail-server migrate` before rolling
//! out a release that adds one.

use std::time::{Duration, Instant};

use hoie_database_client as hoie;
use hoie_database_client::{col, count, now, val, ColumnDef, Db, IndexDef, Query, TableDef, Type, Update, Value};
use serde_json::json;

use super::error::DbError;
use super::pool::{configure_pool, pool, Lock};
use super::repositories::mails::core::{fit_addresses, ADDRESS_KEY_BYTES};
use super::schema;
use super::values::{to_json, Param};
use crate::logger;

/// The named lock one process holds while it changes the schema.
pub const MIGRATE_LOCK: &str = "mail.migrate";

/// How long one schema statement may take: an index built over every
/// mail is the longest.
const MIGRATION_STATEMENT_TIMEOUT: Duration = Duration::from_secs(600);

const LOCK_POLL: Duration = Duration::from_secs(1);
const LOCK_SAY_EVERY: Duration = Duration::from_secs(10);
/// Long enough for another process's index builds to finish.
const LOCK_WAIT: Duration = Duration::from_secs(900);

/// What bringing the schema up to date did.
#[derive(Debug, Default)]
pub struct Migration {
    /// One line per table, column or index added, in the order they were.
    pub added: Vec<String>,
    /// What the database has that the schema does not declare, and what
    /// could not be added to a table that exists.
    pub warnings: Vec<String>,
}

/// The schema cannot be brought up to date: a column has another type.
#[derive(Debug)]
pub struct SchemaMismatch {
    pub problems: Vec<String>,
}

impl std::fmt::Display for SchemaMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Schema migration failed:")?;
        for problem in &self.problems {
            write!(f, "\n  - {problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for SchemaMismatch {}

/// A `NOT NULL` column added to a table that has rows needs a value for
/// them: one inferred from its type unless it declares a default.
fn with_inferred_default(column: ColumnDef) -> ColumnDef {
    if column.nullable || column.default.is_some() {
        return column;
    }
    match column.ty.clone() {
        Type::Bool => column.default(false),
        Type::Int => column.default(0i64),
        Type::Float => column.default(0.0),
        Type::Decimal(_) => column.default(Value::Decimal(0i64.into())),
        Type::Uuid => column.default_random_uuid(),
        Type::Json => column.default(Value::Json(json!({}))),
        Type::Timestamp => column.default_now(),
        Type::Date => column.default(Value::Date((hoie::Timestamp::now().micros().div_euclid(86_400_000_000)) as i32)),
        Type::List(_) => column.default(Value::List(Vec::new())),
        Type::Text | Type::Bytes => column.default(""),
    }
}

/// Stops the migration when rows already share a key the unique `index`
/// is about to forbid, naming every shared key.
async fn refuse_duplicate_keys<D: Db>(db: &D, table: &str, index: &IndexDef) -> anyhow::Result<()> {
    // A key taken from a list per row has no single value to group by;
    // the database refuses the index whole if two rows share one.
    if index.keys.iter().any(|key| key.each) {
        return Ok(());
    }
    let keys: Vec<_> = index.keys.iter().map(|key| key.expr.clone()).collect();
    let mut query = Query::table(table);
    for key in &keys {
        query = query.filter(key.clone().is_not_null());
    }
    if let Some(filter) = &index.filter {
        query = query.filter(filter.clone());
    }
    query = query.group_by(keys.clone()).having(count().gt(1));
    for (position, key) in keys.iter().enumerate() {
        query = query.select(&format!("k{position}"), key.clone());
    }
    for key in &keys {
        query = query.order_by(key.clone());
    }
    let rows = db.query(query).await.map_err(DbError::from)?;
    if rows.is_empty() {
        return Ok(());
    }
    let shared: Vec<String> = rows
        .into_vec()
        .into_iter()
        .map(|row| {
            let values: Vec<String> = row.into_values().into_iter().map(|value| to_json(value).to_string()).collect();
            format!("\n  - {}", values.join(", "))
        })
        .collect();
    anyhow::bail!(
        "These keys of {table} are shared by more than one row, and {} makes them unique. Change the rows so no two share one, then start again:{}",
        index.name,
        shared.concat()
    )
}

/// The type rule: kinds are compared, a decimal's precision is not.
fn same_kind(a: &Type, b: &Type) -> bool {
    match (a, b) {
        (Type::Decimal(_), Type::Decimal(_)) => true,
        (Type::List(a), Type::List(b)) => same_kind(a, b),
        _ => a == b,
    }
}

/// The columns of `declared` that `found` holds with another type.
fn mismatches(declared: &[TableDef], found: &[TableDef]) -> Vec<String> {
    let mut problems = Vec::new();
    for table in declared {
        let Some(existing) = found.iter().find(|t| t.name == table.name) else {
            continue;
        };
        for column in &table.columns {
            if let Some(present) = existing.columns.iter().find(|c| c.name == column.name) {
                if !same_kind(&present.ty, &column.ty) {
                    problems.push(format!(
                        "{}.{} is {} in the database but {} in the schema",
                        table.name,
                        column.name,
                        present.ty.name(),
                        column.ty.name()
                    ));
                }
            }
        }
    }
    problems
}

/// The address lists of a mail, each fitted on write (`fit_addresses`).
const ADDRESS_LISTS: [&str; 5] = ["from_address", "to_address", "cc_address", "bcc_address", "envelope_to"];

/// Fits every stored address over [`ADDRESS_KEY_BYTES`] to it, as a write
/// fits one now, and gives the number of mails changed. Mail stored before
/// the account summaries holds addresses of up to 1,800 bytes, which a
/// summary's group could not: one would fail the summary's creation. A
/// changed mail's `updated` moves, so a client reading changes gets it again.
async fn fit_stored_addresses<D: Db>(db: &D) -> anyhow::Result<usize> {
    let long = Query::table("mails")
        .whole()
        .each("address", schema::recipient_addresses().list_concat(schema::sender_addresses()))
        .filter(col("address").octet_length().gt(ADDRESS_KEY_BYTES as i64))
        .columns(["mail_id"])
        .distinct();
    let ids = db.query(long).await.map_err(DbError::from)?;
    let mails = schema::table("mails");
    let mut changed = 0;
    for row in ids.into_vec() {
        let id = row.value("mail_id").map_err(DbError::from)?.clone();
        let Some(mail) = db.get("mails", [val(id.clone())]).await.map_err(DbError::from)? else {
            continue;
        };
        let mut update = Update::table("mails").key([val(id)]);
        let mut fitted = false;
        for column in ADDRESS_LISTS {
            let mut list = to_json(mail.value(column).map_err(DbError::from)?.clone());
            if fit_addresses(&mut list) {
                update = update.set(column, mails.val(column, Param::Json(list)));
                fitted = true;
            }
        }
        if fitted {
            db.update(update.set("updated", now())).await.map_err(DbError::from)?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Brings `db` up to the declared schema. The caller holds [`MIGRATE_LOCK`].
/// Each table, column and index is its own statement, so a failure leaves
/// what was added before it, and the next run carries on from there.
async fn bring_up_to_date<D: Db>(db: &D) -> anyhow::Result<Migration> {
    let found = db.describe().await.map_err(DbError::from)?;
    let declared = schema::definitions();
    let problems = mismatches(&declared, &found);
    if !problems.is_empty() {
        return Err(SchemaMismatch { problems }.into());
    }

    let mut migration = Migration::default();
    let mut added = |line: String| migration.added.push(line);
    let mut warnings = Vec::new();
    let mut addresses_fitted = false;
    for table in declared {
        let Some(existing) = found.iter().find(|t| t.name == table.name) else {
            let name = table.name.clone();
            db.create_table(table).await.map_err(DbError::from)?;
            added(format!("table {name} created"));
            continue;
        };
        for column in &table.columns {
            if existing.column_index(&column.name).is_none() {
                db.add_column(&table.name, with_inferred_default(column.clone())).await.map_err(DbError::from)?;
                added(format!("column {}.{} added", table.name, column.name));
            }
        }
        for present in &existing.columns {
            if table.column_index(&present.name).is_none() {
                warnings.push(format!("Extra column in database: {}.{} (not in the schema)", table.name, present.name));
            }
        }
        for index in &table.indexes {
            if existing.find_index(&index.name).is_some() {
                continue;
            }
            if index.unique {
                refuse_duplicate_keys(db, &table.name, index).await?;
            }
            if schema::ACCOUNT_SUMMARIES.contains(&index.name.as_str()) && !addresses_fitted {
                let changed = fit_stored_addresses(db).await?;
                if changed > 0 {
                    added(format!("addresses fitted to {ADDRESS_KEY_BYTES} bytes in mails: {changed}"));
                }
                addresses_fitted = true;
            }
            db.create_index(&table.name, index.clone()).await.map_err(DbError::from)?;
            added(format!("index {} created on {}", index.name, table.name));
        }
        for foreign_key in &table.foreign_keys {
            if !existing.foreign_keys.iter().any(|present| present.name == foreign_key.name) {
                warnings.push(format!(
                    "Foreign key {} is not in the database: one cannot be added to a table that exists",
                    foreign_key.name
                ));
            }
        }
        for check in &table.checks {
            if !existing.checks.iter().any(|present| present.name == check.name) {
                warnings.push(format!("Check {} is not in the database: one cannot be added to a table that exists", check.name));
            }
        }
    }
    migration.warnings = warnings;
    Ok(migration)
}

/// Takes [`MIGRATE_LOCK`], waiting while another process holds it.
async fn take_lock() -> anyhow::Result<Lock> {
    let started = Instant::now();
    let mut said: Option<Instant> = None;
    loop {
        if let Some(lock) = pool().try_lock(MIGRATE_LOCK).await? {
            return Ok(lock);
        }
        if started.elapsed() >= LOCK_WAIT {
            anyhow::bail!(
                "another process has held the schema lock ({MIGRATE_LOCK}) for {} seconds",
                LOCK_WAIT.as_secs()
            );
        }
        if said.is_none_or(|at| at.elapsed() >= LOCK_SAY_EVERY) {
            logger::info("[Migration] Waiting for another process to finish bringing the schema up to date", json!({}));
            said = Some(Instant::now());
        }
        tokio::time::sleep(LOCK_POLL).await;
    }
}

/// Brings the pool's database up to the declared schema under
/// [`MIGRATE_LOCK`]. The caller reports what was added.
pub async fn migrate() -> anyhow::Result<Migration> {
    let lock = take_lock().await?;
    // Statements of their own, with the time an index build over every
    // mail takes.
    let mut config = pool().raw()?.config().clone();
    config.statement_timeout = MIGRATION_STATEMENT_TIMEOUT;
    config.pool_size = 1;
    let client = hoie::Client::lazy(config);
    let result = bring_up_to_date(&client).await;
    client.close();
    if let Err(error) = lock.unlock().await {
        logger::warn_with("[Migration] Giving up the schema lock failed", json!({}), &error);
    }
    result
}

/// `mail-server migrate`: reads `DATABASE_URL` (checked as at a start),
/// brings the schema up to date, prints what it added and then
/// `the schema is up to date`, with warnings on standard error. It needs
/// no other setting and starts nothing else. Returns the exit code.
pub fn command() -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("the runtime starts");
    let outcome = runtime.block_on(async {
        configure_pool()?;
        pool().ping().await.map_err(|error| anyhow::anyhow!("Could not reach the database: {error}"))?;
        migrate().await
    });
    pool().end();
    match outcome {
        Ok(migration) => {
            for line in &migration.added {
                println!("{line}");
            }
            for warning in &migration.warnings {
                eprintln!("{warning}");
            }
            println!("the schema is up to date");
            0
        }
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use hoie_database_client::{Insert, KeyRange};

    use super::*;
    use crate::postgres::pool::test_database;
    use crate::postgres::repositories::mails::core::fit_address;

    #[test]
    fn a_column_of_another_type_stops_the_migration() {
        let declared = vec![TableDef::new("t").column(ColumnDef::new("a", Type::Int)).primary_key(["a"])];
        let found = vec![TableDef::new("t").column(ColumnDef::new("a", Type::Text)).primary_key(["a"])];
        assert_eq!(mismatches(&declared, &found), ["t.a is text in the database but int in the schema"]);
        assert!(mismatches(&declared, &declared).is_empty());
    }

    #[test]
    fn a_required_column_added_later_gets_a_default() {
        assert_eq!(with_inferred_default(ColumnDef::new("n", Type::Int)).default, ColumnDef::new("n", Type::Int).default(0i64).default);
        assert!(with_inferred_default(ColumnDef::new("t", Type::Text).nullable()).default.is_none());
    }

    /// A database of its own, on the test server, for one migration test.
    async fn scratch_client() -> Option<hoie::Client> {
        let url = test_database::new_database_url("mail_migrate").await?;
        Some(hoie::Client::lazy(super::super::pool::config_from_url(Some(&url)).expect("a usable URL")))
    }

    #[test]
    fn creates_the_schema_then_finds_nothing_to_add() {
        test_database::run(async {
            let Some(client) = scratch_client().await else {
                return;
            };
            let first = bring_up_to_date(&client).await.expect("the schema is created");
            assert_eq!(first.added.len(), schema::definitions().len());
            assert!(first.added.iter().all(|line| line.starts_with("table ")), "{:?}", first.added);
            assert!(first.warnings.is_empty(), "{:?}", first.warnings);
            let second = bring_up_to_date(&client).await.expect("the schema is checked");
            assert!(second.added.is_empty() && second.warnings.is_empty(), "{second:?}");
        })
    }

    #[test]
    fn adds_missing_columns_and_indexes_to_a_table_that_exists() {
        test_database::run(async {
            let Some(client) = scratch_client().await else {
                return;
            };
            let old_users = TableDef::new("users")
                .column(ColumnDef::new("user_id", Type::Uuid).default_random_uuid())
                .column(ColumnDef::new("username", Type::Text))
                .column(ColumnDef::new("search_vector", Type::Text).nullable())
                .primary_key(["user_id"]);
            client.create_table(old_users).await.unwrap();
            client.insert(Insert::into("users").set("username", "ann")).await.unwrap();
            let migration = bring_up_to_date(&client).await.expect("the table is brought up to date");
            assert!(migration.added.contains(&"column users.password_version added".to_string()), "{:?}", migration.added);
            assert!(migration.added.contains(&"index users_username_key created on users".to_string()));
            assert!(migration.added.contains(&"table mails created".to_string()));
            assert!(migration.warnings.contains(&"Extra column in database: users.search_vector (not in the schema)".to_string()));
            assert!(migration.warnings.iter().any(|warning| warning.starts_with("Check users_username_length")));
            let row = client.query_one(Query::table("users")).await.unwrap();
            assert_eq!(row.get::<i64>("password_version").unwrap(), 1);
            assert!(!row.get::<bool>("is_deleted").unwrap());
        })
    }

    /// Mail stored before the account summaries may name an address too
    /// long for one: it is fitted first, the summaries are made, and the mail
    /// is counted under the fitted address.
    #[test]
    fn fits_stored_addresses_before_making_the_account_summaries() {
        test_database::run(async {
            let Some(client) = scratch_client().await else {
                return;
            };
            bring_up_to_date(&client).await.expect("the schema is created");
            for name in schema::ACCOUNT_SUMMARIES {
                client.drop_index("mails", name).await.unwrap();
            }
            let ann = client.insert(Insert::into("users").set("username", "ann").returning(["user_id"])).await.unwrap();
            let user = ann.one().unwrap().value("user_id").unwrap().clone();
            let long = format!("{}@one.mail.test", "a".repeat(1500));
            let mails = schema::table("mails");
            let addresses = |list: serde_json::Value| mails.val("to_address", Param::Json(list));
            let insert = Insert::into("mails")
                .set("user_id", val(user.clone()))
                .set("message_id", "<long@one.mail.test>")
                .set("thread_subject_key", schema::thread_subject_key(""))
                .set("from_address", addresses(json!([{ "address": long }])))
                .set("to_address", addresses(json!([{ "address": long }, { "address": "b@one.mail.test" }])));
            client.insert(insert).await.unwrap();
            let short = client
                .insert(
                    Insert::into("mails")
                        .set("user_id", val(user.clone()))
                        .set("message_id", "<short@one.mail.test>")
                        .set("thread_subject_key", schema::thread_subject_key(""))
                        .set("to_address", addresses(json!([{ "address": "b@one.mail.test" }])))
                        .returning(["updated"]),
                )
                .await
                .unwrap();
            let short_updated = short.one().unwrap().value("updated").unwrap().clone();

            let migration = bring_up_to_date(&client).await.expect("the summaries are made");
            assert!(migration.added.contains(&"addresses fitted to 960 bytes in mails: 1".to_string()), "{:?}", migration.added);
            for name in schema::ACCOUNT_SUMMARIES {
                assert!(migration.added.contains(&format!("index {name} created on mails")), "{:?}", migration.added);
            }
            let fitted = fit_address(&long);
            let stored = client.query_one(Query::table("mails").filter(col("message_id").eq("<long@one.mail.test>"))).await.unwrap();
            let column = |name: &str| to_json(stored.value(name).unwrap().clone());
            assert_eq!(column("from_address"), json!([{ "address": fitted }]));
            assert_eq!(column("to_address"), json!([{ "address": fitted }, { "address": "b@one.mail.test" }]));
            // The other mail is left as it was.
            let other = client.query_one(Query::table("mails").filter(col("message_id").eq("<short@one.mail.test>"))).await.unwrap();
            assert_eq!(other.value("updated").unwrap(), &short_updated);

            let accounts = Query::table("mails")
                .index(schema::INDEX_MAILS_RECEIVED_ACCOUNTS, KeyRange::eq([val(user)]))
                .columns(["address", "count"]);
            let counted: Vec<(String, i64)> = client
                .query(accounts)
                .await
                .unwrap()
                .into_vec()
                .into_iter()
                .map(|row| (row.get("address").unwrap(), row.get("count").unwrap()))
                .collect();
            let mut expected = vec![("b@one.mail.test".to_string(), 2), (fitted, 1)];
            expected.sort();
            assert_eq!(counted, expected);
            let again = bring_up_to_date(&client).await.expect("the schema is checked");
            assert!(again.added.is_empty(), "{again:?}");
        })
    }

    #[test]
    fn refuses_a_unique_index_over_duplicate_rows_and_adds_nothing_for_it() {
        test_database::run(async {
            let Some(client) = scratch_client().await else {
                return;
            };
            let old_users = TableDef::new("users")
                .column(ColumnDef::new("user_id", Type::Uuid).default_random_uuid())
                .column(ColumnDef::new("username", Type::Text))
                .primary_key(["user_id"]);
            client.create_table(old_users).await.unwrap();
            for _ in 0..2 {
                client.insert(Insert::into("users").set("username", "ann")).await.unwrap();
            }
            let error = bring_up_to_date(&client).await.unwrap_err().to_string();
            assert!(error.contains("users_username_key") && error.contains("\"ann\""), "{error}");
            let users = client.describe_table("users").await.unwrap().unwrap();
            assert!(users.find_index(schema::INDEX_USERS_USERNAME).is_none());
            assert!(users.column_index("password").is_some(), "columns before the index stay added");
        })
    }
}
