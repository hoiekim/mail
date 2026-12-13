//! One-off repair: files into INBOX the mail its owner sent to one of their
//! own addresses before sends filed it (#1254).
//!
//! Since #1254 a send to one's own address files the sent row into INBOX
//! and the account box of that address, under received-side UIDs of their
//! own. The mail sent before it is a sent row alone, so mail apps show it in
//! Sent only. This files each such row as a send would file it now:
//!
//! - addressed to oneself: a `To`, `Cc` or `Bcc` address on a domain the
//!   owner owns, the first such address being the account box
//!   ([`own_recipient`] over [`owned_domain_names`]);
//! - fresh UIDs, above every UID INBOX and the account box have shown, so a
//!   mail app sees the mail arrive and nothing it holds is renumbered
//!   ([`reserve_inbox_filing`], [`file_sent_mail`]), oldest first;
//! - passed over when the copy Mailgun brought back of it is stored as a
//!   mail of its own, which INBOX shows already.
//!
//! It is not part of the server: `cargo build --release` does not build it,
//! and the server never runs it. Run it once, by hand, from a checkout of
//! the release it came with, against the server's database:
//!
//! ```bash
//! cd src/server
//! DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self -- --dry-run
//! DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self
//! ```
//!
//! `--dry-run` counts what it would file and writes nothing. It may run
//! beside the server: each filing takes fresh UIDs, as a delivery does. A
//! mail app idling on INBOX sees the mail at its next check, as the server
//! does not hear of it. Run again, it files nothing: a filed row is passed
//! over. It exits 0 when every owner's mail is filed, 1 when the database
//! can't be reached or an owner's mail could not be filed (it names them by
//! user id; run it again), and 2 for an argument it does not know.

use std::process::ExitCode;

use anyhow::Result;
use hoie_database_client::{col, KeyRange, Query};
use serde_json::Value;

use mail_server::domains::owned_domain_names;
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
    /// is stored as a mail of its own.
    pub returned: usize,
    /// The owners whose mail could not be filed, by user id.
    pub failed_owners: Vec<String>,
}

impl Repair {
    /// The line a run prints.
    pub fn summary(&self, dry_run: bool) -> String {
        let verb = if dry_run { "would file" } else { "filed" };
        format!(
            "{verb} {} mail(s) sent to oneself into INBOX; passed over {} whose returned copy is a mail of its own",
            self.filed, self.returned
        )
    }
}

/// Files every owner's unfiled mail sent to themselves; with `dry_run`,
/// counts it and writes nothing. One owner's failure is reported and the
/// others go on.
pub async fn file_sent_to_self(dry_run: bool) -> Result<Repair> {
    let users = pool().rows(Query::table("users").whole().columns(["user_id"])).await?;
    let mut repair = Repair::default();
    for user in users {
        let user_id = user.text("user_id");
        match file_owner_mail(&user_id, dry_run).await {
            Ok(owner) => {
                repair.filed += owner.filed;
                repair.returned += owner.returned;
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
        let lists = [row.opt_json("to_address"), row.opt_json("cc_address"), row.opt_json("bcc_address")];
        let recipients = stored_recipients(lists);
        let Some(address) = own_recipient(&recipients, &owned) else {
            continue;
        };
        if returned_copy_is_stored(user_id, &row.text("message_id")).await? {
            repair.returned += 1;
            continue;
        }
        if !dry_run {
            let filing = reserve_inbox_filing(user_id, &address).await?;
            file_sent_mail(user_id, &row.text("mail_id"), &filing).await?;
        }
        repair.filed += 1;
    }
    Ok(repair)
}

/// The sent mail of `user_id` filed nowhere on the received side, oldest
/// first: read off the sent side's UID index, with the columns that say
/// whom it was sent to.
pub fn unfiled_sent_mail(user_id: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails")
        .index(INDEX_MAILS_USER_SENT_UID, KeyRange::eq([mails.val("user_id", user_id), mails.val("sent", true)]))
        .filter(col("expunged").eq(false))
        .filter(col("uid_inbox").eq(0))
        .columns(["mail_id", "message_id", "to_address", "cc_address", "bcc_address"])
}

/// The addresses of a stored mail's `To`, `Cc` and `Bcc` lists, in that
/// order: the `address` of each entry, none of a list that is NULL or not a
/// list.
pub fn stored_recipients(lists: [Option<&Value>; 3]) -> Vec<String> {
    lists
        .into_iter()
        .flatten()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|entry| entry.get("address")?.as_str())
        .map(str::to_string)
        .collect()
}

/// The Message-ID a sent copy went out with, when it went out through
/// Mailgun: a send stores its copy under Mailgun's id, itself a bracketed
/// Message-ID, wrapped once more as `<{id}@{domain}>`
/// (`sent_copy_message_id`). `None` for a copy stored under an id of its
/// own, which left nothing to come back.
pub fn outgoing_message_id(stored: &str) -> Option<&str> {
    let inner = stored.strip_prefix('<')?.strip_suffix('>')?;
    let (id, _domain) = inner.rsplit_once('@')?;
    (id.starts_with('<') && id.ends_with('>') && id.len() > 2).then_some(id)
}

/// Whether the copy Mailgun brought back of the sent mail stored as
/// `message_id` is stored as a mail of its own: one received before a
/// returned copy was merged into its sent row. INBOX holds the mail already
/// as that copy, or held it until the user removed it.
pub async fn returned_copy_is_stored(user_id: &str, message_id: &str) -> Result<bool> {
    let Some(outgoing) = outgoing_message_id(message_id) else {
        return Ok(false);
    };
    Ok(get_mail_by_message_id(user_id, outgoing).await?.is_some_and(|mail| !mail.sent))
}
