//! The spam_allowlist table.
//!
//! Per-user allowlist entries for trusted senders. A pattern is an exact
//! address (`user@example.com`) or a domain wildcard (`*@example.com`), stored
//! lowercased.

use hoie_database_client::{col, count, Delete, KeyRange, Query};
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::logger;
use crate::postgres::schema::{self, INDEX_SPAM_ALLOWLIST_USER_LOWER, INDEX_SPAM_ALLOWLIST_USER_PATTERN};
use crate::postgres::{pool, with_transaction, DbError, DbResult, Executor, Row};

/// `pattern` is `TEXT`, so the column imposes no ceiling of its own. The cap is
/// on bytes rather than characters because a non-ASCII character occupies up to
/// four of them, and bytes are what the per-received-mail lookup pays and what
/// an index key is measured in (the pattern keys two indexes, which refuse a
/// key over 1,900 bytes). 320 is the longest address RFC 5321 permits (64-byte
/// local part, `@`, 255-byte domain), so no legal address is refused.
pub const ALLOWLIST_PATTERN_MAX_BYTES: usize = 320;

/// Ceiling on allowlist entries per user. The lookup every received mail makes
/// reads the `(user_id, lower(pattern))` index, two keys at most; the ceiling
/// bounds what one user can store, and the list `get_allowlist_for_user`
/// returns whole.
pub const ALLOWLIST_COUNT_MAX: i64 = 1000;

/// A row of `spam_allowlist`. Serializes with its column names as keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpamAllowlistModel {
    pub allowlist_id: String,
    pub user_id: String,
    pub pattern: String,
    /// ISO 8601 in milliseconds, as the pool returns a `timestamptz`.
    pub created_at: String,
}

impl SpamAllowlistModel {
    pub fn from_row(row: &Row) -> SpamAllowlistModel {
        SpamAllowlistModel::from_map(row.as_map())
    }

    fn from_map(row: &Map<String, Value>) -> SpamAllowlistModel {
        let text = |column: &str| row.get(column).and_then(Value::as_str).unwrap_or_default().to_string();
        SpamAllowlistModel {
            allowlist_id: text("allowlist_id"),
            user_id: text("user_id"),
            pattern: text("pattern"),
            created_at: text("created_at"),
        }
    }
}

/// The outcome of an add attempt. A refusal names its own reason so the route
/// can answer with the message the user acts on — `Exists` is already-done to
/// someone re-adding a trusted sender, while `AtLimit` and `TooLong` are not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddAllowlistEntryResult {
    Created(SpamAllowlistModel),
    Exists,
    AtLimit,
    TooLong,
}

impl AddAllowlistEntryResult {
    /// The `status` discriminant: `created`, `exists`, `at_limit` or `too_long`.
    pub fn status(&self) -> &'static str {
        match self {
            AddAllowlistEntryResult::Created(_) => "created",
            AddAllowlistEntryResult::Exists => "exists",
            AddAllowlistEntryResult::AtLimit => "at_limit",
            AddAllowlistEntryResult::TooLong => "too_long",
        }
    }
}

/// All entries of a user, newest first.
async fn all_for_user(user_id: &str) -> DbResult<Vec<SpamAllowlistModel>> {
    let allowlist = schema::table("spam_allowlist");
    let rows = pool()
        .rows(
            Query::table("spam_allowlist")
                .index(INDEX_SPAM_ALLOWLIST_USER_PATTERN, KeyRange::eq([allowlist.val("user_id", user_id)]))
                .order_by(col("created_at").desc()),
        )
        .await?;
    Ok(rows.iter().map(SpamAllowlistModel::from_row).collect())
}

/// Whether the address matches an exact or a domain-wildcard entry of the user,
/// read through the `lower(pattern)` index: one key for each form.
async fn has_match(user_id: &str, email_address: &str) -> DbResult<bool> {
    let normalized_email = email_address.to_lowercase();
    // `split("@")[1]`: the second component, so `a@b@c` reads as domain `b`,
    // and an address with no `@` interpolates JavaScript's `undefined`.
    let domain = normalized_email.split('@').nth(1).unwrap_or("undefined");
    let wildcard = format!("*@{domain}");
    let allowlist = schema::table("spam_allowlist");
    let mut forms = vec![normalized_email.as_str()];
    if wildcard != normalized_email {
        forms.push(wildcard.as_str());
    }
    let ranges = forms.into_iter().map(|form| KeyRange::eq([allowlist.val("user_id", user_id), allowlist.val("pattern", form)]));
    let query = Query::table("spam_allowlist")
        .index_ranges(INDEX_SPAM_ALLOWLIST_USER_LOWER, ranges)
        .columns(["allowlist_id"])
        .limit(1);
    Ok(pool().query(query).await?.any())
}

/// Inserts a new entry, refusing a pattern over
/// [`ALLOWLIST_PATTERN_MAX_BYTES`] and a user already at
/// [`ALLOWLIST_COUNT_MAX`] rows.
///
/// Both ceilings live here because this is the only write path to the table.
/// The count and the insert are one exclusive transaction, so the row being
/// counted and the row being written are decided together, and a write that
/// added nothing is told apart by probing for the pattern: an entry that
/// already exists reports as existing even at the ceiling.
async fn add_entry(user_id: &str, pattern: &str) -> DbResult<AddAllowlistEntryResult> {
    let normalized_pattern = pattern.to_lowercase();
    if normalized_pattern.len() > ALLOWLIST_PATTERN_MAX_BYTES {
        return Ok(AddAllowlistEntryResult::TooLong);
    }

    let user_id = user_id.to_string();
    with_transaction(|tx| {
        Box::pin(async move {
            let allowlist = schema::table("spam_allowlist");
            let user = allowlist.val("user_id", user_id.as_str());
            let held = tx
                .first(
                    Query::table("spam_allowlist")
                        .index(INDEX_SPAM_ALLOWLIST_USER_PATTERN, KeyRange::eq([user.clone()]))
                        .select("count", count()),
                )
                .await?
                .map_or(0, |row| row.i64("count"));
            if held < ALLOWLIST_COUNT_MAX {
                let insert = allowlist
                    .insert(&[("user_id", user_id.as_str().into()), ("pattern", normalized_pattern.as_str().into())])
                    .on_conflict_do_nothing_on(INDEX_SPAM_ALLOWLIST_USER_PATTERN)
                    .returning_all();
                if let Some(row) = tx.first(insert).await? {
                    return Ok(AddAllowlistEntryResult::Created(SpamAllowlistModel::from_row(&row)));
                }
            }
            let probe = Query::table("spam_allowlist")
                .index(
                    INDEX_SPAM_ALLOWLIST_USER_PATTERN,
                    KeyRange::eq([user, allowlist.val("pattern", normalized_pattern.as_str())]),
                )
                .columns(["allowlist_id"]);
            Ok::<_, DbError>(if tx.query(probe).await?.any() {
                AddAllowlistEntryResult::Exists
            } else {
                AddAllowlistEntryResult::AtLimit
            })
        })
    })
    .await
}

/// Deletes the entries matching the user and pattern (case-insensitive).
async fn remove_by_pattern(user_id: &str, pattern: &str) -> DbResult<bool> {
    let allowlist = schema::table("spam_allowlist");
    let delete = Delete::from("spam_allowlist").index(
        INDEX_SPAM_ALLOWLIST_USER_LOWER,
        KeyRange::eq([allowlist.val("user_id", user_id), allowlist.val("pattern", pattern.to_lowercase())]),
    );
    Ok(pool().delete(delete).await?.row_count.unwrap_or(0) > 0)
}

/// Deletes an entry by its primary key, scoped to the user for safety.
async fn remove_by_id(user_id: &str, allowlist_id: &str) -> DbResult<bool> {
    let allowlist = schema::table("spam_allowlist");
    let delete = Delete::from("spam_allowlist")
        .key(allowlist.key([allowlist_id]))
        .filter(allowlist.eq("user_id", user_id));
    Ok(pool().delete(delete).await?.row_count.unwrap_or(0) > 0)
}

/// All allowlist entries of a user, newest first.
pub async fn get_allowlist_for_user(user_id: &str) -> Result<Vec<SpamAllowlistModel>, DbError> {
    all_for_user(user_id).await
}

/// Whether an address matches an allowlist entry of the user: the address
/// itself, or `*@` and its domain, compared lowercased.
///
/// ```ignore
/// // with `*@example.com` on the user's list
/// is_allowlisted(user_id, "Bob@Example.COM").await?; // true
/// ```
pub async fn is_allowlisted(user_id: &str, email_address: &str) -> Result<bool, DbError> {
    has_match(user_id, email_address).await
}

/// Adds an allowlist entry for a user, lowercased. Refuses a duplicate, an
/// oversized pattern, or a user at the row ceiling.
pub async fn add_allowlist_entry(user_id: &str, pattern: &str) -> Result<AddAllowlistEntryResult, DbError> {
    match add_entry(user_id, pattern).await {
        Ok(result) => Ok(result),
        Err(error) => {
            logger::error_with("Error adding allowlist entry", json!({}), &error);
            Err(error)
        }
    }
}

/// Removes an allowlist entry by user and pattern (case-insensitive).
/// Returns whether a row was deleted.
pub async fn remove_allowlist_entry(user_id: &str, pattern: &str) -> Result<bool, DbError> {
    remove_by_pattern(user_id, pattern).await
}

/// Removes an allowlist entry by id. Returns whether a row was deleted.
pub async fn remove_allowlist_entry_by_id(user_id: &str, allowlist_id: &str) -> Result<bool, DbError> {
    remove_by_id(user_id, allowlist_id).await
}

#[cfg(test)]
mod tests {
    use hoie_database_client::{val, Insert};

    use super::*;
    use crate::postgres::pool::test_database;

    fn created_row(user_id: &str) -> Value {
        json!({
            "allowlist_id": "aaaa",
            "user_id": user_id,
            "pattern": "alice@example.com",
            "created_at": "2026-05-14T00:00:00Z",
        })
    }

    #[test]
    fn the_table_declares_the_unique_index_add_entry_conflicts_on() {
        let table = schema::table("spam_allowlist").def();
        let index = table
            .indexes
            .iter()
            .find(|index| index.name == INDEX_SPAM_ALLOWLIST_USER_PATTERN)
            .expect("the index is declared");
        assert!(index.unique);
        assert_eq!(index.keys.iter().map(|key| key.expr.clone()).collect::<Vec<_>>(), vec![col("user_id"), col("pattern")]);
    }

    #[test]
    fn bounds_the_pattern_at_the_longest_address_rfc_5321_permits() {
        assert_eq!(ALLOWLIST_PATTERN_MAX_BYTES, 320);
    }

    #[test]
    fn caps_rows_per_user() {
        assert_eq!(ALLOWLIST_COUNT_MAX, 1000);
    }

    #[test]
    fn the_model_serializes_with_its_column_names() {
        let model = SpamAllowlistModel::from_map(created_row("u").as_object().unwrap());
        assert_eq!(
            serde_json::to_string(&model).unwrap(),
            r#"{"allowlist_id":"aaaa","user_id":"u","pattern":"alice@example.com","created_at":"2026-05-14T00:00:00Z"}"#
        );
    }

    /// One argument of the cases the retired statement fixture
    /// `tests/golden/spam/sql_allowlist.json` recorded: the text it is stored
    /// and compared as (`lowered`, JavaScript's `toLowerCase` as recorded),
    /// the wildcard an address check also looks for, and what an add gave.
    struct Recorded {
        argument: String,
        lowered: String,
        wildcard: &'static str,
        /// The recording answered every statement with no rows: an add's
        /// count was not under the ceiling and its probe found nothing.
        add_on_a_full_list: &'static str,
    }

    fn case(argument: impl Into<String>, lowered: impl Into<String>, wildcard: &'static str, add: &'static str) -> Recorded {
        Recorded { argument: argument.into(), lowered: lowered.into(), wildcard, add_on_a_full_list: add }
    }

    /// The recorded arguments, in the recording's order. The long ones sit
    /// at either side of the 320-byte ceiling, which is measured on the
    /// lowered text.
    fn recorded() -> Vec<Recorded> {
        let at = |prefix: String, suffix: &str| format!("{prefix}{suffix}");
        vec![
            case("alice@example.com", "alice@example.com", "*@example.com", "at_limit"),
            case("ALICE@Example.COM", "alice@example.com", "*@example.com", "at_limit"),
            case("*@example.com", "*@example.com", "*@example.com", "at_limit"),
            case("*@EXAMPLE.com", "*@example.com", "*@example.com", "at_limit"),
            case("BOB@Example.COM", "bob@example.com", "*@example.com", "at_limit"),
            case("stranger@unknown.com", "stranger@unknown.com", "*@unknown.com", "at_limit"),
            case("x@y.com", "x@y.com", "*@y.com", "at_limit"),
            // No `@`: JavaScript's `split("@")[1]` is `undefined`.
            case("postmaster", "postmaster", "*@undefined", "at_limit"),
            case("trailing@", "trailing@", "*@", "at_limit"),
            case("@leading.example", "@leading.example", "*@leading.example", "at_limit"),
            // The second component, not the last.
            case("a@B.example@c.example", "a@b.example@c.example", "*@b.example", "at_limit"),
            case("", "", "*@undefined", "at_limit"),
            case("@", "@", "*@", "at_limit"),
            case("ÀLICE@ÉXAMPLE.COM", "àlice@éxample.com", "*@éxample.com", "at_limit"),
            // The Kelvin sign lowers to an ASCII k.
            case("user@\u{212A}elvin.example", "user@kelvin.example", "*@kelvin.example", "at_limit"),
            // A dotted capital I lowers to two characters, i and a combining dot.
            case("user@\u{130}stanbul.example", "user@i\u{307}stanbul.example", "*@i\u{307}stanbul.example", "at_limit"),
            // A final sigma: before `@` it ends a word, before `.` it does not.
            case("ΟΔΟΣ@ΟΔΟΣ.GR", "οδος@οδοσ.gr", "*@οδοσ.gr", "at_limit"),
            case("ΟΔΟΣ@ΟΔΟΣ", "οδος@οδος", "*@οδος", "at_limit"),
            case("STRAẞE@example.com", "straße@example.com", "*@example.com", "at_limit"),
            case(" padded@example.com ", " padded@example.com ", "*@example.com ", "at_limit"),
            case(at("a".repeat(308), "@example.com"), at("a".repeat(308), "@example.com"), "*@example.com", "at_limit"),
            case(at("a".repeat(309), "@example.com"), at("a".repeat(309), "@example.com"), "*@example.com", "too_long"),
            case(at("A".repeat(320), "@example.com"), at("a".repeat(320), "@example.com"), "*@example.com", "too_long"),
            case(at("é".repeat(200), "@example.com"), at("é".repeat(200), "@example.com"), "*@example.com", "too_long"),
            case(at("é".repeat(154), "@example.com"), at("é".repeat(154), "@example.com"), "*@example.com", "at_limit"),
            case(at("é".repeat(155), "@example.com"), at("é".repeat(155), "@example.com"), "*@example.com", "too_long"),
            // 216 bytes as given, 323 lowered.
            case(at("\u{130}".repeat(107), "@x"), at("i\u{307}".repeat(107), "@x"), "*@x", "too_long"),
            // 214 bytes as given, 320 lowered.
            case(at("\u{130}".repeat(106), "@x"), at("i\u{307}".repeat(106), "@x"), "*@x", "at_limit"),
            case(at("😀".repeat(79), "@xy"), at("😀".repeat(79), "@xy"), "*@xy", "at_limit"),
            case(at("😀".repeat(80), "@xy"), at("😀".repeat(80), "@xy"), "*@xy", "too_long"),
        ]
    }

    async fn new_user() -> String {
        let username = format!("allowlist-{}", uuid::Uuid::new_v4());
        let row = pool()
            .first(schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]))
            .await
            .expect("the user is created");
        row.expect("a row").text("user_id")
    }

    /// Stores `pattern` as it is, as a writer that does not lower it would.
    async fn store(user_id: &str, pattern: &str) {
        let insert = schema::table("spam_allowlist").insert(&[("user_id", user_id.into()), ("pattern", pattern.into())]);
        pool().insert(insert).await.expect("the pattern is stored");
    }

    async fn patterns(user_id: &str) -> Vec<String> {
        get_allowlist_for_user(user_id).await.unwrap().into_iter().map(|entry| entry.pattern).collect()
    }

    #[test]
    fn the_recorded_cases_give_their_recorded_outcomes() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let cases = recorded();
            assert_eq!(cases.len(), 30);

            // A list at the ceiling, of entries none of the arguments match.
            let full = new_user().await;
            let allowlist = schema::table("spam_allowlist");
            let user = allowlist.val("user_id", full.as_str());
            let mut fill = Insert::into("spam_allowlist").columns(["user_id", "pattern"]);
            for n in 0..ALLOWLIST_COUNT_MAX {
                fill = fill.values([user.clone(), val(format!("filler-{n}@fill.invalid"))]);
            }
            pool().insert(fill).await.unwrap();
            let empty = new_user().await;

            for case in &cases {
                let argument = case.argument.as_str();
                // What the recording gave: an add on the full list, the
                // rest on a list without entries.
                let outcome = add_allowlist_entry(&full, argument).await.unwrap();
                assert_eq!(outcome.status(), case.add_on_a_full_list, "{argument:?}");
                assert!(!is_allowlisted(&empty, argument).await.unwrap(), "{argument:?}");
                assert!(!is_allowlisted(&full, argument).await.unwrap(), "{argument:?}");
                assert!(!remove_allowlist_entry(&empty, argument).await.unwrap(), "{argument:?}");

                // What its statements carried: the lowered text, stored by
                // an add and compared by the check and the removal, and the
                // wildcard the check also looks for.
                let user = new_user().await;
                if case.add_on_a_full_list == "too_long" {
                    assert_eq!(add_allowlist_entry(&user, argument).await.unwrap(), AddAllowlistEntryResult::TooLong);
                } else {
                    let AddAllowlistEntryResult::Created(entry) = add_allowlist_entry(&user, argument).await.unwrap() else {
                        panic!("{argument:?} is not added");
                    };
                    assert_eq!(entry.pattern, case.lowered, "{argument:?}");
                    assert_eq!(add_allowlist_entry(&user, argument).await.unwrap(), AddAllowlistEntryResult::Exists);
                    assert_eq!(add_allowlist_entry(&user, &case.lowered).await.unwrap(), AddAllowlistEntryResult::Exists);
                    assert!(is_allowlisted(&user, argument).await.unwrap(), "{argument:?}");
                    assert!(remove_allowlist_entry(&user, argument).await.unwrap(), "{argument:?}");

                    // Stored as given, the database's lower() of it is
                    // the lowered text this side computes.
                    store(&user, argument).await;
                    assert!(is_allowlisted(&user, &case.lowered).await.unwrap(), "{argument:?}");
                    assert!(remove_allowlist_entry(&user, &case.lowered).await.unwrap(), "{argument:?}");
                }
                assert!(patterns(&user).await.is_empty(), "{argument:?}");
                store(&user, case.wildcard).await;
                assert!(is_allowlisted(&user, argument).await.unwrap(), "{argument:?}");
            }

            // Nothing was added to the full list, and the empty one stayed
            // empty, as `getAllForUser` recorded.
            assert_eq!(patterns(&full).await.len() as i64, ALLOWLIST_COUNT_MAX);
            assert!(patterns(&empty).await.is_empty());
            // The recorded removal by an id nobody holds.
            assert!(!remove_allowlist_entry_by_id(&empty, "55555555-5555-5555-5555-555555555555").await.unwrap());
        })
    }
}
