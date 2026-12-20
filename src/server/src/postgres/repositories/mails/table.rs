//! Statement builders and the table wrapper (`Table`) the mail and mailbox
//! repositories write through.
//!
//! The builders are pure: each returns the [`Statement`] it would run, so a
//! test can look at it, and [`run`] / [`run_in`] carry it out. A `Table`
//! statement reads through the primary key or the declared index that its
//! equalities bind ([`Table::rows_for`]), and names that way in.
//!
//! ```ignore
//! let rows = mails_table()
//!     .update_where(
//!         &[("mail_id", Filter::any_of(&mail_ids))],
//!         &[("expunged", true.into()), ("updated", SetValue::DbNow), ("modseq", modseq.into())],
//!         &["mail_id"],
//!     )
//!     .await?;
//! ```

// `DbError`, the crate's error type, is 152 bytes; the synchronous builders
// here return it as the async repositories do. Boxing it is `error.rs`'s call.
#![allow(clippy::result_large_err)]

use std::collections::HashSet;

use hoie_database_client::{col, count, now, val, Delete, Expr, IndexKind, Insert, KeyRange, Query, Update, Value as DbValue};
use serde_json::{Map, Value};

use crate::postgres::schema::{self, TableSchema};
use crate::postgres::{DbError, DbResult, Executor, Param, Statement, Tx};

/// One result row, column name to value, in select order.
pub type Record = Map<String, Value>;

/// The rows a statement returned and the count it reported.
#[derive(Debug, Clone, Default)]
pub struct Rows {
    pub rows: Vec<Record>,
    /// Rows returned by a query, or written by an insert, update or delete.
    pub row_count: Option<u64>,
}

/// Runs one statement on the pool. Every statement the mail and mailbox
/// repositories issue goes through here or [`run_in`].
pub async fn run(statement: impl Into<Statement>) -> DbResult<Rows> {
    run_in(None, statement).await
}

/// Runs one statement in `tx`, or on the pool when `None`.
pub async fn run_in(tx: Option<&Tx>, statement: impl Into<Statement>) -> DbResult<Rows> {
    let statement = statement.into();
    #[cfg(test)]
    if let Some(scripted) = script::intercept(&statement) {
        return scripted;
    }
    let result = tx.run(statement).await?;
    Ok(Rows {
        row_count: result.row_count,
        rows: result.rows.into_iter().map(|row| row.into_map()).collect(),
    })
}

/// A value in an UPDATE's data bag.
#[derive(Debug, Clone, PartialEq)]
pub enum SetValue {
    Value(Param),
    /// Stamped from the database clock (`now()`). Keeps every mutation on
    /// one timeline: the `?since=` delta cursor reads the database clock
    /// too.
    DbNow,
}

impl<T: Into<Param>> From<T> for SetValue {
    fn from(value: T) -> SetValue {
        SetValue::Value(value.into())
    }
}

/// A comparison operator for [`Filter::Compare`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CompareOp {
    fn apply(self, column: Expr, value: Expr) -> Expr {
        match self {
            CompareOp::Eq => column.eq(value),
            CompareOp::Lt => column.lt(value),
            CompareOp::Le => column.le(value),
            CompareOp::Gt => column.gt(value),
            CompareOp::Ge => column.ge(value),
        }
    }
}

/// One predicate of an UPDATE or DELETE.
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    /// The caller named the column and had no value for it. A mutation never
    /// runs with one of these: dropping the predicate would widen the
    /// statement to every row the remaining ones match.
    Missing,
    /// `column = value`. A NULL value matches nothing, as `= NULL` did.
    Equals(Param),
    /// `column <op> value`, and `column IS NOT NULL` when `not_null`.
    Compare { op: CompareOp, value: Option<Param>, not_null: bool },
    /// `column IN (…)`, and `column IS NOT NULL` when `not_null`.
    In { values: Option<Vec<Param>>, not_null: bool },
    /// `column IS NULL`.
    IsNull,
    /// `column IS NOT TRUE`: FALSE or NULL, the soft-delete test.
    IsNotTrue,
}

impl Filter {
    /// `column IN (…)` over the given values.
    pub fn any_of<T: Clone + Into<Param>>(values: &[T]) -> Filter {
        Filter::In { values: Some(values.iter().cloned().map(Into::into).collect()), not_null: false }
    }

    pub fn compare(op: CompareOp, value: impl Into<Param>) -> Filter {
        Filter::Compare { op, value: Some(value.into()), not_null: false }
    }

    /// A plain equality on a value that may be absent; `None` is
    /// [`Filter::Missing`], which a mutation refuses.
    pub fn optional<T: Into<Param>>(value: Option<T>) -> Filter {
        match value {
            Some(value) => Filter::Equals(value.into()),
            None => Filter::Missing,
        }
    }
}

macro_rules! filter_from {
    ($($ty:ty),*) => {$(
        impl From<$ty> for Filter {
            fn from(value: $ty) -> Filter { Filter::Equals(Param::from(value)) }
        }
    )*};
}
filter_from!(&str, String, &String, i32, i64, u32, u64, usize, bool, f64, Param);

/// Checks the filters of a mutation, rejecting any bag that would produce a
/// wider statement than the caller asked for: one that names a column with
/// no value, or names nothing at all.
pub fn resolve_mutation_filters(method: &str, filters: &[(&str, Filter)]) -> DbResult<()> {
    let missing: Vec<&str> = filters
        .iter()
        .filter(|(_, filter)| {
            matches!(
                filter,
                Filter::Missing | Filter::Compare { value: None, .. } | Filter::In { values: None, .. }
            )
        })
        .map(|(column, _)| *column)
        .collect();
    if !missing.is_empty() {
        return Err(DbError::new(format!(
            "{method} received undefined for {} — refusing to run a mutation without the intended predicate",
            missing.join(", ")
        )));
    }
    if filters.is_empty() {
        return Err(DbError::new(format!("{method} requires at least one filter")));
    }
    Ok(())
}

/// What a predicate binds a key column to: one value, or any of several.
#[derive(Debug, Clone)]
enum KeyValues {
    One(DbValue),
    Any(Vec<DbValue>),
}

/// Each value once, in the order given: a repeated value would read its
/// rows twice where `IN` matched them once.
fn distinct_values(values: Vec<DbValue>) -> Vec<DbValue> {
    let mut seen = HashSet::new();
    values.into_iter().filter(|value| seen.insert(format!("{value:?}"))).collect()
}

/// The rows of `table` whose key columns hold the values `bound` gives
/// them, read through the primary key or the declared index that binds the
/// most of them from its first key on (a wholly bound unique key first, then
/// the most parts, then the primary key, then the index declared first),
/// and the columns that read binds. A partial, full-text or per-item index
/// is never chosen, since it does not hold every row. With nothing bound,
/// the server chooses from the filter.
fn bound_rows(table: &TableSchema, bound: &[(&str, KeyValues)]) -> (Query, Vec<String>) {
    let def = table.def();
    let lookup = |column: &str| bound.iter().find(|(name, _)| *name == column).map(|(_, values)| values);
    let mut candidates: Vec<(Option<&str>, Vec<&str>, bool)> =
        vec![(None, def.primary_key.iter().map(String::as_str).collect(), true)];
    for index in &def.indexes {
        if index.filter.is_some() || !matches!(index.kind, IndexKind::Ordered) {
            continue;
        }
        let columns: Vec<&str> = index
            .keys
            .iter()
            .map_while(|key| match &key.expr {
                Expr::Column(None, name) if !key.each => Some(name.as_str()),
                _ => None,
            })
            .collect();
        let whole_key = columns.len() == index.keys.len();
        candidates.push((Some(index.name.as_str()), columns, index.unique && whole_key));
    }

    // (rank, index name, key prefixes, the filter columns the key binds)
    type Choice<'a> = ((bool, usize, bool), Option<&'a str>, Vec<Vec<DbValue>>, Vec<&'a str>);
    let mut best: Option<Choice> = None;
    for (name, columns, unique) in candidates {
        let mut prefixes: Vec<Vec<DbValue>> = vec![Vec::new()];
        let mut used: Vec<&str> = Vec::new();
        let mut forked = false;
        for &column in &columns {
            match lookup(column) {
                Some(KeyValues::One(value)) => prefixes.iter_mut().for_each(|prefix| prefix.push(value.clone())),
                Some(KeyValues::Any(values)) if !forked => {
                    forked = true;
                    prefixes = prefixes
                        .into_iter()
                        .flat_map(|prefix| {
                            values.iter().map(move |value| prefix.iter().cloned().chain([value.clone()]).collect())
                        })
                        .collect();
                }
                _ => break,
            }
            used.push(column);
        }
        if used.is_empty() {
            continue;
        }
        let rank = (unique && used.len() == columns.len(), used.len(), name.is_none());
        if best.as_ref().is_none_or(|(best_rank, ..)| rank > *best_rank) {
            best = Some((rank, name, prefixes, used));
        }
    }

    let query = Query::table(table.name());
    match best {
        None => (query.planned(), Vec::new()),
        Some((_, None, prefixes, used)) => (query.keys(prefixes), used.iter().map(|c| c.to_string()).collect()),
        Some((_, Some(index), prefixes, used)) => (
            query.index_ranges(index, prefixes.into_iter().map(KeyRange::eq)),
            used.iter().map(|c| c.to_string()).collect(),
        ),
    }
}

/// The key values a mutation filter binds, if it is one an index can read.
/// A NULL binds nothing: `= NULL` matches no row, where an index key of
/// NULL would read the rows that hold NULL; and in an IN list it matches
/// nothing, so only the list's other values are read.
fn filter_key_values(table: &TableSchema, column: &str, filter: &Filter) -> Option<KeyValues> {
    match filter {
        Filter::Equals(value) | Filter::Compare { op: CompareOp::Eq, value: Some(value), .. } if !value.is_null() => {
            Some(KeyValues::One(table.value(column, value.clone())))
        }
        Filter::In { values: Some(values), .. } => {
            let values: Vec<DbValue> =
                values.iter().filter(|value| !value.is_null()).map(|value| table.value(column, value.clone())).collect();
            (!values.is_empty()).then(|| KeyValues::Any(distinct_values(values)))
        }
        _ => None,
    }
}

/// The filters that give key values, by position and column, and the key
/// values by column, as [`bound_rows`] takes them.
type BoundFilters<'a> = (Vec<(usize, &'a str)>, Vec<(&'a str, KeyValues)>);

/// The positions of the filters a read through `bound` consumed: for each
/// column it binds, the first filter that gave the column its key values,
/// which is the one [`bound_rows`] read. Any other filter on the column still
/// applies.
fn consumed(bound: &[(usize, &str)], used: &[String]) -> HashSet<usize> {
    used.iter()
        .filter_map(|column| bound.iter().find(|(_, name)| name == column).map(|(position, _)| *position))
        .collect()
}

/// The condition a mutation filter puts on its column. An empty IN list is
/// refused, as Postgres refused `col IN ()`.
fn filter_condition(table: &TableSchema, column: &str, filter: &Filter) -> DbResult<Expr> {
    let not_null = |not_null: bool, condition: Expr| {
        if not_null {
            col(column).is_not_null().and(condition)
        } else {
            condition
        }
    };
    Ok(match filter {
        Filter::IsNull => col(column).is_null(),
        Filter::IsNotTrue => col(column).is_not_true(),
        Filter::In { values, not_null: required } => {
            let values = values.as_deref().unwrap_or(&[]);
            if values.is_empty() {
                return Err(DbError::new(format!("IN filter for {column} requires a non-empty array")));
            }
            not_null(*required, table.in_list(column, values.iter().cloned()))
        }
        Filter::Compare { op, value, not_null: required } => {
            let value = table.val(column, value.clone().unwrap_or(Param::Null));
            not_null(*required, op.apply(col(column), value))
        }
        Filter::Equals(value) => table.eq(column, value.clone()),
        Filter::Missing => table.eq(column, Param::Null),
    })
}

/// The rows a mutation's filters match: the way in they bind, and a filter
/// for the rest.
fn mutation_rows(table: &TableSchema, filters: &[(&str, Filter)]) -> DbResult<Query> {
    let (positions, bound): BoundFilters = filters
        .iter()
        .enumerate()
        .filter_map(|(position, (column, filter))| {
            filter_key_values(table, column, filter).map(|values| ((position, *column), (*column, values)))
        })
        .unzip();
    let (mut query, used) = bound_rows(table, &bound);
    let consumed = consumed(&positions, &used);
    for (position, (column, filter)) in filters.iter().enumerate() {
        let condition = filter_condition(table, column, filter)?;
        if !consumed.contains(&position) {
            query = query.filter(condition);
        }
    }
    Ok(query)
}

/// One predicate of a SELECT.
#[derive(Debug, Clone, PartialEq)]
pub enum SelectFilter {
    /// `column = value`; a NULL value reads as `column IS NULL`.
    Equals(Param),
    /// The json column contains this document (Postgres's `@>`). This is
    /// how a mail is found by one of its attachments.
    Contains(Value),
}

impl<T: Into<Param>> From<T> for SelectFilter {
    fn from(value: T) -> SelectFilter {
        SelectFilter::Equals(value.into())
    }
}

/// The rows of `table` matching the select filters: the way in their
/// equalities bind, and a filter for the rest.
fn select_rows(table: &TableSchema, filters: &[(&str, SelectFilter)]) -> Query {
    let (positions, bound): BoundFilters = filters
        .iter()
        .enumerate()
        .filter_map(|(position, (column, filter))| match filter {
            SelectFilter::Equals(value) if !value.is_null() => {
                Some(((position, *column), (*column, KeyValues::One(table.value(column, value.clone())))))
            }
            _ => None,
        })
        .unzip();
    let (mut query, used) = bound_rows(table, &bound);
    let consumed = consumed(&positions, &used);
    for (position, (column, filter)) in filters.iter().enumerate() {
        if consumed.contains(&position) {
            continue;
        }
        query = query.filter(match filter {
            SelectFilter::Equals(Param::Null) => col(column).is_null(),
            SelectFilter::Equals(value) => table.eq(column, value.clone()),
            SelectFilter::Contains(document) => col(column).json_contains(val(DbValue::Json(document.clone().into()))),
        });
    }
    query
}

fn limit_of(limit: i64) -> u64 {
    u64::try_from(limit).unwrap_or(0)
}

/// One table: its name, its primary key, and the statements the repositories
/// run against it.
#[derive(Debug, Clone, Copy)]
pub struct Table {
    pub name: &'static str,
    pub primary_key: &'static str,
}

impl Table {
    fn schema(&self) -> &'static TableSchema {
        schema::table(self.name)
    }

    /// The table's columns in declaration order, from the declared schema.
    pub fn columns(&self) -> Vec<&'static str> {
        self.schema().columns()
    }

    /// The builders stamp `updated` only where the schema declares the column.
    fn stamp_updated(&self) -> bool {
        self.schema().has_column("updated")
    }

    /// The rows the select filters match, read through the way in their
    /// equalities bind. See the module's notes.
    pub fn rows_for(&self, filters: &[(&str, SelectFilter)]) -> Query {
        select_rows(self.schema(), filters)
    }

    pub fn prepare_select(
        &self,
        columns: Option<&[&str]>,
        filters: &[(&str, SelectFilter)],
        limit: Option<i64>,
    ) -> Statement {
        let mut query = self.rows_for(filters);
        if let Some(columns) = columns {
            query = query.columns(columns.iter().copied());
        }
        if let Some(limit) = limit {
            query = query.limit(limit_of(limit));
        }
        query.into()
    }

    /// Every row matching the filters.
    pub async fn query(&self, filters: &[(&str, SelectFilter)]) -> DbResult<Vec<Record>> {
        Ok(run(self.prepare_select(None, filters, None)).await?.rows)
    }

    pub fn prepare_count(&self, filters: &[(&str, SelectFilter)]) -> Statement {
        self.rows_for(filters).select("count", count()).into()
    }

    pub async fn count(&self, filters: &[(&str, SelectFilter)]) -> DbResult<i64> {
        let result = run(self.prepare_count(filters)).await?;
        Ok(result.rows.first().and_then(|row| row.get("count")).and_then(Value::as_i64).unwrap_or(0))
    }

    /// The statement `query_one` runs. A column the table does not declare
    /// fails here instead of as a database error at run time.
    pub fn prepare_query_one(
        &self,
        filters: &[(&str, SelectFilter)],
        columns: Option<&[&str]>,
    ) -> DbResult<Statement> {
        if let Some(columns) = columns {
            let known = self.columns();
            let unknown: Vec<&str> = columns.iter().copied().filter(|column| !known.contains(column)).collect();
            if !unknown.is_empty() {
                return Err(DbError::new(format!(
                    "queryOne: unknown columns {} for table {}",
                    unknown.join(", "),
                    self.name
                )));
            }
        }
        Ok(self.prepare_select(columns, filters, Some(1)))
    }

    /// The first row matching the filters, whole or projected to `columns`.
    pub async fn query_one(
        &self,
        filters: &[(&str, SelectFilter)],
        columns: Option<&[&str]>,
    ) -> DbResult<Option<Record>> {
        let query = self.prepare_query_one(filters, columns)?;
        Ok(run(query).await?.rows.into_iter().next())
    }

    /// An insert of one row, each value typed by its column, `updated`
    /// stamped from the database clock where the table has it. `["*"]`
    /// returns the whole row.
    pub fn prepare_insert(&self, data: &[(&str, Param)], returning: &[&str]) -> Statement {
        let table = self.schema();
        let mut insert = Insert::into(self.name);
        if self.stamp_updated() {
            insert = insert.set("updated", now());
        }
        for (column, value) in data {
            insert = insert.set(column, table.val(column, value.clone()));
        }
        insert.returning(returning.iter().copied()).into()
    }

    /// Inserts one row; `None` when nothing came back.
    pub async fn insert(&self, data: &[(&str, Param)], returning: &[&str]) -> DbResult<Option<Record>> {
        Ok(run(self.prepare_insert(data, returning)).await?.rows.into_iter().next())
    }

    /// The rows whose primary key column (`self.primary_key`) holds this
    /// value.
    fn by_primary_key(&self, primary_key_value: Param) -> Query {
        let table = self.schema();
        let bound = [(self.primary_key, KeyValues::One(table.value(self.primary_key, primary_key_value.clone())))];
        let (query, used) = bound_rows(table, &bound);
        if used.is_empty() {
            query.filter(table.eq(self.primary_key, primary_key_value))
        } else {
            query
        }
    }

    /// The update of the row with this primary key, or `None` when the data
    /// bag sets nothing. A `raw` entry is never written.
    pub fn prepare_update(
        &self,
        primary_key_value: Param,
        data: &[(&str, Param)],
        returning: &[&str],
    ) -> Option<Statement> {
        let data: Vec<(&str, Param)> =
            data.iter().filter(|(column, _)| *column != "raw").map(|(column, value)| (*column, value.clone())).collect();
        if data.is_empty() {
            return None;
        }
        let mut update = Update::rows(self.by_primary_key(primary_key_value));
        if self.stamp_updated() {
            update = update.set("updated", now());
        }
        let update = self.schema().assign(update, &data);
        Some(update.returning(returning.iter().copied()).into())
    }

    /// Updates the row with this primary key; `None` when no row matched or
    /// the data bag sets nothing.
    pub async fn update(
        &self,
        primary_key_value: Param,
        data: &[(&str, Param)],
        returning: &[&str],
    ) -> DbResult<Option<Record>> {
        let Some(query) = self.prepare_update(primary_key_value, data, returning) else {
            return Ok(None);
        };
        Ok(run(query).await?.rows.into_iter().next())
    }

    pub fn prepare_hard_delete(&self, primary_key_value: Param) -> Statement {
        Delete::rows(self.by_primary_key(primary_key_value)).returning([self.primary_key]).into()
    }

    pub async fn hard_delete(&self, primary_key_value: Param) -> DbResult<bool> {
        let result = run(self.prepare_hard_delete(primary_key_value)).await?;
        Ok(result.row_count.is_some_and(|count| count > 0))
    }

    pub fn prepare_delete_where(&self, filters: &[(&str, Filter)]) -> DbResult<Statement> {
        resolve_mutation_filters("deleteWhere", filters)?;
        let rows = mutation_rows(self.schema(), filters)?;
        Ok(Delete::rows(rows).returning([self.primary_key]).into())
    }

    /// Deletes every row matching the filters and returns how many there were.
    pub async fn delete_where(&self, filters: &[(&str, Filter)]) -> DbResult<u64> {
        let query = self.prepare_delete_where(filters)?;
        Ok(run(query).await?.row_count.unwrap_or(0))
    }

    /// The statement `update_where` runs; `None` when the data bag sets
    /// nothing.
    pub fn prepare_update_where(
        &self,
        filters: &[(&str, Filter)],
        data: &[(&str, SetValue)],
        returning: &[&str],
    ) -> DbResult<Option<Statement>> {
        resolve_mutation_filters("updateWhere", filters)?;
        if data.is_empty() {
            return Ok(None);
        }
        let table = self.schema();
        let mut update = Update::rows(mutation_rows(table, filters)?);
        for (column, value) in data {
            update = match value {
                SetValue::DbNow => update.set(column, now()),
                SetValue::Value(value) => update.set(column, table.val(column, value.clone())),
            };
        }
        Ok(Some(update.returning(returning.iter().copied()).into()))
    }

    /// Updates every row matching the filters and returns the `returning`
    /// columns of each.
    pub async fn update_where(
        &self,
        filters: &[(&str, Filter)],
        data: &[(&str, SetValue)],
        returning: &[&str],
    ) -> DbResult<Vec<Record>> {
        let Some(query) = self.prepare_update_where(filters, data, returning)? else {
            return Ok(Vec::new());
        };
        Ok(run(query).await?.rows)
    }
}

/// A scripted stand-in for the pool: unit tests hand it the results each
/// statement gets, and read back the statements that were issued.
#[cfg(test)]
pub(crate) mod script {
    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::{Arc, Mutex};

    use super::{DbResult, Rows, Statement};

    #[derive(Default)]
    struct Script {
        responses: VecDeque<DbResult<Rows>>,
        trace: Vec<Statement>,
    }

    tokio::task_local! {
        static SCRIPT: Arc<Mutex<Script>>;
    }

    pub(crate) fn intercept(statement: &Statement) -> Option<DbResult<Rows>> {
        SCRIPT
            .try_with(|script| {
                let mut script = script.lock().unwrap();
                script.trace.push(statement.clone());
                let at = script.trace.len();
                script
                    .responses
                    .pop_front()
                    .unwrap_or_else(|| panic!("no scripted response for statement {at}: {statement:?}"))
            })
            .ok()
    }

    /// A response of these rows, given as a JSON array of objects.
    pub(crate) fn rows(rows: serde_json::Value) -> DbResult<Rows> {
        let rows: Vec<super::Record> = rows
            .as_array()
            .expect("the rows are a JSON array")
            .iter()
            .map(|row| row.as_object().expect("a row is a JSON object").clone())
            .collect();
        Ok(Rows { row_count: Some(rows.len() as u64), rows })
    }

    /// A response with no rows that reports `count` rows affected.
    pub(crate) fn affected(count: u64) -> DbResult<Rows> {
        Ok(Rows { rows: Vec::new(), row_count: Some(count) })
    }

    /// A failed statement with this SQLSTATE.
    pub(crate) fn fault(code: &str) -> DbResult<Rows> {
        Err(super::DbError { code: Some(code.to_string()), ..super::DbError::new(format!("scripted fault {code}")) })
    }

    /// Runs `work` with every statement answered from `responses` in order,
    /// and returns its output with the statements it issued.
    pub(crate) async fn with_script<F: Future>(
        responses: Vec<DbResult<Rows>>,
        work: F,
    ) -> (F::Output, Vec<Statement>) {
        let script = Arc::new(Mutex::new(Script { responses: responses.into(), trace: Vec::new() }));
        let output = SCRIPT.scope(script.clone(), work).await;
        let trace = std::mem::take(&mut script.lock().unwrap().trace);
        (output, trace)
    }
}

#[cfg(test)]
mod tests {
    use hoie_database_client::Access;
    use serde_json::json;

    use super::script::with_script;
    use super::*;
    use crate::postgres::pool::test_database;
    use crate::postgres::schema::{INDEX_MAILBOXES_PARENT, INDEX_MAILBOXES_USER_NAME, INDEX_MAILS_USER_MESSAGE, INDEX_MAILS_USER_SENT_UID};

    const USER_ID: &str = "11111111-1111-1111-1111-111111111111";
    const MAIL_ID: &str = "22222222-2222-2222-2222-222222222222";

    const MAILS: Table = Table { name: "mails", primary_key: "mail_id" };
    const MAILBOXES: Table = Table { name: "mailboxes", primary_key: "mailbox_id" };
    const MAILBOX_UIDS: Table = Table { name: "mail_mailbox_uid", primary_key: "user_id" };

    fn refusal(method: &str, filters: &[(&str, Filter)]) -> String {
        resolve_mutation_filters(method, filters).expect_err("the filters are refused").message
    }

    /// The way into the table a statement reads by.
    fn access(statement: &Statement) -> &Access {
        match statement {
            Statement::Query(query) => &query.access,
            Statement::Update(update) => &update.rows.access,
            Statement::Delete(delete) => &delete.rows.access,
            Statement::Insert(_) => panic!("an insert reads no rows"),
        }
    }

    fn index_name(statement: &Statement) -> Option<&str> {
        match access(statement) {
            Access::Index { index, .. } => Some(index),
            _ => None,
        }
    }

    // resolve_mutation_filters rejects an undefined filter value

    #[test]
    fn refuses_rather_than_dropping_the_predicate_and_widening_the_statement() {
        let message = refusal("updateWhere", &[("mail_id", Filter::Missing), ("user_id", USER_ID.into())]);
        assert!(message.contains("updateWhere received undefined for mail_id"));
    }

    #[test]
    fn names_the_calling_method() {
        let message = refusal("deleteWhere", &[("mail_id", Filter::Missing), ("user_id", USER_ID.into())]);
        assert!(message.contains("deleteWhere received undefined for mail_id"));
    }

    #[test]
    fn names_every_undefined_column_not_just_the_first() {
        let message = refusal(
            "updateWhere",
            &[("mail_id", Filter::Missing), ("message_id", Filter::Missing), ("user_id", USER_ID.into())],
        );
        assert!(message.contains("mail_id, message_id"));
    }

    #[test]
    fn refuses_even_when_a_scoping_column_survives() {
        // The shape a mark with no mail id produced: the owner alone would
        // have matched the whole mailbox.
        let filters = [("mail_id", Filter::optional(None::<&str>)), ("user_id", Filter::from(USER_ID))];
        assert!(resolve_mutation_filters("updateWhere", &filters).is_err());
    }

    #[test]
    fn refuses_an_entirely_empty_filter_bag() {
        assert!(refusal("updateWhere", &[]).contains("updateWhere requires at least one filter"));
        assert!(refusal("deleteWhere", &[]).contains("deleteWhere requires at least one filter"));
    }

    // resolve_mutation_filters keeps every legitimate filter shape

    #[test]
    fn accepts_the_scoped_id_and_owner_case() {
        let filters = [("mail_id", Filter::from(MAIL_ID)), ("user_id", Filter::from(USER_ID))];
        assert!(resolve_mutation_filters("updateWhere", &filters).is_ok());
    }

    #[test]
    fn an_absent_key_is_not_an_undefined_key() {
        let quarantined = false;
        let mut filters =
            vec![("user_id", Filter::from(USER_ID)), ("sent", Filter::from(false)), ("expunged", Filter::from(false))];
        if quarantined {
            filters.push(("is_spam", Filter::from(false)));
        }
        assert!(resolve_mutation_filters("updateWhere", &filters).is_ok());
    }

    #[test]
    fn includes_the_conditional_key_when_it_is_given() {
        let filters =
            [("user_id", Filter::from(USER_ID)), ("expunged", Filter::from(false)), ("is_spam", Filter::from(false))];
        assert!(resolve_mutation_filters("updateWhere", &filters).is_ok());
    }

    #[test]
    fn refuses_a_condition_whose_value_is_missing() {
        let filters = [
            ("mail_id", Filter::Compare { op: CompareOp::Eq, value: None, not_null: false }),
            ("user_id", Filter::from(USER_ID)),
        ];
        assert!(refusal("updateWhere", &filters).contains("updateWhere received undefined for mail_id"));
    }

    #[test]
    fn passes_an_in_list_through_untouched() {
        let filters = [("mail_id", Filter::any_of(&[MAIL_ID]))];
        assert!(resolve_mutation_filters("updateWhere", &filters).is_ok());
    }

    #[test]
    fn treats_false_zero_empty_string_and_null_as_real_predicates() {
        let filters = [
            ("expunged", Filter::from(false)),
            ("uid_domain", Filter::from(0)),
            ("subject", Filter::from("")),
            ("insight", Filter::Equals(Param::Null)),
        ];
        assert!(resolve_mutation_filters("deleteWhere", &filters).is_ok());
        assert!(MAILS.prepare_delete_where(&filters).is_ok());
    }

    #[test]
    fn refuses_an_empty_in_list() {
        let filters = [("user_id", Filter::from(USER_ID)), ("mail_id", Filter::any_of::<&str>(&[]))];
        let error = MAILS.prepare_delete_where(&filters).unwrap_err();
        assert_eq!(error.message, "IN filter for mail_id requires a non-empty array");
    }

    // Table wires both mutation builders through the guard

    #[tokio::test]
    async fn update_where_and_delete_where_both_run_the_guard_before_any_statement() {
        let unguarded = [("mail_id", Filter::Missing), ("user_id", Filter::from(USER_ID))];
        let data = [("read", SetValue::from(true))];

        let (updated, trace) = with_script(vec![], MAILS.update_where(&unguarded, &data, &[])).await;
        assert!(updated.unwrap_err().message.contains("updateWhere received undefined for mail_id"));
        assert!(trace.is_empty());

        let (deleted, trace) = with_script(vec![], MAILS.delete_where(&unguarded)).await;
        assert!(deleted.unwrap_err().message.contains("deleteWhere received undefined for mail_id"));
        assert!(trace.is_empty());

        // The data bag legitimately sets nothing without failing: only
        // filters are strict.
        let (updated, trace) = with_script(vec![], MAILS.update_where(&[("mail_id", MAIL_ID.into())], &[], &[])).await;
        assert!(updated.unwrap().is_empty());
        assert!(trace.is_empty());
    }

    // Each statement reads through the key its equalities bind

    #[test]
    fn a_statement_reads_through_the_key_its_equalities_bind() {
        let by_message = MAILS.prepare_select(None, &[("user_id", USER_ID.into()), ("message_id", "<m@x>".into())], None);
        assert_eq!(index_name(&by_message), Some(INDEX_MAILS_USER_MESSAGE));
        let Statement::Query(query) = &by_message else { panic!("a query") };
        assert!(query.filter.is_none(), "the index binds both columns");

        // The primary key, wholly bound, wins over an index bound in part.
        let one = MAILS.prepare_query_one(&[("mail_id", MAIL_ID.into()), ("user_id", USER_ID.into())], None).unwrap();
        assert!(matches!(access(&one), Access::Primary { ranges, .. } if ranges.len() == 1));

        // An IN list on the next key part reads one range per distinct value.
        let uids = MAILS
            .prepare_update_where(
                &[("user_id", USER_ID.into()), ("sent", false.into()), ("uid_domain", Filter::any_of(&[4i64, 9, 4]))],
                &[("read", true.into())],
                &[],
            )
            .unwrap()
            .unwrap();
        assert_eq!(index_name(&uids), Some(INDEX_MAILS_USER_SENT_UID));
        assert!(matches!(access(&uids), Access::Index { ranges, .. } if ranges.len() == 2));

        let boxes = MAILBOXES.prepare_count(&[("user_id", USER_ID.into())]);
        assert_eq!(index_name(&boxes), Some(INDEX_MAILBOXES_USER_NAME));

        // A table keyed here by the first column of its primary key reads
        // that prefix of it.
        let mapped = MAILBOX_UIDS.prepare_hard_delete(Param::from(USER_ID));
        assert!(matches!(access(&mapped), Access::Primary { ranges, .. } if ranges.len() == 1));

        // `= NULL` binds no key, as a key of NULL would read the rows that
        // hold NULL: it stays a filter, which matches nothing.
        let nulls = [
            Filter::Equals(Param::Null),
            Filter::Compare { op: CompareOp::Eq, value: Some(Param::Null), not_null: true },
        ];
        for null in nulls {
            let top = MAILBOXES.prepare_update_where(&[("parent_id", null)], &[("name", "x".into())], &[]).unwrap().unwrap();
            assert_eq!(index_name(&top), None);
            let Statement::Update(update) = &top else { panic!("an update") };
            assert!(update.rows.filter.is_some());
        }
        // In an IN list, a NULL is left out of the keys read.
        let parents = Filter::In { values: Some(vec![Param::Null, MAIL_ID.into()]), not_null: false };
        let under = MAILBOXES.prepare_delete_where(&[("parent_id", parents)]).unwrap();
        assert_eq!(index_name(&under), Some(INDEX_MAILBOXES_PARENT));
        assert!(matches!(access(&under), Access::Index { ranges, .. } if ranges.len() == 1));
        let only_null = Filter::In { values: Some(vec![Param::Null]), not_null: false };
        assert_eq!(index_name(&MAILBOXES.prepare_delete_where(&[("parent_id", only_null)]).unwrap()), None);
    }

    #[test]
    fn a_mutation_names_the_rows_it_touches_and_nothing_else() {
        // A bare primary-key update: no data, no statement.
        assert!(MAILBOXES.prepare_update(Param::from(MAIL_ID), &[("raw", "x".into())], &[]).is_none());
        assert!(MAILBOXES.prepare_update(Param::from(MAIL_ID), &[("name", "Archive".into())], &["*"]).is_some());
    }

    /// The statements against a real database: what they write and return.
    #[test]
    fn the_statements_read_and_write_what_they_say() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let users = Table { name: "users", primary_key: "user_id" };
            let user = users
                .insert(&[("username", "table-runner".into())], &["user_id"])
                .await
                .unwrap()
                .unwrap()["user_id"]
                .as_str()
                .unwrap()
                .to_string();
            let mail = |n: u32| {
                MAILS.prepare_insert(
                    &[
                        ("user_id", user.as_str().into()),
                        ("message_id", format!("<{n}@table.test>").into()),
                        ("uid_domain", i64::from(n).into()),
                        ("attachments", Param::json(&json!([{ "content": { "data": format!("file-{n}") } }]))),
                        ("thread_subject_key", schema::thread_subject_key("").into()),
                    ],
                    &["mail_id", "updated"],
                )
            };
            let mut ids = Vec::new();
            for n in 1..=3 {
                let row = run(mail(n)).await.unwrap().rows.remove(0);
                // `mails` has `updated`, stamped from the database clock.
                assert!(row["updated"].is_string());
                ids.push(row["mail_id"].as_str().unwrap().to_string());
            }

            // `mailboxes` has no `updated`: its insert stamps nothing.
            let mailbox = MAILBOXES
                .insert(&[("user_id", user.as_str().into()), ("name", "Archive".into())], &["*"])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(mailbox["name"], json!("Archive"));
            assert!(!mailbox.contains_key("updated"));
            assert_eq!(MAILBOXES.count(&[("user_id", user.as_str().into())]).await.unwrap(), 1);
            let renamed = MAILBOXES
                .update(Param::from(mailbox["mailbox_id"].as_str().unwrap()), &[("name", "Old".into())], &["name"])
                .await
                .unwrap();
            assert_eq!(renamed.unwrap()["name"], json!("Old"));

            let mine = [("user_id", SelectFilter::from(user.as_str()))];
            assert_eq!(MAILS.query(&mine).await.unwrap().len(), 3);
            assert_eq!(MAILS.count(&mine).await.unwrap(), 3);
            let by_attachment = [
                ("user_id", SelectFilter::from(user.as_str())),
                ("attachments", SelectFilter::Contains(json!([{ "content": { "data": "file-2" } }]))),
            ];
            let found = MAILS.query_one(&by_attachment, Some(&["mail_id", "message_id"])).await.unwrap().unwrap();
            assert_eq!(found["message_id"], json!("<2@table.test>"));
            assert_eq!(found.len(), 2);
            let unknown = MAILS.query_one(&by_attachment, Some(&["nope"])).await.unwrap_err();
            assert_eq!(unknown.message, "queryOne: unknown columns nope for table mails");
            assert!(
                MAILS
                    .query_one(&[("user_id", SelectFilter::from(user.as_str())), ("in_reply_to", SelectFilter::Equals(Param::Null))], None)
                    .await
                    .unwrap()
                    .is_some()
            );

            // An IN list, a NULL-guarded comparison, and the clock stamp.
            let marked = MAILS
                .update_where(
                    &[
                        ("user_id", Filter::from(user.as_str())),
                        ("mail_id", Filter::any_of(&ids)),
                        ("uid_domain", Filter::Compare { op: CompareOp::Ge, value: Some(2.into()), not_null: true }),
                    ],
                    &[("read", true.into()), ("updated", SetValue::DbNow)],
                    &["message_id"],
                )
                .await
                .unwrap();
            let mut marked: Vec<&str> = marked.iter().map(|row| row["message_id"].as_str().unwrap()).collect();
            marked.sort();
            assert_eq!(marked, ["<2@table.test>", "<3@table.test>"]);
            // `= NULL` matches nothing.
            let none = MAILS
                .update_where(&[("user_id", Filter::from(user.as_str())), ("in_reply_to", Filter::Equals(Param::Null))], &[("read", true.into())], &[])
                .await
                .unwrap();
            assert!(none.is_empty());
            // Two equalities on one column: the key reads one, and the other
            // still applies, so no row passes both.
            let both = MAILS
                .update_where(
                    &[
                        ("user_id", Filter::from(user.as_str())),
                        ("mail_id", Filter::from(ids[1].as_str())),
                        ("mail_id", Filter::from(ids[2].as_str())),
                    ],
                    &[("read", false.into())],
                    &["message_id"],
                )
                .await
                .unwrap();
            assert!(both.is_empty());
            let either = [("mail_id", SelectFilter::from(ids[1].as_str())), ("mail_id", SelectFilter::from(ids[2].as_str()))];
            assert!(MAILS.query_one(&either, None).await.unwrap().is_none());

            assert_eq!(
                MAILS.delete_where(&[("user_id", Filter::from(user.as_str())), ("read", Filter::from(true))]).await.unwrap(),
                2
            );
            assert!(MAILS.hard_delete(Param::from(ids[0].as_str())).await.unwrap());
            assert!(!MAILS.hard_delete(Param::from(ids[0].as_str())).await.unwrap());
            assert_eq!(MAILS.count(&mine).await.unwrap(), 0);

            // A malformed key is refused as Postgres refused it.
            let malformed = MAILS.query_one(&[("mail_id", "not-a-uuid".into())], None).await.unwrap_err();
            assert_eq!(malformed.code.as_deref(), Some("22P02"));
        })
    }
}
