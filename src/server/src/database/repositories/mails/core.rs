//! Saving, reading and deleting mails.
//!
//! A save writes one `mails` row, the `mail_mailbox_uid` rows that file it
//! into its mailboxes, and the `Starred` / `Trash` pivots its flags imply. A
//! second delivery of a Message-ID the user already holds merges into the
//! row that exists instead of failing.
//!
//! A mail its owner sent to one of their own addresses is one row, on both
//! sides: sent, in Sent under its `uid_domain`, and filed into INBOX and the
//! account box of the address under a received-side UID, its `uid_inbox`
//! ([`InboxFiling`]). Only a send files it: a received delivery that merges
//! into a sent row never does, since the delivery's sender chose the
//! Message-ID.
//!
//! ```ignore
//! let saved = save_mail(&SaveMailInput {
//!     user_id,
//!     message_id: "<id@example.com>".into(),
//!     uid_domain: Some(get_domain_uid_next(&user_id, false).await?),
//!     domain_mailbox: Some(INBOX_VIEW.into()),
//!     ..Default::default()
//! })
//! .await?;
//! ```

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, Result};
use futures_util::future::join_all;
use hoie_database_client::Query;
use md5::{Digest, Md5};
use serde_json::{json, Value};

use super::core_query::{build_mail_exists_query, build_mark_mail_spam_query};
use super::counters::{
    build_delete_mailbox_uid_query, build_domain_uid_query, build_mailbox_uid_query, build_modseq_query,
    build_write_mailbox_uid_query, get_next_modseq, reserve_next_uid_in, sync_mailbox_pivot, write_mailbox_uid,
};
use super::mapping_decisions::{decide_mapping_writes, MappingScope, MappingWrite, MappingWriteInput};
use super::model::{
    mails_table, MailModel, ENVELOPE_TO, MAIL_ID, MESSAGE_ID, MODSEQ, READ, RFC822_SIZE, SAVED, SENT, UID_DOMAIN,
    UID_INBOX, UPDATED, USER_ID,
};
use super::pivot_decisions::{STARRED_MAILBOX, TRASH_MAILBOX};
use super::rfc822_size::{compute_full_message_size, MailForSize};
use super::table::{run, run_in, Filter, Record, SelectFilter, SetValue};
use super::views::INBOX_VIEW;
use crate::database::{schema, with_transaction, DbError, DbResult, Param, Tx};
use crate::{js, logger};

pub use super::pivot_decisions::{decide_mapped_pivots, MappedPivotDecision};

/// Issues the pivot writes `decide_mapped_pivots` asks for, in order.
pub async fn sync_mapped_pivots_for_row(
    user_id: &str,
    mail_id: &str,
    saved: Option<bool>,
    deleted: Option<bool>,
    dest_mailbox: Option<&str>,
) -> DbResult<()> {
    for decision in decide_mapped_pivots(saved, deleted, dest_mailbox) {
        sync_mailbox_pivot(user_id, decision.mailbox, mail_id, decision.present).await?;
    }
    Ok(())
}

/// The flags a utility destination requires of the row filed into it, such
/// as `draft` for `Drafts`. A flag left `None` is not touched.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Placement {
    pub draft: Option<bool>,
    pub is_spam: Option<bool>,
    pub saved: Option<bool>,
    pub deleted: Option<bool>,
}

impl Placement {
    /// The flags the placement sets, as `(column, value)`.
    fn entries(&self) -> Vec<(&'static str, bool)> {
        [("draft", self.draft), ("is_spam", self.is_spam), ("saved", self.saved), ("deleted", self.deleted)]
            .into_iter()
            .filter_map(|(column, value)| value.map(|value| (column, value)))
            .collect()
    }
}

/// What `save_mail` stores. Address fields, attachments and insight are the
/// JSON documents their columns hold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SaveMailInput {
    pub user_id: String,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub reference_ids: Option<Vec<String>>,
    pub subject: Option<String>,
    /// An ISO timestamp; the time of the save when absent.
    pub date: Option<String>,
    pub html: Option<String>,
    pub text: Option<String>,
    pub from_address: Option<Value>,
    pub from_text: Option<String>,
    pub to_address: Option<Value>,
    pub to_text: Option<String>,
    pub cc_address: Option<Value>,
    pub cc_text: Option<String>,
    pub bcc_address: Option<Value>,
    pub bcc_text: Option<String>,
    pub reply_to_address: Option<Value>,
    pub reply_to_text: Option<String>,
    pub envelope_from: Option<Value>,
    pub envelope_to: Option<Value>,
    pub attachments: Option<Value>,
    pub read: bool,
    pub saved: bool,
    pub sent: bool,
    pub deleted: bool,
    pub draft: bool,
    pub answered: bool,
    pub expunged: bool,
    pub insight: Option<Value>,
    /// The UID reserved in the user's domain-wide sequence.
    pub uid_domain: Option<i64>,
    /// The UID reserved in `mailbox`'s own sequence.
    pub uid_mailbox: Option<i64>,
    pub spam_score: Option<f64>,
    pub spam_reasons: Option<Vec<String>>,
    pub is_spam: bool,
    pub placement: Option<Placement>,
    /// The mapped destination: a per-account view or a user-created box.
    pub mailbox: Option<String>,
    /// A domain view this mail also belongs to (`INBOX`), recorded in
    /// `mail_mailbox_uid` against `uid_domain`. Independent of `mailbox`,
    /// which carries `uid_mailbox`: a received mail belongs to its
    /// per-account view and to INBOX at once.
    pub domain_mailbox: Option<String>,
    /// Where a sent mail its owner addressed to one of their own addresses is
    /// also filed on the received side. Ignored on a received mail.
    pub inbox_filing: Option<InboxFiling>,
}

/// Where a sent mail addressed to its owner's own address is filed on the
/// received side: INBOX under `uid`, reserved in the owner's received
/// domain-wide sequence and held in `mails.uid_inbox`, and the account box
/// of the address it was sent to (`mailbox`) under `uid_mailbox`, reserved in
/// that account's received sequence. Both are what a received delivery of the
/// mail to that address would have reserved.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InboxFiling {
    pub uid: i64,
    pub mailbox: Option<String>,
    pub uid_mailbox: Option<i64>,
}

impl InboxFiling {
    /// The mapping rows that file a row holding `uid_inbox` into INBOX and
    /// this filing's account box.
    pub fn mapping_writes(&self, uid_inbox: i64) -> Vec<MappingWrite> {
        decide_mapping_writes(&MappingWriteInput {
            mailbox: self.mailbox.clone(),
            uid_mailbox: self.uid_mailbox,
            domain_mailbox: Some(INBOX_VIEW.to_string()),
            uid_domain: Some(uid_inbox),
            sent: false,
        })
    }
}

/// The `uid_inbox` a new row is written with: the filing's UID for a sent
/// mail filed into INBOX, 0 (filed nowhere) otherwise.
fn filed_uid(input: &SaveMailInput) -> i64 {
    match &input.inbox_filing {
        Some(filing) if input.sent && filing.uid > 0 => filing.uid,
        _ => 0,
    }
}

/// The row a save wrote or merged into.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedMail {
    /// The row's `mail_id`.
    pub id: String,
    /// The UID the mapped destination holds for the mail, which is the
    /// earlier one when the mapping already existed.
    pub uid_mailbox: Option<i64>,
    /// The row's `uid_domain`: the caller's reservation for a new row, the
    /// surviving row's own for a merge.
    pub uid_domain: Option<i64>,
}

/// Whether JavaScript reads the value as true in a condition.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// A JSONB parameter: the document as JSON text, NULL when there is none.
fn json_param(value: &Option<Value>) -> Param {
    match value {
        Some(value) if truthy(value) => Param::json(value),
        _ => Param::Null,
    }
}

// `mail_mailbox_uid` is UNIQUE on `(user_id, mailbox, uid)` while `mails`
// constrains only `(user_id, message_id)`, so two received rows can hold the
// same `uid_domain`: rows written before UID reservation became atomic still
// do, and the merge branch files them under their historical value. A domain
// view row is a scope marker whose UID is already authoritative in
// `mails.uid_domain`, so losing one costs a marker no read consults;
// aborting would cost the delivery it rides on. The mapped destination keeps
// aborting: it is the only UID source its box has.
async fn write_one_mapping<F, Fut>(
    write: &F,
    user_id: &str,
    mailbox: &str,
    mail_id: &str,
    uid: i64,
    scope: MappingScope,
) -> DbResult<Option<i64>>
where
    F: Fn(String, String, String, i64) -> Fut,
    Fut: Future<Output = DbResult<i64>>,
{
    match write(user_id.to_string(), mailbox.to_string(), mail_id.to_string(), uid).await {
        Ok(persisted) => Ok(Some(persisted)),
        Err(error) => {
            if scope != MappingScope::Domain || !error.is_unique_violation() {
                return Err(error);
            }
            logger::warn(
                "Skipping a domain view mapping row whose UID is already taken",
                json!({ "user_id": user_id, "mailbox": mailbox, "mail_id": mail_id, "uid": uid }),
            );
            Ok(None)
        }
    }
}

/// Issues the mapping writes for one row through `write` and returns the UID
/// persisted for the mapped destination. The rows are independent, so the
/// round trips overlap: every write is started and runs to its end, and the
/// first failure to arrive is the one reported.
///
/// `write` is a seam: this is the only place the decided rows become round
/// trips. It receives `(user_id, mailbox, mail_id, uid)`.
pub async fn record_mappings_with<F, Fut>(
    user_id: &str,
    mail_id: &str,
    writes: &[MappingWrite],
    mapped_destination: Option<&str>,
    write: F,
) -> DbResult<Option<i64>>
where
    F: Fn(String, String, String, i64) -> Fut,
    Fut: Future<Output = DbResult<i64>>,
{
    // The order the writes settle in, so the failure that arrived first is
    // the one reported.
    let settled = AtomicUsize::new(0);
    let write = &write;
    let settled = &settled;
    let outcomes = join_all(writes.iter().map(|decided| async move {
        let outcome = write_one_mapping(write, user_id, &decided.mailbox, mail_id, decided.uid, decided.scope).await;
        (settled.fetch_add(1, Ordering::Relaxed), decided.mailbox.as_str(), outcome)
    }))
    .await;

    let first_failure = outcomes
        .iter()
        .filter_map(|(at, _, outcome)| outcome.as_ref().err().map(|error| (*at, error)))
        .min_by_key(|(at, _)| *at);
    if let Some((_, error)) = first_failure {
        return Err(error.clone());
    }
    Ok(outcomes
        .iter()
        .find(|(_, mailbox, _)| Some(*mailbox) == mapped_destination)
        .and_then(|(_, _, outcome)| outcome.as_ref().ok().copied().flatten()))
}

/// Issues the mapping writes for one row and returns the UID persisted for
/// the mapped destination, which the caller reconciles onto the mail's
/// account UID.
pub async fn record_mappings(
    user_id: &str,
    mail_id: &str,
    writes: &[MappingWrite],
    mapped_destination: Option<&str>,
) -> DbResult<Option<i64>> {
    record_mappings_with(user_id, mail_id, writes, mapped_destination, |user_id, mailbox, mail_id, uid| async move {
        write_mailbox_uid(&user_id, &mailbox, &mail_id, uid).await
    })
    .await
}

/// The columns and values of the INSERT a save issues, in statement order.
fn insert_data(
    input: &SaveMailInput,
    mail_id: &str,
    modseq: i64,
    date: &str,
    rfc822_size: i64,
) -> Vec<(&'static str, Param)> {
    let text = |value: &Option<String>| Param::from(value.clone().unwrap_or_default());
    let mut data: Vec<(&'static str, Param)> = vec![
        ("mail_id", Param::from(mail_id)),
        ("user_id", Param::from(&input.user_id)),
        ("message_id", Param::from(&input.message_id)),
        ("subject", text(&input.subject)),
        ("thread_subject_key", Param::from(schema::thread_subject_key(input.subject.as_deref().unwrap_or("")))),
        ("date", Param::from(date)),
        ("html", text(&input.html)),
        ("text", text(&input.text)),
        // Populated at INSERT so the RFC822.SIZE fetch handler's cache-hit
        // branch fires from the first observation.
        (RFC822_SIZE, Param::from(rfc822_size)),
        ("from_address", json_param(&input.from_address)),
        ("from_text", Param::from(input.from_text.clone())),
        ("to_address", json_param(&input.to_address)),
        ("to_text", Param::from(input.to_text.clone())),
        ("cc_address", json_param(&input.cc_address)),
        ("cc_text", Param::from(input.cc_text.clone())),
        ("bcc_address", json_param(&input.bcc_address)),
        ("bcc_text", Param::from(input.bcc_text.clone())),
        ("reply_to_address", json_param(&input.reply_to_address)),
        ("reply_to_text", Param::from(input.reply_to_text.clone())),
        ("envelope_from", json_param(&input.envelope_from)),
        ("envelope_to", json_param(&input.envelope_to)),
        ("attachments", json_param(&input.attachments)),
        ("read", Param::from(input.read)),
        ("saved", Param::from(input.saved)),
        ("sent", Param::from(input.sent)),
        ("deleted", Param::from(input.deleted)),
        ("draft", Param::from(input.draft)),
        ("answered", Param::from(input.answered)),
        ("expunged", Param::from(input.expunged)),
        ("insight", json_param(&input.insight)),
        ("uid_domain", Param::from(input.uid_domain.unwrap_or(0))),
        (UID_INBOX, Param::from(filed_uid(input))),
        ("modseq", Param::from(modseq)),
        ("spam_score", Param::from(input.spam_score.unwrap_or(0.0))),
        ("spam_reasons", input.spam_reasons.as_ref().map(Param::json).unwrap_or(Param::Null)),
        ("is_spam", Param::from(input.is_spam)),
        ("in_reply_to", Param::from(input.in_reply_to.clone())),
        (
            "reference_ids",
            input.reference_ids.as_ref().filter(|ids| !ids.is_empty()).map(Param::json).unwrap_or(Param::Null),
        ),
    ];
    // A placement overrides the flags it names, in place.
    for (column, value) in input.placement.map(|placement| placement.entries()).unwrap_or_default() {
        if let Some(entry) = data.iter_mut().find(|(name, _)| *name == column) {
            entry.1 = Param::from(value);
        }
    }
    data
}

fn column_text(record: &Record, column: &str) -> String {
    record.get(column).and_then(Value::as_str).unwrap_or_default().to_string()
}

async fn insert_mail(input: &SaveMailInput) -> Result<Option<SavedMail>> {
    let mail_id = uuid::Uuid::new_v4().to_string();
    // Stamp the new message with a fresh mod-sequence so it advances the
    // mailbox's HIGHESTMODSEQ (CONDSTORE, RFC 7162). Reserved before the
    // INSERT, like the UIDs the caller reserved.
    let modseq = get_next_modseq(&input.user_id).await?;
    let text = input.text.as_deref().unwrap_or("");
    let html = input.html.as_deref().unwrap_or("");
    let date = input.date.clone().unwrap_or_else(js::now_iso);
    // Sized from the body octet counts, the same measure every later FETCH
    // of the row uses. Attachments are on disk by the time a mail is saved.
    let rfc822_size = compute_full_message_size(&MailForSize {
        message_id: &input.message_id,
        date: &date,
        subject: input.subject.as_deref(),
        text_octets: text.len(),
        html_octets: html.len(),
        mail_id: &mail_id,
        attachments: input.attachments.as_ref(),
        from_text: input.from_text.as_deref(),
        to_text: input.to_text.as_deref(),
        cc_text: input.cc_text.as_deref(),
        bcc_text: input.bcc_text.as_deref(),
        reply_to_text: input.reply_to_text.as_deref(),
    })?;
    let data = insert_data(input, &mail_id, modseq, &date, rfc822_size);

    let Some(row) = mails_table().insert(&data, &[MAIL_ID]).await? else {
        return Ok(None);
    };
    let inserted_id = column_text(&row, MAIL_ID);
    let mut writes = decide_mapping_writes(&MappingWriteInput {
        mailbox: input.mailbox.clone(),
        uid_mailbox: input.uid_mailbox,
        domain_mailbox: input.domain_mailbox.clone(),
        uid_domain: input.uid_domain,
        sent: input.sent,
    });
    // A sent mail addressed to its owner is filed on the received side too.
    if let (uid_inbox @ 1.., Some(filing)) = (filed_uid(input), &input.inbox_filing) {
        writes.extend(filing.mapping_writes(uid_inbox));
    }
    let persisted_uid = record_mappings(&input.user_id, &inserted_id, &writes, input.mailbox.as_deref()).await?;
    // Mapped-utility invariant sync. A fresh row has no prior pivot, so the
    // write is only issued when the flag is TRUE.
    let placement = input.placement.unwrap_or_default();
    let saved = placement.saved.unwrap_or(input.saved);
    let deleted = placement.deleted.unwrap_or(input.deleted);
    sync_mapped_pivots_for_row(
        &input.user_id,
        &inserted_id,
        saved.then_some(true),
        deleted.then_some(true),
        input.mailbox.as_deref(),
    )
    .await?;
    // The row just written holds the caller's `uid_domain`; it is returned
    // as given so the caller can report it for a domain-scoped COPY/APPEND.
    Ok(Some(SavedMail { id: inserted_id, uid_mailbox: persisted_uid, uid_domain: input.uid_domain }))
}

/// How an address entry is told apart when envelope recipients are merged:
/// by its `address`, compared as JavaScript compares set members.
#[derive(Debug, Clone, PartialEq)]
enum AddressKey {
    Missing,
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    /// An object or array is equal to nothing but itself.
    Unmatched,
}

fn address_key(entry: &Value) -> Result<AddressKey> {
    if entry.is_null() {
        bail!("an envelope recipient entry is null");
    }
    Ok(match entry.get("address") {
        None => AddressKey::Missing,
        Some(Value::Null) => AddressKey::Null,
        Some(Value::Bool(flag)) => AddressKey::Bool(*flag),
        Some(Value::Number(number)) => AddressKey::Number(number.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(text)) => AddressKey::Text(text.clone()),
        Some(Value::Array(_) | Value::Object(_)) => AddressKey::Unmatched,
    })
}

/// The stored envelope recipients followed by the incoming ones whose
/// address is not stored yet.
fn merge_envelope_to(existing: Option<&Value>, incoming: &Value) -> Result<Value> {
    let existing_to: &[Value] = match existing {
        None | Some(Value::Null) => &[],
        Some(Value::Array(entries)) => entries,
        Some(_) => bail!("the stored envelope_to is not a list"),
    };
    let Value::Array(incoming_to) = incoming else {
        bail!("the incoming envelope_to is not a list");
    };
    let seen: Vec<AddressKey> = existing_to.iter().map(address_key).collect::<Result<_>>()?;
    let mut merged: Vec<Value> = existing_to.to_vec();
    for entry in incoming_to {
        let key = address_key(entry)?;
        if key == AddressKey::Unmatched || !seen.contains(&key) {
            merged.push(entry.clone());
        }
    }
    Ok(Value::Array(merged))
}

/// The unique `(user_id, message_id)` refused the INSERT: the user already
/// holds this Message-ID. That happens legitimately when one mail is
/// delivered to several of the user's accounts under separate envelopes, or
/// when a self-sent mail's returning delivery meets its Sent copy in either
/// arrival order, so the write is merged into the row that exists.
async fn merge_into_existing(input: &SaveMailInput) -> Result<Option<SavedMail>> {
    let Some(existing) = get_mail_by_message_id(&input.user_id, &input.message_id).await? else {
        return Ok(None);
    };
    let same_message = [(USER_ID, Filter::from(&input.user_id)), (MESSAGE_ID, Filter::from(&input.message_id))];

    // Merge the envelope recipients, so BCC recipients can be told later.
    if let Some(incoming) = input.envelope_to.as_ref().filter(|value| truthy(value)) {
        let merged = merge_envelope_to(existing.envelope_to.as_ref(), incoming)?;
        mails_table()
            .update_where(
                &same_message,
                &[(ENVELOPE_TO, SetValue::Value(Param::json(&merged))), (UPDATED, SetValue::DbNow)],
                &[],
            )
            .await?;
    }

    // A mapped destination gets its membership from the mapping row below; a
    // utility destination gets it from the flag, and `existing` predates this
    // write, so the flag has to be set here too. The flip is a membership
    // change, so it advances the mod-sequence.
    if let Some(placement) = &input.placement {
        let mut data: Vec<(&str, SetValue)> =
            placement.entries().into_iter().map(|(column, value)| (column, SetValue::from(value))).collect();
        data.push((MODSEQ, SetValue::from(get_next_modseq(&input.user_id).await?)));
        data.push((UPDATED, SetValue::DbNow));
        mails_table().update_where(&same_message, &data, &[]).await?;
    }

    // When a self-sent mail's returning delivery lands before its Sent copy
    // is saved, promote the received row in place: keep its INBOX UID in
    // `uid_inbox` so IMAP INBOX never renumbers, move it onto `sent = true`
    // under the freshly reserved Sent UID, and carry over sender/Bcc fields
    // the delivery did not have.
    let (surviving_uid_domain, surviving_sent, received_uid) =
        if !existing.sent && input.sent && input.inbox_filing.is_some() {
            let (mail_id, input_owned) = (existing.mail_id.clone(), input.clone());
            let (sent_uid, uid_inbox) = with_transaction(move |tx| {
                Box::pin(async move { promote_received_to_sent(tx, &mail_id, &input_owned).await })
            })
            .await?;
            (sent_uid, true, Some(uid_inbox))
        } else {
            // A sent write that carries a filing files an unfiled sent row
            // into INBOX, under the filing's UID. A delivery never files one:
            // its sender chose the Message-ID, so filing on it would let
            // anyone who knows a sent mail's id put that mail in its owner's
            // INBOX.
            let received_uid = match received_side_uid(&existing, input) {
                ReceivedUid::Held(uid) => Some(uid),
                ReceivedUid::Offered(uid) => {
                    let (user_id, mail_id) = (input.user_id.clone(), existing.mail_id.clone());
                    let filed = with_transaction(move |tx| {
                        Box::pin(async move { file_into_inbox(tx, &user_id, &mail_id, uid).await })
                    });
                    Some(filed.await?.0)
                }
                ReceivedUid::None => None,
            };
            (existing.uid_domain, existing.sent, received_uid)
        };

    // The domain view describes the SURVIVING row, so its UID and side come
    // off the surviving row: the caller's reservation belongs to an INSERT
    // that never happened, unless promotion above claimed it for Sent. A sent
    // write carrying an `inbox_filing` writes INBOX mappings through
    // `filing.mapping_writes(uid_inbox)`, so its primary mapping write stays
    // on the sent side without duplicating the INBOX domain row.
    let writes = if let (true, Some(filing), Some(uid_inbox)) = (input.sent, &input.inbox_filing, received_uid) {
        let mut writes = decide_mapping_writes(&MappingWriteInput {
            mailbox: input.mailbox.clone(),
            uid_mailbox: input.uid_mailbox,
            domain_mailbox: None,
            uid_domain: Some(surviving_uid_domain),
            sent: true,
        });
        writes.extend(filing.mapping_writes(uid_inbox));
        writes
    } else {
        let (side_uid, side_sent) = match received_uid {
            Some(uid) => (uid, false),
            None => (surviving_uid_domain, surviving_sent),
        };
        decide_mapping_writes(&MappingWriteInput {
            mailbox: input.mailbox.clone(),
            uid_mailbox: input.uid_mailbox,
            domain_mailbox: input.domain_mailbox.clone(),
            uid_domain: Some(side_uid),
            sent: side_sent,
        })
    };
    let persisted_uid = record_mappings(&input.user_id, &existing.mail_id, &writes, input.mailbox.as_deref()).await?;
    // Mirror the placement flip into the mapped-utility pivots. A flag the
    // placement didn't touch is skipped: the invariant already held.
    sync_mapped_pivots_for_row(
        &input.user_id,
        &existing.mail_id,
        input.placement.and_then(|placement| placement.saved),
        input.placement.and_then(|placement| placement.deleted),
        input.mailbox.as_deref(),
    )
    .await?;
    // The caller's `uid_domain` is a fresh reservation no row carries (unless
    // promotion above claimed it for Sent); the surviving row's own is what a
    // COPYUID / APPENDUID has to report: on the received side, the UID INBOX
    // shows it under.
    let uid_domain = match (input.sent, received_uid) {
        (false, Some(uid)) => uid,
        _ => surviving_uid_domain,
    };
    Ok(Some(SavedMail { id: existing.mail_id, uid_mailbox: persisted_uid, uid_domain: Some(uid_domain) }))
}

/// Promotes a received row `mail_id` to a filed Sent row in `tx` when a
/// self-sent mail's returning delivery landed before `send_mail` saved its
/// Sent copy. Returns `(sent_uid_domain, uid_inbox)`.
async fn promote_received_to_sent(tx: &Tx, mail_id: &str, input: &SaveMailInput) -> Result<(i64, i64)> {
    let filing = input.inbox_filing.as_ref().expect("promote_received_to_sent requires an inbox_filing");
    let this_row = [(MAIL_ID, SelectFilter::from(mail_id)), (USER_ID, SelectFilter::from(&input.user_id))];
    let row = match run_in(Some(tx), mails_table().prepare_query_one(&this_row, None)?).await?.rows.first() {
        Some(record) => MailModel::from_record(record)?,
        None => bail!("the received mail to promote to sent is gone"),
    };
    if row.sent {
        if row.uid_inbox > 0 {
            return Ok((row.uid_domain, row.uid_inbox));
        }
        let (uid_inbox, _) = file_into_inbox(tx, &input.user_id, mail_id, filing.uid).await?;
        return Ok((row.uid_domain, uid_inbox));
    }

    let uid_inbox = if row.uid_domain > 0 { row.uid_domain } else { filing.uid };
    if uid_inbox <= 0 {
        bail!("a mail is filed into INBOX under a UID above 0, not {uid_inbox}");
    }
    let sent_uid = match input.uid_domain.filter(|uid| *uid > 0) {
        Some(uid) => uid,
        None => reserve_next_uid_in(Some(tx), build_domain_uid_query(&input.user_id, true)).await?,
    };
    let modseq = reserve_next_uid_in(Some(tx), build_modseq_query(&input.user_id)).await?;

    let mut data: Vec<(&str, SetValue)> = vec![
        (SENT, SetValue::from(true)),
        (UID_DOMAIN, SetValue::from(sent_uid)),
        (UID_INBOX, SetValue::from(uid_inbox)),
        (MODSEQ, SetValue::from(modseq)),
        (UPDATED, SetValue::DbNow),
    ];
    if let Some(envelope_from) = input.envelope_from.as_ref().filter(|value| truthy(value)) {
        data.push(("envelope_from", SetValue::Value(Param::json(envelope_from))));
    }
    if row.bcc_address.is_none() {
        if let Some(bcc_address) = input.bcc_address.as_ref().filter(|value| truthy(value)) {
            data.push(("bcc_address", SetValue::Value(Param::json(bcc_address))));
            if let Some(bcc_text) = input.bcc_text.as_deref().filter(|text| !text.is_empty()) {
                data.push(("bcc_text", SetValue::from(bcc_text)));
            }
        }
    }
    if row.from_address.is_none() {
        if let Some(from_address) = input.from_address.as_ref().filter(|value| truthy(value)) {
            data.push(("from_address", SetValue::Value(Param::json(from_address))));
            if let Some(from_text) = input.from_text.as_deref().filter(|text| !text.is_empty()) {
                data.push(("from_text", SetValue::from(from_text)));
            }
        }
    }

    let filters = [(USER_ID, Filter::from(&input.user_id)), (MAIL_ID, Filter::from(mail_id))];
    if let Some(update) = mails_table().prepare_update_where(&filters, &data, &[])? {
        run_in(Some(tx), update).await?;
    }
    Ok((sent_uid, uid_inbox))
}

/// The UID a merge finds or makes for the surviving row on the received side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceivedUid {
    /// The row is on the received side already: a received mail's
    /// `uid_domain`, or a sent one's `uid_inbox`.
    Held(i64),
    /// A sent row not filed into INBOX, which a sent write files there under
    /// its filing's UID.
    Offered(i64),
    /// A sent row the write does not file.
    None,
}

fn received_side_uid(existing: &MailModel, input: &SaveMailInput) -> ReceivedUid {
    if !existing.sent {
        return ReceivedUid::Held(existing.uid_domain);
    }
    if existing.uid_inbox > 0 {
        return ReceivedUid::Held(existing.uid_inbox);
    }
    let offered = match &input.inbox_filing {
        Some(filing) if input.sent => Some(filing.uid),
        _ => None,
    };
    match offered.filter(|uid| *uid > 0) {
        Some(uid) => ReceivedUid::Offered(uid),
        None => ReceivedUid::None,
    }
}

/// Files the sent row `mail_id` into INBOX under `uid`, in `tx`. Returns
/// the UID INBOX shows it under, and whether this call filed it: a row filed
/// already keeps its UID, and its pivots are left as they are. The check and
/// the writes are one transaction, so however many writers file one row, it
/// is filed and renumbered once. The filing adds the row to the received
/// side's views, so it advances the mod-sequence.
async fn file_into_inbox(tx: &Tx, user_id: &str, mail_id: &str, uid: i64) -> Result<(i64, bool)> {
    if uid <= 0 {
        bail!("a mail is filed into INBOX under a UID above 0, not {uid}");
    }
    let this_row = [(MAIL_ID, SelectFilter::from(mail_id)), (USER_ID, SelectFilter::from(user_id))];
    let row = match run_in(Some(tx), mails_table().prepare_query_one(&this_row, None)?).await?.rows.first() {
        Some(record) => MailModel::from_record(record)?,
        None => bail!("the sent mail to file into INBOX is gone"),
    };
    if !row.sent {
        bail!("the mail to file into INBOX is not a sent mail");
    }
    if row.uid_inbox > 0 {
        return Ok((row.uid_inbox, false));
    }
    renumber_hidden_pivots(tx, user_id, mail_id).await?;
    let data = [
        (UID_INBOX, SetValue::from(uid)),
        (MODSEQ, SetValue::from(reserve_next_uid_in(Some(tx), build_modseq_query(user_id)).await?)),
        (UPDATED, SetValue::DbNow),
    ];
    let filters = [(USER_ID, Filter::from(user_id)), (MAIL_ID, Filter::from(mail_id))];
    if let Some(update) = mails_table().prepare_update_where(&filters, &data, &[])? {
        run_in(Some(tx), update).await?;
    }
    Ok((uid, true))
}

/// Gives the `Starred` and `Trash` pivots of the sent row `mail_id`, which is
/// about to be filed into INBOX, fresh UIDs, in `tx`. Those boxes show the
/// received side only, so a pivot an unfiled sent row holds is hidden, and
/// the box may have reported a UIDNEXT past its UID since: shown under that
/// UID once the row is filed, the mail would sit where a client that synced
/// from UIDNEXT never looks (RFC 3501 §2.3.1.1). The counters never go back,
/// so a fresh UID is above any the box has reported.
async fn renumber_hidden_pivots(tx: &Tx, user_id: &str, mail_id: &str) -> DbResult<()> {
    let pivots = schema::table("mail_mailbox_uid");
    for mailbox in [STARRED_MAILBOX, TRASH_MAILBOX] {
        let held = Query::table("mail_mailbox_uid").key(pivots.key([user_id, mailbox, mail_id]));
        if run_in(Some(tx), held).await?.rows.is_empty() {
            continue;
        }
        run_in(Some(tx), build_delete_mailbox_uid_query(user_id, mailbox, mail_id)).await?;
        let uid = reserve_next_uid_in(Some(tx), build_mailbox_uid_query(user_id, mailbox)).await?;
        run_in(Some(tx), build_write_mailbox_uid_query(user_id, mailbox, mail_id, uid)).await?;
    }
    Ok(())
}

/// Files the stored sent row `mail_id`, a mail its owner addressed to one of
/// their own addresses, into INBOX and the filing's account box, as a send
/// that met the row would. Returns the UID INBOX shows it under, or `None`
/// when the row was filed already, which this leaves as it is. One
/// transaction: the row is filed with its mapping rows or not at all. For
/// the one-off filing of the mail sent before sends filed it
/// (`examples/file_sent_to_self.rs`).
pub async fn file_sent_mail(user_id: &str, mail_id: &str, filing: &InboxFiling) -> Result<Option<i64>> {
    let (user_id, mail_id, filing) = (user_id.to_string(), mail_id.to_string(), filing.clone());
    with_transaction(move |tx| {
        Box::pin(async move {
            let (uid, filed) = file_into_inbox(tx, &user_id, &mail_id, filing.uid).await?;
            if !filed {
                return Ok(None);
            }
            for write in filing.mapping_writes(uid) {
                run_in(Some(tx), build_write_mailbox_uid_query(&user_id, &write.mailbox, &mail_id, write.uid)).await?;
            }
            Ok(Some(uid))
        })
    })
    .await
}

fn is_unique_violation(error: &anyhow::Error) -> bool {
    error.downcast_ref::<DbError>().is_some_and(DbError::is_unique_violation)
}

/// Takes the NUL characters out of a text in place.
fn strip_nul(text: &mut String) {
    if text.contains('\0') {
        text.retain(|c| c != '\0');
    }
}

/// Takes the NUL characters out of every string in a JSON document, at any
/// depth. Object keys are left as they are.
fn strip_nul_json(value: &mut Value) {
    match value {
        Value::String(text) => strip_nul(text),
        Value::Array(items) => items.iter_mut().for_each(strip_nul_json),
        Value::Object(entries) => entries.values_mut().for_each(strip_nul_json),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// `input` with the NUL characters taken out of every text and JSON document
/// it holds. No stored mail has ever held one: PostgreSQL text could not and
/// JSONB refused `\u0000`, so a single NUL anywhere in a message failed its
/// INSERT, and a sender retrying the delivery met the same failure every
/// time. Rows stay as they were. The character carries nothing a reader
/// would miss.
pub fn without_nul(input: &SaveMailInput) -> SaveMailInput {
    let mut input = input.clone();
    for text in [&mut input.user_id, &mut input.message_id] {
        strip_nul(text);
    }
    let optional_texts = [
        &mut input.in_reply_to,
        &mut input.subject,
        &mut input.date,
        &mut input.html,
        &mut input.text,
        &mut input.from_text,
        &mut input.to_text,
        &mut input.cc_text,
        &mut input.bcc_text,
        &mut input.reply_to_text,
        &mut input.mailbox,
        &mut input.domain_mailbox,
    ];
    optional_texts.into_iter().flatten().for_each(strip_nul);
    for list in [&mut input.reference_ids, &mut input.spam_reasons].into_iter().flatten() {
        list.iter_mut().for_each(strip_nul);
    }
    let documents = [
        &mut input.from_address,
        &mut input.to_address,
        &mut input.cc_address,
        &mut input.bcc_address,
        &mut input.reply_to_address,
        &mut input.envelope_from,
        &mut input.envelope_to,
        &mut input.attachments,
        &mut input.insight,
    ];
    documents.into_iter().flatten().for_each(strip_nul_json);
    input
}

/// The most bytes of text a Message-ID may put in an index key. The database
/// refuses a key over 1,900 bytes (`54000`), and the key holds more than the
/// text: measured, the Message-ID indexes (`mails_user_message_unique`,
/// `mails_user_in_reply_to`, `mails_reference`) take 1,863 bytes of it.
pub const INDEX_KEY_TEXT_BYTES: usize = 1800;

/// The most bytes an address may put in an index key. The address indexes
/// (`mails_recipient`, `mails_sender`) would take 1,837, but the account
/// summaries (`schema::account_summary`) hold a group's keys twice, beside
/// room for its totals: with the user's id, three counts and a maximum, an
/// address of up to 972 bytes. A real address has at most 254. An address
/// stored longer than this while the limit was 1,800 is not found by a read
/// by address, which fits it first.
pub const ADDRESS_KEY_BYTES: usize = 960;

/// The characters `message_id` and `in_reply_to` hold (`VARCHAR(512)`).
const MESSAGE_ID_CHARS: usize = 512;

/// The hex MD5 of `text`, `~`, and as much of its end, in whole characters,
/// as fits beside them in `max_bytes` and `max_chars`.
fn digest_and_tail(text: &str, max_bytes: usize, max_chars: usize) -> String {
    let digest = hex::encode(Md5::digest(text.as_bytes()));
    let (room_bytes, room_chars) = (max_bytes - digest.len() - 1, max_chars - digest.len() - 1);
    let mut start = text.len();
    for (taken, (index, _)) in text.char_indices().rev().enumerate() {
        if taken == room_chars || text.len() - index > room_bytes {
            break;
        }
        start = index;
    }
    format!("{digest}~{}", &text[start..])
}

/// A Message-ID as an index key holds it: unchanged when it fits, else its
/// text inside any angle brackets becomes [`digest_and_tail`]'s, the
/// brackets kept. The result fits [`INDEX_KEY_TEXT_BYTES`] and 512
/// characters.
///
/// Threading matches a stored id in either spelling, `<id>` and `id`
/// (`stored_id_forms`), so the choice is made on the text inside the
/// brackets: both spellings of one id stay the two spellings of one key.
/// The result fits, so a second pass leaves it as it is. Every writer of
/// `message_id`, `in_reply_to` and `reference_ids`, and every read of those
/// indexes by id, goes through this.
pub fn fit_message_id(id: &str) -> String {
    let open = if id.starts_with('<') { "<" } else { "" };
    let rest = &id[open.len()..];
    let close = if rest.ends_with('>') { ">" } else { "" };
    let inner = &rest[..rest.len() - close.len()];
    // The brackets' room is kept whether or not this spelling has them.
    let (max_bytes, max_chars) = (INDEX_KEY_TEXT_BYTES - 2, MESSAGE_ID_CHARS - 2);
    if inner.len() <= max_bytes {
        return id.to_string();
    }
    format!("{open}{}{close}", digest_and_tail(inner, max_bytes, max_chars))
}

/// An address as the address indexes hold it: unchanged when it fits
/// [`ADDRESS_KEY_BYTES`], else [`digest_and_tail`]'s form. The tail keeps the
/// domain, so the mail still belongs to it (`domain_scope`). Every writer of
/// an address list, and every read of those indexes by address, goes
/// through this. The result fits, so a second pass leaves it as it is.
pub fn fit_address(address: &str) -> String {
    if address.len() <= ADDRESS_KEY_BYTES {
        return address.to_string();
    }
    digest_and_tail(address, ADDRESS_KEY_BYTES, usize::MAX)
}

/// Each `address` of an address list, fitted ([`fit_address`]). Only a list's
/// entries are indexed, so nothing else is touched.
fn fit_addresses(document: &mut Value) {
    if let Value::Array(entries) = document {
        for entry in entries {
            if let Some(Value::String(address)) = entry.get_mut("address") {
                if address.len() > ADDRESS_KEY_BYTES {
                    *address = fit_address(address);
                }
            }
        }
    }
}

/// `input` with every value an index key holds fitted to it, so that no mail
/// fails its insert on a key over the database's limit: each address of
/// the address lists, each entry of `reference_ids`, and `message_id` and
/// `in_reply_to`. Those two are left as they are past 512 characters, which
/// `VARCHAR(512)` refused before and still does (`22001`).
///
/// Only values over the limit change, and nothing a reader matches on is
/// lost: a Message-ID and every reference to it change alike, as do an
/// address and its lookups. What is lost is the exact text of a Message-ID
/// over about 1.8 KB, or of an address over 960 bytes.
pub fn fitted_to_index_keys(input: &SaveMailInput) -> SaveMailInput {
    let mut input = input.clone();
    for id in [Some(&mut input.message_id), input.in_reply_to.as_mut()].into_iter().flatten() {
        if id.chars().count() <= MESSAGE_ID_CHARS {
            *id = fit_message_id(id);
        }
    }
    for id in input.reference_ids.iter_mut().flatten() {
        *id = fit_message_id(id);
    }
    let lists = [&mut input.from_address, &mut input.to_address, &mut input.cc_address, &mut input.bcc_address, &mut input.envelope_to];
    lists.into_iter().flatten().for_each(fit_addresses);
    input
}

/// Stores a mail and files it into its mailboxes. `None` when the INSERT
/// returned no row, or when the Message-ID was refused as a duplicate and the
/// row that holds it could not be read back.
///
/// A unique violation anywhere in the save, not only on the `mails` INSERT,
/// takes the merge path; a violation raised while merging is an error. Any
/// other fault is logged and returned: a save never reports success for a
/// row it did not write.
pub async fn save_mail(input: &SaveMailInput) -> Result<Option<SavedMail>> {
    // Every mail row is written here, whichever protocol it came in by.
    let input = &fitted_to_index_keys(&without_nul(input));
    match insert_mail(input).await {
        Ok(saved) => Ok(saved),
        Err(error) if is_unique_violation(&error) => merge_into_existing(input).await,
        Err(error) => {
            logger::error_with("Failed to save mail", json!({}), &error);
            Err(error)
        }
    }
}

/// The user's mail with this Message-ID, the row a duplicate delivery
/// conflicts with.
pub async fn get_mail_by_message_id(user_id: &str, message_id: &str) -> Result<Option<MailModel>> {
    let message_id = fit_message_id(message_id);
    let rows = mails_table().query(&[(USER_ID, SelectFilter::from(user_id)), (MESSAGE_ID, SelectFilter::from(message_id))]).await?;
    let models = rows.iter().map(MailModel::from_record).collect::<Result<Vec<_>, _>>()?;
    Ok(models.into_iter().next())
}

/// The user's mail with this id. A database fault is an error, never "not
/// found".
pub async fn get_mail_by_id(user_id: &str, mail_id: &str) -> Result<Option<MailModel>> {
    let row = mails_table().query_one(&[(MAIL_ID, SelectFilter::from(mail_id)), (USER_ID, SelectFilter::from(user_id))], None).await?;
    Ok(row.as_ref().map(MailModel::from_record).transpose()?)
}

/// Persists the derived `rfc822_size` for a mail on the first FETCH that
/// computes it. Deliberately does not bump `updated`: this is metadata
/// derivation, not a semantic edit, and touching `updated` would wake every
/// delta-sync client on a first observation.
///
/// Idempotent and unconditional: a mail's content is immutable after insert,
/// so concurrent callers write the same value.
pub async fn update_rfc822_size(user_id: &str, mail_id: &str, rfc822_size: i64) -> DbResult<()> {
    mails_table()
        .update_where(
            &[(MAIL_ID, Filter::from(mail_id)), (USER_ID, Filter::from(user_id))],
            &[(RFC822_SIZE, SetValue::from(rfc822_size))],
            &[],
        )
        .await?;
    Ok(())
}

fn flag(record: &Record, column: &str) -> bool {
    record.get(column).is_some_and(truthy)
}

/// Marks a mail read. `false` only when the user has no such mail; marking a
/// mail that is already read is a success that reserves no mod-sequence.
pub async fn mark_mail_read(user_id: &str, mail_id: &str) -> DbResult<bool> {
    let table = mails_table();
    let one_mail = [(MAIL_ID, SelectFilter::from(mail_id)), (USER_ID, SelectFilter::from(user_id))];
    // Probe the current flag before reserving a mod-sequence: the reservation
    // writes the user's counter and burns a value, so a re-mark must not
    // reserve. The probe projects only the flag; the full row would read the
    // body columns for a boolean.
    let Some(current) = table.query_one(&one_mail, Some(&[READ])).await? else {
        return Ok(false);
    };
    if flag(&current, READ) {
        return Ok(true);
    }
    // The update still carries the `read = false` filter: the flag can flip
    // between probe and update, and the flip can only land as a zero-row
    // match, never as a write to a row that already holds the target value.
    let modseq = get_next_modseq(user_id).await?;
    let rows = table
        .update_where(
            &[(MAIL_ID, Filter::from(mail_id)), (USER_ID, Filter::from(user_id)), (READ, Filter::from(false))],
            &[(READ, SetValue::from(true)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(modseq))],
            &[MAIL_ID],
        )
        .await?;
    if !rows.is_empty() {
        return Ok(true);
    }
    // The update matched no row after the probe said unread: the flag flipped
    // between the two calls. A re-mark of an existing mail stays a success,
    // only a missing mail fails.
    Ok(table.query_one(&one_mail, Some(&[READ])).await?.is_some())
}

/// Sets or clears a mail's saved flag and keeps its `Starred` pivot in step.
/// `false` only when the user has no such mail.
pub async fn mark_mail_saved(user_id: &str, mail_id: &str, saved: bool) -> DbResult<bool> {
    let table = mails_table();
    let one_mail = [(MAIL_ID, SelectFilter::from(mail_id)), (USER_ID, SelectFilter::from(user_id))];
    // Same probe-before-reservation shape as `mark_mail_read`: a re-save of a
    // mail that already holds the requested value reserves nothing and still
    // runs the pivot sync for the existing mail.
    let Some(current) = table.query_one(&one_mail, Some(&[SAVED])).await? else {
        return Ok(false);
    };
    if current.get(SAVED) == Some(&Value::Bool(saved)) {
        sync_mailbox_pivot(user_id, "Starred", mail_id, saved).await?;
        return Ok(true);
    }
    let modseq = get_next_modseq(user_id).await?;
    let rows = table
        .update_where(
            &[(MAIL_ID, Filter::from(mail_id)), (USER_ID, Filter::from(user_id)), (SAVED, Filter::from(!saved))],
            &[(SAVED, SetValue::from(saved)), (UPDATED, SetValue::DbNow), (MODSEQ, SetValue::from(modseq))],
            &[MAIL_ID],
        )
        .await?;
    if !rows.is_empty() {
        sync_mailbox_pivot(user_id, "Starred", mail_id, saved).await?;
        return Ok(true);
    }
    // Zero-row match after the probe said the flag differed: the flag flipped
    // between the two calls. An existing mail keeps the pivot sync and stays
    // a success, a missing mail fails.
    if table.query_one(&one_mail, Some(&[SAVED])).await?.is_none() {
        return Ok(false);
    }
    sync_mailbox_pivot(user_id, "Starred", mail_id, saved).await?;
    Ok(true)
}

/// Deletes the user's mail outright. Returns whether there was one.
pub async fn delete_mail(user_id: &str, mail_id: &str) -> DbResult<bool> {
    let count =
        mails_table().delete_where(&[(MAIL_ID, Filter::from(mail_id)), (USER_ID, Filter::from(user_id))]).await?;
    Ok(count > 0)
}

/// What a spam mark did: whether the user has the mail, and whether its flag
/// changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkMailSpamResult {
    pub found: bool,
    pub changed: bool,
}

/// Marks or unmarks a mail as spam. A mod-sequence is reserved up front and
/// stamped only when the flag changes.
pub async fn mark_mail_spam(user_id: &str, mail_id: &str, is_spam: bool) -> DbResult<MarkMailSpamResult> {
    let update = build_mark_mail_spam_query(user_id, mail_id, is_spam, get_next_modseq(user_id).await?);
    let result = run(update).await?;
    if result.row_count.unwrap_or(0) > 0 {
        return Ok(MarkMailSpamResult { found: true, changed: true });
    }
    let exists = run(build_mail_exists_query(user_id, mail_id)).await?;
    Ok(MarkMailSpamResult { found: exists.row_count.unwrap_or(0) > 0, changed: false })
}

#[cfg(test)]
mod tests {
    use hoie_database_client::{KeyRange, Query};

    use super::super::domain_scope::mail_in_domains;
    use super::super::table::script::{affected, fault, rows, with_script};
    use super::super::table::Rows;
    use super::super::thread::{get_thread_candidates, get_thread_seed};
    use super::*;
    use crate::mails::threading::{linked_ids, stored_id_forms, ThreadCandidate};
    use crate::database::pool::test_database;
    use crate::database::schema::INDEX_MAILS_USER_DATE;
    use crate::database::{pool, Executor};

    const USER: &str = "11111111-1111-1111-1111-111111111111";
    const MAIL: &str = "22222222-2222-2222-2222-222222222222";
    const INBOX: &str = "INBOX";
    const ACCOUNT_BOX: &str = "INBOX/accounts/admin";

    const UNIQUE_VIOLATION: &str = "23505";
    const ADMIN_SHUTDOWN: &str = "57P01";

    #[allow(clippy::result_large_err)] // A scripted answer: `DbError` is as large as it is.
    fn none() -> DbResult<Rows> {
        rows(json!([]))
    }

    #[allow(clippy::result_large_err)]
    fn reserved(value: i64) -> DbResult<Rows> {
        rows(json!([{ "next_uid": value }]))
    }

    fn duplicate() -> DbError {
        DbError { code: Some(UNIQUE_VIOLATION.to_string()), ..DbError::new("duplicate key value") }
    }

    fn inbox_tree_writes() -> Vec<MappingWrite> {
        decide_mapping_writes(&MappingWriteInput {
            mailbox: Some(ACCOUNT_BOX.into()),
            uid_mailbox: Some(7),
            domain_mailbox: Some(INBOX.into()),
            uid_domain: Some(42),
            sent: false,
        })
    }

    // record_mappings — the consumer that turns the decisions into rows

    #[tokio::test]
    async fn record_mappings_writes_every_decided_row_at_its_own_uid_and_reports_the_mapped_one() {
        let calls = std::sync::Mutex::new(Vec::new());
        let persisted = record_mappings_with("user", "mail", &inbox_tree_writes(), Some(ACCOUNT_BOX), |_, mailbox, _, uid| {
            calls.lock().unwrap().push((mailbox, uid));
            async move { Ok(uid) }
        })
        .await;
        assert_eq!(*calls.lock().unwrap(), vec![(ACCOUNT_BOX.to_string(), 7), (INBOX.to_string(), 42)]);
        assert_eq!(persisted.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn record_mappings_reports_the_uid_the_mapping_holds_not_the_one_reserved() {
        let writes = decide_mapping_writes(&MappingWriteInput {
            mailbox: Some(ACCOUNT_BOX.into()),
            uid_mailbox: Some(7),
            ..Default::default()
        });
        let persisted = record_mappings_with("user", "mail", &writes, Some(ACCOUNT_BOX), |_, _, _, _| async { Ok(3) }).await;
        assert_eq!(persisted.unwrap(), Some(3));
    }

    #[tokio::test]
    async fn record_mappings_drops_a_domain_view_row_whose_uid_is_taken_rather_than_the_mail() {
        let persisted =
            record_mappings_with("user", "mail", &inbox_tree_writes(), Some(ACCOUNT_BOX), |_, mailbox, _, _| async move {
                if mailbox == INBOX {
                    Err(duplicate())
                } else {
                    Ok(7)
                }
            })
            .await;
        assert_eq!(persisted.unwrap(), Some(7));
    }

    #[tokio::test]
    async fn record_mappings_still_aborts_when_the_mapped_destinations_uid_is_taken() {
        let persisted =
            record_mappings_with("user", "mail", &inbox_tree_writes(), Some(ACCOUNT_BOX), |_, mailbox, _, _| async move {
                if mailbox == ACCOUNT_BOX {
                    Err(duplicate())
                } else {
                    Ok(42)
                }
            })
            .await;
        assert_eq!(persisted.unwrap_err().message, "duplicate key value");
    }

    #[tokio::test]
    async fn record_mappings_still_aborts_on_a_domain_view_row_for_any_other_fault() {
        let persisted =
            record_mappings_with("user", "mail", &inbox_tree_writes(), Some(ACCOUNT_BOX), |_, mailbox, _, _| async move {
                if mailbox == INBOX {
                    Err(DbError { code: Some(ADMIN_SHUTDOWN.to_string()), ..DbError::new("connection terminated") })
                } else {
                    Ok(7)
                }
            })
            .await;
        assert_eq!(persisted.unwrap_err().message, "connection terminated");
    }

    #[tokio::test]
    async fn record_mappings_lets_every_write_finish_and_reports_the_first_failure_to_arrive() {
        // The mapped write fails late, the domain write fails first with a
        // fault that is not a duplicate: the earlier one is what the caller
        // sees, and neither write is abandoned half way.
        let finished = std::sync::Mutex::new(Vec::new());
        let finished = &finished;
        let persisted =
            record_mappings_with("user", "mail", &inbox_tree_writes(), Some(ACCOUNT_BOX), |_, mailbox, _, _| async move {
                if mailbox == ACCOUNT_BOX {
                    tokio::task::yield_now().await;
                    tokio::task::yield_now().await;
                }
                finished.lock().unwrap().push(mailbox.clone());
                Err::<i64, _>(DbError::new(format!("failed {mailbox}")))
            })
            .await;
        assert_eq!(persisted.unwrap_err().message, "failed INBOX");
        assert_eq!(*finished.lock().unwrap(), vec![INBOX.to_string(), ACCOUNT_BOX.to_string()]);
    }


    // save_mail, against a real database

    fn received(message_id: &str) -> SaveMailInput {
        SaveMailInput {
            user_id: USER.into(),
            message_id: message_id.into(),
            uid_domain: Some(9),
            domain_mailbox: Some(INBOX.into()),
            ..Default::default()
        }
    }

    async fn new_user(username: &str) -> String {
        let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
        pool().first(insert).await.unwrap().unwrap().text("user_id")
    }

    /// The user's row for this Message-ID, whole.
    async fn stored(user_id: &str, message_id: &str) -> MailModel {
        get_mail_by_message_id(user_id, message_id).await.unwrap().expect("the row")
    }

    /// The UID `mail_id` holds in `mailbox`, if it is filed there.
    async fn filed(user_id: &str, mailbox: &str, mail_id: &str) -> Option<i64> {
        let mapping = schema::table("mail_mailbox_uid");
        let query = Query::table("mail_mailbox_uid").key(mapping.key([user_id, mailbox, mail_id]));
        pool().first(query).await.unwrap().map(|row| row.i64("uid"))
    }

    #[test]
    fn a_save_files_the_mail_and_a_second_delivery_merges_into_it() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("core-save").await;
            let first = SaveMailInput {
                user_id: user.clone(),
                subject: Some("Re: Quarterly report".into()),
                text: Some("body".into()),
                envelope_to: Some(json!([{ "address": "admin@example.com" }])),
                mailbox: Some(ACCOUNT_BOX.into()),
                uid_mailbox: Some(7),
                ..received("<dup@example.com>")
            };
            let saved = save_mail(&first).await.unwrap().unwrap();
            assert_eq!((saved.uid_mailbox, saved.uid_domain), (Some(7), Some(9)));
            let row = stored(&user, "<dup@example.com>").await;
            assert_eq!(row.mail_id, saved.id);
            // The subject's threading key is written with it.
            assert_eq!(row.thread_subject_key, Some(schema::thread_subject_key("quarterly report")));
            assert!(row.rfc822_size.is_some_and(|size| size > 0));
            assert_eq!((row.uid_domain, row.modseq), (9, 1));
            assert_eq!(filed(&user, INBOX, &saved.id).await, Some(9));
            assert_eq!(filed(&user, ACCOUNT_BOX, &saved.id).await, Some(7));

            // A second delivery merges its envelope into the row that holds
            // the Message-ID, and files that row at its own `uid_domain`; with
            // no placement it touches no flag and stamps no mod-sequence.
            let second = SaveMailInput {
                user_id: user.clone(),
                uid_domain: Some(31),
                envelope_to: Some(json!([{ "address": "admin@example.com" }, { "address": "sales@example.com" }])),
                mailbox: Some("INBOX/accounts/sales".into()),
                uid_mailbox: Some(3),
                ..received("<dup@example.com>")
            };
            let merged = save_mail(&second).await.unwrap().unwrap();
            assert_eq!(merged, SavedMail { id: saved.id.clone(), uid_mailbox: Some(3), uid_domain: Some(9) });
            let row = stored(&user, "<dup@example.com>").await;
            let envelope = json!([{ "address": "admin@example.com" }, { "address": "sales@example.com" }]);
            assert_eq!(row.envelope_to, Some(envelope));
            assert_eq!((row.modseq, row.is_spam), (1, false));
            assert_eq!(filed(&user, "INBOX/accounts/sales", &saved.id).await, Some(3));
            assert_eq!(filed(&user, INBOX, &saved.id).await, Some(9));

            // A placement on the merge sets its flags with a fresh mod-sequence.
            // Every save reserves one for its INSERT first, so the two
            // deliveries burned 2 and 3, and the flip stamps 4.
            let placement = Placement { is_spam: Some(true), saved: Some(true), ..Default::default() };
            let junk = SaveMailInput { user_id: user.clone(), placement: Some(placement), ..received("<dup@example.com>") };
            assert_eq!(save_mail(&junk).await.unwrap().unwrap().id, saved.id);
            let row = stored(&user, "<dup@example.com>").await;
            assert!(row.is_spam && row.saved && row.modseq == 4, "{row:?}");
            assert!(filed(&user, "Starred", &saved.id).await.is_some());

            // A placement on the insert overrides the flag it names. The
            // domain view's UID 9 is taken, so that marker row is dropped
            // and the mail saved all the same.
            let draft = SaveMailInput {
                user_id: user.clone(),
                deleted: true,
                placement: Some(Placement { draft: Some(true), ..Default::default() }),
                ..received("<draft@example.com>")
            };
            let saved = save_mail(&draft).await.unwrap().unwrap();
            let row = stored(&user, "<draft@example.com>").await;
            assert!(row.draft && row.deleted);
            assert_eq!(filed(&user, INBOX, &saved.id).await, None);
            assert!(filed(&user, "Trash", &saved.id).await.is_some());
        })
    }

    // without_nul

    #[test]
    fn without_nul_takes_the_character_out_of_every_text_and_document() {
        let input = SaveMailInput {
            subject: Some("nu\0l".into()),
            html: Some("<p>a\0b</p>".into()),
            text: Some("a\0b\0".into()),
            from_address: Some(json!([{ "address": "jo@remote.example", "name": "Jo\0e" }])),
            from_text: Some("Jo\0e <jo@remote.example>".into()),
            attachments: Some(json!([{ "filename": "re\0port.pdf", "contentType": "application/pdf", "content": { "data": "id" }, "size": 1 }])),
            reference_ids: Some(vec!["<r\0@remote.example>".into()]),
            insight: Some(json!({ "a\0": ["x\0", 1, null, true] })),
            read: true,
            spam_score: Some(1.5),
            ..received("<id\0@example.com>")
        };
        let stored = without_nul(&input);
        assert_eq!(
            stored,
            SaveMailInput {
                message_id: "<id@example.com>".into(),
                subject: Some("nul".into()),
                html: Some("<p>ab</p>".into()),
                text: Some("ab".into()),
                from_address: Some(json!([{ "address": "jo@remote.example", "name": "Joe" }])),
                from_text: Some("Joe <jo@remote.example>".into()),
                attachments: Some(json!([{ "filename": "report.pdf", "contentType": "application/pdf", "content": { "data": "id" }, "size": 1 }])),
                reference_ids: Some(vec!["<r@remote.example>".into()]),
                // Keys are ours, not the message's, and are left alone.
                insight: Some(json!({ "a\0": ["x", 1, null, true] })),
                ..input.clone()
            }
        );
        // Nothing else changes.
        assert_eq!(without_nul(&stored), stored);
    }

    #[test]
    fn a_nul_character_is_taken_out_before_the_row_is_written() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("core-nul").await;
            let input = SaveMailInput {
                user_id: user.clone(),
                subject: Some("nu\0l".into()),
                text: Some("a\0b".into()),
                from_address: Some(json!([{ "address": "jo@remote.example", "name": "Jo\0e" }])),
                ..received("<id\0@example.com>")
            };
            let saved = save_mail(&input).await.unwrap().unwrap();
            let row = stored(&user, "<id@example.com>").await;
            assert_eq!((row.mail_id.as_str(), row.subject.as_str(), row.text.as_str()), (saved.id.as_str(), "nul", "ab"));
            assert_eq!(row.from_address, Some(json!([{ "address": "jo@remote.example", "name": "Joe" }])));
            // A second delivery with the character merges under the id without it.
            assert_eq!(save_mail(&input).await.unwrap().unwrap().id, saved.id);
        })
    }

    // The index key rule

    #[test]
    fn a_value_too_long_for_an_index_key_keeps_its_digest_and_its_end() {
        let short = "<a@example.com>";
        assert_eq!(fit_message_id(short), short);
        assert_eq!(fit_address("a@example.com"), "a@example.com");

        // 490 four-byte characters: 504 characters, 1,973 bytes.
        let inner = format!("{}@example.com", "\u{1d538}".repeat(490));
        let bare = fit_message_id(&inner);
        let bracketed = fit_message_id(&format!("<{inner}>"));
        // Both spellings of one id stay the two spellings of one key.
        assert_eq!(bracketed, format!("<{bare}>"));
        assert!(bracketed.len() <= INDEX_KEY_TEXT_BYTES && bracketed.chars().count() <= 512);
        assert!(bare.starts_with(&format!("{}~", hex::encode(Md5::digest(inner.as_bytes())))));
        assert!(bare.ends_with("\u{1d538}@example.com"));
        assert_eq!(fit_message_id(&bracketed), bracketed);
        // A long ASCII id keeps 477 characters of its end.
        let ascii = fit_message_id(&"r".repeat(5000));
        assert_eq!(ascii.chars().count(), 32 + 1 + 477);

        let address = format!("{}@example.com", "\u{fc}".repeat(1000));
        let fitted = fit_address(&address);
        assert!(fitted.len() <= ADDRESS_KEY_BYTES && fitted.ends_with("\u{fc}@example.com"));
        assert_eq!(fit_address(&fitted), fitted);
        // An address of the limit is kept whole; one byte more is fitted.
        let at_limit = format!("{}@example.com", "a".repeat(ADDRESS_KEY_BYTES - "@example.com".len()));
        assert_eq!(fit_address(&at_limit), at_limit);
        let over = format!("b{at_limit}");
        assert_ne!(fit_address(&over), over);
        assert!(fit_address(&over).len() <= ADDRESS_KEY_BYTES);

        let input = SaveMailInput {
            message_id: format!("<{inner}>"),
            in_reply_to: Some(format!("<{}>", "x".repeat(600))),
            reference_ids: Some(vec!["<short@x>".into(), "y".repeat(3000)]),
            to_address: Some(json!([{ "address": address, "name": "n".repeat(3000) }, { "address": "b@x" }])),
            cc_address: Some(json!({ "address": address })),
            ..Default::default()
        };
        let fitted_input = fitted_to_index_keys(&input);
        assert_eq!(fitted_input.message_id, bracketed);
        // Past 512 characters the column refuses it, as before.
        assert_eq!(fitted_input.in_reply_to, input.in_reply_to);
        assert_eq!(fitted_input.reference_ids, Some(vec!["<short@x>".into(), fit_message_id(&"y".repeat(3000))]));
        assert_eq!(
            fitted_input.to_address,
            Some(json!([{ "address": fitted, "name": "n".repeat(3000) }, { "address": "b@x" }]))
        );
        // A document that is not a list is in no index.
        assert_eq!(fitted_input.cc_address, input.cc_address);
        assert_eq!(fitted_to_index_keys(&fitted_input), fitted_input);
    }

    /// A mail whose ids and address are far too long for an index key is
    /// stored, merges a second delivery, belongs to its domain, and threads
    /// with its reply by the fitted ids.
    #[test]
    fn a_hostile_mail_is_stored_and_threads_by_its_fitted_ids() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("core-hostile").await;
            let parent_id = format!("<{}@example.com>", "\u{1d538}".repeat(490));
            let long_reference = format!("<{}@example.com>", "r".repeat(5000));
            let address = format!("{}@example.com", "a".repeat(3000));
            let parent = SaveMailInput {
                user_id: user.clone(),
                message_id: parent_id.clone(),
                subject: Some("Hostile".into()),
                from_address: Some(json!([{ "address": address }])),
                to_address: Some(json!([{ "address": address }])),
                envelope_to: Some(json!([{ "address": address }])),
                ..Default::default()
            };
            let parent_mail = save_mail(&parent).await.unwrap().unwrap().id;
            assert_eq!(save_mail(&parent).await.unwrap().unwrap().id, parent_mail);
            let reply = SaveMailInput {
                user_id: user.clone(),
                message_id: "<reply@example.com>".into(),
                subject: Some("Re: Hostile".into()),
                in_reply_to: Some(parent_id.clone()),
                reference_ids: Some(vec![long_reference.clone(), parent_id.clone()]),
                ..Default::default()
            };
            let reply_mail = save_mail(&reply).await.unwrap().unwrap().id;

            let row = stored(&user, &parent_id).await;
            assert_eq!(row.message_id, fit_message_id(&parent_id));
            assert_eq!(row.to_address, Some(json!([{ "address": fit_address(&address) }])));
            // The address keeps its domain.
            let mails = schema::table("mails");
            let in_domain = Query::table("mails")
                .index(INDEX_MAILS_USER_DATE, KeyRange::eq([mails.val("user_id", user.as_str())]))
                .filter(mail_in_domains(&["example.com".to_string()]))
                .columns(["mail_id"]);
            let found: Vec<String> = pool().rows(in_domain).await.unwrap().iter().map(|row| row.text("mail_id")).collect();
            assert_eq!(found, [parent_mail.as_str()]);

            // Each finds the other by the ids it names.
            let seed = get_thread_seed(&user, &parent_mail).await.unwrap().unwrap();
            let found = get_thread_candidates(&user, &stored_id_forms(linked_ids(&seed)), false).await.unwrap();
            let mut ids: Vec<&str> = found.iter().map(|row| row.mail_id()).collect();
            ids.sort();
            let mut both = vec![parent_mail.as_str(), reply_mail.as_str()];
            both.sort();
            assert_eq!(ids, both);
            let seed = get_thread_seed(&user, &reply_mail).await.unwrap().unwrap();
            let found = get_thread_candidates(&user, &stored_id_forms(linked_ids(&seed)), false).await.unwrap();
            assert!(found.iter().any(|row| row.mail_id() == parent_mail));
            // Looked up by the id as sent, the mail is found too.
            assert_eq!(stored(&user, &parent_id).await.mail_id, parent_mail);

            // A Message-ID over 512 characters is refused, as `VARCHAR(512)` refused it.
            let refused = save_mail(&SaveMailInput { user_id: user.clone(), message_id: long_reference, ..Default::default() }).await;
            let refused = refused.unwrap_err();
            assert_eq!(refused.downcast_ref::<DbError>().and_then(|error| error.code.as_deref()), Some("22001"));
        })
    }

    // save_mail — 23505 code narrows the merge branch

    #[tokio::test]
    async fn only_a_unique_violation_takes_the_merge_path() {
        // The script holds no answer for a merge: taking it would fail the test.
        let (saved, _) = with_script(vec![reserved(31), fault(ADMIN_SHUTDOWN)], save_mail(&received("<m@example.com>"))).await;
        let error = saved.unwrap_err();
        assert_eq!(error.downcast_ref::<DbError>().and_then(|error| error.code.as_deref()), Some(ADMIN_SHUTDOWN));
    }

    // Marks, against a real database

    async fn mail_row(user_id: &str, mail_id: &str) -> MailModel {
        get_mail_by_id(user_id, mail_id).await.unwrap().expect("the mail")
    }

    #[test]
    fn a_mark_changes_its_flag_once_and_stamps_a_fresh_mod_sequence() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("core-marks").await;
            let other = new_user("core-marks-other").await;
            let mail = save_mail(&SaveMailInput { user_id: user.clone(), ..received("<mark@example.com>") }).await;
            let mail = mail.unwrap().unwrap().id;
            assert_eq!(mail_row(&user, &mail).await.modseq, 1);

            assert!(mark_mail_read(&user, &mail).await.unwrap());
            let row = mail_row(&user, &mail).await;
            assert!(row.read && row.modseq == 2);
            // A re-mark is a success that reserves nothing: the next change
            // stamps the very next value.
            assert!(mark_mail_read(&user, &mail).await.unwrap());
            assert!(mark_mail_saved(&user, &mail, true).await.unwrap());
            let row = mail_row(&user, &mail).await;
            assert!(row.saved && row.modseq == 3);
            let starred = filed(&user, "Starred", &mail).await;
            assert!(starred.is_some());
            assert!(mark_mail_saved(&user, &mail, true).await.unwrap());
            assert_eq!(mail_row(&user, &mail).await.modseq, 3);
            assert_eq!(filed(&user, "Starred", &mail).await, starred);
            assert!(mark_mail_saved(&user, &mail, false).await.unwrap());
            let row = mail_row(&user, &mail).await;
            assert!(!row.saved && row.modseq == 4);
            assert_eq!(filed(&user, "Starred", &mail).await, None);

            // Another user has no such mail.
            assert!(!mark_mail_read(&other, &mail).await.unwrap());
            assert!(!mark_mail_saved(&other, &mail, true).await.unwrap());
            assert_eq!(get_mail_by_id(&other, &mail).await.unwrap(), None);
            assert_eq!(mark_mail_spam(&other, &mail, true).await.unwrap(), MarkMailSpamResult { found: false, changed: false });

            // A spam mark reserves up front and stamps only a change.
            let changed = MarkMailSpamResult { found: true, changed: true };
            assert_eq!(mark_mail_spam(&user, &mail, true).await.unwrap(), changed);
            let row = mail_row(&user, &mail).await;
            assert!(row.is_spam && row.modseq == 5);
            let unchanged = MarkMailSpamResult { found: true, changed: false };
            assert_eq!(mark_mail_spam(&user, &mail, true).await.unwrap(), unchanged);
            assert_eq!(mail_row(&user, &mail).await.modseq, 5);

            // The size is derived metadata: it leaves `updated` alone.
            update_rfc822_size(&user, &mail, 1234).await.unwrap();
            let sized = mail_row(&user, &mail).await;
            assert_eq!((sized.rfc822_size, &sized.updated), (Some(1234), &row.updated));

            // An expunged mail is as missing as one that never existed.
            let mails = schema::table("mails");
            let expunge = mails.assign(hoie_database_client::Update::table("mails").key(mails.key([mail.as_str()])), &[("expunged", true.into())]);
            pool().update(expunge).await.unwrap();
            assert_eq!(mark_mail_spam(&user, &mail, false).await.unwrap(), MarkMailSpamResult { found: false, changed: false });

            assert!(!delete_mail(&other, &mail).await.unwrap());
            assert!(delete_mail(&user, &mail).await.unwrap());
            assert!(!delete_mail(&user, &mail).await.unwrap());
            assert_eq!(get_mail_by_id(&user, &mail).await.unwrap(), None);
        })
    }

    #[tokio::test]
    async fn a_mark_that_loses_a_race_with_another_writer_still_answers_for_the_mail() {
        // The probe says unread, then the update matches nothing: the flag
        // flipped in between. An existing mail is a success, a missing one not.
        let script = vec![rows(json!([{ "read": false }])), reserved(8), none(), rows(json!([{ "read": true }]))];
        assert!(with_script(script, mark_mail_read(USER, MAIL)).await.0.unwrap());
        let script = vec![rows(json!([{ "read": false }])), reserved(8), none(), none()];
        assert!(!with_script(script, mark_mail_read(USER, MAIL)).await.0.unwrap());

        // The same for saved, where an existing mail still has its pivot synced.
        let script = vec![rows(json!([{ "saved": true }])), reserved(8), none(), rows(json!([{ "saved": false }])), affected(0)];
        let (marked, trace) = with_script(script, mark_mail_saved(USER, MAIL, false)).await;
        assert!(marked.unwrap());
        assert_eq!(trace.len(), 5, "the pivot sync ran");
        let script = vec![rows(json!([{ "saved": true }])), reserved(8), none(), none()];
        assert!(!with_script(script, mark_mail_saved(USER, MAIL, false)).await.0.unwrap());
    }


    // A database fault is not reported as not-found

    #[tokio::test]
    async fn get_mail_by_id_swallows_no_error() {
        let (found, _) = with_script(vec![fault(ADMIN_SHUTDOWN)], get_mail_by_id(USER, MAIL)).await;
        assert!(found.is_err());
    }

    #[tokio::test]
    async fn mark_mail_read_swallows_no_error() {
        let (marked, _) = with_script(vec![fault(ADMIN_SHUTDOWN)], mark_mail_read(USER, MAIL)).await;
        assert!(marked.is_err());
        let script = vec![rows(json!([{ "read": false }])), reserved(8), fault(ADMIN_SHUTDOWN)];
        let (marked, _) = with_script(script, mark_mail_read(USER, MAIL)).await;
        assert!(marked.is_err());
    }

    #[tokio::test]
    async fn mark_mail_saved_swallows_no_error() {
        let (marked, _) = with_script(vec![fault(ADMIN_SHUTDOWN)], mark_mail_saved(USER, MAIL, true)).await;
        assert!(marked.is_err());
        // Not even from the pivot sync behind a flag that already held.
        let script = vec![rows(json!([{ "saved": true }])), fault(ADMIN_SHUTDOWN)];
        let (marked, _) = with_script(script, mark_mail_saved(USER, MAIL, true)).await;
        assert!(marked.is_err());
    }

    #[tokio::test]
    async fn delete_mail_swallows_no_error() {
        let (deleted, _) = with_script(vec![fault(ADMIN_SHUTDOWN)], delete_mail(USER, MAIL)).await;
        assert!(deleted.is_err());
    }

    #[tokio::test]
    async fn mark_mail_spam_swallows_no_error() {
        let (marked, _) = with_script(vec![fault(ADMIN_SHUTDOWN)], mark_mail_spam(USER, MAIL, true)).await;
        assert!(marked.is_err());
        let (marked, _) = with_script(vec![reserved(8), none(), fault(ADMIN_SHUTDOWN)], mark_mail_spam(USER, MAIL, true)).await;
        assert!(marked.is_err());
    }

    // The servers run these on spawned tasks.

    #[test]
    fn every_repository_call_can_cross_threads() {
        use super::super::counters::*;
        use crate::database::repositories::mailboxes::*;

        fn sendable<T: Send>(_: T) {}
        let input = SaveMailInput::default();
        sendable(save_mail(&input));
        sendable(get_mail_by_id(USER, MAIL));
        sendable(get_mail_by_message_id(USER, "<m@x>"));
        sendable(update_rfc822_size(USER, MAIL, 1));
        sendable(mark_mail_read(USER, MAIL));
        sendable(mark_mail_saved(USER, MAIL, true));
        sendable(mark_mail_spam(USER, MAIL, true));
        sendable(delete_mail(USER, MAIL));
        sendable(record_mappings(USER, MAIL, &[], None));
        sendable(sync_mapped_pivots_for_row(USER, MAIL, None, None, None));
        sendable(get_domain_uid_next(USER, false));
        sendable(get_account_uid_next(USER, "a@x", false));
        sendable(get_mailbox_uid_next(USER, "Starred"));
        sendable(get_uid_next(USER, &UidScope::Domain { sent: false }));
        sendable(get_next_modseq(USER));
        sendable(get_highest_modseq(USER, None, false, None));
        sendable(sync_mailbox_pivot(USER, "Starred", MAIL, true));
        sendable(write_mailbox_uid(USER, "Starred", MAIL, 1));
        sendable(delete_mailbox_uid(USER, "Starred", MAIL));
        let create = CreateMailboxInput::default();
        sendable(create_mailbox(&create));
        sendable(get_mailboxes_by_user(USER));
        sendable(get_mailbox_by_name(USER, "Archive"));
        sendable(get_mailbox_by_address(USER, "a@x"));
        sendable(delete_mailbox_by_name(USER, "Archive"));
        sendable(rename_mailbox(USER, "Archive", "Old"));
        sendable(set_mailbox_subscribed(USER, "Archive", true));
    }

    // Envelope merging, which the merge branch does in JavaScript terms.

    #[test]
    fn merging_envelopes_appends_only_addresses_not_stored_yet() {
        let stored = json!([{ "address": "a@x", "name": "A" }, { "name": "no address" }]);
        let incoming = json!([{ "address": "a@x" }, { "address": "b@x" }, { "address": "b@x" }, { "name": "also none" }]);
        assert_eq!(
            merge_envelope_to(Some(&stored), &incoming).unwrap(),
            json!([{ "address": "a@x", "name": "A" }, { "name": "no address" }, { "address": "b@x" }, { "address": "b@x" }])
        );
        assert_eq!(merge_envelope_to(None, &json!([{ "address": "a@x" }])).unwrap(), json!([{ "address": "a@x" }]));
        assert!(merge_envelope_to(Some(&json!({ "address": "a@x" })), &json!([])).is_err());
        assert!(merge_envelope_to(None, &json!({ "address": "a@x" })).is_err());
    }
}
