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
//! under the Message-ID Mailgun gave it; such a copy is merged into the sent
//! row ([`sent_copy_message_id`]), so the mail is in INBOX once.
//!
//! A send files the mail as it saves it. The mail sent before sends did is
//! filed once, by hand, with `mail-server file-sent-to-self` ([`command`],
//! [`backfill_inbox_filing`]).
//!
//! ```ignore
//! if let Some(address) = own_recipient(&recipients, &owned) {
//!     input.inbox_filing = Some(reserve_inbox_filing(user_id, &address).await?);
//! }
//! ```

use std::collections::BTreeMap;

use anyhow::Result;
use hoie_database_client::{col, KeyRange, Query};
use serde_json::{json, Value};

use super::core::{file_sent_mail, get_mail_by_message_id, InboxFiling};
use super::counters::{get_account_uid_next, get_domain_uid_next};
use super::domain_scope::mail_addressed_to_domains;
use crate::domains::AddressOnDomains;
use crate::imap::util::account_to_box;
use crate::logger;
use crate::postgres::pool::configure_pool;
use crate::postgres::schema::{self, INDEX_MAILS_USER_SENT_UID};
use crate::postgres::{pool, DbResult, Executor};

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

/// The addresses of a stored party list (`to_address`, …): the `address` of
/// each entry, none when the column is NULL or not a list.
pub fn party_addresses(list: Option<&Value>) -> Vec<String> {
    list.and_then(Value::as_array)
        .map(|entries| entries.iter().filter_map(|entry| entry.get("address")?.as_str()).map(str::to_string).collect())
        .unwrap_or_default()
}

/// The `To`, `Cc` and `Bcc` addresses of a stored mail, in that order.
pub fn stored_recipients(to: Option<&Value>, cc: Option<&Value>, bcc: Option<&Value>) -> Vec<String> {
    [to, cc, bcc].into_iter().flat_map(party_addresses).collect()
}

/// The Message-ID a send stores its sender's copy under, for the Message-ID
/// `id` the mail went out with from `domain`: the send wraps it once more.
pub fn sent_copy_message_id(id: &str, domain: &str) -> String {
    format!("<{id}@{domain}>")
}

/// The reverse of [`sent_copy_message_id`]: the Message-ID a sent copy went
/// out with, when it went out through Mailgun, whose id is itself a
/// bracketed Message-ID. `None` for a copy under an id of its own (a send
/// that left nothing to come back).
pub fn outgoing_message_id(stored: &str) -> Option<&str> {
    let inner = stored.strip_prefix('<')?.strip_suffix('>')?;
    let (id, _domain) = inner.rsplit_once('@')?;
    (id.starts_with('<') && id.ends_with('>') && id.len() > 2).then_some(id)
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

/// The sent mail of `user_id` addressed to one of `owned_domains` that is not
/// filed into INBOX, oldest first: `mail_id`, `message_id` and the three
/// recipient lists.
pub fn build_unfiled_self_sent_query(user_id: &str, owned_domains: &[String]) -> Query {
    let mails = schema::table("mails");
    Query::table("mails")
        .index(INDEX_MAILS_USER_SENT_UID, KeyRange::eq([mails.val("user_id", user_id), mails.val("sent", true)]))
        .filter(col("expunged").eq(false))
        .filter(col("uid_inbox").eq(0))
        .filter(mail_addressed_to_domains(owned_domains))
        .columns(["mail_id", "message_id", "to_address", "cc_address", "bcc_address"])
}

/// Whether the copy Mailgun brought back of the sent mail stored as
/// `message_id` is stored as a mail of its own: one received before a
/// returned copy was merged into its sent row. INBOX holds the mail already,
/// as that copy, or held it until the user removed it.
async fn returned_copy_is_stored(user_id: &str, message_id: &str) -> Result<bool> {
    let Some(outgoing) = outgoing_message_id(message_id) else {
        return Ok(false);
    };
    Ok(get_mail_by_message_id(user_id, outgoing).await?.is_some_and(|mail| !mail.sent))
}

/// Files into INBOX the sent mail of `user_id` addressed to one of
/// `owned_domains` that is not filed yet, oldest first, so the UIDs follow
/// the order it was sent in. Returns how many it filed. Each filing reserves
/// fresh UIDs, above every UID INBOX and the account box have shown, so a
/// client sees the mail arrive and nothing it holds is renumbered.
pub async fn backfill_user_inbox_filing(user_id: &str, owned_domains: &[String]) -> Result<usize> {
    if owned_domains.is_empty() {
        return Ok(0);
    }
    let rows = pool().rows(build_unfiled_self_sent_query(user_id, owned_domains)).await?;
    let mut filed = 0;
    for row in rows {
        let recipients =
            stored_recipients(row.opt_json("to_address"), row.opt_json("cc_address"), row.opt_json("bcc_address"));
        let Some(address) = own_recipient(&recipients, owned_domains) else {
            continue;
        };
        let message_id = row.text("message_id");
        if returned_copy_is_stored(user_id, &message_id).await? {
            continue;
        }
        let filing = reserve_inbox_filing(user_id, &address).await?;
        file_sent_mail(user_id, &row.text("mail_id"), &filing).await?;
        filed += 1;
    }
    Ok(filed)
}

/// The domains each owner owns, by owner.
async fn owned_domains_by_owner() -> DbResult<BTreeMap<String, Vec<String>>> {
    let rows = pool().rows(Query::table("domains").whole().columns(["user_id", "name"])).await?;
    let mut owners: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for row in rows {
        owners.entry(row.text("user_id")).or_default().push(row.text("name").to_lowercase());
    }
    Ok(owners)
}

/// What [`backfill_inbox_filing`] did: how many mails it filed, and the
/// owners whose mail it could not file.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Backfill {
    pub filed: usize,
    pub failed_owners: Vec<String>,
}

/// Files into INBOX every owner's sent mail addressed to themselves that is
/// not filed yet: the mail sent before sends filed it. Idempotent: a filed
/// mail is passed over. One owner's failure is logged and the others go on.
pub async fn backfill_inbox_filing() -> Result<Backfill> {
    let mut backfill = Backfill::default();
    for (owner, domains) in owned_domains_by_owner().await? {
        match backfill_user_inbox_filing(&owner, &domains).await {
            Ok(count) => backfill.filed += count,
            Err(error) => {
                logger::error_with(
                    "Failed to file the mail sent to oneself into INBOX",
                    json!({ "user_id": owner }),
                    &format!("{error:#}"),
                );
                backfill.failed_owners.push(owner);
            }
        }
    }
    Ok(backfill)
}

/// `mail-server file-sent-to-self`: run once, by hand, after the upgrade that
/// files a send to oneself into INBOX, and after `mail-server migrate`. Files
/// the mail sent before it ([`backfill_inbox_filing`]) and prints how many.
/// It may run beside the server: each filing takes fresh UIDs, as a delivery
/// does. Reads `DATABASE_URL` and nothing else. Returns the exit code: 1 when
/// the database cannot be read or an owner's mail could not be filed (run it
/// again: what is filed is passed over).
pub fn command() -> i32 {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("the runtime starts");
    let outcome = runtime.block_on(async {
        configure_pool()?;
        pool().ping().await.map_err(|error| anyhow::anyhow!("Could not reach the database: {error}"))?;
        backfill_inbox_filing().await
    });
    pool().end();
    match outcome {
        Ok(Backfill { filed, failed_owners }) if failed_owners.is_empty() => {
            println!("filed {filed} mail(s) sent to oneself into INBOX");
            0
        }
        Ok(Backfill { filed, failed_owners }) => {
            println!("filed {filed} mail(s) sent to oneself into INBOX");
            eprintln!("could not file the mail of {} owner(s): {}", failed_owners.len(), failed_owners.join(", "));
            1
        }
        Err(error) => {
            eprintln!("{error:#}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::core::{save_mail, SaveMailInput, SavedMail};
    use super::super::counters::{get_highest_modseq, get_uid_next, UidScope};
    use super::super::imap::{
        count_messages, expunge_mails_by_uid, get_all_uids, get_first_unseen_uid, get_mail_flag_updates,
        get_mails_by_range, search_mails_by_uid, set_mail_flags, MessageCounts, StoreOperationType,
    };
    use super::super::imap_query::{SimplifiedCriterion, TextKey};
    use super::super::views::INBOX_VIEW;
    use super::*;
    use crate::imap::types::SequenceRange;
    use crate::imap::util::account_to_sent_box;
    use crate::postgres::pool::test_database;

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
            .await;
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
            .await;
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
    fn a_delivery_that_merges_into_a_sent_mail_files_it_into_inbox_once() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-merge").await;
            own_domain(&user, "merge.test").await;
            let owned = domains(&["merge.test"]);
            let me = "me@merge.test";
            // Stored before sends filed it: in Sent only.
            send(&user, "<m1@merge.test>", me, me, &owned, false).await;
            assert_eq!(stored(&user, "<m1@merge.test>").await.1, 0);
            assert!(get_all_uids(&user, None, false, None).await.is_empty());

            // The delivery of the same Message-ID merges into it and files it
            // under the UID it reserved, which it reports.
            let merged = receive(&user, "<m1@merge.test>", me).await;
            let (_, inbox_uid, sent, _) = stored(&user, "<m1@merge.test>").await;
            assert!(sent && inbox_uid > 0);
            assert_eq!(merged.uid_domain, Some(inbox_uid));
            assert_eq!(get_all_uids(&user, None, false, None).await, vec![inbox_uid]);
            assert_eq!(get_all_uids(&user, Some(&account_to_box(me)), false, None).await.len(), 1);

            // A second delivery finds it filed and keeps its UID.
            let again = receive(&user, "<m1@merge.test>", me).await;
            assert_eq!(again.uid_domain, Some(inbox_uid));
            assert_eq!(stored(&user, "<m1@merge.test>").await.1, inbox_uid);
            assert_eq!(get_all_uids(&user, None, false, None).await, vec![inbox_uid]);
        })
    }

    #[test]
    fn the_backfill_files_the_mail_sent_to_oneself_once() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("filing-backfill").await;
            own_domain(&user, "backfill.test").await;
            let owned = domains(&["backfill.test"]);
            let me = "me@backfill.test";
            let returned_id = sent_copy_message_id("<returned@mailgun.test>", "backfill.test");
            send(&user, "<b1@backfill.test>", me, me, &owned, false).await;
            send(&user, "<b2@backfill.test>", me, "you@outside.test", &owned, false).await;
            send(&user, &returned_id, me, me, &owned, false).await;
            // The copy Mailgun brought back of the last, stored on its own.
            let returned = receive(&user, "<returned@mailgun.test>", me).await;
            send(&user, "<b3@backfill.test>", me, "Me@Backfill.TEST", &owned, false).await;

            assert_eq!(backfill_user_inbox_filing(&user, &owned).await.unwrap(), 2);
            let first = stored(&user, "<b1@backfill.test>").await.1;
            let third = stored(&user, "<b3@backfill.test>").await.1;
            // Filed oldest first, above every UID the received side held.
            assert!(returned.uid_domain.unwrap() < first && first < third);
            assert_eq!(stored(&user, "<b2@backfill.test>").await.1, 0);
            assert_eq!(stored(&user, &returned_id).await.1, 0);
            assert_eq!(get_all_uids(&user, None, false, None).await, vec![returned.uid_domain.unwrap(), first, third]);
            assert_eq!(get_all_uids(&user, Some(&account_to_box(me)), false, None).await.len(), 3);

            // Idempotent.
            assert_eq!(backfill_user_inbox_filing(&user, &owned).await.unwrap(), 0);
            assert_eq!(backfill_user_inbox_filing(&user, &[]).await.unwrap(), 0);
            assert_eq!(get_all_uids(&user, None, false, None).await, vec![returned.uid_domain.unwrap(), first, third]);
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
    fn the_recipients_of_a_stored_mail_are_to_then_cc_then_bcc() {
        let to = json!([{ "address": "a@x.test", "name": "A" }, { "name": "no address" }]);
        let cc = json!({ "address": "not-a-list@x.test" });
        let bcc = json!([{ "address": "c@x.test" }]);
        assert_eq!(stored_recipients(Some(&to), Some(&cc), Some(&bcc)), ["a@x.test", "c@x.test"]);
        assert!(stored_recipients(None, None, None).is_empty());
    }

    #[test]
    fn a_sent_copy_is_stored_under_the_outgoing_id_wrapped_once_more() {
        let stored = sent_copy_message_id("<20261210.abc@alice.example>", "alice.example");
        assert_eq!(stored, "<<20261210.abc@alice.example>@alice.example>");
        assert_eq!(outgoing_message_id(&stored), Some("<20261210.abc@alice.example>"));
        // A copy under an id of its own went out through no Mailgun send.
        assert_eq!(outgoing_message_id("<0b7c8f1e-uuid@alice.example>"), None);
        assert_eq!(outgoing_message_id("<<>@alice.example>"), None);
        assert_eq!(outgoing_message_id("no-brackets@alice.example"), None);
    }

    #[test]
    fn the_unfiled_self_sent_mail_is_read_off_the_sent_uid_index_oldest_first() {
        let query = build_unfiled_self_sent_query("11111111-1111-4111-8111-111111111111", &domains(&["alice.example"]));
        match &query.access {
            hoie_database_client::Access::Index { index, reverse, .. } => {
                assert_eq!((index.as_str(), *reverse), (INDEX_MAILS_USER_SENT_UID, false));
            }
            other => panic!("an unexpected way in: {other:?}"),
        }
        let filter = format!("{:?}", query.filter);
        for column in ["expunged", "uid_inbox", "to_address", "cc_address", "bcc_address"] {
            assert!(filter.contains(column), "{column}: {filter}");
        }
    }
}
