//! The rows of the account statements, read again only once the user's mail
//! has changed.
//!
//! An account statement (`build_account_stats_query`,
//! `build_account_addresses_query`) groups every mail of its user by address,
//! so it reads the whole of the user's `mails_user_date` range: every row of
//! every mail. Its rows are kept per statement and given again while both of
//! these hold:
//!
//! - this process has finished no write to `mails` since the rows were read
//!   ([`mail_writes`]): an insert, a flag change, an expunge, a delete;
//! - the user's most recently written row is the one it was when they were
//!   read: the newest entry of `mails_user_updated`. That one index entry and
//!   one row are all a call reads when nothing has changed, and they catch a
//!   row another process inserts, or updates with a new `updated`.
//!
//! Calls that miss at the same moment share one read ([`single_flight`]).
//!
//! ```ignore
//! let rows = account_cache::rows(user_id, build_account_stats_query(user_id, false, Some(&own), false, None)).await?;
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use futures_util::future::{BoxFuture, FutureExt};
use hoie_database_client::{KeyRange, Query};

use super::inflight::single_flight;
use super::table::{run, Record};
use crate::postgres::pool::mail_writes;
use crate::postgres::schema::{self, INDEX_MAILS_USER_UPDATED};
use crate::postgres::DbResult;

/// The user's most recently written row: its `mail_id` and `updated`, or
/// `None` when they have no mail.
type Newest = Option<Record>;

/// Rows read at one moment: the count of mail writes then, and the user's
/// newest row then.
#[derive(Debug, Clone)]
struct Kept {
    mail_writes: u64,
    newest: Newest,
    rows: Arc<Vec<Record>>,
}

/// Kept rows by user and statement.
#[derive(Debug, Default)]
struct Shelf {
    kept: HashMap<String, Kept>,
}

impl Shelf {
    /// The rows kept under `key`, if they were read at this count of writes
    /// and with this newest row.
    fn find(&self, key: &str, mail_writes: u64, newest: &Newest) -> Option<Arc<Vec<Record>>> {
        let kept = self.kept.get(key)?;
        (kept.mail_writes == mail_writes && kept.newest == *newest).then(|| kept.rows.clone())
    }

    /// Keeps `kept` under `key` unless the server has written mail since it
    /// was read (`now` writes), and lets go of every other such: none can be
    /// given again.
    fn keep(&mut self, key: String, kept: Kept, now: u64) {
        self.kept.retain(|_, other| other.mail_writes == now);
        if kept.mail_writes == now {
            self.kept.insert(key, kept);
        }
    }
}

fn shelf() -> MutexGuard<'static, Shelf> {
    static SHELF: OnceLock<Mutex<Shelf>> = OnceLock::new();
    SHELF.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The statement that reads the user's newest row.
pub fn build_newest_row_query(user_id: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails")
        .index(INDEX_MAILS_USER_UPDATED, KeyRange::eq([mails.val("user_id", user_id)]))
        .reverse()
        .limit(1)
        .columns(["mail_id", "updated"])
}

/// The rows of `query`, an account statement over `user_id`'s mail: kept
/// ones while the user's mail is as it was, else read now. Boxed, as the
/// pool's statements are, so the IMAP session's future stays small.
pub fn rows(user_id: &str, query: Query) -> BoxFuture<'static, DbResult<Arc<Vec<Record>>>> {
    let user_id = user_id.to_string();
    async move {
        #[cfg(test)]
        if super::table::script::active() {
            return Ok(Arc::new(run(query).await?.rows));
        }
        let writes = mail_writes();
        let newest = run(build_newest_row_query(&user_id)).await?.rows.into_iter().next();
        let key = format!("{user_id}\n{query:?}");
        if let Some(rows) = shelf().find(&key, writes, &newest) {
            return Ok(rows);
        }
        let flight = format!("account rows\n{writes}\n{newest:?}\n{key}");
        single_flight(&flight, move || async move {
            let rows = Arc::new(run(query).await?.rows);
            shelf().keep(key, Kept { mail_writes: writes, newest, rows: rows.clone() }, mail_writes());
            Ok(rows)
        })
        .await
    }
    .boxed()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn newest(mail_id: &str, updated: &str) -> Newest {
        Some(json!({ "mail_id": mail_id, "updated": updated }).as_object().unwrap().clone())
    }

    fn rows(address: &str) -> Arc<Vec<Record>> {
        Arc::new(vec![json!({ "address": address }).as_object().unwrap().clone()])
    }

    fn kept(mail_writes: u64, newest: Newest, rows: &Arc<Vec<Record>>) -> Kept {
        Kept { mail_writes, newest, rows: rows.clone() }
    }

    #[test]
    fn rows_are_given_again_only_at_the_same_writes_and_newest_row() {
        let mut shelf = Shelf::default();
        let first = rows("a@x.test");
        let at = newest("m1", "2026-12-01T00:00:00Z");
        shelf.keep("k".into(), kept(4, at.clone(), &first), 4);
        assert!(Arc::ptr_eq(&shelf.find("k", 4, &at).unwrap(), &first));
        // Another statement, a write by this server, another newest row, no
        // mail at all.
        assert!(shelf.find("other", 4, &at).is_none());
        assert!(shelf.find("k", 5, &at).is_none());
        assert!(shelf.find("k", 4, &newest("m2", "2026-12-01T00:00:00Z")).is_none());
        assert!(shelf.find("k", 4, &newest("m1", "2026-12-01T00:00:01Z")).is_none());
        assert!(shelf.find("k", 4, &None).is_none());
    }

    #[test]
    fn a_user_with_no_mail_has_rows_kept_too() {
        let mut shelf = Shelf::default();
        let empty = Arc::new(Vec::new());
        shelf.keep("k".into(), kept(1, None, &empty), 1);
        assert!(Arc::ptr_eq(&shelf.find("k", 1, &None).unwrap(), &empty));
        assert!(shelf.find("k", 1, &newest("m1", "2026-12-01T00:00:00Z")).is_none());
    }

    #[test]
    fn rows_read_before_a_write_finished_are_not_kept() {
        let mut shelf = Shelf::default();
        let at = newest("m1", "2026-12-01T00:00:00Z");
        shelf.keep("k".into(), kept(4, at.clone(), &rows("old@x.test")), 5);
        assert!(shelf.find("k", 4, &at).is_none());
        assert!(shelf.find("k", 5, &at).is_none());
    }

    #[test]
    fn a_write_lets_go_of_every_user_s_rows() {
        let mut shelf = Shelf::default();
        let at = newest("m1", "2026-12-01T00:00:00Z");
        shelf.keep("one".into(), kept(4, at.clone(), &rows("a@x.test")), 4);
        shelf.keep("two".into(), kept(4, None, &rows("b@x.test")), 4);
        let fresh = rows("c@x.test");
        shelf.keep("three".into(), kept(5, at.clone(), &fresh), 5);
        assert_eq!(shelf.kept.keys().collect::<Vec<_>>(), ["three"]);
        assert!(Arc::ptr_eq(&shelf.find("three", 5, &at).unwrap(), &fresh));
    }
}
