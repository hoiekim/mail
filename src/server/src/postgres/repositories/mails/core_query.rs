//! The statements the core mail routes issue, built with no pool involved.
//!
//! ```ignore
//! let update = build_mark_mail_spam_query(user_id, mail_id, is_spam, modseq);
//! let result = run(update).await?;
//! ```

use hoie_database_client::{col, now, Query, Update};

use crate::postgres::schema;

/// `is_spam IS DISTINCT FROM is_spam` makes a re-mark of the same value
/// match no row, so the reserved mod-sequence goes unused and a CONDSTORE
/// client is not told a mail changed when nothing did. The flip is a
/// membership change (it moves the mail out of INBOX), so it has to stamp
/// `modseq` or the client reads an unchanged HIGHESTMODSEQ and never resyncs.
///
/// An expunged row matches neither this nor [`build_mail_exists_query`]: it is
/// kept only so the delta can report it gone, and to a route that takes a
/// mail id it is as missing as one that never existed.
pub fn build_mark_mail_spam_query(user_id: &str, mail_id: &str, is_spam: bool, modseq: i64) -> Update {
    let mails = schema::table("mails");
    Update::table("mails")
        .key(mails.key([mail_id]))
        .filter(mails.eq("user_id", user_id))
        .filter(col("expunged").eq(false))
        .filter(col("is_spam").is_distinct_from(is_spam))
        .set("is_spam", is_spam)
        .set("updated", now())
        .set("modseq", modseq)
        .returning(["mail_id"])
}

/// Distinguishes "no such mail" from "the update matched nothing".
pub fn build_mail_exists_query(user_id: &str, mail_id: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails")
        .key(mails.key([mail_id]))
        .filter(mails.eq("user_id", user_id))
        .filter(col("expunged").eq(false))
        .columns(["mail_id"])
        .limit(1)
}
