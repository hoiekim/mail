//! The spam_training table.
//!
//! Per-user Naive Bayes training data: one row per word, counting how many
//! spam and how many ham documents it appeared in. The row whose word is
//! `__total__` holds the number of documents trained in each class. Every
//! statement reads or writes through the `(user_id, word)` index.

use std::collections::{HashMap, HashSet};

use hoie_database_client::{col, excluded, val, Delete, Insert, KeyRange, Query};
use serde_json::json;

use crate::logger;
use crate::postgres::schema::{self, INDEX_SPAM_TRAINING_USER_WORD};
use crate::postgres::{pool, DbError, Executor, Row};

/// The word of the sentinel row that holds the per-class document totals. No
/// token can collide with it: tokens are letters only.
const TOTAL_WORD: &str = "__total__";

/// A row of `spam_training`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpamTrainingModel {
    pub training_id: String,
    pub user_id: String,
    pub word: String,
    pub spam_count: i64,
    pub ham_count: i64,
}

impl SpamTrainingModel {
    pub fn from_row(row: &Row) -> SpamTrainingModel {
        SpamTrainingModel {
            training_id: row.text("training_id"),
            user_id: row.text("user_id"),
            word: row.text("word"),
            spam_count: row.i64("spam_count"),
            ham_count: row.i64("ham_count"),
        }
    }
}

/// How many spam and ham documents a user's classifier was trained with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DocCounts {
    pub spam_docs: i64,
    pub ham_docs: i64,
}

/// How many spam and ham documents a word appeared in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WordCounts {
    pub spam_count: i64,
    pub ham_count: i64,
}

/// One multi-row upsert for every distinct word plus the totals row, or
/// `None` when there is nothing to train with. The words are de-duplicated
/// first: one statement must not upsert one key twice.
fn train_statement(user_id: &str, words: &[String], is_spam: bool) -> Option<Insert> {
    if words.is_empty() {
        return None;
    }

    let spam_increment = if is_spam { 1 } else { 0 };
    let ham_increment = if is_spam { 0 } else { 1 };

    let training = schema::table("spam_training");
    let user = training.val("user_id", user_id);
    let mut seen = HashSet::new();
    let unique_words = words.iter().map(String::as_str).filter(|word| seen.insert(*word));
    let insert = unique_words.chain([TOTAL_WORD]).fold(
        Insert::into("spam_training").columns(["user_id", "word", "spam_count", "ham_count"]),
        |insert, word| insert.values([user.clone(), training.val("word", word), val(spam_increment), val(ham_increment)]),
    );
    Some(
        insert
            .on_conflict_update(INDEX_SPAM_TRAINING_USER_WORD)
            .update("spam_count", col("spam_count").add(excluded("spam_count")))
            .update("ham_count", col("ham_count").add(excluded("ham_count"))),
    )
}

/// Whether the document names the totals row as a word, which the upsert
/// then names twice. Postgres refused that statement (`21000`); the database
/// would add both rows' counts, so the refusal is made here, as long as no
/// word is too long for the column: that word failed the statement first
/// (`22001`), and still does.
fn names_the_totals_row(words: &[String]) -> bool {
    let fits = schema::length_limit("spam_training_word_length").map_or(usize::MAX, |limit| limit.max as usize);
    words.iter().any(|word| word == TOTAL_WORD) && words.iter().all(|word| word.chars().count() <= fits)
}

/// Every training row of a user, the totals row included, by word.
pub async fn get_all_training_for_user(user_id: &str) -> Result<Vec<SpamTrainingModel>, DbError> {
    let training = schema::table("spam_training");
    let query = Query::table("spam_training")
        .index(INDEX_SPAM_TRAINING_USER_WORD, KeyRange::eq([training.val("user_id", user_id)]));
    let rows = pool().rows(query).await?;
    Ok(rows.iter().map(SpamTrainingModel::from_row).collect())
}

/// Trains the classifier for a user with a document's words: `is_spam` counts
/// each distinct word, and the document itself, as spam; otherwise as ham.
///
/// A word longer than the column's 100 characters fails the whole statement,
/// and nothing of that document is recorded.
pub async fn train_classifier(user_id: &str, words: &[String], is_spam: bool) -> Result<(), DbError> {
    let Some(insert) = train_statement(user_id, words, is_spam) else {
        return Ok(());
    };
    let result = if names_the_totals_row(words) {
        Err(DbError::with_code("21000", "ON CONFLICT DO UPDATE command cannot affect row a second time"))
    } else {
        pool().insert(insert).await
    };
    match result {
        Ok(_) => Ok(()),
        Err(error) => {
            logger::error_with("Error training spam classifier", json!({}), &error);
            Err(error)
        }
    }
}

/// The total spam and ham document counts of a user's classifier; zeros
/// before the first training.
pub async fn get_classifier_doc_counts(user_id: &str) -> Result<DocCounts, DbError> {
    let training = schema::table("spam_training");
    let query = Query::table("spam_training")
        .index(
            INDEX_SPAM_TRAINING_USER_WORD,
            KeyRange::eq([training.val("user_id", user_id), training.val("word", TOTAL_WORD)]),
        )
        .columns(["spam_count", "ham_count"]);
    Ok(match pool().first(query).await? {
        Some(row) => DocCounts { spam_docs: row.i64("spam_count"), ham_docs: row.i64("ham_count") },
        None => DocCounts::default(),
    })
}

/// Training counts of the given words, read in one pass over the index (one
/// key per distinct word). Words never trained are absent.
pub async fn get_word_counts(
    user_id: &str,
    words: &[String],
) -> Result<HashMap<String, WordCounts>, DbError> {
    if words.is_empty() {
        return Ok(HashMap::new());
    }
    let training = schema::table("spam_training");
    let mut seen = HashSet::new();
    let ranges = words
        .iter()
        .filter(|word| seen.insert(word.as_str()))
        .map(|word| KeyRange::eq([training.val("user_id", user_id), training.val("word", word.as_str())]));
    let query = Query::table("spam_training")
        .index_ranges(INDEX_SPAM_TRAINING_USER_WORD, ranges)
        .columns(["word", "spam_count", "ham_count"]);
    let rows = pool().rows(query).await?;
    Ok(rows
        .iter()
        .map(|row| {
            (row.text("word"), WordCounts { spam_count: row.i64("spam_count"), ham_count: row.i64("ham_count") })
        })
        .collect())
}

/// Clears all training data of a user (full reset).
pub async fn clear_classifier_data(user_id: &str) -> Result<(), DbError> {
    let training = schema::table("spam_training");
    let delete = Delete::from("spam_training")
        .index(INDEX_SPAM_TRAINING_USER_WORD, KeyRange::eq([training.val("user_id", user_id)]));
    match pool().delete(delete).await {
        Ok(_) => Ok(()),
        Err(error) => {
            logger::error_with("Error clearing spam training data", json!({}), &error);
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::postgres::pool::test_database;

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|word| word.to_string()).collect()
    }

    const USER: &str = "11111111-1111-1111-1111-111111111111";

    #[test]
    fn train_with_no_words_issues_nothing() {
        assert!(train_statement(USER, &[], true).is_none());
    }

    #[test]
    fn only_a_document_naming_the_totals_row_is_refused_here() {
        assert!(names_the_totals_row(&words(&["free", "__total__"])));
        assert!(!names_the_totals_row(&words(&["free", "total", "__TOTAL__"])));
        // A word the column cannot hold fails the statement first.
        assert!(!names_the_totals_row(&["__total__".to_string(), "a".repeat(101)]));
        assert!(names_the_totals_row(&["__total__".to_string(), "a".repeat(100)]));
    }

    /// The word lists the retired statement fixture
    /// `tests/golden/spam/sql_training.json` recorded, in its order: each
    /// was trained as spam, then as ham, for one user, and its counts were
    /// asked for another who never trained. `Err` is the SQLSTATE both
    /// trainings fail with, writing nothing.
    fn recorded() -> Vec<(Vec<String>, Result<(), &'static str>)> {
        // `w` and four letters counting from `waaaa`: 500 distinct words,
        // the most a document trains.
        let five_hundred: Vec<String> = (0..500u32)
            .map(|n| {
                let letters: String =
                    [n / 17576, n / 676, n / 26, n].iter().map(|digit| char::from(b'a' + (digit % 26) as u8)).collect();
                format!("w{letters}")
            })
            .collect();
        vec![
            (words(&[]), Ok(())),
            (words(&["free"]), Ok(())),
            (words(&["free", "prize", "winner"]), Ok(())),
            // Each distinct word counts once per document.
            (words(&["free", "free", "prize", "free"]), Ok(())),
            // The column holds 100 characters and no more.
            (vec!["a".repeat(100)], Ok(())),
            (vec!["a".repeat(101)], Err("22001")),
            // The totals row's own name.
            (words(&["__total__"]), Err("21000")),
            (words(&["with space", "quote'd", "semi;colon", "$1", "ünïcode"]), Ok(())),
            (five_hundred, Ok(())),
            (words(&["click", "http", "bit", "claim", "your", "free", "money", "prize", "winner", "act", "now"]), Ok(())),
        ]
    }

    async fn new_user() -> String {
        let username = format!("training-{}", uuid::Uuid::new_v4());
        let row = pool()
            .first(schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]))
            .await
            .expect("the user is created");
        row.expect("a row").text("user_id")
    }

    #[test]
    fn the_recorded_cases_give_their_outcomes() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let cases = recorded();
            assert_eq!(cases.iter().map(|(list, _)| list.len()).sum::<usize>(), 1 + 3 + 4 + 1 + 1 + 1 + 5 + 500 + 11);
            assert_eq!(cases[8].0[..2], words(&["waaaa", "waaab"]));
            assert_eq!(cases[8].0[499], "waatf");

            let (trained, untrained) = (new_user().await, new_user().await);
            // How many documents of each class every word was in, so far.
            let mut expected: HashMap<String, i64> = HashMap::new();
            let mut documents = 0;
            for (list, outcome) in &cases {
                for is_spam in [true, false] {
                    let result = train_classifier(&trained, list, is_spam).await;
                    assert_eq!(result.as_ref().map_err(|error| error.code.as_deref().unwrap_or_default()), outcome.as_ref().map_err(|code| *code), "{list:?}");
                }
                if outcome.is_ok() && !list.is_empty() {
                    let distinct: HashSet<&String> = list.iter().collect();
                    for word in distinct {
                        *expected.entry(word.clone()).or_default() += 1;
                    }
                    documents += 1;
                }
                // As recorded: the counts of a user who never trained.
                assert!(get_word_counts(&untrained, list).await.unwrap().is_empty(), "{list:?}");
                // And of the one who did: each known word once, both classes
                // alike; the totals row is a known word too.
                let counts = get_word_counts(&trained, list).await.unwrap();
                let known: HashMap<String, WordCounts> = list
                    .iter()
                    .filter_map(|word| {
                        let n = if word == TOTAL_WORD { Some(documents).filter(|n| *n > 0) } else { expected.get(word).copied() };
                        n.map(|n| (word.clone(), WordCounts { spam_count: n, ham_count: n }))
                    })
                    .collect();
                assert_eq!(counts, known, "{list:?}");
                assert_eq!(get_classifier_doc_counts(&trained).await.unwrap(), DocCounts { spam_docs: documents, ham_docs: documents });
            }

            // The recorded reads and the reset, on the user who trained.
            let rows = get_all_training_for_user(&trained).await.unwrap();
            assert_eq!(rows.len(), expected.len() + 1);
            assert_eq!(expected.len(), 3 + 1 + 5 + 500 + 8);
            for row in &rows {
                let n = if row.word == TOTAL_WORD { documents } else { expected[&row.word] };
                assert_eq!((row.spam_count, row.ham_count, row.user_id.as_str()), (n, n, trained.as_str()), "{}", row.word);
            }
            assert_eq!((expected["free"], expected["prize"], expected["winner"], documents), (4, 3, 2, 7));
            assert_eq!(get_classifier_doc_counts(&trained).await.unwrap(), DocCounts { spam_docs: 7, ham_docs: 7 });
            clear_classifier_data(&trained).await.unwrap();
            assert!(get_all_training_for_user(&trained).await.unwrap().is_empty());
            assert_eq!(get_classifier_doc_counts(&trained).await.unwrap(), DocCounts::default());
        })
    }
}
