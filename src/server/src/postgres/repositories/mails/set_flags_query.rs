//! The statements one IMAP STORE runs, built without touching the pool so a
//! test can look at them.
//!
//! A STORE on a domain view with no UNCHANGEDSINCE is one UPDATE over the
//! rows it addresses. Otherwise the addressed rows are read first
//! (`matched_uid`) and the UPDATE takes them by id, two statements as the
//! old guarded STORE was:
//!
//! - a guarded STORE has to report what the guard left alone, so it reads
//!   what the range matched before it writes;
//! - an UPDATE starts from `mails`, the table it changes. A mapped box's rows
//!   are found through `mail_mailbox_uid`, so one UPDATE could reach them
//!   only by reading every mail of the owner, or by a subquery the engine
//!   runs again for each of those mails. Read by the box's UID index first,
//!   the UPDATE reads only the mails it changes, by primary key.
//!
//! ```ignore
//! let queries = build_set_mail_flags_queries(user_id, mailbox, sent, start, end, true, &[("read", true)], None);
//! let rows = match queries.update(modseq) {
//!     Some(update) => run(update).await?,
//!     None => {
//!         let ids = /* the `mail_id`s of */ run(queries.matched_uid.clone()).await?;
//!         run(queries.update_matched(&ids, modseq, ceiling)).await?
//!     }
//! };
//! ```

use hoie_database_client::{col, now, val, Expr, Query, Update};

use super::imap_query::{mail_is, mails, mapped_box, mapping_of_mail, on_side, shown, uid_of, Window, FLAG_COLUMNS};
use super::model::{MODSEQ, UPDATED, USER_ID};

#[derive(Debug, Clone, PartialEq)]
pub struct SetMailFlagsQueries {
    /// The messages the STORE addresses as they stand, in UID order:
    /// `mail_id`, `uid`, the five flags and `modseq`. What a STORE that names
    /// no stored flag answers with.
    pub select: Query,
    /// The same messages, `mail_id` and `uid` only: what the UPDATE takes by
    /// id, and what a guarded STORE reports as MODIFIED when the guard left
    /// it alone. A `UID STORE 1:*` over a large mailbox has no reason to
    /// read eight flag columns per row for that.
    pub matched_uid: Query,
    /// The UPDATE of a domain view without a guard, which reaches its rows
    /// itself.
    direct: Option<Query>,
    user_id: String,
    sent: bool,
    mailbox: Option<String>,
    window: Window,
    /// What the box shows: the condition every row the UPDATE takes by id
    /// must still meet.
    shown: Expr,
    set_clause: Vec<(&'static str, bool)>,
}

/// Builds the statements for a STORE over `start..=end` of `mailbox`.
///
/// `start` and `end` are UIDs when `use_uid`, 1-based sequence numbers
/// otherwise. `set_clause` is the flag columns to assign and their values.
#[allow(clippy::too_many_arguments)]
pub fn build_set_mail_flags_queries(
    user_id: &str,
    mailbox: Option<&str>,
    sent: bool,
    start: i64,
    end: i64,
    use_uid: bool,
    set_clause: &[(&'static str, bool)],
    domains: Option<&[String]>,
) -> SetMailFlagsQueries {
    // A STORE addresses messages in the selected mailbox, so it has to see
    // the same set the reads do: otherwise `UID STORE 1:* +FLAGS (\Deleted)`
    // on INBOX would flag quarantined spam the client was never shown, and
    // the following EXPUNGE would destroy it.
    let shown = shown(mailbox, sent, domains);
    let mapped = mapped_box(mailbox);
    let window = Window::of_store(start, end, use_uid);
    // A sequence number is a position in the box's UID-ordered list, the
    // one the sequence map is built from: so positions count only what the
    // box shows. In a mapped box that is the mapping rows whose mail is on
    // this side, not expunged and a member; mapping rows outlive the expunge
    // that hid their mail.
    let addressed = window.positioned(window.rows(user_id, sent, mapped).filter(shown.clone()));
    let uid = uid_of(mapped, sent);
    let matched = addressed.clone().columns(["m.mail_id"]).select("uid", uid);
    SetMailFlagsQueries {
        select: matched.clone().columns(FLAG_COLUMNS).columns(["m.modseq"]),
        matched_uid: matched,
        direct: mapped.is_none().then_some(addressed),
        user_id: user_id.to_string(),
        sent,
        mailbox: mapped.map(str::to_string),
        window,
        shown,
        set_clause: set_clause.to_vec(),
    }
}

impl SetMailFlagsQueries {
    /// The UPDATE of a domain view's addressed rows, unguarded, stamping
    /// `modseq`; `None` in a mapped box, whose rows [`Self::update_matched`]
    /// takes by id.
    pub fn update(&self, modseq: i64) -> Option<Update> {
        let rows = self.direct.clone()?;
        Some(self.assigned(Update::rows(rows), modseq))
    }

    /// The UPDATE of the mails `matched_uid` found, by id, stamping `modseq`.
    /// A mail that left the box since, or whose UID left the range, is not
    /// changed. With `ceiling` (UNCHANGEDSINCE) a mail whose mod-sequence
    /// exceeds it is left alone too.
    pub fn update_matched<S: AsRef<str>>(&self, mail_ids: &[S], modseq: i64, ceiling: Option<i64>) -> Update {
        let mut rows = Query::table("mails")
            .alias("m")
            .keys(mail_ids.iter().map(|id| mails().key([id.as_ref()])))
            .filter(mail_is(USER_ID, &self.user_id).and(on_side(self.sent)).and(self.shown.clone()));
        if let Some(mailbox) = &self.mailbox {
            rows = rows.join(mapping_of_mail(mailbox));
        }
        if let Window::Uids { low, high } = self.window {
            rows = rows.filter(uid_of(self.mailbox.as_deref(), self.sent).between(val(low), val(high)));
        }
        if let Some(ceiling) = ceiling {
            rows = rows.filter(col("m.modseq").le(val(ceiling)));
        }
        self.assigned(Update::rows(rows), modseq)
    }

    /// `update` assigning the flags, the database clock and `modseq`, and
    /// returning what `select` reads of each row it changed.
    fn assigned(&self, update: Update, modseq: i64) -> Update {
        let update = self.set_clause.iter().fold(update, |update, (column, value)| update.set(column, val(*value)));
        update
            .set(UPDATED, now())
            .set(MODSEQ, mails().val(MODSEQ, modseq))
            .returning(["m.mail_id"])
            .returning_expr("uid", uid_of(self.mailbox.as_deref(), self.sent))
            .returning(FLAG_COLUMNS)
            .returning(["m.modseq"])
    }
}

#[cfg(test)]
mod tests {
    use hoie_database_client::{Access, Bound, KeyRange};

    use super::*;
    use crate::postgres::repositories::mails::imap_query::inbox_uid;
    use crate::postgres::schema::{
        INDEX_MAILS_USER_INBOX_UID, INDEX_MAILS_USER_SENT_UID, INDEX_MAIL_MAILBOX_UID_BOX_UID,
    };

    const USER: &str = "11111111-1111-4111-8111-111111111111";
    const IDS: [&str; 2] = ["22222222-2222-4222-8222-222222222222", "33333333-3333-4333-8333-333333333333"];
    const SEEN: [(&str, bool); 1] = [("read", true)];

    fn build(mailbox: Option<&str>, use_uid: bool) -> SetMailFlagsQueries {
        build_set_mail_flags_queries(USER, mailbox, false, 3, 9, use_uid, &SEEN, None)
    }

    fn index_of(query: &Query) -> &str {
        match &query.access {
            Access::Index { index, .. } => index,
            Access::Primary { .. } => "PRIMARY",
            other => panic!("an unexpected way in: {other:?}"),
        }
    }

    fn assigned(update: &Update) -> Vec<&str> {
        update.set.iter().map(|assign| assign.column.as_str()).collect()
    }

    fn returned(update: &Update) -> Vec<&str> {
        update.returning.iter().map(|select| select.name.as_str()).collect()
    }

    #[test]
    fn a_domain_store_is_one_update_over_the_rows_it_addresses() {
        // INBOX: the received side's UID index, under the inbox UID.
        let queries = build(None, true);
        let update = queries.update(7).expect("a domain view updates its rows itself");
        assert_eq!(update.rows, Query::table("mails").alias("m").index(INDEX_MAILS_USER_INBOX_UID, {
            KeyRange::within([mails().val("user_id", USER)], Bound::included([val(3)]), Bound::included([val(9)]))
        }).filter(shown(None, false, None)));
        assert_eq!(assigned(&update), ["read", "updated", "modseq"]);
        assert_eq!(update.set[2].value, val(7));
        assert_eq!(returned(&update), ["mail_id", "uid", "read", "saved", "deleted", "draft", "answered", "modseq"]);
        assert_eq!(update.returning[1].expr, inbox_uid());

        // The unified Sent view: the sent side's, under `uid_domain`.
        let queries = build_set_mail_flags_queries(USER, None, true, 3, 9, true, &SEEN, None);
        let update = queries.update(7).unwrap();
        assert_eq!(update.rows, Query::table("mails").alias("m").index(INDEX_MAILS_USER_SENT_UID, {
            let [user_id, sent] = [mails().val("user_id", USER), mails().val("sent", true)];
            KeyRange::within([user_id, sent], Bound::included([val(3)]), Bound::included([val(9)]))
        }).filter(shown(None, true, None)));
        assert_eq!(update.returning[1].expr, col("m.uid_domain"));
    }

    #[test]
    fn a_store_by_id_takes_the_mails_of_the_box_side() {
        // A received box also takes the sent mail filed into INBOX.
        let received = build(Some("Archive"), true).update_matched(&IDS, 7, None);
        let filter = format!("{:?}", received.rows.filter);
        assert!(filter.contains("uid_inbox"), "{filter}");
        let sent = build_set_mail_flags_queries(USER, Some("Sent Messages/accounts/a"), true, 3, 9, true, &SEEN, None)
            .update_matched(&IDS, 7, None);
        let filter = format!("{:?}", sent.rows.filter);
        assert!(!filter.contains("uid_inbox"), "{filter}");
    }

    #[test]
    fn a_sequence_store_addresses_positions_of_what_the_box_shows() {
        for mailbox in [None, Some("Archive")] {
            let queries = build(mailbox, false);
            for query in [&queries.select, &queries.matched_uid] {
                assert_eq!((query.offset, query.limit), (2, Some(7)), "{mailbox:?}");
                assert!(query.filter.is_some());
            }
        }
        let update = build(None, false).update(7).unwrap();
        assert_eq!((update.rows.offset, update.rows.limit), (2, Some(7)));
    }

    #[test]
    fn a_mapped_store_reads_the_box_and_updates_its_mails_by_id() {
        let queries = build(Some("Archive"), true);
        assert_eq!(index_of(&queries.matched_uid), INDEX_MAIL_MAILBOX_UID_BOX_UID);
        assert!(queries.update(7).is_none());
        let update = queries.update_matched(&IDS, 7, None);
        assert_eq!((update.rows.table.as_str(), index_of(&update.rows)), ("mails", "PRIMARY"));
        assert_eq!(update.rows.joins[0].query.table, "mail_mailbox_uid");
        assert_eq!(update.returning[1].expr, col("x.uid"));
        assert_eq!(assigned(&update), ["read", "updated", "modseq"]);
    }

    #[test]
    fn a_guarded_store_leaves_newer_rows_alone_and_the_read_unguarded() {
        for mailbox in [None, Some("Archive")] {
            let queries = build(mailbox, true);
            let guard = col("m.modseq").le(val(4));
            let guarded = queries.update_matched(&IDS, 7, Some(4));
            let unguarded = queries.update_matched(&IDS, 7, None);
            assert_eq!(guarded.rows.filter, unguarded.rows.filter.map(|filter| filter.and(guard)));
            assert_ne!(queries.matched_uid.filter, guarded.rows.filter);
        }
    }

    #[test]
    fn a_store_postgres_refused_addresses_nothing() {
        let queries = build_set_mail_flags_queries(USER, None, false, 0, 9, false, &SEEN, None);
        assert_eq!((queries.select.offset, queries.select.limit), (0, Some(0)));
    }
}
