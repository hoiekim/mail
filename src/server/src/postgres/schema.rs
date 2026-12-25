//! The schema: every table, column, key, index and check the server
//! expects, declared here and brought about by [`migrate`](super::migration::migrate).
//!
//! Tables and columns keep the names and meanings they had in Postgres, so
//! the rows of a Postgres database copy over by name. Types are the
//! database's: `UUID` is a uuid, `TEXT` and `VARCHAR(n)` are text (the
//! limit a check named `<table>_<column>_length`, reported as Postgres
//! reported an over-long value, `22001`), `INTEGER` and `BIGINT` are 64-bit
//! integers, `TIMESTAMPTZ` a timestamp in microseconds, `JSONB` json.
//!
//! Unique keys keep their Postgres names (`users_username_key`,
//! `mails_user_message_unique`), since callers test them; the primary key is
//! reported as `<table>_pkey`. Foreign keys are named `<table>_<columns>_fkey`
//! as Postgres named them. Secondary indexes are named for what they serve;
//! the `INDEX_*` constants below say which reads each one is for.
//!
//! `mails` differs from Postgres in four columns. It has `ingested`, the
//! insert-only arrival timestamp the push gate reads, which came after the
//! move: [`migrate`](super::migration::migrate) adds it with the column's
//! `now()` default on existing rows, and each new row stamps its arrival
//! time. It has `uid_inbox`, the
//! UID a sent mail addressed to its owner holds in INBOX, which came after
//! the move: every mail copied from Postgres has 0, as for a mail not filed
//! into INBOX. A send files one there, and the one-off repair
//! `examples/file_sent_to_self.rs` the mail sent before sends did. It has
//! no `search_vector`: the full-text index [`INDEX_MAILS_SEARCH`] is kept by
//! the database from the same four columns. And it has `thread_subject_key`,
//! the digest ([`thread_subject_key`]) of the normalized subject that
//! [`INDEX_MAILS_THREAD_SUBJECT`] finds header-less mails by, which Postgres
//! computed in an expression index and the database cannot (it has no
//! regular expressions). Every row has one: the writer of `subject` writes
//! it too, and the copy from Postgres wrote it for the rows it brought
//! over.

use std::sync::LazyLock;

use hoie_database_client::{
    call, col, count, max, min, val, when, ColumnDef, Expr, Func, IndexDef, Insert, OnDelete, TableDef, TextConfig, Type,
    Update, Value,
};
use md5::{Digest, Md5};

use super::values::Param;

/// One row per (user, Message-ID): the duplicate-delivery signal.
pub const INDEX_MAILS_USER_MESSAGE: &str = "mails_user_message_unique";
/// A user's IMAP UID space, per sent flag: `(user_id, sent, uid_domain)`.
pub const INDEX_MAILS_USER_SENT_UID: &str = "mails_user_sent_uid";
/// The highest mod-sequence (CONDSTORE), read backwards: `(user_id, sent, modseq)`.
pub const INDEX_MAILS_USER_SENT_MODSEQ: &str = "mails_user_sent_modseq";
/// The received side of a user's IMAP UID space, INBOX's:
/// `(user_id, inbox_uid())`, over the mails [`on_received_side`] holds. A
/// received mail is there under its `uid_domain`, and a sent mail addressed
/// to its owner under its `uid_inbox`, so the one mail is in INBOX and in
/// `Sent Messages` at once.
pub const INDEX_MAILS_USER_INBOX_UID: &str = "mails_user_inbox_uid";
/// The same mails by mod-sequence (CONDSTORE): `(user_id, modseq)`.
pub const INDEX_MAILS_USER_INBOX_MODSEQ: &str = "mails_user_inbox_modseq";
/// A user's mails newest first: `(user_id, date DESC, mail_id DESC)`.
pub const INDEX_MAILS_USER_DATE: &str = "mails_user_date";
/// The `?since=` delta: `(user_id, updated)`.
pub const INDEX_MAILS_USER_UPDATED: &str = "mails_user_updated";
/// Replies to a message: `(user_id, in_reply_to)`, mails that have one.
pub const INDEX_MAILS_USER_IN_REPLY_TO: &str = "mails_user_in_reply_to";
/// One entry per recipient address (to, cc, bcc and envelope-to), newest
/// first within the address: `(user_id, address, date DESC, mail_id DESC)`.
pub const INDEX_MAILS_RECIPIENT: &str = "mails_recipient";
/// The same per sender address.
pub const INDEX_MAILS_SENDER: &str = "mails_sender";
/// One entry per Message-ID a mail lists in `reference_ids`: `(user_id, id)`.
pub const INDEX_MAILS_REFERENCE: &str = "mails_reference";
/// Header-less mails by normalized subject:
/// `(user_id, thread_subject_key, date DESC)`, mails without `in_reply_to`
/// and `reference_ids`.
pub const INDEX_MAILS_THREAD_SUBJECT: &str = "mails_thread_subject";
/// The words of subject, body, sender and recipients, per user.
pub const INDEX_MAILS_SEARCH: &str = "mails_search";
/// The received accounts: one entry per user and recipient address, with
/// the counts and the newest date of the mails [`counted_for_accounts`]
/// keeps, a mail counted once under each address it names (a summary index,
/// kept by the database as mails change; see [`account_summary`]).
pub const INDEX_MAILS_RECEIVED_ACCOUNTS: &str = "mails_received_accounts";
/// The sent accounts: the same per sender address.
pub const INDEX_MAILS_SENT_ACCOUNTS: &str = "mails_sent_accounts";
/// The spam accounts: the same per recipient address, over received spam.
pub const INDEX_MAILS_SPAM_ACCOUNTS: &str = "mails_spam_accounts";
/// Per-user IMAP domain-view counts and lowest unseen UID on the received side
/// (`INBOX`, `Drafts`, `Junk`), grouped by `(user_id, is_spam, draft)`.
pub const INDEX_MAILS_INBOX_SUMMARY: &str = "mails_inbox_summary";
/// Per-user IMAP domain-view counts and lowest unseen UID on the sent side
/// (`Sent Messages`), grouped by `(user_id, is_spam, draft)`.
pub const INDEX_MAILS_SENT_SUMMARY: &str = "mails_sent_summary";

pub const INDEX_USERS_USERNAME: &str = "users_username_key";
pub const INDEX_USERS_AUTH_SUB: &str = "users_auth_sub_key";
/// Linking a login compares emails without case: `lower(email)`.
pub const INDEX_USERS_EMAIL_LOWER: &str = "users_email_lower";
pub const INDEX_SESSIONS_USER: &str = "sessions_user";
pub const INDEX_SESSIONS_AUTH_SID: &str = "sessions_auth_sid";
/// The purge of expired sessions: sessions that have an expiry.
pub const INDEX_SESSIONS_COOKIE_EXPIRES: &str = "sessions_cookie_expires";
/// A user's mailboxes, and one by name without case: `(user_id, lower(name))`.
pub const INDEX_MAILBOXES_USER_NAME: &str = "mailboxes_user_name";
/// A mailbox's children, which go with it.
pub const INDEX_MAILBOXES_PARENT: &str = "mailboxes_parent";
pub const INDEX_PUSH_SUBSCRIPTIONS_USER: &str = "push_subscriptions_user";
pub const INDEX_SPAM_ALLOWLIST_USER_PATTERN: &str = "spam_allowlist_user_id_pattern_key";
/// The check made for every received mail compares `lower(pattern)`.
pub const INDEX_SPAM_ALLOWLIST_USER_LOWER: &str = "spam_allowlist_user_lower";
pub const INDEX_SPAM_TRAINING_USER_WORD: &str = "spam_training_user_id_word_key";
/// A mapped mailbox in UID order: unique `(user_id, mailbox, uid)`.
pub const INDEX_MAIL_MAILBOX_UID_BOX_UID: &str = "mail_mailbox_uid_user_id_mailbox_uid_key";
/// The mailboxes a mail is mapped in: `(mail_id)`.
pub const INDEX_MAIL_MAILBOX_UID_MAIL: &str = "mail_mailbox_uid_mail";
pub const INDEX_DOMAINS_NAME: &str = "domains_name_key";
pub const INDEX_DOMAINS_USER: &str = "domains_user";
pub const INDEX_DOMAIN_CLAIMS_NAME_USER: &str = "domain_claims_name_user_id_key";
pub const INDEX_DOMAIN_CLAIMS_USER: &str = "domain_claims_user";
pub const INDEX_DOMAIN_ROLES_USER: &str = "domain_roles_user";

/// The `VARCHAR(n)` limits Postgres enforced, as `(table, column, n)`.
const LENGTH_LIMITS: &[(&str, &str, u32)] = &[
    ("users", "username", 255),
    ("users", "password", 255),
    ("users", "email", 255),
    ("users", "token", 255),
    ("sessions", "session_id", 255),
    ("sessions", "session_username", 255),
    ("sessions", "session_email", 255),
    ("sessions", "session_authenticated_as", 255),
    ("sessions", "cookie_secure", 10),
    ("sessions", "cookie_same_site", 20),
    ("mailboxes", "name", 255),
    ("mailboxes", "address", 255),
    ("mailboxes", "special_use", 50),
    ("mails", "message_id", 512),
    ("mails", "in_reply_to", 512),
    ("spam_training", "word", 100),
    ("mail_uid_counters", "uid_kind", 16),
    ("domains", "name", 253),
    ("domain_claims", "name", 253),
    ("domain_claims", "token", 64),
    ("domain_roles", "role", 16),
    ("former_domains", "name", 253),
];

/// A `VARCHAR(n)` limit, found by the name of its check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LengthLimit {
    pub table: &'static str,
    pub column: &'static str,
    pub max: u32,
}

fn length_check_name(table: &str, column: &str) -> String {
    format!("{table}_{column}_length")
}

/// The limit a check named `<table>_<column>_length` enforces.
pub fn length_limit(check: &str) -> Option<LengthLimit> {
    LENGTH_LIMITS
        .iter()
        .find(|(table, column, _)| length_check_name(table, column) == check)
        .map(|&(table, column, max)| LengthLimit { table, column, max })
}

/// Adds the length checks of `table`'s `VARCHAR(n)` columns.
fn with_length_checks(mut table: TableDef) -> TableDef {
    for &(name, column, max) in LENGTH_LIMITS {
        if name == table.name {
            table = table.check(&length_check_name(name, column), col(column).length().le(i64::from(max)));
        }
    }
    table
}

fn uuid_key(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Uuid).default_random_uuid()
}

fn text(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Text)
}

fn optional(name: &str, ty: Type) -> ColumnDef {
    ColumnDef::new(name, ty).nullable()
}

/// `TIMESTAMPTZ DEFAULT CURRENT_TIMESTAMP`, which Postgres left nullable.
fn stamped(name: &str) -> ColumnDef {
    optional(name, Type::Timestamp).default_now()
}

/// `TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP`.
fn created(name: &str) -> ColumnDef {
    ColumnDef::new(name, Type::Timestamp).default_now()
}

fn users() -> TableDef {
    TableDef::new("users")
        .column(uuid_key("user_id"))
        .column(text("username"))
        .column(optional("password", Type::Text))
        .column(optional("password_version", Type::Int).default(1))
        .column(optional("email", Type::Text))
        .column(optional("expiry", Type::Timestamp))
        .column(optional("token", Type::Text))
        .column(stamped("updated"))
        .column(optional("is_deleted", Type::Bool).default(false))
        .column(optional("imap_uid_validity", Type::Int))
        .column(optional("auth_sub", Type::Text))
        .primary_key(["user_id"])
        .unique(INDEX_USERS_USERNAME, ["username"])
        // Unique among the users that have one: most have none.
        .unique(INDEX_USERS_AUTH_SUB, ["auth_sub"])
        .index(IndexDef::new(INDEX_USERS_EMAIL_LOWER).on_expr(col("email").lower()))
}

fn sessions() -> TableDef {
    let mut table = TableDef::new("sessions")
        .column(text("session_id"))
        .column(ColumnDef::new("session_user_id", Type::Uuid))
        .column(text("session_username"))
        .column(text("session_email"));
    let optional_columns = [
        ("session_is_read_only", Type::Bool),
        ("session_authenticated_as", Type::Text),
        ("session_password_version", Type::Int),
        ("auth_sid", Type::Text),
        ("auth_refresh_token", Type::Text),
        ("auth_recheck_at", Type::Timestamp),
        ("cookie_original_max_age", Type::Int),
        ("cookie_max_age", Type::Int),
        ("cookie_signed", Type::Bool),
        ("cookie_expires", Type::Timestamp),
        ("cookie_http_only", Type::Bool),
        ("cookie_path", Type::Text),
        ("cookie_domain", Type::Text),
        ("cookie_secure", Type::Text),
        ("cookie_same_site", Type::Text),
    ];
    for (name, ty) in optional_columns {
        table = table.column(optional(name, ty));
    }
    // No foreign key to users: sessions are deleted explicitly.
    table
        .column(stamped("updated"))
        .primary_key(["session_id"])
        .index(IndexDef::new(INDEX_SESSIONS_USER).on(["session_user_id"]))
        .index(IndexDef::new(INDEX_SESSIONS_AUTH_SID).on(["auth_sid"]))
        .index(IndexDef::new(INDEX_SESSIONS_COOKIE_EXPIRES).on(["cookie_expires"]).filter(col("cookie_expires").is_not_null()))
}

fn mailboxes() -> TableDef {
    TableDef::new("mailboxes")
        .column(uuid_key("mailbox_id"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("name"))
        .column(optional("address", Type::Text))
        .column(optional("parent_id", Type::Uuid))
        .column(ColumnDef::new("uid_validity", Type::Int).default(1))
        .column(ColumnDef::new("uid_next", Type::Int).default(1))
        .column(ColumnDef::new("subscribed", Type::Bool).default(true))
        .column(optional("special_use", Type::Text))
        .column(stamped("created"))
        .primary_key(["mailbox_id"])
        .index(IndexDef::new(INDEX_MAILBOXES_USER_NAME).on(["user_id"]).on_expr(col("name").lower()))
        .index(IndexDef::new(INDEX_MAILBOXES_PARENT).on(["parent_id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .foreign_key(["parent_id"], "mailboxes", OnDelete::Cascade)
}

/// Every recipient address of a mail, from its four address arrays; a NULL
/// array counts as empty.
pub fn recipient_addresses() -> Expr {
    col("to_address")
        .json_pluck("address")
        .list_concat(col("cc_address").json_pluck("address"))
        .list_concat(col("bcc_address").json_pluck("address"))
        .list_concat(col("envelope_to").json_pluck("address"))
}

/// The sender addresses of a mail.
pub fn sender_addresses() -> Expr {
    col("from_address").json_pluck("address")
}

/// The Message-IDs a mail lists in `reference_ids`, as text.
pub fn reference_ids() -> Expr {
    call(Func::JsonTexts, [col("reference_ids")])
}

/// Whether a mail is on the received side of its owner's IMAP UID space:
/// a received mail, or a sent one addressed to its owner, which holds a UID
/// there (`uid_inbox`). Unqualified columns, as an index filter names them.
pub fn on_received_side() -> Expr {
    col("sent").eq(false).or(col("uid_inbox").gt(0))
}

/// The UID a mail holds on the received side: `uid_domain` for a received
/// mail, `uid_inbox` for a sent one.
pub fn inbox_uid() -> Expr {
    when(col("sent"), col("uid_inbox"), col("uid_domain"))
}

/// Mails without threading headers: the ones a subject match applies to.
pub fn headerless() -> Expr {
    col("in_reply_to").is_null().and(col("reference_ids").is_null())
}

/// The mails the account statements count: neither expunged nor drafts,
/// and not spam, or (`spam_only`) received spam. Unqualified columns, as an
/// index filter names them.
pub fn counted_for_accounts(spam_only: bool) -> Expr {
    let kept = col("expunged").eq(false).and(col("draft").eq(false));
    if spam_only {
        kept.and(col("is_spam").eq(true)).and(col("sent").eq(false))
    } else {
        kept.and(col("is_spam").eq(false))
    }
}

/// A summary index of the account statement over the mails `filter` keeps,
/// under each distinct address of `addresses`: one entry per user and
/// address, read as the columns `user_id`, `address`, `count`, `unread`,
/// `saved_count` and `latest`. The database keeps it in the transaction of
/// every write to `mails`, so a read gives what the grouped statement over
/// the rows would, without reading them.
///
/// A group's keys are held to the size of an index key: beside the user's
/// id, three counts and a maximum, an address of up to 972 bytes. Every
/// address is stored fitted to 960 (`fit_address`). Mail stored while the
/// limit was 1,800 may hold a longer one. Over 972 bytes it fails the
/// summary's creation: `migrate` then stops with the database's error,
/// naming the summary, and the start fails until that address is fitted.
/// From 961 to 972 bytes it is counted whole, but a read by address fits
/// it first, so its account opens empty.
fn account_summary(name: &str, addresses: Expr, filter: Expr) -> IndexDef {
    IndexDef::new(name).on(["user_id"]).on_each(addresses).filter(filter).summary(
        ["user_id", "address"],
        [
            ("count", count()),
            ("unread", count().filter(col("read").eq(false))),
            ("saved_count", count().filter(col("saved").eq(true))),
            ("latest", max(col("date"))),
        ],
    )
}

/// A summary index of non-expunged mails on one IMAP domain side, grouped by
/// `(user_id, is_spam, draft)` (at most four entries per user): answers
/// `count_messages` and `get_first_unseen_uid` for `INBOX`, `Drafts`, `Junk`
/// and unified `Sent Messages` without scanning rows.
fn imap_domain_summary(name: &str, uid: Expr, filter: Expr) -> IndexDef {
    IndexDef::new(name).on(["user_id", "is_spam", "draft"]).filter(col("expunged").eq(false).and(filter)).summary(
        ["user_id", "is_spam", "draft"],
        [
            ("total", count()),
            ("unread", count().filter(col("read").eq(false))),
            ("first_unseen_uid", min(uid).filter(col("read").eq(false))),
        ],
    )
}

fn mails() -> TableDef {
    let mut table = TableDef::new("mails")
        .column(uuid_key("mail_id"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("message_id"))
        .column(text("subject").default(""))
        .column(created("date"))
        .column(text("html").default(""))
        .column(text("text").default(""));
    for header in ["from", "to", "cc", "bcc", "reply_to"] {
        table = table
            .column(optional(&format!("{header}_address"), Type::Json))
            .column(optional(&format!("{header}_text"), Type::Text));
    }
    for name in ["envelope_from", "envelope_to", "attachments"] {
        table = table.column(optional(name, Type::Json));
    }
    for flag in ["read", "saved", "sent", "deleted", "draft", "answered", "expunged"] {
        table = table.column(ColumnDef::new(flag, Type::Bool).default(false));
    }
    table
        .column(optional("insight", Type::Json))
        .column(ColumnDef::new("uid_domain", Type::Int).default(0))
        .column(ColumnDef::new("modseq", Type::Int).default(1))
        .column(ColumnDef::new("spam_score", Type::Int).default(0))
        .column(optional("spam_reasons", Type::Json))
        .column(ColumnDef::new("is_spam", Type::Bool).default(false))
        .column(optional("rfc822_size", Type::Int))
        .column(optional("text_line_count", Type::Int))
        .column(optional("html_line_count", Type::Int))
        .column(optional("in_reply_to", Type::Text))
        .column(optional("reference_ids", Type::Json))
        .column(created("ingested"))
        .column(stamped("updated"))
        .column(text("thread_subject_key"))
        // The UID a sent mail addressed to its owner holds in INBOX, from the
        // received side's domain counter; 0 for every other mail.
        .column(ColumnDef::new("uid_inbox", Type::Int).default(0))
        .primary_key(["mail_id"])
        .unique(INDEX_MAILS_USER_MESSAGE, ["user_id", "message_id"])
        .index(IndexDef::new(INDEX_MAILS_USER_SENT_UID).on(["user_id", "sent", "uid_domain"]))
        .index(IndexDef::new(INDEX_MAILS_USER_SENT_MODSEQ).on(["user_id", "sent", "modseq"]))
        .index(
            IndexDef::new(INDEX_MAILS_USER_INBOX_UID).on(["user_id"]).on_expr(inbox_uid()).filter(on_received_side()),
        )
        .index(IndexDef::new(INDEX_MAILS_USER_INBOX_MODSEQ).on(["user_id", "modseq"]).filter(on_received_side()))
        .index(IndexDef::new(INDEX_MAILS_USER_DATE).on(["user_id"]).on_desc("date").on_desc("mail_id"))
        .index(IndexDef::new(INDEX_MAILS_USER_UPDATED).on(["user_id", "updated"]))
        .index(
            IndexDef::new(INDEX_MAILS_USER_IN_REPLY_TO)
                .on(["user_id", "in_reply_to"])
                .filter(col("in_reply_to").is_not_null()),
        )
        .index(
            IndexDef::new(INDEX_MAILS_RECIPIENT)
                .on(["user_id"])
                .on_each(recipient_addresses())
                .on_desc("date")
                .on_desc("mail_id"),
        )
        .index(
            IndexDef::new(INDEX_MAILS_SENDER).on(["user_id"]).on_each(sender_addresses()).on_desc("date").on_desc("mail_id"),
        )
        .index(IndexDef::new(INDEX_MAILS_REFERENCE).on(["user_id"]).on_each(reference_ids()))
        .index(account_summary(INDEX_MAILS_RECEIVED_ACCOUNTS, recipient_addresses(), counted_for_accounts(false)))
        .index(account_summary(INDEX_MAILS_SENT_ACCOUNTS, sender_addresses(), counted_for_accounts(false)))
        .index(account_summary(INDEX_MAILS_SPAM_ACCOUNTS, recipient_addresses(), counted_for_accounts(true)))
        .index(imap_domain_summary(INDEX_MAILS_INBOX_SUMMARY, inbox_uid(), on_received_side()))
        .index(imap_domain_summary(INDEX_MAILS_SENT_SUMMARY, col("uid_domain"), col("sent").eq(true)))
        .index(
            IndexDef::new(INDEX_MAILS_THREAD_SUBJECT)
                .on(["user_id", "thread_subject_key"])
                .on_desc("date")
                .filter(headerless()),
        )
        // One unweighted document of the four columns, a missing header
        // counting as no words, as the Postgres search vector was.
        .index(IndexDef::new(INDEX_MAILS_SEARCH).on(["user_id"]).full_text(
            TextConfig::English,
            [
                (col("subject"), 1.0),
                (col("text"), 1.0),
                (col("from_text").or_else(""), 1.0),
                (col("to_text").or_else(""), 1.0),
            ],
        ))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn push_subscriptions() -> TableDef {
    TableDef::new("push_subscriptions")
        .column(uuid_key("push_subscription_id"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("endpoint"))
        .column(text("keys_p256dh"))
        .column(text("keys_auth"))
        .column(optional("last_notified", Type::Timestamp))
        .column(stamped("updated"))
        .primary_key(["push_subscription_id"])
        .index(IndexDef::new(INDEX_PUSH_SUBSCRIPTIONS_USER).on(["user_id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn spam_allowlist() -> TableDef {
    TableDef::new("spam_allowlist")
        .column(uuid_key("allowlist_id"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("pattern"))
        .column(created("created_at"))
        .primary_key(["allowlist_id"])
        .unique(INDEX_SPAM_ALLOWLIST_USER_PATTERN, ["user_id", "pattern"])
        .index(IndexDef::new(INDEX_SPAM_ALLOWLIST_USER_LOWER).on(["user_id"]).on_expr(col("pattern").lower()))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn spam_training() -> TableDef {
    TableDef::new("spam_training")
        .column(uuid_key("training_id"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("word"))
        .column(ColumnDef::new("spam_count", Type::Int).default(0))
        .column(ColumnDef::new("ham_count", Type::Int).default(0))
        .primary_key(["training_id"])
        .unique(INDEX_SPAM_TRAINING_USER_WORD, ["user_id", "word"])
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn mail_uid_counters() -> TableDef {
    // No foreign key: counter rows outlive their user.
    TableDef::new("mail_uid_counters")
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("uid_kind"))
        .column(text("uid_scope"))
        .column(ColumnDef::new("sent", Type::Bool))
        .column(ColumnDef::new("last_uid", Type::Int))
        .primary_key(["user_id", "uid_kind", "uid_scope", "sent"])
}

fn mail_mailbox_uid() -> TableDef {
    TableDef::new("mail_mailbox_uid")
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("mailbox"))
        .column(ColumnDef::new("mail_id", Type::Uuid))
        .column(ColumnDef::new("uid", Type::Int))
        .primary_key(["user_id", "mailbox", "mail_id"])
        .unique(INDEX_MAIL_MAILBOX_UID_BOX_UID, ["user_id", "mailbox", "uid"])
        .index(IndexDef::new(INDEX_MAIL_MAILBOX_UID_MAIL).on(["mail_id"]))
        .foreign_key(["mail_id"], "mails", OnDelete::Cascade)
}

fn mailgun_events() -> TableDef {
    // Written once per event and never read back: no index beyond its key.
    TableDef::new("mailgun_events")
        .column(text("event_id"))
        .column(text("event"))
        .column(optional("message_id", Type::Text))
        .column(optional("recipient", Type::Text))
        .column(optional("severity", Type::Text))
        .column(optional("reason", Type::Text))
        .column(ColumnDef::new("occurred_at", Type::Timestamp))
        .column(created("received_at"))
        .column(ColumnDef::new("raw", Type::Json))
        .column(created("updated"))
        .primary_key(["event_id"])
}

fn domains() -> TableDef {
    TableDef::new("domains")
        .column(uuid_key("domain_id"))
        .column(text("name"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(optional("verified_at", Type::Timestamp))
        .column(created("created_at"))
        // How mail from it goes out: `smtp`, or none for Mailgun.
        .column(optional("sends_via", Type::Text))
        // A verified domain keeps the record that proved it in DNS: the
        // token it holds, when it was last looked for, and since when it has
        // been missing. NULL for a domain this server or its operator
        // assigned, which has no record.
        .column(optional("token", Type::Text))
        .column(optional("record_checked_at", Type::Timestamp))
        .column(optional("record_missing_since", Type::Timestamp))
        .primary_key(["domain_id"])
        .unique(INDEX_DOMAINS_NAME, ["name"])
        .index(IndexDef::new(INDEX_DOMAINS_USER).on(["user_id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn domain_claims() -> TableDef {
    TableDef::new("domain_claims")
        .column(uuid_key("claim_id"))
        .column(text("name"))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("token"))
        .column(created("created_at"))
        .primary_key(["claim_id"])
        .unique(INDEX_DOMAIN_CLAIMS_NAME_USER, ["name", "user_id"])
        .index(IndexDef::new(INDEX_DOMAIN_CLAIMS_USER).on(["user_id"]))
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

fn domain_roles() -> TableDef {
    TableDef::new("domain_roles")
        .column(ColumnDef::new("domain_id", Type::Uuid))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("role"))
        .column(created("created_at"))
        .primary_key(["domain_id", "user_id"])
        .index(IndexDef::new(INDEX_DOMAIN_ROLES_USER).on(["user_id"]))
        .foreign_key(["domain_id"], "domains", OnDelete::Cascade)
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
        .check("domain_roles_role_check", col("role").in_list(hoie_database_client::list([val("viewer")])))
}

fn former_domains() -> TableDef {
    TableDef::new("former_domains")
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(text("name"))
        .column(created("created_at"))
        .primary_key(["user_id", "name"])
        .foreign_key(["user_id"], "users", OnDelete::Cascade)
}

/// Every table, parents before the tables that point at them.
pub fn definitions() -> Vec<TableDef> {
    [
        users(),
        sessions(),
        mailboxes(),
        mails(),
        push_subscriptions(),
        spam_allowlist(),
        spam_training(),
        mail_uid_counters(),
        mail_mailbox_uid(),
        mailgun_events(),
        domains(),
        domain_claims(),
        domain_roles(),
        former_domains(),
    ]
    .into_iter()
    .map(with_length_checks)
    .collect()
}

static TABLES: LazyLock<Vec<TableSchema>> =
    LazyLock::new(|| definitions().into_iter().map(|def| TableSchema { def }).collect());

/// Every declared table.
pub fn tables() -> &'static [TableSchema] {
    &TABLES
}

/// The declared table of this name. Table names are literals in the code,
/// so an unknown one is a bug, and panics.
pub fn table(name: &str) -> &'static TableSchema {
    tables()
        .iter()
        .find(|table| table.def.name == name)
        .unwrap_or_else(|| panic!("no table {name} in the declared schema"))
}

/// A declared table, and values typed by its columns.
///
/// ```ignore
/// let mails = schema::table("mails");
/// let query = Query::table("mails")
///     .filter(mails.eq("user_id", user_id))
///     .filter(mails.in_list("mail_id", &mail_ids));
/// let insert = mails.insert(&[("user_id", user_id.into()), ("subject", subject.into())]);
/// ```
#[derive(Debug)]
pub struct TableSchema {
    def: TableDef,
}

impl TableSchema {
    pub fn name(&self) -> &str {
        &self.def.name
    }

    pub fn def(&self) -> &TableDef {
        &self.def
    }

    /// The column names, in declaration order (`SELECT *`'s order).
    pub fn columns(&self) -> Vec<&str> {
        self.def.columns.iter().map(|column| column.name.as_str()).collect()
    }

    pub fn has_column(&self, column: &str) -> bool {
        self.def.column_index(column).is_some()
    }

    pub fn primary_key(&self) -> &[String] {
        &self.def.primary_key
    }

    pub fn column_type(&self, column: &str) -> Option<&Type> {
        self.def.columns.iter().find(|def| def.name == column).map(|def| &def.ty)
    }

    /// `param` as `column` holds it ([`Param::typed`]); as it is for a
    /// column the table does not declare.
    pub fn value(&self, column: &str, param: impl Into<Param>) -> Value {
        let param = param.into();
        match self.column_type(column) {
            Some(ty) => param.typed(ty),
            None => param.into_value(),
        }
    }

    /// [`value`](Self::value) as an expression.
    pub fn val(&self, column: &str, param: impl Into<Param>) -> Expr {
        val(self.value(column, param))
    }

    /// `column = param`. A NULL matches nothing, as `= NULL` did.
    pub fn eq(&self, column: &str, param: impl Into<Param>) -> Expr {
        col(column).eq(self.val(column, param))
    }

    /// `column IN (params…)`, each typed by the column.
    pub fn in_list<P: Into<Param>>(&self, column: &str, params: impl IntoIterator<Item = P>) -> Expr {
        let items: Vec<Value> = params.into_iter().map(|param| self.value(column, param)).collect();
        col(column).in_list(val(Value::List(items)))
    }

    /// A primary key's values, typed by its columns, for `key([..])`.
    pub fn key<P: Into<Param>>(&self, params: impl IntoIterator<Item = P>) -> Vec<Value> {
        self.def.primary_key.iter().zip(params).map(|(column, param)| self.value(column, param)).collect()
    }

    /// An insert of one row, each value typed by its column.
    pub fn insert(&self, data: &[(&str, Param)]) -> Insert {
        data.iter().fold(Insert::into(&self.def.name), |insert, (column, param)| {
            insert.set(column, self.val(column, param.clone()))
        })
    }

    /// `update` setting each column to its value, typed by the column.
    pub fn assign(&self, update: Update, data: &[(&str, Param)]) -> Update {
        data.iter().fold(update, |update, (column, param)| update.set(column, self.val(column, param.clone())))
    }
}

/// `thread_subject_key` for a subject: the hex MD5 of its normalized form
/// (reply and forward markers dropped, whitespace collapsed, lower-cased),
/// short enough for an index key whatever the subject's length.
pub fn thread_subject_key(subject: &str) -> String {
    let normalized = crate::mails::threading::normalize_subject(subject);
    hex::encode(Md5::digest(normalized.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_has_a_primary_key_and_its_postgres_columns() {
        for table in tables() {
            assert!(!table.primary_key().is_empty(), "{}", table.name());
        }
        assert_eq!(
            tables().iter().map(TableSchema::name).collect::<Vec<_>>(),
            [
                "users",
                "sessions",
                "mailboxes",
                "mails",
                "push_subscriptions",
                "spam_allowlist",
                "spam_training",
                "mail_uid_counters",
                "mail_mailbox_uid",
                "mailgun_events",
                "domains",
                "domain_claims",
                "domain_roles",
                "former_domains",
            ]
        );
        let mails = table("mails");
        assert_eq!(mails.columns().len(), 42);
        assert!(mails.has_column("ingested"));
        assert!(!mails.has_column("search_vector"));
        assert_eq!(mails.column_type("modseq"), Some(&Type::Int));
        assert_eq!(mails.columns().first(), Some(&"mail_id"));
    }

    #[test]
    fn every_length_limit_is_a_check_on_a_text_column() {
        for &(name, column, max) in LENGTH_LIMITS {
            let table = table(name);
            assert_eq!(table.column_type(column), Some(&Type::Text), "{name}.{column}");
            assert!(table.def().checks.iter().any(|check| check.name == length_check_name(name, column)));
            assert_eq!(length_limit(&format!("{name}_{column}_length")).map(|limit| limit.max), Some(max));
        }
        assert_eq!(length_limit("domain_roles_role_check"), None);
    }

    #[test]
    fn values_are_typed_by_their_column() {
        let users = table("users");
        let id = "22222222-2222-4222-8222-222222222222";
        assert!(matches!(users.value("user_id", id), Value::Uuid(_)));
        assert_eq!(users.value("password_version", "3"), Value::Int(3));
        assert_eq!(users.value("no_such_column", "3"), Value::Text("3".into()));
        assert_eq!(users.key([id]).len(), 1);
    }

    #[test]
    fn the_subject_key_ignores_reply_markers_case_and_spacing() {
        assert_eq!(thread_subject_key("Re: Quarterly  Invoices"), thread_subject_key("quarterly invoices"));
        assert_ne!(thread_subject_key("Quarterly invoices"), thread_subject_key("Monthly invoices"));
        assert_eq!(thread_subject_key(&"x".repeat(10_000)).len(), 32);
    }

    /// The index shapes the repositories read by, against a real database.
    #[test]
    fn the_indexes_find_what_they_are_for() {
        use hoie_database_client::{Bound, Func, KeyRange, Query};
        use serde_json::json;

        use crate::postgres::pool::{pool, test_database, Executor};

        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = pool()
                .first(table("users").insert(&[("username", "indexes".into())]).returning(["user_id"]))
                .await
                .unwrap()
                .unwrap()
                .text("user_id");
            let mails = table("mails");
            let mail = |n: u32, subject: &str| {
                mails.insert(&[
                    ("user_id", user.as_str().into()),
                    ("message_id", format!("<{n}@indexes.test>").into()),
                    ("subject", subject.into()),
                    ("thread_subject_key", thread_subject_key(subject).into()),
                ])
            };
            pool()
                .insert(
                    mail(1, "Invoice overdue")
                        .set("text", "Your invoices are overdue, please pay")
                        .set("from_address", mails.val("from_address", Param::json(&json!([{ "address": "ann@x.test" }]))))
                        .set("from_text", "Ann <ann@x.test>")
                        .set("to_address", mails.val("to_address", Param::json(&json!([{ "address": "bob@x.test" }]))))
                        .set("reference_ids", mails.val("reference_ids", Param::json(&json!(["<r1@x>", "<r2@x>"])))),
                )
                .await
                .unwrap();
            pool().insert(mail(2, "Re: Lunch")).await.unwrap();
            let user_id = mails.value("user_id", user.as_str());
            let found = |index: &str, key: &str| {
                pool().rows(Query::table("mails").index(index, KeyRange::eq([val(user_id.clone()), val(key)])).columns(["message_id"]))
            };
            let ids = |rows: Vec<crate::postgres::Row>| rows.iter().map(|row| row.text("message_id")).collect::<Vec<_>>();
            assert_eq!(ids(found(INDEX_MAILS_RECIPIENT, "bob@x.test").await.unwrap()), ["<1@indexes.test>"]);
            assert_eq!(ids(found(INDEX_MAILS_SENDER, "ann@x.test").await.unwrap()), ["<1@indexes.test>"]);
            assert_eq!(ids(found(INDEX_MAILS_REFERENCE, "<r2@x>").await.unwrap()), ["<1@indexes.test>"]);
            let lunch = thread_subject_key("lunch");
            assert_eq!(ids(found(INDEX_MAILS_THREAD_SUBJECT, &lunch).await.unwrap()), ["<2@indexes.test>"]);
            // A mail with threading headers is not in the subject index.
            assert!(found(INDEX_MAILS_THREAD_SUBJECT, &thread_subject_key("invoice overdue")).await.unwrap().is_empty());

            let words = "invoice x.test";
            let hits = pool()
                .rows(
                    Query::table("mails")
                        .search(INDEX_MAILS_SEARCH, [val(user_id.clone())], words)
                        .select("message_id", col("message_id"))
                        .select("headline", call(Func::Headline, [col("text"), val(words), val("english"), val("<em>"), val("</em>"), val(50), val(10)])),
                )
                .await
                .unwrap();
            assert_eq!(ids(hits.clone()), ["<1@indexes.test>"]);
            assert_eq!(hits[0].text("headline"), "Your <em>invoices</em> are overdue, please pay");

            // The received side holds received mail by `uid_domain` and sent
            // mail addressed to its owner by `uid_inbox`, in one UID order.
            for (n, sent, uid_domain, uid_inbox, modseq) in
                [(3, false, 7, 0, 30), (4, true, 7, 5, 31), (5, true, 8, 0, 32), (6, false, 9, 0, 29)]
            {
                pool()
                    .insert(
                        mail(n, "")
                            .set("sent", sent)
                            .set("uid_domain", uid_domain)
                            .set("uid_inbox", uid_inbox)
                            .set("modseq", mails.val("modseq", modseq)),
                    )
                    .await
                    .unwrap();
            }
            let inbox = |index: &str, low: i64| {
                pool().rows(
                    Query::table("mails")
                        .index(
                            index,
                            KeyRange::within([val(user_id.clone())], Bound::included([val(low)]), Bound::Unbounded),
                        )
                        .columns(["message_id"]),
                )
            };
            // Mails 1 and 2 hold UID 0 and mod-sequence 1, the defaults.
            assert_eq!(
                ids(inbox(INDEX_MAILS_USER_INBOX_UID, 1).await.unwrap()),
                ["<4@indexes.test>", "<3@indexes.test>", "<6@indexes.test>"]
            );
            assert_eq!(
                ids(inbox(INDEX_MAILS_USER_INBOX_MODSEQ, 2).await.unwrap()),
                ["<6@indexes.test>", "<3@indexes.test>", "<4@indexes.test>"]
            );
        })
    }
}
