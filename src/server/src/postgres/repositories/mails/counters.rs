//! UID and mod-sequence allocation.
//!
//! `mail_uid_counters` is the authority that assigns IMAP UIDs and
//! mod-sequences: one row per (user, kind, scope, sent), incremented by an
//! insert that updates the row on conflict. A statement is atomic and its
//! write exclusive, which is what makes concurrent mail receipt race-free.
//! `mail_mailbox_uid` records the UID one mail holds in one mailbox.
//!
//! ```ignore
//! let uid = get_domain_uid_next(user_id, false).await?;                       // allocates
//! let next = get_uid_next(user_id, &UidScope::Domain { sent: false }).await?; // only reads
//! ```

use hoie_database_client::{coalesce, col, greatest, max, scalar, val, Bound, Delete, Expr, Insert, KeyRange, Query, PRIMARY};
use serde_json::{json, Value};

use super::domain_scope::mail_in_domains_on_side;
use super::imap_query::{domain_key, domain_modseq_index, on_side};
use super::table::{run, run_in, Record};
use super::views::uses_domain_uid_space;
use crate::logger;
use crate::postgres::schema::{
    self, INDEX_MAILS_USER_INBOX_UID, INDEX_MAILS_USER_SENT_MODSEQ, INDEX_MAILS_USER_SENT_UID,
    INDEX_MAIL_MAILBOX_UID_BOX_UID,
};
use crate::postgres::{DbError, DbResult, Param, Tx};

/// The highest `column` of `rows`, an index range whose last key part is
/// `column`: read backwards, the first row holds it. NULL without rows.
fn highest(rows: Query, column: &str) -> Expr {
    highest_key(rows, column, col(column))
}

/// The highest `key` of `rows`, an index range whose last key part is the
/// expression `key`, selected as `name`.
fn highest_key(rows: Query, name: &str, key: Expr) -> Expr {
    scalar(rows.reverse().limit(1).select(name, key))
}

/// The seed a counter row starts from: one past the highest value already
/// assigned in the scope, the highest of each index range given.
struct Seed {
    highest: Vec<Expr>,
}

impl Seed {
    /// The greatest of the ranges' highest values, an empty range counting
    /// as 0, plus one.
    fn value(self) -> Expr {
        greatest(self.highest.into_iter().map(|highest| highest.or_else(0))) + 1
    }
}

/// The counter row's key, typed by its columns.
fn counter_key(user_id: &str, kind: &str, scope: &str, sent: bool) -> Vec<hoie_database_client::Value> {
    schema::table("mail_uid_counters").key([Param::from(user_id), kind.into(), scope.into(), sent.into()])
}

/// The reservation: the first one inserts the seed, read in the same
/// statement; every later one finds the row and adds one. Either way the
/// statement returns the value reserved, as `next_uid`.
fn build_reserve_uid_query(user_id: &str, kind: &str, scope: &str, sent: bool, seed: Seed) -> Insert {
    schema::table("mail_uid_counters")
        .insert(&[("user_id", user_id.into()), ("uid_kind", kind.into()), ("uid_scope", scope.into()), ("sent", sent.into())])
        .set("last_uid", seed.value())
        .on_conflict_update(PRIMARY)
        .update("last_uid", col("last_uid") + 1)
        .returning_expr("next_uid", col("last_uid"))
}

/// The non-allocating counterpart of the reservation: what the NEXT
/// reservation would return, without consuming it. This is UIDNEXT
/// (RFC 3501 §2.3.1.1), which must exceed every UID ever assigned in the
/// scope and must never decrease, so it has to come from the counter that
/// assigns UIDs, not from a `MAX(uid)` over surviving rows.
///
/// The `coalesce` covers the pre-reservation state: a scope whose counter
/// row does not exist yet answers with the very seed the first reservation
/// would insert, so a peek and the allocation it predicts can never disagree.
fn build_peek_uid_next_query(user_id: &str, kind: &str, scope: &str, sent: bool, seed: Seed) -> Query {
    let counter = Query::table("mail_uid_counters").key(counter_key(user_id, kind, scope, sent)).select("next", col("last_uid") + 1);
    Query::row().select("uid_next", coalesce([scalar(counter), seed.value()]))
}

/// Seed for the domain-wide sequence, shared by the reservation and the peek.
///
/// The received side's UIDs are the received mail's `uid_domain` and the
/// `uid_inbox` of the sent mail filed into INBOX, both reserved from this
/// side's counter: its seed is the highest key of `mails_user_inbox_uid`,
/// which holds the two.
fn domain_seed(user_id: &str, sent: bool) -> Seed {
    let user = schema::table("mails").val("user_id", user_id);
    let highest = if sent {
        let rows = Query::table("mails").index(INDEX_MAILS_USER_SENT_UID, KeyRange::eq([user, val(true)]));
        highest(rows, "uid_domain")
    } else {
        let rows = Query::table("mails").index(INDEX_MAILS_USER_INBOX_UID, KeyRange::eq([user]));
        highest_key(rows, "uid_domain", schema::inbox_uid())
    };
    Seed { highest: vec![highest] }
}

/// Domain-wide UID-reservation query (kind `domain`, no scope).
pub fn build_domain_uid_query(user_id: &str, sent: bool) -> Insert {
    build_reserve_uid_query(user_id, "domain", "", sent, domain_seed(user_id, sent))
}

/// Domain-wide UIDNEXT peek: the same counter row as `build_domain_uid_query`.
pub fn build_domain_uid_next_query(user_id: &str, sent: bool) -> Query {
    build_peek_uid_next_query(user_id, "domain", "", sent, domain_seed(user_id, sent))
}

/// The highest UID of each of these mailboxes, from their mapping rows.
fn mailboxes_seed(user_id: &str, mailboxes: &[&str]) -> Seed {
    let mapping = schema::table("mail_mailbox_uid");
    let highest = mailboxes.iter().map(|mailbox| {
        let range = KeyRange::eq([mapping.val("user_id", user_id), mapping.val("mailbox", *mailbox)]);
        highest(Query::table("mail_mailbox_uid").index(INDEX_MAIL_MAILBOX_UID_BOX_UID, range), "uid")
    });
    Seed { highest: highest.collect() }
}

/// The kind of the counter an account's boxes take their UIDs from, keyed
/// by [`account_counter_scope`].
///
/// A kind of its own, not [`PER_ADDRESS_COUNTER_KIND`]'s: a folder's name
/// may be a whole address (`alerts@mydomain.test`), which is the key of an
/// old counter for another box. Under one kind, the folder's first
/// reservation would meet that row and carry on from its count, below the
/// folder's own UIDs, without reading its seed.
const ACCOUNT_COUNTER_KIND: &str = "account_box";

/// The kind of the counters an account's boxes took their UIDs from before,
/// one per address, keyed by the whole address. Nothing writes them now;
/// [`per_address_counters_highest`] reads them.
const PER_ADDRESS_COUNTER_KIND: &str = "account";

/// The scope of the counter an account's boxes take their UIDs from: the
/// account with its domain taken off, after its last `@`.
///
/// - For an address, that is its local part, which names its boxes
///   (`INBOX/accounts/<local>`, `Sent Messages/accounts/<local>`, as
///   `account_to_box` names them). An owner's addresses that share a local
///   part on different domains share those boxes, so they share the
///   counter: keyed by the whole address, two counters would hand out the
///   same UID in one box.
/// - For a folder the owner made, which the IMAP side names as
///   `<folder>@<domain>` (`box_to_account`), it is the folder's own name,
///   `@` and all: folders named `alerts@github.example` and
///   `alerts@gitlab.example` each keep a counter of their own, so neither's
///   UIDNEXT moves when the other gets mail.
fn account_counter_scope(account: &str) -> &str {
    account.rsplit_once('@').map_or(account, |(local, _)| local)
}

/// Seed for a per-account sequence, shared by the reservation and the peek.
///
/// Sources from `mail_mailbox_uid.uid`, the authoritative per-mailbox UID
/// store. The mailboxes are the paths the write side derives from (address,
/// sent): the per-account path `INBOX/accounts/<local>` or
/// `Sent Messages/accounts/<local>`, plus the raw local part for
/// user-created mailboxes, where the write side stores the box name
/// unchanged. And from the counters the boxes took their UIDs from before
/// they were keyed by local part ([`per_address_counters_highest`]), which
/// handed out UIDs no mapping row holds: a mail deleted for good takes its
/// rows with it, and a reservation whose save then failed (a refused
/// duplicate, a fault) keeps its UID. Mail apps saw UIDNEXT from those
/// counters, so the box must not start below them. The seed is the
/// value the reservation inserts, worked out before the insert meets the
/// row already there, so these reads run with every reservation and every
/// peek, as the mapping-row reads always have; they only count once the
/// row is made.
fn account_seed(user_id: &str, account: &str, sent: bool) -> Seed {
    let local_part = account_counter_scope(account);
    let per_account_path = if sent {
        format!("Sent Messages/accounts/{local_part}")
    } else {
        format!("INBOX/accounts/{local_part}")
    };
    let Seed { mut highest } = mailboxes_seed(user_id, &[&per_account_path, local_part]);
    highest.push(per_address_counters_highest(user_id, local_part, sent));
    Seed { highest }
}

/// The highest UID handed out on this side (`sent`) by the counters keyed by
/// a whole address with this local part, one per address, as account
/// counters were keyed before: the scopes from `<local>@` up to, not
/// including, `<local>A`. Text keys compare by their bytes and `A` follows
/// `@`, so those are exactly the scopes that start `<local>@`. NULL without
/// such counters. It also finds the old counter of a folder whose name
/// starts `<local>@`, which only starts the box higher: a gap in its UIDs.
fn per_address_counters_highest(user_id: &str, local_part: &str, sent: bool) -> Expr {
    let counters = schema::table("mail_uid_counters");
    let prefix = [counters.val("user_id", user_id), counters.val("uid_kind", PER_ADDRESS_COUNTER_KIND)];
    let range = KeyRange::within(
        prefix,
        Bound::included([counters.val("uid_scope", format!("{local_part}@"))]),
        Bound::excluded([counters.val("uid_scope", format!("{local_part}A"))]),
    );
    let rows = Query::table("mail_uid_counters").range(range).filter(col("sent").eq(counters.val("sent", sent)));
    scalar(rows.select("highest", max(col("last_uid"))))
}

/// Per-account UID-reservation query (kind [`ACCOUNT_COUNTER_KIND`], scope
/// [`account_counter_scope`]).
pub fn build_account_uid_query(user_id: &str, account: &str, sent: bool) -> Insert {
    let scope = account_counter_scope(account);
    build_reserve_uid_query(user_id, ACCOUNT_COUNTER_KIND, scope, sent, account_seed(user_id, account, sent))
}

/// Per-account UIDNEXT peek: the same counter row as `build_account_uid_query`.
pub fn build_account_uid_next_query(user_id: &str, account: &str, sent: bool) -> Query {
    let scope = account_counter_scope(account);
    build_peek_uid_next_query(user_id, ACCOUNT_COUNTER_KIND, scope, sent, account_seed(user_id, account, sent))
}

/// Seed for a mapped-utility sequence, shared by the reservation and the peek.
///
/// Scoped to the single `mail_mailbox_uid.mailbox` value the pivot rows
/// carry, with no `sent` axis: `Starred` and `Trash` are one mailbox each,
/// not a received/sent pair, so `(user, mailbox)` is the whole key.
fn mailbox_seed(user_id: &str, mailbox: &str) -> Seed {
    mailboxes_seed(user_id, &[mailbox])
}

/// Mapped-utility UID-reservation query (kind `mailbox`, scope = box name).
pub fn build_mailbox_uid_query(user_id: &str, mailbox: &str) -> Insert {
    build_reserve_uid_query(user_id, "mailbox", mailbox, false, mailbox_seed(user_id, mailbox))
}

/// Mapped-utility UIDNEXT peek: the same counter row as `build_mailbox_uid_query`.
pub fn build_mailbox_uid_next_query(user_id: &str, mailbox: &str) -> Query {
    build_peek_uid_next_query(user_id, "mailbox", mailbox, false, mailbox_seed(user_id, mailbox))
}

/// A counter value as the statement returned it; a missing or zero value
/// reads as 1.
fn counter_value(row: Option<&Record>, column: &str) -> i64 {
    row.and_then(|row| row.get(column))
        .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|number| number as i64)))
        .filter(|value| *value != 0)
        .unwrap_or(1)
}

async fn reserve_next_uid(query: Insert) -> DbResult<i64> {
    reserve_next_uid_in(None, query).await
}

/// Reserves the value the counter `query` names (one of the `build_*_query`
/// reservations here) in `tx`, or on the pool when `None`. In a transaction
/// that rolls back, the reservation goes back with it.
pub async fn reserve_next_uid_in(tx: Option<&Tx>, query: Insert) -> DbResult<i64> {
    let result = run_in(tx, query).await?;
    Ok(counter_value(result.rows.first(), "next_uid"))
}

#[allow(clippy::result_large_err)] // `DbError` is the crate's error type, as large as it is.
fn logged<T>(message: &str, context: Value, result: DbResult<T>) -> DbResult<T> {
    if let Err(error) = &result {
        logger::error_with(message, context, error);
    }
    result
}

/// Reserves the next UID of the user's domain-wide sequence.
///
/// The counter is the authoritative UID source, so a reservation failure
/// aborts the save: an `Err` here must never be replaced by a fabricated
/// UID, which would collide with the mailbox's first message.
pub async fn get_domain_uid_next(user_id: &str, sent: bool) -> DbResult<i64> {
    logged("Error getting next UID", json!({}), reserve_next_uid(build_domain_uid_query(user_id, sent)).await)
}

/// Reserves the next UID of one account's sequence: the sequence of the
/// boxes its local part names, shared by every address with that local part.
pub async fn get_account_uid_next(user_id: &str, account: &str, sent: bool) -> DbResult<i64> {
    logged(
        "Error getting account UID next",
        json!({}),
        reserve_next_uid(build_account_uid_query(user_id, account, sent)).await,
    )
}

/// Reserves the next UID for a mapped-utility mailbox (`Starred`, `Trash`).
/// Callers pass the literal box name, the same string persisted in
/// `mail_mailbox_uid.mailbox`. Not for per-account boxes: those go through
/// `get_account_uid_next`, because their sent and received halves are
/// different mailboxes that share one number space.
pub async fn get_mailbox_uid_next(user_id: &str, mailbox: &str) -> DbResult<i64> {
    logged(
        "Error getting mailbox UID next",
        json!({ "mailbox": mailbox }),
        reserve_next_uid(build_mailbox_uid_query(user_id, mailbox)).await,
    )
}

/// Which counter row assigns a mailbox's UIDs. One variant per reservation
/// function (`Domain` pairs with `get_domain_uid_next`, `Account` with
/// `get_account_uid_next`, `Mailbox` with `get_mailbox_uid_next`), so a peek
/// can never read a row its own write path does not use. An `Account` names
/// an address, and reads the counter of its local part: every address with
/// that local part, on any domain, reads the same row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UidScope {
    Domain { sent: bool },
    Account { account: String, sent: bool },
    Mailbox { mailbox: String },
}

/// The statement `get_uid_next` runs for `scope`.
pub fn build_uid_next_query(user_id: &str, scope: &UidScope) -> Query {
    match scope {
        UidScope::Domain { sent } => build_domain_uid_next_query(user_id, *sent),
        UidScope::Mailbox { mailbox } => build_mailbox_uid_next_query(user_id, mailbox),
        UidScope::Account { account, sent } => build_account_uid_next_query(user_id, account, *sent),
    }
}

/// UIDNEXT for a mailbox (RFC 3501 §2.3.1.1) without allocating a UID: what
/// the reservation function matching `scope` would hand out next.
///
/// Fails on a database fault instead of returning a floor. A fabricated-low
/// UIDNEXT re-promises a UID the counter has already handed out, and every
/// caller (SELECT / EXAMINE / STATUS) turns an `Err` into a retry-friendly
/// tagged `NO`.
pub async fn get_uid_next(user_id: &str, scope: &UidScope) -> DbResult<i64> {
    let result = run(build_uid_next_query(user_id, scope)).await.map(|result| counter_value(result.rows.first(), "uid_next"));
    logged("Error reading UIDNEXT", json!({}), result)
}

/// The statement `delete_mailbox_uid` runs.
pub fn build_delete_mailbox_uid_query(user_id: &str, mailbox: &str, mail_id: &str) -> Delete {
    Delete::from("mail_mailbox_uid").key(schema::table("mail_mailbox_uid").key([user_id, mailbox, mail_id]))
}

/// Drops a `mail_mailbox_uid` mapping row. Used by the mapped-utility flag
/// hook (see `sync_mailbox_pivot`): a STORE that clears `\Flagged` on a
/// starred mail has to remove its `Starred` pivot. Idempotent: a delete
/// against a pivot that does not exist is a legal no-op.
///
/// Not a substitute for an expunge on a mapped destination, which keeps the
/// pivot so the mailbox's UID sequence stays intact. This drops the pivot
/// outright, so the UID it held is retired forever: a re-star draws a fresh
/// higher UID.
pub async fn delete_mailbox_uid(user_id: &str, mailbox: &str, mail_id: &str) -> DbResult<()> {
    let result = run(build_delete_mailbox_uid_query(user_id, mailbox, mail_id)).await.map(|_| ());
    logged(
        "Failed to delete mail_mailbox_uid mapping",
        json!({ "user_id": user_id, "mailbox": mailbox, "mail_id": mail_id }),
        result,
    )
}

/// Mirrors a mail's mapped-utility membership flag into `mail_mailbox_uid`.
/// The pivot table for a mapped-utility folder (`Starred`, `Trash`) has to
/// agree with the corresponding `mails` flag (`saved`, `deleted`): the view
/// shows exactly the mails with a pivot row. Called from every path that
/// flips the flag.
///
/// `is_present` names the target state, not the delta. Both branches are
/// idempotent, so a repeat STORE that doesn't change the flag stays cheap.
pub async fn sync_mailbox_pivot(user_id: &str, mailbox: &str, mail_id: &str, is_present: bool) -> DbResult<()> {
    if is_present {
        // Reserve a fresh mailbox UID and try to insert. If the pivot already
        // exists the write keeps the old uid and the reservation is wasted:
        // cheap, and it preserves UID monotonicity for the case that matters,
        // where an unstar-then-restar draws a NEW higher uid.
        let uid = get_mailbox_uid_next(user_id, mailbox).await?;
        write_mailbox_uid(user_id, mailbox, mail_id, uid).await?;
        Ok(())
    } else {
        delete_mailbox_uid(user_id, mailbox, mail_id).await
    }
}

/// Records a mail's per-mailbox UID. On a conflict on the primary key the
/// row's own `uid` is written back, so a row that already exists still comes
/// back through `returning`: skipping the conflict would return no row, and
/// the caller could not tell the persisted UID from the one it proposed. A
/// UID already taken in the mailbox is still a unique violation.
pub fn build_write_mailbox_uid_query(user_id: &str, mailbox: &str, mail_id: &str, uid: i64) -> Insert {
    schema::table("mail_mailbox_uid")
        .insert(&[("user_id", user_id.into()), ("mailbox", mailbox.into()), ("mail_id", mail_id.into()), ("uid", uid.into())])
        .on_conflict_update(PRIMARY)
        .update("uid", col("uid"))
        .returning(["uid"])
}

/// Records a UID assignment in the per-(user, mailbox, mail) mapping.
///
/// Returns the UID the mapping actually holds: the just-inserted `uid`, or
/// the earlier one when a row for `(user, mailbox, mail_id)` already exists
/// (COPY twice, or a retry after a partial failure). Callers reporting a
/// destination UID over the wire must use the return value, not the `uid`
/// they reserved.
///
/// Fails rather than answering nothing: this mapping is the sole per-mailbox
/// UID source, so a swallowed fault would leave the mail invisible in its
/// destination.
pub async fn write_mailbox_uid(user_id: &str, mailbox: &str, mail_id: &str, uid: i64) -> DbResult<i64> {
    let result = run(build_write_mailbox_uid_query(user_id, mailbox, mail_id, uid)).await.map(|result| {
        result
            .rows
            .first()
            .and_then(|row| row.get("uid"))
            .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|number| number as i64)))
            .unwrap_or(uid)
    });
    logged(
        "Failed to record mail_mailbox_uid mapping — aborting to force retry",
        json!({ "user_id": user_id, "mailbox": mailbox, "mail_id": mail_id, "uid": uid }),
        result,
    )
}

/// Mod-sequence reservation query (kind `modseq`; scope and `sent` unused),
/// seeded from the highest `modseq` of the user's mail on either side of
/// `sent`.
pub fn build_modseq_query(user_id: &str) -> Insert {
    let user = schema::table("mails").val("user_id", user_id);
    let highest = [false, true].map(|sent| {
        let rows = Query::table("mails").index(INDEX_MAILS_USER_SENT_MODSEQ, KeyRange::eq([user.clone(), val(sent)]));
        highest(rows, "modseq")
    });
    build_reserve_uid_query(user_id, "modseq", "", false, Seed { highest: highest.to_vec() })
}

/// Reserves the next mod-sequence for a user's next mailbox mutation. Every
/// insert, flag change and expunge that alters a mailbox stamps the value
/// returned here, so HIGHESTMODSEQ advances monotonically.
pub async fn get_next_modseq(user_id: &str) -> DbResult<i64> {
    logged("Error reserving next modseq", json!({}), reserve_next_uid(build_modseq_query(user_id)).await)
}

/// The statement `get_highest_modseq` runs: one row, `highest`, or none for
/// a domain view with no mail.
///
/// A scoped login's HIGHESTMODSEQ covers only its domains' mail. Unscoped it
/// stays the box-wide maximum, membership aside, as before.
pub fn build_highest_modseq_query(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> Query {
    let scope = |query: Query| match domains {
        Some(domains) => query.filter(mail_in_domains_on_side(sent, domains)),
        None => query,
    };
    match mailbox.filter(|name| !uses_domain_uid_space(Some(name))) {
        // Read backwards along the side's mod-sequence index: the first row
        // in scope holds the highest. The received side's holds the sent
        // mail filed into INBOX too.
        None => {
            let side = KeyRange::eq(domain_key(user_id, sent));
            scope(Query::table("mails").alias("m").index(domain_modseq_index(sent), side))
                .reverse()
                .limit(1)
                .select("highest", col("m.modseq"))
        }
        Some(mailbox) => {
            let user = schema::table("mails").val("user_id", user_id);
            let mapping = schema::table("mail_mailbox_uid");
            let mails = Query::table("mails")
                .alias("m")
                .key([col("x.mail_id")])
                .filter(col("m.user_id").eq(col("x.user_id")))
                .filter(on_side(sent));
            Query::table("mail_mailbox_uid")
                .alias("x")
                .index(INDEX_MAIL_MAILBOX_UID_BOX_UID, KeyRange::eq([user, mapping.val("mailbox", mailbox)]))
                .join(scope(mails))
                .select("highest", max(col("m.modseq")).or_else(1))
        }
    }
}

/// HIGHESTMODSEQ for a mailbox: the largest mod-sequence of any message
/// routed to it. A database fault reads as 1, the floor every row starts at,
/// never as 0, which would signal "no persistent mod-sequences".
pub async fn get_highest_modseq(user_id: &str, mailbox: Option<&str>, sent: bool, domains: Option<&[String]>) -> i64 {
    let result: Result<i64, DbError> = run(build_highest_modseq_query(user_id, mailbox, sent, domains)).await.map(|result| {
        result
            .rows
            .first()
            .and_then(|row| row.get("highest"))
            .and_then(|value| value.as_i64().or_else(|| value.as_f64().map(|number| number as i64)))
            .unwrap_or(1)
    });
    result.unwrap_or_else(|error| {
        logger::error_with("Failed to get highest modseq", json!({}), &error);
        1
    })
}

#[cfg(test)]
mod tests {
    use hoie_database_client::Type;
    use serde_json::json;

    use super::super::table::script::{fault, with_script};
    use super::*;
    use crate::postgres::pool::test_database;
    use crate::postgres::{pool, Executor};

    const USER_ID: &str = "11111111-1111-1111-1111-111111111111";

    async fn new_user(username: &str) -> String {
        let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
        pool().first(insert).await.unwrap().unwrap().text("user_id")
    }

    /// A mail with these numbers, received unless `sent`, delivered to `to`.
    async fn new_mail(user_id: &str, number: u32, sent: bool, uid_domain: i64, modseq: i64, to: &str) -> String {
        let insert = schema::table("mails")
            .insert(&[
                ("user_id", user_id.into()),
                ("message_id", format!("<{number}@counters.test>").into()),
                ("sent", sent.into()),
                ("uid_domain", uid_domain.into()),
                ("modseq", modseq.into()),
                ("to_address", Param::json(&json!([{ "address": to }]))),
                // The key of its empty subject, as a writer stores it.
                ("thread_subject_key", schema::thread_subject_key("").into()),
            ])
            .returning(["mail_id"]);
        pool().first(insert).await.unwrap().unwrap().text("mail_id")
    }

    async fn mapped_uid(user_id: &str, mailbox: &str, mail_id: &str) -> Option<i64> {
        let mapping = schema::table("mail_mailbox_uid");
        let row = pool().first(Query::table("mail_mailbox_uid").key(mapping.key([user_id, mailbox, mail_id]))).await.unwrap();
        row.map(|row| row.i64("uid"))
    }

    /// Reservations and peeks against a real database: each counter starts
    /// one past the highest number its scope's data holds, reads that seed
    /// once, and counts up from there; a peek allocates nothing.
    #[test]
    fn a_counter_is_seeded_from_the_data_once_and_then_counts_up() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            // A user with no mail: every counter starts at one.
            let bob = new_user("counters-seed-bob").await;
            assert_eq!(get_uid_next(&bob, &UidScope::Domain { sent: false }).await.unwrap(), 1);
            assert_eq!(get_domain_uid_next(&bob, false).await.unwrap(), 1);
            assert_eq!(get_domain_uid_next(&bob, false).await.unwrap(), 2);
            assert_eq!(get_next_modseq(&bob).await.unwrap(), 1);

            let ann = new_user("counters-seed-ann").await;
            let first = new_mail(&ann, 1, false, 5, 40, "a@one.test").await;
            let second = new_mail(&ann, 2, false, 9, 42, "b@two.test").await;
            new_mail(&ann, 3, true, 3, 7, "c@one.test").await;
            write_mailbox_uid(&ann, "INBOX/accounts/sales", &first, 7).await.unwrap();
            write_mailbox_uid(&ann, "sales", &second, 12).await.unwrap();
            write_mailbox_uid(&ann, "INBOX/accounts/info", &first, 30).await.unwrap();

            // Received mail continues after the highest UID given; the peek
            // before the counter exists answers the seed, and allocates nothing.
            let received = UidScope::Domain { sent: false };
            assert_eq!(get_uid_next(&ann, &received).await.unwrap(), 10);
            assert_eq!(get_uid_next(&ann, &received).await.unwrap(), 10);
            assert_eq!(get_domain_uid_next(&ann, false).await.unwrap(), 10);
            assert_eq!(get_domain_uid_next(&ann, false).await.unwrap(), 11);
            assert_eq!(get_uid_next(&ann, &received).await.unwrap(), 12);
            // Sent mail has a counter of its own.
            assert_eq!(get_domain_uid_next(&ann, true).await.unwrap(), 4);
            // An account is seeded from the mapping rows under both its names.
            assert_eq!(get_account_uid_next(&ann, "sales@example.com", false).await.unwrap(), 13);
            assert_eq!(get_account_uid_next(&ann, "sales@example.com", false).await.unwrap(), 14);
            let sales = UidScope::Account { account: "sales@example.com".into(), sent: false };
            assert_eq!(get_uid_next(&ann, &sales).await.unwrap(), 15);
            assert_eq!(get_account_uid_next(&ann, "sales@example.com", true).await.unwrap(), 13);
            assert_eq!(get_account_uid_next(&ann, "info@example.com", false).await.unwrap(), 31);
            // A mapped-utility box has no sent axis, and no rows yet.
            assert_eq!(get_mailbox_uid_next(&ann, "Starred").await.unwrap(), 1);
            assert_eq!(get_uid_next(&ann, &UidScope::Mailbox { mailbox: "Starred".into() }).await.unwrap(), 2);
            assert_eq!(get_uid_next(&ann, &UidScope::Mailbox { mailbox: "Trash".into() }).await.unwrap(), 1);
            // One mod-sequence counter per user, over all of the user's mail.
            assert_eq!(get_next_modseq(&ann).await.unwrap(), 43);

            // The seed is read when the counter row is made and never again.
            new_mail(&ann, 4, false, 500, 900, "d@one.test").await;
            assert_eq!(get_domain_uid_next(&ann, false).await.unwrap(), 12);
            assert_eq!(get_next_modseq(&ann).await.unwrap(), 44);
        })
    }

    /// An owner's addresses that share a local part on different domains
    /// share the boxes named after it, `INBOX/accounts/<local>` and
    /// `Sent Messages/accounts/<local>`: they take those boxes' UIDs from one
    /// counter, and a session on any domain reads its UIDNEXT there.
    #[test]
    fn addresses_sharing_a_local_part_take_their_boxes_uids_from_one_counter() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let eve = new_user("counters-local-eve").await;
            assert_eq!(get_account_uid_next(&eve, "me@a.test", false).await.unwrap(), 1);
            assert_eq!(get_account_uid_next(&eve, "me@b.test", false).await.unwrap(), 2);
            assert_eq!(get_account_uid_next(&eve, "me@a.test", false).await.unwrap(), 3);
            for account in ["me@a.test", "me@b.test", "me@c.test"] {
                let scope = UidScope::Account { account: account.into(), sent: false };
                assert_eq!(get_uid_next(&eve, &scope).await.unwrap(), 4, "{account}");
            }
            // The sent side's box, and another local part's, count on their own.
            assert_eq!(get_account_uid_next(&eve, "me@b.test", true).await.unwrap(), 1);
            assert_eq!(get_account_uid_next(&eve, "me@a.test", true).await.unwrap(), 2);
            assert_eq!(get_account_uid_next(&eve, "you@a.test", false).await.unwrap(), 1);
        })
    }

    /// A folder the owner made comes to the counter as the IMAP side names
    /// it, `<folder>@<domain>`. One whose name holds an `@` keeps a counter
    /// of its own, which starts above its own mapping rows, and every
    /// session reads it, whatever its domain: another folder's mail, or the
    /// account box's, never moves its UIDNEXT.
    #[test]
    fn a_folder_whose_name_holds_an_at_keeps_a_counter_of_its_own() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let gus = new_user("counters-folder-gus").await;
            let mail = new_mail(&gus, 1, false, 1, 1, "alerts@a.test").await;
            write_mailbox_uid(&gus, "alerts@github.example", &mail, 9).await.unwrap();
            let gitlab = UidScope::Account { account: "alerts@gitlab.example@a.test".into(), sent: false };
            assert_eq!(get_uid_next(&gus, &gitlab).await.unwrap(), 1);

            assert_eq!(get_account_uid_next(&gus, "alerts@a.test", false).await.unwrap(), 1);
            assert_eq!(get_account_uid_next(&gus, "alerts@github.example@a.test", false).await.unwrap(), 10);
            assert_eq!(get_uid_next(&gus, &gitlab).await.unwrap(), 1);
            let github = UidScope::Account { account: "alerts@github.example@b.test".into(), sent: false };
            assert_eq!(get_uid_next(&gus, &github).await.unwrap(), 11);
        })
    }

    /// A folder named after a whole address is keyed by that address, which
    /// is the key an old counter of another box has: the account box of that
    /// address. The folder's new counter never carries on from that one. It
    /// starts above the folder's own UIDs and its own old counter, and the
    /// account box above its own.
    #[test]
    fn a_new_counter_never_carries_on_from_an_old_one_keyed_like_it() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let hal = new_user("counters-folder-hal").await;
            let counters = schema::table("mail_uid_counters");
            for (scope, last_uid) in [("alerts@mydomain.test", 3), ("alerts@mydomain.test@mydomain.test", 9)] {
                let insert = counters.insert(&[
                    ("user_id", hal.as_str().into()),
                    ("uid_kind", PER_ADDRESS_COUNTER_KIND.into()),
                    ("uid_scope", scope.into()),
                    ("sent", false.into()),
                    ("last_uid", last_uid.into()),
                ]);
                pool().insert(insert).await.unwrap();
            }
            let mail = new_mail(&hal, 1, false, 1, 1, "alerts@mydomain.test").await;
            write_mailbox_uid(&hal, "alerts@mydomain.test", &mail, 9).await.unwrap();

            let folder = "alerts@mydomain.test@mydomain.test";
            let scope = UidScope::Account { account: folder.into(), sent: false };
            assert_eq!(get_uid_next(&hal, &scope).await.unwrap(), 10);
            assert_eq!(get_account_uid_next(&hal, folder, false).await.unwrap(), 10);
            assert!(get_account_uid_next(&hal, "alerts@mydomain.test", false).await.unwrap() > 3);
        })
    }

    /// A box's counter replaces the one each of its addresses had before
    /// counters were keyed by local part, so it starts above the highest of
    /// them: a UID they handed out is never handed out again, even where the
    /// box's mapping rows no longer hold it.
    #[test]
    fn a_boxs_counter_starts_above_the_per_address_counters_it_replaces() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let fay = new_user("counters-local-fay").await;
            let counters = schema::table("mail_uid_counters");
            for (scope, sent, last_uid) in [
                ("me@a.test", false, 7),
                ("me@b.test", false, 12),
                ("me@b.test", true, 30),
                // Not the box's: another local part that starts the same.
                ("mel@a.test", false, 99),
                ("me.x@a.test", false, 98),
                ("Me@a.test", false, 97),
            ] {
                let insert = counters.insert(&[
                    ("user_id", fay.as_str().into()),
                    ("uid_kind", PER_ADDRESS_COUNTER_KIND.into()),
                    ("uid_scope", scope.into()),
                    ("sent", sent.into()),
                    ("last_uid", last_uid.into()),
                ]);
                pool().insert(insert).await.unwrap();
            }
            let mail = new_mail(&fay, 1, false, 1, 1, "me@a.test").await;
            write_mailbox_uid(&fay, "INBOX/accounts/me", &mail, 5).await.unwrap();

            let received = UidScope::Account { account: "me@c.test".into(), sent: false };
            assert_eq!(get_uid_next(&fay, &received).await.unwrap(), 13);
            assert_eq!(get_account_uid_next(&fay, "me@a.test", false).await.unwrap(), 13);
            assert_eq!(get_account_uid_next(&fay, "me@b.test", false).await.unwrap(), 14);
            assert_eq!(get_account_uid_next(&fay, "me@a.test", true).await.unwrap(), 31);
        })
    }

    #[test]
    fn twenty_tasks_reserving_at_once_get_distinct_consecutive_numbers() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let carol = new_user("counters-race-carol").await;
            new_mail(&carol, 1, false, 7, 1, "a@one.test").await;
            let tasks: Vec<_> = (0..20)
                .map(|_| {
                    let carol = carol.clone();
                    tokio::spawn(async move {
                        let mut mine = Vec::new();
                        for _ in 0..10 {
                            mine.push(get_domain_uid_next(&carol, false).await.unwrap());
                        }
                        mine
                    })
                })
                .collect();
            let mut all = Vec::new();
            for task in tasks {
                let mine = task.await.unwrap();
                assert!(mine.windows(2).all(|pair| pair[0] < pair[1]), "{mine:?}");
                all.extend(mine);
            }
            all.sort();
            assert_eq!(all, (8..=207).collect::<Vec<i64>>());
        })
    }

    #[test]
    fn a_mapping_keeps_its_first_uid_and_a_pivot_follows_its_flag() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let dan = new_user("counters-mapping-dan").await;
            let first = new_mail(&dan, 1, false, 1, 1, "a@one.test").await;
            let second = new_mail(&dan, 2, false, 2, 2, "a@one.test").await;

            // A second write of the same mapping reports the UID it holds.
            assert_eq!(write_mailbox_uid(&dan, "Archive", &first, 3).await.unwrap(), 3);
            assert_eq!(write_mailbox_uid(&dan, "Archive", &first, 8).await.unwrap(), 3);
            // A UID another mail holds in the box is a unique violation.
            let taken = write_mailbox_uid(&dan, "Archive", &second, 3).await.unwrap_err();
            assert!(taken.is_unique_violation(), "{taken:?}");
            // Deleting is idempotent, and retires the UID.
            delete_mailbox_uid(&dan, "Archive", &first).await.unwrap();
            delete_mailbox_uid(&dan, "Archive", &first).await.unwrap();
            assert_eq!(mapped_uid(&dan, "Archive", &first).await, None);
            assert_eq!(write_mailbox_uid(&dan, "Archive", &first, 8).await.unwrap(), 8);

            // Starring files the mail at a fresh UID, a repeat keeps it, and
            // a re-star after an unstar draws a higher one.
            sync_mailbox_pivot(&dan, "Starred", &first, true).await.unwrap();
            assert_eq!(mapped_uid(&dan, "Starred", &first).await, Some(1));
            sync_mailbox_pivot(&dan, "Starred", &first, true).await.unwrap();
            assert_eq!(mapped_uid(&dan, "Starred", &first).await, Some(1));
            sync_mailbox_pivot(&dan, "Starred", &first, false).await.unwrap();
            assert_eq!(mapped_uid(&dan, "Starred", &first).await, None);
            sync_mailbox_pivot(&dan, "Starred", &first, true).await.unwrap();
            assert_eq!(mapped_uid(&dan, "Starred", &first).await, Some(3));
        })
    }

    #[test]
    fn highest_modseq_covers_the_box_and_the_logins_domains_only() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let eve = new_user("counters-modseq-eve").await;
            assert_eq!(get_highest_modseq(&eve, None, false, None).await, 1);
            let first = new_mail(&eve, 1, false, 1, 40, "a@one.test").await;
            new_mail(&eve, 2, false, 2, 42, "b@two.test").await;
            new_mail(&eve, 3, true, 1, 7, "c@two.test").await;
            write_mailbox_uid(&eve, "INBOX/accounts/sales", &first, 1).await.unwrap();

            assert_eq!(get_highest_modseq(&eve, None, false, None).await, 42);
            assert_eq!(get_highest_modseq(&eve, None, true, None).await, 7);
            // The utility views read the domain space.
            assert_eq!(get_highest_modseq(&eve, Some("Junk"), false, None).await, 42);
            let one = ["one.test".to_string()];
            assert_eq!(get_highest_modseq(&eve, None, false, Some(&one[..])).await, 40);
            let none = ["none.test".to_string()];
            assert_eq!(get_highest_modseq(&eve, None, false, Some(&none[..])).await, 1);
            // A mapped box: its mails only.
            assert_eq!(get_highest_modseq(&eve, Some("INBOX/accounts/sales"), false, None).await, 40);
            assert_eq!(get_highest_modseq(&eve, Some("INBOX/accounts/sales"), false, Some(&one[..])).await, 40);
            let two = ["two.test".to_string()];
            assert_eq!(get_highest_modseq(&eve, Some("INBOX/accounts/sales"), false, Some(&two[..])).await, 1);
            assert_eq!(get_highest_modseq(&eve, Some("Trash"), false, None).await, 1);
        })
    }

    #[tokio::test]
    async fn a_fault_fails_a_reservation_and_a_peek_but_reads_as_the_floor_for_highestmodseq() {
        let (reserved, _) = with_script(vec![fault("57014")], get_domain_uid_next(USER_ID, false)).await;
        assert_eq!(reserved.unwrap_err().code.as_deref(), Some("57014"));
        let (peeked, _) = with_script(vec![fault("57014")], get_uid_next(USER_ID, &UidScope::Domain { sent: false })).await;
        assert_eq!(peeked.unwrap_err().code.as_deref(), Some("57014"));
        let (written, _) = with_script(vec![fault("57014")], write_mailbox_uid(USER_ID, "Archive", USER_ID, 1)).await;
        assert!(written.is_err());
        let (highest, _) = with_script(vec![fault("57014")], get_highest_modseq(USER_ID, None, false, None)).await;
        assert_eq!(highest, 1);
    }

    // The schema the counters rely on

    #[test]
    fn modseq_column_is_an_integer_not_null_default_1() {
        let mails = schema::table("mails");
        let modseq = mails.def().columns.iter().find(|column| column.name == "modseq").unwrap();
        assert_eq!((&modseq.ty, modseq.nullable), (&Type::Int, false));
        assert_eq!(modseq.default, Some(val(1)));
    }

    #[test]
    fn counters_table_declares_the_composite_primary_key() {
        assert_eq!(schema::table("mail_uid_counters").primary_key(), ["user_id", "uid_kind", "uid_scope", "sent"]);
    }
}
