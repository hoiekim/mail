//! Filing the mail a user sends to their own address into INBOX.
//!
//! A user holds one row per Message-ID (`mails_user_message_unique`), so a
//! mail they send to one of their own addresses is one row: the sent row of
//! Sent, which is also in INBOX and in the account box of the address it was
//! sent to, as the web app's inbox shows it. The received side numbers the
//! row by a UID of its own, `mails.uid_inbox`, reserved from the received
//! domain-wide sequence, and the account box by its mapping row: the two
//! UIDs a received delivery to that address would have reserved
//! ([`InboxFiling`]). Its flags are the row's, shared by every view of it.
//!
//! "Addressed to yourself" is read off the mail, not waited for: a `To`,
//! `Cc` or `Bcc` address on a domain the sender owns ([`own_recipient`]). A
//! mail to the bare served zone never leaves the server, and one sent
//! through Mailgun to another of the sender's domains may come back to it,
//! under the Message-ID Mailgun gave it; since the sent copy is stored under
//! that same Message-ID, the two meet on `mails_user_message_unique` in
//! either arrival order, so the mail is in INBOX and Sent once.
//!
//! A send files the mail as it saves it (or promotes an already-delivered
//! copy in place if Mailgun delivered it back first); a delivery never files
//! an unfiled sent row, since its sender chose its Message-ID. The mail sent
//! to oneself before sends filed it stays in Sent alone until the one-off
//! repair `examples/file_sent_to_self.rs`, run by hand, files it; the server
//! never does.
//!
//! ```ignore
//! if let Some(address) = own_recipient(&recipients, &owned) {
//!     input.inbox_filing = Some(reserve_inbox_filing(user_id, &address).await?);
//! }
//! ```

use super::core::InboxFiling;
use super::counters::{get_account_uid_next, get_domain_uid_next};
use crate::domains::AddressOnDomains;
use crate::imap::util::account_to_box;
use crate::database::DbResult;

/// The first of `recipients` (`To`, then `Cc`, then `Bcc`) on one of
/// `owned_domains`, lower-cased: the sender's own address a mail is
/// addressed to, which files it into INBOX. `None` for a mail addressed to
/// no address of theirs.
pub fn own_recipient<I, S>(recipients: I, owned_domains: &[String]) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let owned = AddressOnDomains::new(owned_domains);
    recipients
        .into_iter()
        .map(|address| address.as_ref().trim().to_lowercase())
        .find(|address| address.contains('@') && owned.matches(address))
}

/// Reserves what filing a mail addressed to `address` takes: a UID in the
/// owner's received domain-wide sequence and one in the received sequence of
/// `address`'s account box, as a received delivery to `address` reserves
/// them.
pub async fn reserve_inbox_filing(user_id: &str, address: &str) -> DbResult<InboxFiling> {
    let (uid, uid_mailbox) =
        tokio::join!(get_domain_uid_next(user_id, false), get_account_uid_next(user_id, address, false));
    Ok(InboxFiling { uid: uid?, mailbox: Some(account_to_box(address)), uid_mailbox: Some(uid_mailbox?) })
}

#[cfg(test)]
mod tests {
    use super::super::core::{get_mail_by_message_id, save_mail, SaveMailInput, SavedMail};
    use super::super::counters::{get_highest_modseq, get_uid_next, sync_mailbox_pivot, UidScope};
    use super::super::imap::{
        count_messages, expunge_mails_by_uid, get_all_uids, get_first_unseen_uid, get_mail_flag_updates,
        get_mails_by_range, search_mails_by_uid, set_mail_flags, MessageCounts, StoreOperationType,
    };
    use super::super::imap_query::{SimplifiedCriterion, TextKey};
    use super::super::pivot_decisions::{STARRED_MAILBOX, TRASH_MAILBOX};
    use super::super::views::INBOX_VIEW;
    use super::*;
    use crate::imap::types::SequenceRange;
    use crate::imap::util::account_to_sent_box;
    use crate::database::pool::test_database;
    use crate::database::{pool, schema, Executor};
    use serde_json::{json, Value};

    fn domains(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    async fn new_user(username: &str) -> String {
        let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
        pool().first(insert).await.unwrap().unwrap().text("user_id")
    }

    async fn own_domain(user_id: &str, name: &str) {
        let insert = schema::table("domains").insert(&[("name", name.into()), ("user_id", user_id.into())]);
        pool().insert(insert).await.unwrap();
    }

    fn party(address: &str) -> Value {
        json!([{ "address": address }])
    }

    /// A mail delivered to `to`, saved as the SMTP lane saves it.
    async fn receive(user_id: &str, message_id: &str, to: &str) -> SavedMail {
        let uid_domain = get_domain_uid_next(user_id, false).await.unwrap();
        let uid_mailbox = get_account_uid_next(user_id, to, false).await.unwrap();
        let input = SaveMailInput {
            user_id: user_id.to_string(),
            message_id: message_id.to_string(),
            subject: Some(format!("received {message_id}")),
            from_address: Some(party("someone@outside.test")),
            to_address: Some(party(to)),
            envelope_to: Some(party(to)),
            uid_domain: Some(uid_domain),
            uid_mailbox: Some(uid_mailbox),
            mailbox: Some(account_to_box(to)),
            domain_mailbox: Some(INBOX_VIEW.to_string()),
            ..Default::default()
        };
        save_mail(&input).await.unwrap().unwrap()
    }

    /// A mail `from` sent to `to`, saved as a send saves it: filed into INBOX
    /// when `file` and it is addressed to an owned domain.
    async fn send(user_id: &str, message_id: &str, from: &str, to: &str, owned: &[String], file: bool) -> SavedMail {
        let uid_domain = get_domain_uid_next(user_id, true).await.unwrap();
        let uid_mailbox = get_account_uid_next(user_id, from, true).await.unwrap();
        let inbox_filing = match own_recipient([to], owned).filter(|_| file) {
            Some(address) => Some(reserve_inbox_filing(user_id, &address).await.unwrap()),
            None => None,
        };
        let input = SaveMailInput {
            user_id: user_id.to_string(),
            message_id: message_id.to_string(),
            subject: Some(format!("sent {message_id}")),
            from_address: Some(party(from)),
            to_address: Some(party(to)),
            envelope_from: Some(party(from)),
            envelope_to: Some(party(to)),
            read: true,
            sent: true,
            uid_domain: Some(uid_domain),
            uid_mailbox: Some(uid_mailbox),
            mailbox: Some(account_to_sent_box(from)),
            domain_mailbox: Some(INBOX_VIEW.to_string()),
            inbox_filing,
            ..Default::default()
        };
        save_mail(&input).await.unwrap().unwrap()
    }

    /// `(uid_domain, uid_inbox, sent, expunged)` of a stored mail.
    async fn stored(user_id: &str, message_id: &str) -> (i64, i64, bool, bool) {
        let mail = get_mail_by_message_id(user_id, message_id).await.unwrap().expect("the mail is stored");
        (mail.uid_domain, mail.uid_inbox, mail.sent, mail.expunged)
    }

    #[test]
    fn a_mail_sent_to_oneself_is_one_row_in_inbox_its_account_box_and_sent() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-send").await;
            own_domain(&user, "filing.test").await;
            let owned = domains(&["filing.test"]);
            let me = "me@filing.test";
            let (account_box, sent_box) = (account_to_box(me), account_to_sent_box(me));
            let (inbox, sent) = (None, Some(sent_box.as_str()));
            let account = Some(account_box.as_str());

            let received = receive(&user, "<in@outside.test>", me).await;
            let to_self = send(&user, "<self@filing.test>", me, me, &owned, true).await;
            let to_other = send(&user, "<other@filing.test>", me, "you@outside.test", &owned, true).await;
            let (sent_uid, inbox_uid, is_sent, _) = stored(&user, "<self@filing.test>").await;
            assert!(is_sent);
            assert_eq!(sent_uid, to_self.uid_domain.unwrap());
            // The received side numbers it after the mail received before it.
            assert_eq!(inbox_uid, received.uid_domain.unwrap() + 1);
            assert_eq!(stored(&user, "<other@filing.test>").await.1, 0);

            // INBOX and the account box list it under their own UIDs, Sent
            // under its sent UID; the mail to someone else is in Sent only.
            assert_eq!(get_all_uids(&user, inbox, false, None).await, vec![received.uid_domain.unwrap(), inbox_uid]);
            let account_uids = get_all_uids(&user, account, false, None).await;
            assert_eq!(account_uids.len(), 2);
            assert_eq!(account_uids[0], received.uid_mailbox.unwrap());
            assert_eq!(get_all_uids(&user, None, true, None).await, vec![sent_uid, to_other.uid_domain.unwrap()]);
            assert_eq!(get_all_uids(&user, sent, true, None).await.len(), 2);
            assert_eq!(count_messages(&user, inbox, false, None).await, MessageCounts { total: 2, unread: 1 });
            assert_eq!(count_messages(&user, account, false, None).await, MessageCounts { total: 2, unread: 1 });
            assert_eq!(get_first_unseen_uid(&user, inbox, false, None).await, received.uid_domain);
            // UIDNEXT is past every UID the received side shows.
            assert_eq!(get_uid_next(&user, &UidScope::Domain { sent: false }).await.unwrap(), inbox_uid + 1);

            // A login scoped to the domain the mail was sent to sees it in
            // INBOX; one scoped elsewhere does not.
            let scoped = domains(&["filing.test"]);
            assert_eq!(count_messages(&user, inbox, false, Some(&scoped)).await.total, 2);
            let elsewhere = domains(&["elsewhere.test"]);
            assert_eq!(count_messages(&user, inbox, false, Some(&elsewhere)).await.total, 0);

            // A range read reports INBOX's UID as the domain UID the session
            // reads, and SEARCH finds it under it.
            let fields = ["uid_domain", "uid_mailbox", "read"];
            let rows =
                get_mails_by_range(&user, inbox, false, inbox_uid as f64, inbox_uid as f64, true, &fields, None, None)
                    .await;
            assert_eq!(rows.len(), 1);
            assert_eq!((rows[0].1.uid_domain(), rows[0].1.uid_mailbox()), (Some(inbox_uid), Some(inbox_uid)));
            let rows = get_mails_by_range(&user, None, true, 1.0, f64::INFINITY, true, &fields, None, None).await;
            assert_eq!(rows[0].1.uid_domain(), Some(sent_uid));
            let uid_set = SimplifiedCriterion::UidSet(vec![SequenceRange::single(inbox_uid as f64)]);
            assert_eq!(search_mails_by_uid(&user, inbox, false, &[uid_set], None).await, vec![inbox_uid]);
            let subject = SimplifiedCriterion::text(TextKey::Subject, "sent <self");
            assert_eq!(search_mails_by_uid(&user, inbox, false, &[subject.clone()], None).await, vec![inbox_uid]);
            assert_eq!(search_mails_by_uid(&user, None, true, &[subject], None).await, vec![sent_uid]);

            // A STORE in INBOX flags the one row: Sent sees the flag under its
            // own UID, and CHANGEDSINCE finds the change on both sides.
            let before = get_highest_modseq(&user, inbox, false, None).await;
            let flagged = set_mail_flags(
                &user,
                inbox,
                false,
                inbox_uid as f64,
                inbox_uid as f64,
                &["\\Flagged"],
                true,
                StoreOperationType::Add,
                None,
                None,
            )
            .await
            .expect("set_mail_flags");
            assert_eq!(
                flagged.updated.iter().map(|row| (row.uid, row.saved)).collect::<Vec<_>>(),
                vec![(inbox_uid, true)]
            );
            let modseq = flagged.updated[0].modseq;
            assert!(modseq > before);
            assert_eq!(get_highest_modseq(&user, inbox, false, None).await, modseq);
            assert_eq!(get_highest_modseq(&user, None, true, None).await, modseq);
            assert_eq!(get_highest_modseq(&user, account, false, None).await, modseq);
            let id = flagged.updated[0].mail_id.clone();
            let in_sent = get_mail_flag_updates(&user, None, true, &[id.as_str()], None).await;
            assert_eq!(
                in_sent.iter().map(|update| (update.uid, update.saved)).collect::<Vec<_>>(),
                vec![(sent_uid, true)]
            );
            let in_inbox = get_mail_flag_updates(&user, inbox, false, &[id.as_str()], None).await;
            assert_eq!(in_inbox.iter().map(|update| update.uid).collect::<Vec<_>>(), vec![inbox_uid]);
            let changed =
                get_mails_by_range(&user, inbox, false, 1.0, f64::INFINITY, true, &fields, Some(before as f64), None)
                    .await;
            assert_eq!(changed.iter().map(|(_, mail)| mail.uid_domain()).collect::<Vec<_>>(), vec![Some(inbox_uid)]);
            let changed =
                get_mails_by_range(&user, account, false, 1.0, 9.0, false, &fields, Some(before as f64), None).await;
            assert_eq!(changed.len(), 1);
            // Sent's STORE reaches the same row.
            let unseen = set_mail_flags(
                &user,
                None,
                true,
                sent_uid as f64,
                sent_uid as f64,
                &["\\Seen"],
                true,
                StoreOperationType::Remove,
                None,
                None,
            )
            .await
            .expect("set_mail_flags");
            assert_eq!(unseen.updated.iter().map(|row| row.uid).collect::<Vec<_>>(), vec![sent_uid]);
            assert_eq!(count_messages(&user, inbox, false, None).await, MessageCounts { total: 2, unread: 2 });

            // A MOVE out of INBOX removes the one row from every view.
            assert_eq!(
                expunge_mails_by_uid(&user, inbox, false, &[inbox_uid, 999], None).await.unwrap(),
                vec![inbox_uid]
            );
            assert!(stored(&user, "<self@filing.test>").await.3);
            assert_eq!(get_all_uids(&user, inbox, false, None).await, vec![received.uid_domain.unwrap()]);
            assert_eq!(get_all_uids(&user, None, true, None).await, vec![to_other.uid_domain.unwrap()]);
            assert!(get_highest_modseq(&user, inbox, false, None).await > modseq);
        })
    }

    #[test]
    fn a_delivery_never_files_a_sent_mail_into_inbox() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-merge").await;
            own_domain(&user, "merge.test").await;
            let owned = domains(&["merge.test"]);
            let me = "me@merge.test";
            // Its sender chose the Message-ID: a delivery naming a sent mail
            // to someone else merges into it and leaves it in Sent alone.
            send(&user, "<m1@merge.test>", me, "you@outside.test", &owned, true).await;
            receive(&user, "<m1@merge.test>", me).await;
            assert_eq!(stored(&user, "<m1@merge.test>").await.1, 0);
            // So does one naming a mail sent to oneself that is not filed.
            send(&user, "<m2@merge.test>", me, me, &owned, false).await;
            receive(&user, "<m2@merge.test>", me).await;
            assert_eq!(stored(&user, "<m2@merge.test>").await.1, 0);
            assert!(get_all_uids(&user, None, false, None).await.is_empty());
            assert!(get_all_uids(&user, Some(&account_to_box(me)), false, None).await.is_empty());

            // A filed one keeps its UID, which the delivery reports.
            send(&user, "<m3@merge.test>", me, me, &owned, true).await;
            let inbox_uid = stored(&user, "<m3@merge.test>").await.1;
            let merged = receive(&user, "<m3@merge.test>", me).await;
            assert_eq!(merged.uid_domain, Some(inbox_uid));
            assert_eq!(stored(&user, "<m3@merge.test>").await.1, inbox_uid);
            assert_eq!(get_all_uids(&user, None, false, None).await, vec![inbox_uid]);
        })
    }

    #[test]
    fn filing_a_stored_sent_mail_gives_its_starred_and_trash_pivots_fresh_uids() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-pivots").await;
            own_domain(&user, "pivots.test").await;
            let owned = domains(&["pivots.test"]);
            let me = "me@pivots.test";
            // A mail to oneself stored unfiled, starred and trashed: its
            // pivots are hidden, since Starred and Trash show the received
            // side only.
            let sent = send(&user, "<p1@pivots.test>", me, me, &owned, false).await;
            sync_mailbox_pivot(&user, STARRED_MAILBOX, &sent.id, true).await.unwrap();
            sync_mailbox_pivot(&user, TRASH_MAILBOX, &sent.id, true).await.unwrap();
            // A received mail starred after it, above the hidden pivot.
            let received = receive(&user, "<r1@outside.test>", me).await;
            sync_mailbox_pivot(&user, STARRED_MAILBOX, &received.id, true).await.unwrap();
            let starred = get_all_uids(&user, Some(STARRED_MAILBOX), false, None).await;
            assert_eq!(starred.len(), 1);
            let next = |mailbox: &'static str| {
                let user = user.clone();
                async move { get_uid_next(&user, &UidScope::Mailbox { mailbox: mailbox.to_string() }).await.unwrap() }
            };
            let (starred_next, trash_next) = (next(STARRED_MAILBOX).await, next(TRASH_MAILBOX).await);

            // A send of the same Message-ID files it: in Starred and Trash it
            // arrives at or above the UIDNEXT each box reported.
            send(&user, "<p1@pivots.test>", me, me, &owned, true).await;
            assert!(stored(&user, "<p1@pivots.test>").await.1 > 0);
            let starred_after = get_all_uids(&user, Some(STARRED_MAILBOX), false, None).await;
            assert_eq!(starred_after.len(), 2);
            assert_eq!(starred_after[0], starred[0]);
            assert!(starred_after[1] >= starred_next);
            let trash_after = get_all_uids(&user, Some(TRASH_MAILBOX), false, None).await;
            assert_eq!(trash_after.len(), 1);
            assert!(trash_after[0] >= trash_next);
        })
    }

    #[test]
    fn the_own_recipient_is_the_first_address_on_an_owned_domain() {
        let owned = domains(&["alice.example", "custom.test"]);
        assert_eq!(
            own_recipient(["bob@other.test", "Me@Custom.TEST", "alice@alice.example"], &owned).as_deref(),
            Some("me@custom.test")
        );
        assert_eq!(own_recipient(["bob@other.test"], &owned), None);
        assert_eq!(own_recipient(Vec::<String>::new(), &owned), None);
        // A domain is a whole name: neither a suffix nor a parent matches.
        assert_eq!(own_recipient(["a@xalice.example", "a@sub.alice.example", "a@example"], &owned), None);
        // A bare domain or a name with no address is no address.
        assert_eq!(own_recipient(["alice.example", " "], &owned), None);
        assert_eq!(own_recipient([" Ann@Alice.Example "], &owned).as_deref(), Some("ann@alice.example"));
        assert_eq!(own_recipient(["a@alice.example"], &[]), None);
    }

    #[test]
    fn a_delivery_arriving_before_the_sent_copy_keeps_its_inbox_uid_and_joins_sent() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-delivery-first").await;
            own_domain(&user, "race.test").await;
            let sender = "me@race.test";
            let recipient = "hello@race.test";
            let (account_box, sent_box) = (account_to_box(recipient), account_to_sent_box(sender));

            // A prior mail establishes UID 1 in INBOX, so the racing self-send
            // receives INBOX UID 2 on delivery.
            let prior = receive(&user, "<prior@outside.test>", recipient).await;
            let delivered = receive(&user, "<race@mailgun.test>", recipient).await;
            let inbox_uid = delivered.uid_domain.unwrap();
            assert!(inbox_uid > prior.uid_domain.unwrap());
            let modseq_before = get_highest_modseq(&user, None, false, None).await;

            // The Sent save arrives after the delivery, with Bcc and envelope_from.
            let uid_domain = get_domain_uid_next(&user, true).await.unwrap();
            let uid_mailbox = get_account_uid_next(&user, sender, true).await.unwrap();
            let inbox_filing = Some(reserve_inbox_filing(&user, recipient).await.unwrap());
            let sent_saved = save_mail(&SaveMailInput {
                user_id: user.clone(),
                message_id: "<race@mailgun.test>".to_string(),
                subject: Some("sent <race@mailgun.test>".to_string()),
                from_address: Some(party(sender)),
                to_address: Some(party("client@outside.test")),
                bcc_address: Some(party(recipient)),
                bcc_text: Some(recipient.to_string()),
                envelope_from: Some(party(sender)),
                envelope_to: Some(json!([{ "address": "client@outside.test" }, { "address": recipient }])),
                read: true,
                sent: true,
                uid_domain: Some(uid_domain),
                uid_mailbox: Some(uid_mailbox),
                mailbox: Some(sent_box.clone()),
                domain_mailbox: Some(INBOX_VIEW.to_string()),
                inbox_filing,
                ..Default::default()
            })
            .await
            .unwrap()
            .unwrap();

            assert_eq!(sent_saved.id, delivered.id);
            assert_eq!(sent_saved.uid_domain, Some(uid_domain));
            assert_eq!(sent_saved.uid_mailbox, Some(uid_mailbox));

            let row = get_mail_by_message_id(&user, "<race@mailgun.test>").await.unwrap().unwrap();
            assert!(row.sent);
            assert_eq!(row.uid_domain, uid_domain);
            // INBOX keeps the UID the delivery already showed, never renumbering.
            assert_eq!(row.uid_inbox, inbox_uid);
            assert_eq!(row.bcc_address, Some(party(recipient)));
            assert_eq!(row.bcc_text.as_deref(), Some(recipient));
            assert_eq!(row.envelope_from, Some(party(sender)));
            assert!(row.modseq > modseq_before);

            assert_eq!(get_all_uids(&user, None, false, None).await, vec![prior.uid_domain.unwrap(), inbox_uid]);
            assert_eq!(get_all_uids(&user, Some(&account_box), false, None).await.len(), 2);
            assert_eq!(get_all_uids(&user, None, true, None).await, vec![uid_domain]);
            assert_eq!(get_all_uids(&user, Some(&sent_box), true, None).await, vec![uid_mailbox]);
        })
    }
}
