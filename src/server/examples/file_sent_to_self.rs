//! One-off repair: files into INBOX the mail its owner sent to one of their
//! own addresses before a send to one's own address filed it there.
//!
//! A send to one's own address files the sent row into INBOX and the account
//! box of that address, under received-side UIDs of their own. The mail sent
//! before sends did that is a sent row alone, so mail apps show it in Sent
//! only. This files each such row as a send would file it now:
//!
//! - the copy a send kept: stored under the id the mail went out with,
//!   wrapped on the sender's domain, with the sender as the envelope's
//!   ([`stored_by_a_send`]). A mail app's own copy in Sent (APPEND, COPY,
//!   MOVE) is filed only where the app put it, as the server files it;
//! - addressed to oneself: a `To`, `Cc` or `Bcc` address on a domain the
//!   owner owns, the first such address being the account box
//!   ([`own_recipient`] over [`owned_domain_names`]);
//! - fresh UIDs, above every UID INBOX and the account box have shown, so a
//!   mail app sees the mail arrive and nothing it holds is renumbered
//!   ([`reserve_inbox_filing`], [`file_sent_mail`]), oldest first;
//! - passed over when the copy Mailgun brought back of it is stored as a
//!   mail of its own outside Junk, which INBOX shows already;
//! - passed over when it went out through the provider before Mailgun
//!   ([`went_out_through_an_earlier_provider`]): it came back as a mail of
//!   its own too, under an id the repair can't find it by.
//!
//! It is not part of the server: `cargo build --release` does not build it,
//! and the server never runs it. Run it once, by hand, from a checkout of
//! the release the server runs, against the server's database: a release
//! that takes UIDs from other counters than the server's would hand out
//! UIDs the server has handed out.
//!
//! ```bash
//! cd src/server
//! DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self -- --dry-run
//! DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self
//! ```
//!
//! `--dry-run` counts what it would file and writes nothing. It may run
//! beside the server: each filing takes fresh UIDs, as a delivery does, and
//! files the row with its mapping rows in one transaction, or not at all. A
//! mail app idling on INBOX sees the mail at its next check, as the server
//! does not hear of it. Run again, it files nothing: a filed row is passed
//! over. It exits 0 when every owner's mail is filed, 1 when the database
//! can't be reached or an owner's mail could not be filed (it names them by
//! user id; run it again), and 2 for an argument it does not know.
//!
//! Run it while sends still store their copy under the wrapped id: a send's
//! copy is told from a mail app's by that id.

use std::process::ExitCode;

use anyhow::Result;
use hoie_database_client::{col, KeyRange, Query};
use serde_json::Value;

use mail_server::domains::owned_domain_names;
use mail_server::mails::send::parse_address_list;
use mail_server::postgres::pool::configure_pool;
use mail_server::postgres::repositories::mails::core::{file_sent_mail, get_mail_by_message_id};
use mail_server::postgres::repositories::mails::inbox_filing::{own_recipient, reserve_inbox_filing};
use mail_server::postgres::schema::{self, INDEX_MAILS_USER_SENT_UID};
use mail_server::postgres::{pool, Executor};

fn main() -> ExitCode {
    let dry_run = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [flag] if flag == "--dry-run" => true,
        _ => {
            eprintln!("usage: file_sent_to_self [--dry-run]");
            return ExitCode::from(2);
        }
    };
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("the runtime starts");
    let outcome = runtime.block_on(async {
        configure_pool()?;
        pool().ping().await.map_err(|error| anyhow::anyhow!("Could not reach the database: {error}"))?;
        file_sent_to_self(dry_run).await
    });
    pool().end();
    match outcome {
        Ok(repair) => {
            println!("{}", repair.summary(dry_run));
            if repair.failed_owners.is_empty() {
                return ExitCode::SUCCESS;
            }
            eprintln!(
                "could not file the mail of {} owner(s): {}",
                repair.failed_owners.len(),
                repair.failed_owners.join(", ")
            );
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

/// What a run did, or would do with `--dry-run`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repair {
    /// The mails filed into INBOX.
    pub filed: usize,
    /// The mails passed over because the copy Mailgun brought back of them
    /// is stored as a mail of its own, outside Junk.
    pub returned: usize,
    /// The mails passed over because they went out through the provider
    /// before Mailgun, which brought back a copy the repair can't find.
    pub earlier: usize,
    /// The owners whose mail could not be filed, by user id.
    pub failed_owners: Vec<String>,
}

impl Repair {
    /// The line a run prints.
    pub fn summary(&self, dry_run: bool) -> String {
        let verb = if dry_run { "would file" } else { "filed" };
        format!(
            "{verb} {} mail(s) sent to oneself into INBOX; passed over {} whose returned copy is a mail of its own \
             and {} sent through the provider before Mailgun",
            self.filed, self.returned, self.earlier
        )
    }
}

/// Files every owner's unfiled mail sent to themselves; with `dry_run`,
/// counts it and writes nothing. One owner's failure is reported and the
/// others go on.
pub async fn file_sent_to_self(dry_run: bool) -> Result<Repair> {
    let users = pool().rows_unindexed(Query::table("users").whole().columns(["user_id"])).await?;
    let mut repair = Repair::default();
    for user in users {
        let user_id = user.text("user_id");
        match file_owner_mail(&user_id, dry_run).await {
            Ok(owner) => {
                repair.filed += owner.filed;
                repair.returned += owner.returned;
                repair.earlier += owner.earlier;
            }
            Err(error) => {
                eprintln!("{user_id}: {error:#}");
                repair.failed_owners.push(user_id);
            }
        }
    }
    Ok(repair)
}

/// Files the unfiled mail `user_id` sent to one of their own addresses,
/// oldest first; with `dry_run`, counts it.
pub async fn file_owner_mail(user_id: &str, dry_run: bool) -> Result<Repair> {
    let mut repair = Repair::default();
    let owned = owned_domain_names(user_id).await?;
    if owned.is_empty() {
        return Ok(repair);
    }
    for row in pool().rows(unfiled_sent_mail(user_id)).await? {
        let message_id = row.text("message_id");
        if !stored_by_a_send(&message_id, row.opt_json("envelope_from")) {
            continue;
        }
        let lists = [row.opt_json("to_address"), row.opt_json("cc_address"), row.opt_json("bcc_address")];
        let recipients = stored_recipients(lists);
        let Some(address) = own_recipient(&recipients, &owned) else {
            continue;
        };
        if went_out_through_an_earlier_provider(&message_id) {
            repair.earlier += 1;
            continue;
        }
        if returned_copy_is_stored(user_id, &message_id).await? {
            repair.returned += 1;
            continue;
        }
        if dry_run {
            repair.filed += 1;
            continue;
        }
        let filing = reserve_inbox_filing(user_id, &address).await?;
        if file_sent_mail(user_id, &row.text("mail_id"), &filing).await?.is_some() {
            repair.filed += 1;
        }
    }
    Ok(repair)
}

/// The sent mail of `user_id` filed nowhere on the received side, oldest
/// first: read off the sent side's UID index, with the columns that say
/// who sent it and whom to.
pub fn unfiled_sent_mail(user_id: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails")
        .index(INDEX_MAILS_USER_SENT_UID, KeyRange::eq([mails.val("user_id", user_id), mails.val("sent", true)]))
        .filter(col("expunged").eq(false))
        .filter(col("uid_inbox").eq(0))
        .columns(["mail_id", "message_id", "envelope_from", "to_address", "cc_address", "bcc_address"])
}

/// Whether the sent row stored as `message_id`, with the envelope sender
/// `envelope_from`, is the copy a send kept of the mail. A send stores it
/// under the id the mail went out with, wrapped once more as
/// `<{id}@{domain}>` on the sender's domain (`sent_copy_message_id`), and
/// names the sender alone in the envelope. A mail app's own copy in Sent is
/// stored otherwise: APPEND keeps its id bare and names no envelope sender,
/// and COPY or MOVE gives it a bare id derived from its source's.
pub fn stored_by_a_send(message_id: &str, envelope_from: Option<&Value>) -> bool {
    let [sender] = addresses(envelope_from).collect::<Vec<_>>()[..] else {
        return false;
    };
    let Some((_, sender_domain)) = sender.rsplit_once('@') else {
        return false;
    };
    let Some(wrapped) = message_id.strip_prefix('<').and_then(|id| id.strip_suffix('>')) else {
        return false;
    };
    wrapped.rsplit_once('@').is_some_and(|(id, domain)| !id.is_empty() && domain.eq_ignore_ascii_case(sender_domain))
}

/// The addresses of a stored mail's `To`, `Cc` and `Bcc` lists, in that
/// order: the `address` of each entry, split as a send splits what it is
/// given ([`parse_address_list`]), none of a list that is NULL or not a list.
/// A send before 2026-03-30 stored each list as one entry holding the whole
/// comma-separated string.
pub fn stored_recipients(lists: [Option<&Value>; 3]) -> Vec<String> {
    lists.into_iter().flat_map(addresses).flat_map(parse_address_list).map(|recipient| recipient.address).collect()
}

/// The `address` of each entry of a stored address list: none of a list that
/// is NULL or not a list.
fn addresses(list: Option<&Value>) -> impl Iterator<Item = &str> {
    list.and_then(Value::as_array).into_iter().flatten().filter_map(|entry| entry.get("address")?.as_str())
}

/// The id a send's copy stored as `stored` wraps: `id` of `<{id}@{domain}>`
/// (`sent_copy_message_id`).
fn wrapped_id(stored: &str) -> Option<&str> {
    let inner = stored.strip_prefix('<')?.strip_suffix('>')?;
    inner.rsplit_once('@').map(|(id, _domain)| id).filter(|id| !id.is_empty())
}

/// The Message-ID a sent copy went out with, when it went out through
/// Mailgun: a send stores its copy under Mailgun's id, itself a bracketed
/// Message-ID, wrapped once more as `<{id}@{domain}>`
/// (`sent_copy_message_id`). `None` for any other id.
pub fn outgoing_message_id(stored: &str) -> Option<&str> {
    wrapped_id(stored).filter(|id| id.starts_with('<') && id.ends_with('>') && id.len() > 2)
}

/// Whether the sent copy stored as `stored` went out through the provider
/// the server sent with before Mailgun. That provider gave a bare id, not a
/// Message-ID, and the mail came back under a Message-ID it made, which the
/// stored id doesn't name: a mail addressed to its sender came back as a mail
/// of its own that INBOX shows, and the repair can't find it. A copy stored
/// under a UUID went out under no provider's id: mostly a send whose
/// recipients are all on the served zone, which stays on the server and
/// leaves nothing to come back, and rarely a send Mailgun took without
/// answering an id.
pub fn went_out_through_an_earlier_provider(stored: &str) -> bool {
    wrapped_id(stored).is_some_and(|id| outgoing_message_id(stored).is_none() && uuid::Uuid::parse_str(id).is_err())
}

/// Whether the copy Mailgun brought back of the sent mail stored as
/// `message_id` is stored as a mail of its own outside Junk: one received
/// before a returned copy was merged into its sent row. INBOX holds the mail
/// already as that copy, or held it until the user removed it. INBOX does
/// not show a copy in Junk, so the sent row is filed, as a send today files
/// it and merges the copy into it.
pub async fn returned_copy_is_stored(user_id: &str, message_id: &str) -> Result<bool> {
    let Some(outgoing) = outgoing_message_id(message_id) else {
        return Ok(false);
    };
    Ok(get_mail_by_message_id(user_id, outgoing).await?.is_some_and(|mail| !mail.sent && !mail.is_spam))
}
