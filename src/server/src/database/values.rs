//! The one place values cross between the database and the rest of the
//! server, both ways.
//!
//! Rows come back as [`Row`]s of `serde_json` values shaped the way the
//! HTTP API serializes them ([`to_json`]):
//!
//! - an integer as a number, exact; a float or a decimal as a JS number;
//! - a timestamp as an ISO 8601 string in milliseconds (`…T10:00:00.123Z`),
//!   the microseconds dropped as a JS `Date` drops them;
//! - a uuid as a lowercase hyphenated string, a date as `YYYY-MM-DD`;
//! - json as the parsed value, keys in the order the database keeps them
//!   (shorter keys first, as Postgres keeps `jsonb`);
//! - a list as an array, bytes as lowercase hex, NULL as `null`.
//!
//! Values go in as [`Param`]s, each of its own kind, converted to the type
//! of the column they are written to or compared with ([`Param::typed`]):
//! text into a uuid, timestamp, date, integer, boolean or json column is
//! parsed as Postgres parsed a text parameter, and a number or a boolean
//! into a text column is written as its text. A value that does not
//! convert is sent as it is, and the database refuses it as Postgres would
//! have (`22P02`).
//!
//! ```ignore
//! let users = schema::table("users");
//! let row = pool()
//!     .first(Query::table("users").key([users.val("user_id", user_id)]).filter(not_deleted()))
//!     .await?;
//! let name = row.map(|row| row.text("username"));
//! ```

use chrono::{DateTime, TimeZone, Utc};
use hoie_database_client as hoie;
use hoie_database_client::{Type, Value};
use serde_json::{Map, Number, Value as Json};

use crate::js;

// ---------------------------------------------------------------------------
// Rows
// ---------------------------------------------------------------------------

/// A JSON number for a float: an integer when it is one a JS number holds
/// exactly, as the API has always written whole numbers.
fn number(value: f64) -> Json {
    if value.is_finite() && value == value.trunc() && value.abs() < 9.007_199_254_740_992e15 {
        Json::Number(Number::from(value as i64))
    } else {
        Number::from_f64(value).map(Json::Number).unwrap_or(Json::Null)
    }
}

/// A timestamp's microseconds as the point in time, if it is one chrono holds.
fn time_of(micros: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_micros(micros).single()
}

/// A value read from the database, as the JSON the rest of the server works on.
pub fn to_json(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(b),
        Value::Int(n) => Json::Number(Number::from(n)),
        Value::Float(f) => number(f),
        Value::Decimal(d) => number(d.to_string().parse().unwrap_or(f64::NAN)),
        Value::Text(text) => Json::String(text),
        Value::Bytes(bytes) => Json::String(hex::encode(bytes)),
        Value::Uuid(bytes) => Json::String(hoie::Uuid(bytes).to_string()),
        Value::Timestamp(micros) => match time_of(micros) {
            Some(time) => Json::String(js::iso_string(&time)),
            None => Json::Null,
        },
        Value::Date(days) => Json::String(hoie::Date(days).to_string()),
        Value::Json(json) => json.into(),
        Value::List(items) => Json::Array(items.into_iter().map(to_json).collect()),
    }
}

/// One result row, every column converted by [`to_json`], in the order the
/// statement names them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Row {
    columns: Map<String, Json>,
}

impl Row {
    pub fn from_database(row: hoie::Row) -> Row {
        let names = row.columns().to_vec();
        let columns = names.into_iter().zip(row.into_values()).map(|(name, value)| (name.to_string(), to_json(value))).collect();
        Row { columns }
    }

    /// A row of these columns, for tests and fakes.
    pub fn from_map(columns: Map<String, Json>) -> Row {
        Row { columns }
    }

    /// The column's value; `null` for NULL or a column the statement did not read.
    pub fn get(&self, column: &str) -> &Json {
        self.columns.get(column).unwrap_or(&Json::Null)
    }

    /// The value moved out of the row, leaving `null` behind.
    pub fn take(&mut self, column: &str) -> Json {
        self.columns.get_mut(column).map(Json::take).unwrap_or(Json::Null)
    }

    pub fn has(&self, column: &str) -> bool {
        self.columns.contains_key(column)
    }

    /// A text, uuid or timestamp column; empty when NULL.
    pub fn text(&self, column: &str) -> String {
        self.opt_text(column).unwrap_or_default()
    }

    pub fn opt_text(&self, column: &str) -> Option<String> {
        self.get(column).as_str().map(str::to_string)
    }

    pub fn bool(&self, column: &str) -> bool {
        self.get(column).as_bool().unwrap_or(false)
    }

    pub fn opt_bool(&self, column: &str) -> Option<bool> {
        self.get(column).as_bool()
    }

    pub fn i64(&self, column: &str) -> i64 {
        self.opt_i64(column).unwrap_or(0)
    }

    pub fn opt_i64(&self, column: &str) -> Option<i64> {
        let value = self.get(column);
        value.as_i64().or_else(|| value.as_f64().map(|f| f as i64))
    }

    /// A timestamp column as a point in time.
    pub fn opt_time(&self, column: &str) -> Option<DateTime<Utc>> {
        let text = self.get(column).as_str()?;
        DateTime::parse_from_rfc3339(text).ok().map(|t| t.with_timezone(&Utc))
    }

    /// A json column, `None` when NULL.
    pub fn opt_json(&self, column: &str) -> Option<&Json> {
        match self.get(column) {
            Json::Null => None,
            value => Some(value),
        }
    }

    /// The whole row, column name to value, in the statement's order.
    pub fn into_map(self) -> Map<String, Json> {
        self.columns
    }

    pub fn as_map(&self) -> &Map<String, Json> {
        &self.columns
    }
}

/// What a statement gave.
#[derive(Debug, Default, Clone)]
pub struct QueryResult {
    pub rows: Vec<Row>,
    /// Rows a query returned, or rows an insert, update or delete wrote
    /// (an insert's skipped conflicts are not counted).
    pub row_count: Option<u64>,
    /// For a query made `with_total`: the rows it matched before `limit`
    /// and `offset`.
    pub total: Option<u64>,
}

impl QueryResult {
    /// A query's rows, or a write's rows and count.
    pub fn of(rows: hoie::Rows, write: bool) -> QueryResult {
        let affected = rows.affected();
        let total = rows.total();
        let rows: Vec<Row> = rows.into_vec().into_iter().map(Row::from_database).collect();
        let row_count = if write { affected } else { rows.len() as u64 };
        QueryResult { rows, row_count: Some(row_count), total }
    }

    /// The first row, consumed.
    pub fn into_first(self) -> Option<Row> {
        self.rows.into_iter().next()
    }

    /// Whether the statement returned or wrote at least one row.
    pub fn any(&self) -> bool {
        self.row_count.unwrap_or(self.rows.len() as u64) > 0
    }
}

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

/// A value to write or compare, of its own kind until it meets a column
/// ([`Param::typed`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Null,
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Bytes(Vec<u8>),
    Uuid([u8; 16]),
    /// Microseconds since 1970-01-01T00:00:00Z.
    Timestamp(i64),
    /// A json value itself, not its text.
    Json(Json),
    List(Vec<Param>),
}

impl Param {
    /// A value for a json column: the value itself, not its text.
    pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Param {
        match serde_json::to_value(value) {
            Ok(json) => Param::Json(json),
            Err(_) => Param::Null,
        }
    }

    /// A list of text, for `in_list` or a membership test.
    pub fn array<T: AsRef<str>>(values: &[T]) -> Param {
        Param::List(values.iter().map(|value| Param::Text(value.as_ref().to_string())).collect())
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Param::Null)
    }

    /// The value as it is, for an expression that has no column to go by.
    pub fn into_value(self) -> Value {
        match self {
            Param::Null => Value::Null,
            Param::Text(text) => Value::Text(text),
            Param::Int(n) => Value::Int(n),
            Param::Float(f) => Value::Float(f),
            Param::Bool(b) => Value::Bool(b),
            Param::Bytes(bytes) => Value::Bytes(bytes),
            Param::Uuid(bytes) => Value::Uuid(bytes),
            Param::Timestamp(micros) => Value::Timestamp(micros),
            Param::Json(json) => Value::Json(json.into()),
            Param::List(items) => Value::List(items.into_iter().map(Param::into_value).collect()),
        }
    }

    /// The value as a column of type `ty` holds it, converted as Postgres
    /// converted a parameter's text for that column. A value that does not
    /// convert is left as it is, for the database to refuse.
    pub fn typed(self, ty: &Type) -> Value {
        typed(self.into_value(), ty)
    }
}

/// The text Postgres was given for a value: the text a column of text
/// type stores.
fn as_text(value: &Value) -> Option<String> {
    Some(match value {
        Value::Text(text) => text.clone(),
        Value::Int(n) => n.to_string(),
        Value::Float(f) => js::number_to_string(*f),
        Value::Decimal(d) => d.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Uuid(bytes) => hoie::Uuid(*bytes).to_string(),
        Value::Timestamp(micros) => js::iso_string(&time_of(*micros)?),
        Value::Date(days) => hoie::Date(*days).to_string(),
        Value::Json(json) => Json::from(json.clone()).to_string(),
        Value::Null | Value::Bytes(_) | Value::List(_) => return None,
    })
}

fn parse_bool(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "y" | "yes" | "on" | "1" => Some(true),
        "f" | "false" | "n" | "no" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// A uuid as Postgres read one: 32 hex digits in either case, a hyphen
/// allowed after any group of four of them, the whole optionally in braces
/// (`{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}`).
fn parse_uuid(text: &str) -> Option<[u8; 16]> {
    let bytes = text.as_bytes();
    let braces = bytes.first() == Some(&b'{');
    let mut at = usize::from(braces);
    let mut uuid = [0u8; 16];
    for (i, byte) in uuid.iter_mut().enumerate() {
        let digit = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
        *byte = (digit(at)? << 4 | digit(at + 1)?) as u8;
        at += 2;
        if bytes.get(at) == Some(&b'-') && i % 2 == 1 && i < 15 {
            at += 1;
        }
    }
    if braces {
        if bytes.get(at) != Some(&b'}') {
            return None;
        }
        at += 1;
    }
    (at == bytes.len()).then_some(uuid)
}

fn typed(value: Value, ty: &Type) -> Value {
    let converted = match (&value, ty) {
        (Value::Null, _) => return Value::Null,
        (Value::List(items), Type::List(of)) => {
            return Value::List(items.iter().cloned().map(|item| typed(item, of)).collect());
        }
        (_, Type::Text) => as_text(&value).map(Value::Text),
        (Value::Text(text), Type::Uuid) => parse_uuid(text.trim()).map(Value::Uuid),
        (Value::Text(text), Type::Timestamp) => hoie::Timestamp::parse(text.trim()).map(|t| Value::Timestamp(t.0)),
        (Value::Text(text), Type::Date) => hoie::Date::parse(text.trim()).map(|d| Value::Date(d.0)),
        (Value::Text(text), Type::Int) => text.trim().parse().ok().map(Value::Int),
        (Value::Text(text), Type::Float) => text.trim().parse().ok().map(Value::Float),
        (Value::Text(text), Type::Decimal(_)) => text.trim().parse().ok().map(Value::Decimal),
        (Value::Text(text), Type::Bool) => parse_bool(text).map(Value::Bool),
        // Postgres read a parameter for a json column as JSON text.
        (Value::Text(text), Type::Json) => serde_json::from_str::<Json>(text).ok().map(|v| Value::Json(v.into())),
        (Value::Text(text), Type::Bytes) => Some(Value::Bytes(text.as_bytes().to_vec())),
        // A whole float is the integer it prints as; Postgres refused
        // "1.5" for an integer column, and so does the database.
        (Value::Float(f), Type::Int) if f.is_finite() && *f == f.trunc() && f.abs() < 9.2e18 => {
            Some(Value::Int(*f as i64))
        }
        (Value::Bool(b), Type::Int) => Some(Value::Int(i64::from(*b))),
        (Value::Int(n), Type::Bool) if *n == 0 || *n == 1 => Some(Value::Bool(*n == 1)),
        // A JSON string, number or boolean bound to a column of that kind; a
        // json column keeps it as the JSON it is.
        (Value::Json(hoie::Json::String(text)), _) if !matches!(ty, Type::Json) => return typed(Value::Text(text.clone()), ty),
        (Value::Json(hoie::Json::Bool(b)), _) if !matches!(ty, Type::Json) => return typed(Value::Bool(*b), ty),
        (Value::Json(hoie::Json::Number(n)), _) if !matches!(ty, Type::Json) => {
            let number = n.as_i64().map(Value::Int).unwrap_or_else(|| Value::Float(n.as_f64().unwrap_or(f64::NAN)));
            return typed(number, ty);
        }
        _ => None,
    };
    converted.unwrap_or(value)
}

macro_rules! param_from {
    ($($ty:ty => $make:expr),* $(,)?) => {$(
        impl From<$ty> for Param {
            fn from(value: $ty) -> Param {
                let make: fn($ty) -> Param = $make;
                make(value)
            }
        }
    )*};
}

param_from! {
    &str => |value| Param::Text(value.to_string()),
    String => Param::Text,
    &String => |value| Param::Text(value.clone()),
    i16 => |value| Param::Int(value.into()),
    i32 => |value| Param::Int(value.into()),
    i64 => Param::Int,
    u16 => |value| Param::Int(value.into()),
    u32 => |value| Param::Int(value.into()),
    u64 => |value| i64::try_from(value).map(Param::Int).unwrap_or(Param::Float(value as f64)),
    usize => |value| i64::try_from(value).map(Param::Int).unwrap_or(Param::Float(value as f64)),
    f64 => Param::Float,
    bool => Param::Bool,
    uuid::Uuid => |value| Param::Uuid(value.into_bytes()),
    // Whole milliseconds, as the API's ISO strings carry them.
    DateTime<Utc> => |value| Param::Timestamp(value.timestamp_millis() * 1000),
    Vec<u8> => Param::Bytes,
}

impl From<&[String]> for Param {
    fn from(values: &[String]) -> Param {
        Param::array(values)
    }
}

impl From<&Vec<String>> for Param {
    fn from(values: &Vec<String>) -> Param {
        Param::array(values)
    }
}

impl From<Vec<String>> for Param {
    fn from(values: Vec<String>) -> Param {
        Param::List(values.into_iter().map(Param::Text).collect())
    }
}

impl From<&Param> for Param {
    fn from(param: &Param) -> Param {
        param.clone()
    }
}

impl<T: Into<Param>> From<Option<T>> for Param {
    fn from(value: Option<T>) -> Param {
        value.map(Into::into).unwrap_or(Param::Null)
    }
}

/// Builds a `Vec<Param>` from values of mixed types.
///
/// ```ignore
/// let values = params![user_id, true, Option::<String>::None];
/// ```
#[macro_export]
macro_rules! params {
    () => { Vec::<$crate::database::Param>::new() };
    ($($value:expr),+ $(,)?) => { vec![$($crate::database::Param::from($value)),+] };
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_values_as_the_api_writes_them() {
        assert_eq!(to_json(Value::Int(9_007_199_254_740_993)), json!(9_007_199_254_740_993i64));
        assert_eq!(to_json(Value::Float(2.0)), json!(2));
        assert_eq!(to_json(Value::Float(2.5)), json!(2.5));
        assert_eq!(to_json(Value::Decimal("1234.50".parse().unwrap())), json!(1234.5));
        assert_eq!(to_json(Value::Timestamp(1_705_312_800_123_456)), json!("2024-01-15T10:00:00.123Z"));
        assert_eq!(to_json(Value::Date(19_737)), json!("2024-01-15"));
        assert_eq!(to_json(Value::Uuid([0xAB; 16])), json!("abababab-abab-abab-abab-abababababab"));
        assert_eq!(to_json(Value::Bytes(vec![0, 0xff])), json!("00ff"));
        assert_eq!(to_json(Value::List(vec![Value::Text("a".into()), Value::Null])), json!(["a", null]));
        assert_eq!(to_json(Value::Json(json!({ "a": [1, "b"] }).into())), json!({ "a": [1, "b"] }));
    }

    #[test]
    fn converts_a_param_to_its_column_type() {
        let uuid = "22222222-2222-4222-8222-222222222222";
        assert_eq!(Param::from(uuid).typed(&Type::Uuid), Value::Uuid(hoie::Uuid::parse(uuid).unwrap().0));
        assert_eq!(Param::from("not a uuid").typed(&Type::Uuid), Value::Text("not a uuid".into()));
        // Postgres' other spellings of a uuid.
        let bytes = Value::Uuid(hoie::Uuid::parse(uuid).unwrap().0);
        for spelling in [
            "{22222222-2222-4222-8222-222222222222}",
            "22222222-2222-4222-8222-222222222222".to_uppercase().as_str(),
            "22222222222242228222222222222222",
            "{22222222222242228222222222222222}",
            "2222-2222-2222-4222-8222-2222-2222-2222",
            "22222222-22224222-82222222-22222222",
        ] {
            assert_eq!(Param::from(spelling).typed(&Type::Uuid), bytes, "{spelling}");
        }
        for refused in [
            "{22222222-2222-4222-8222-222222222222",
            "22222222-2222-4222-8222-222222222222}",
            "{{22222222-2222-4222-8222-222222222222}}",
            "2-2222222-2222-4222-8222-222222222222",
            "22222222-2222-4222-8222-22222222222-2",
            "22222222-2222-4222-8222-2222222222222",
            "22222222--2222-4222-8222-222222222222",
            "22222222-2222-4222-8222-22222222222",
            "-22222222-2222-4222-8222-222222222222",
        ] {
            assert_eq!(Param::from(refused).typed(&Type::Uuid), Value::Text(refused.into()), "{refused}");
        }
        assert_eq!(
            Param::from("2024-01-15T10:00:00.123Z").typed(&Type::Timestamp),
            Value::Timestamp(1_705_312_800_123_000)
        );
        assert_eq!(Param::from("7").typed(&Type::Int), Value::Int(7));
        assert_eq!(Param::from(3.0).typed(&Type::Int), Value::Int(3));
        assert_eq!(Param::from(1.5).typed(&Type::Int), Value::Float(1.5));
        assert_eq!(Param::from(5).typed(&Type::Text), Value::Text("5".into()));
        assert_eq!(Param::from(true).typed(&Type::Text), Value::Text("true".into()));
        assert_eq!(Param::from("true").typed(&Type::Bool), Value::Bool(true));
        assert_eq!(Param::from(r#"{"a":1}"#).typed(&Type::Json), Value::Json(json!({ "a": 1 }).into()));
        assert_eq!(Param::json(&json!(["x"])).typed(&Type::Json), Value::Json(json!(["x"]).into()));
        // A JSON scalar bound to a json column stays the JSON it is.
        for scalar in [json!("hello"), json!("true"), json!(true), json!(7), json!(null)] {
            assert_eq!(Param::json(&scalar).typed(&Type::Json), Value::Json(scalar.clone().into()), "{scalar}");
        }
        assert_eq!(Param::json(&json!(true)).typed(&Type::Bool), Value::Bool(true));
        assert_eq!(Param::json(&json!(7)).typed(&Type::Int), Value::Int(7));
        assert_eq!(Param::json(&json!({ "a": 1 })).typed(&Type::Text), Value::Text(r#"{"a":1}"#.into()));
        assert_eq!(
            Param::array(&["a", "b"]).typed(&Type::list(Type::Text)),
            Value::List(vec![Value::Text("a".into()), Value::Text("b".into())])
        );
        assert_eq!(Param::from(Option::<String>::None).typed(&Type::Uuid), Value::Null);
    }

    #[test]
    fn a_time_is_written_in_whole_milliseconds() {
        let time = Utc.timestamp_micros(1_705_312_800_123_456).single().unwrap();
        assert_eq!(Param::from(time).into_value(), Value::Timestamp(1_705_312_800_123_000));
    }

    #[test]
    fn params_builds_mixed_values() {
        let values = params!["a", 5, true, Option::<String>::None, 1.5];
        assert_eq!(
            values.into_iter().map(Param::into_value).collect::<Vec<_>>(),
            vec![Value::Text("a".into()), Value::Int(5), Value::Bool(true), Value::Null, Value::Float(1.5)]
        );
    }
}
