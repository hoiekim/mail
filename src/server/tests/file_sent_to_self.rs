//! The one-off repair `examples/file_sent_to_self.rs` against a real
//! database: which mail it files into INBOX and the account box, under
//! which UIDs, what a dry run leaves, that a second run files nothing, and
//! that a mail app's own copy in Sent is left where the app put it.
//!
//! These run when `TEST_DATABASE_URL` names the database server's
//! administrator, and report themselves skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test file_sent_to_self
//! ```
//!
//! A database named `mail_file_sent_<pid>_<random>` is created with the
//! server's schema and dropped when the test process exits. The repair
//! reads every user, so the tests take turns.

mod common;

#[allow(dead_code)]
#[path = "../examples/file_sent_to_self.rs"]
mod repair;

use std::future::Future;
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::runtime::Runtime;

use common::database::{TestDatabase, SKIPPED};
use mail_server::imap::handler::serve_connection;
use mail_server::imap::util::{account_to_box, account_to_sent_box, SENT_MESSAGES_FOLDER};
use mail_server::database::repositories::mails::imap::{expunge_mails_by_uid, get_all_uids};
use mail_server::database::repositories::mails::inbox_filing::{own_recipient, reserve_inbox_filing};
use mail_server::database::repositories::mails::pivot_decisions::STARRED_MAILBOX;
use mail_server::database::repositories::mails::{
    file_sent_mail, get_account_uid_next, get_domain_uid_next, get_mail_by_message_id, get_uid_next, save_mail,
    sync_mailbox_pivot, write_mailbox_uid, InboxFiling, SaveMailInput, SavedMail, UidScope, INBOX_VIEW,
};
use mail_server::database::schema::{self, INDEX_MAILS_USER_SENT_UID};
use mail_server::database::{pool, Executor};
use mail_server::proxy_protocol::Peer;
use mail_server::verify_password::hash_password;
use repair::{
    file_owner_mail, file_sent_to_self, outgoing_message_id, stored_by_a_send, stored_recipients, unfiled_sent_mail,
    went_out_through_an_earlier_provider, Repair,
};

/// One runtime for every test: the process-wide pool keeps connections that
/// belong to the runtime they were opened on.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("a runtime")
});

/// The repair reads every user's mail: one test at a time.
static TURN: Mutex<()> = Mutex::new(());

/// The database the tests run on, set up once; `None` when they are not enabled.
fn database() -> Option<&'static str> {
    static DATABASE: OnceLock<Option<String>> = OnceLock::new();
    DATABASE
        .get_or_init(|| {
            RUNTIME.block_on(async {
                let database = TestDatabase::create("mail_file_sent").await?;
                database.drop_at_exit();
                database.install();
                std::env::set_var("LOG_LEVEL", "error");
                common::database::migrate().await;
                Some(database.name)
            })
        })
        .as_deref()
}

/// Runs a test against the database, in its turn, or reports it skipped.
fn with_database<F: Future<Output = ()>>(test: impl FnOnce() -> F) {
    if database().is_none() {
        eprintln!("{SKIPPED}");
        return;
    }
    let _turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    RUNTIME.block_on(test());
}

/// A new user owning `domain`.
async fn new_owner(domain: &str) -> String {
    new_owner_named(domain, None).await.0
}

/// The password of the owners that sign in over IMAP.
const PASSWORD: &str = "correct horse";

/// A new user owning `domain`, and their username. With a `password`, they
/// can sign in over IMAP.
async fn new_owner_named(domain: &str, password: Option<&str>) -> (String, String) {
    let username = format!("file-sent-{}", uuid::Uuid::new_v4());
    let email = format!("{username}@mail.test");
    let mut data = vec![("username", username.as_str().into())];
    let digest = match password {
        Some(password) => Some(hash_password(password).await),
        None => None,
    };
    if let Some(digest) = &digest {
        data.extend([("password", digest.as_str().into()), ("email", email.as_str().into())]);
    }
    let user = pool()
        .first(schema::table("users").insert(&data).returning(["user_id"]))
        .await
        .expect("the user is created")
        .expect("the new row")
        .text("user_id");
    let insert = schema::table("domains").insert(&[("name", domain.into()), ("user_id", user.as_str().into())]);
    pool().insert(insert).await.expect("the domain is created");
    (user, username)
}

fn party(address: &str) -> Value {
    json!([{ "address": address }])
}

/// A mail delivered to `to`, saved as the SMTP lane saves it.
async fn receive(user_id: &str, message_id: &str, to: &str) -> SavedMail {
    deliver(user_id, message_id, to, false).await
}

/// A mail delivered to `to`, which the spam filter put in Junk when `junk`.
async fn deliver(user_id: &str, message_id: &str, to: &str, junk: bool) -> SavedMail {
    let input = SaveMailInput {
        user_id: user_id.to_string(),
        message_id: message_id.to_string(),
        subject: Some(format!("received {message_id}")),
        from_address: Some(party("someone@outside.test")),
        to_address: Some(party(to)),
        envelope_from: Some(party("someone@outside.test")),
        envelope_to: Some(party(to)),
        is_spam: junk,
        uid_domain: Some(get_domain_uid_next(user_id, false).await.unwrap()),
        uid_mailbox: Some(get_account_uid_next(user_id, to, false).await.unwrap()),
        mailbox: Some(account_to_box(to)),
        domain_mailbox: Some(INBOX_VIEW.to_string()),
        ..Default::default()
    };
    save_mail(&input).await.unwrap().unwrap()
}

/// A mail `from` sent to `to` and Bcc `bcc`, saved as a send saves it. With
/// `file`, filed into INBOX as a send files it now; without, as a send
/// stored it before it filed any.
async fn send(user_id: &str, message_id: &str, from: &str, to: &str, bcc: Option<&str>, file: bool) -> SavedMail {
    let owned = mail_server::domains::owned_domain_names(user_id).await.unwrap();
    let inbox_filing = match own_recipient([Some(to), bcc].into_iter().flatten(), &owned).filter(|_| file) {
        Some(address) => Some(reserve_inbox_filing(user_id, &address).await.unwrap()),
        None => None,
    };
    let input = SaveMailInput {
        user_id: user_id.to_string(),
        message_id: message_id.to_string(),
        subject: Some(format!("sent {message_id}")),
        from_address: Some(party(from)),
        to_address: Some(party(to)),
        bcc_address: bcc.map(party),
        envelope_from: Some(party(from)),
        envelope_to: Some(party(to)),
        read: true,
        sent: true,
        uid_domain: Some(get_domain_uid_next(user_id, true).await.unwrap()),
        uid_mailbox: Some(get_account_uid_next(user_id, from, true).await.unwrap()),
        mailbox: Some(account_to_sent_box(from)),
        domain_mailbox: Some(INBOX_VIEW.to_string()),
        inbox_filing,
        ..Default::default()
    };
    save_mail(&input).await.unwrap().unwrap()
}

/// Historical double-wrapped Message-ID written before sends stored unwrapped ids.
fn sent_copy_message_id(id: &str, domain: &str) -> String {
    format!("<{id}@{domain}>")
}

/// The id a send stores its copy under for a mail Mailgun took as `local`.
fn sent_id(local: &str, domain: &str) -> String {
    sent_copy_message_id(&format!("<{local}@mailgun.test>"), domain)
}

/// The `uid_inbox` of a stored mail.
async fn uid_inbox(user_id: &str, message_id: &str) -> i64 {
    get_mail_by_message_id(user_id, message_id).await.unwrap().expect("the mail is stored").uid_inbox
}

fn repaired(filed: usize, returned: usize) -> Repair {
    Repair { filed, returned, ..Repair::default() }
}

/// A mail app signed in over IMAP, on an in-memory connection.
struct MailApp {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    tag: u32,
}

impl MailApp {
    async fn signed_in(username: &str) -> MailApp {
        let (server, client) = tokio::io::duplex(1 << 20);
        tokio::spawn(serve_connection(Box::new(server), Peer { address: "198.51.100.9".into(), port: 50_000 }, false));
        let (read, writer) = tokio::io::split(client);
        let mut app = MailApp { reader: BufReader::new(read), writer, tag: 0 };
        let mut greeting = String::new();
        app.reader.read_line(&mut greeting).await.unwrap();
        app.ok(format!("LOGIN {username} \"{PASSWORD}\"").as_bytes()).await;
        app
    }

    /// Sends `command` and reads every line up to its tagged answer, which
    /// is OK.
    async fn ok(&mut self, command: &[u8]) -> Vec<String> {
        self.tag += 1;
        let tag = format!("T{} ", self.tag);
        self.writer.write_all(&[tag.as_bytes(), command, b"\r\n"].concat()).await.unwrap();
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let read = tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                .await
                .expect("the server answers")
                .unwrap();
            assert!(read > 0, "the connection closed after {lines:?}");
            let done = line.starts_with(&tag);
            lines.push(line);
            if done {
                break;
            }
        }
        assert!(lines.last().unwrap().starts_with(&format!("{tag}OK")), "{lines:?}");
        lines
    }

    /// APPENDs a mail `from` itself to `mailbox`, as a mail app keeps its
    /// copy of a mail it sent.
    async fn append_sent_copy(&mut self, mailbox: &str, from: &str, message_id: &str) {
        let message = format!(
            "From: {from}\r\nTo: {from}\r\nSubject: kept {message_id}\r\nMessage-ID: {message_id}\r\n\
             Date: Mon, 21 Sep 2026 10:00:00 +0000\r\n\r\nthe app's copy\r\n"
        );
        let mut command = format!("APPEND \"{mailbox}\" (\\Seen) {{{}+}}\r\n", message.len()).into_bytes();
        command.extend_from_slice(message.as_bytes());
        self.ok(&command).await;
    }
}

#[test]
fn files_the_mail_sent_to_oneself_oldest_first_once() {
    with_database(|| async {
        let user = new_owner("oldest.test").await;
        let me = "me@oldest.test";
        let hello = "hello@oldest.test";
        let returned_id = sent_copy_message_id("<returned@mailgun.test>", "oldest.test");
        send(&user, &sent_id("o1", "oldest.test"), me, hello, None, false).await;
        send(&user, &sent_id("o2", "oldest.test"), me, "you@outside.test", None, false).await;
        send(&user, &returned_id, me, hello, None, false).await;
        // The copy Mailgun brought back of the last, stored on its own.
        let returned = receive(&user, "<returned@mailgun.test>", hello).await.uid_domain.unwrap();
        send(&user, &sent_id("o3", "oldest.test"), me, "you@outside.test", Some("Hello@Oldest.TEST"), false).await;
        // Sent since sends file: filed already, and kept as it is.
        let filed_at_send = send(&user, &sent_id("o4", "oldest.test"), me, hello, None, true).await;
        let o4 = uid_inbox(&user, &sent_id("o4", "oldest.test")).await;
        assert!(o4 > returned);
        let inbox_next = get_uid_next(&user, &UidScope::Domain { sent: false }).await.unwrap();
        let box_next = get_uid_next(&user, &UidScope::Account { account: hello.into(), sent: false }).await.unwrap();

        // A dry run counts and writes nothing.
        assert_eq!(file_owner_mail(&user, true).await.unwrap(), repaired(2, 1));
        assert_eq!(uid_inbox(&user, &sent_id("o1", "oldest.test")).await, 0);
        assert_eq!(get_uid_next(&user, &UidScope::Domain { sent: false }).await.unwrap(), inbox_next);

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(2, 1));
        let o1 = uid_inbox(&user, &sent_id("o1", "oldest.test")).await;
        let o3 = uid_inbox(&user, &sent_id("o3", "oldest.test")).await;
        // Oldest first, above every UID INBOX has shown.
        assert_eq!((o1, o3), (inbox_next, inbox_next + 1));
        assert_eq!(uid_inbox(&user, &sent_id("o2", "oldest.test")).await, 0);
        assert_eq!(uid_inbox(&user, &returned_id).await, 0);
        assert_eq!(get_all_uids(&user, None, false, None).await, vec![returned, o4, o1, o3]);
        // The account box of the address each was sent to, Bcc included,
        // above every UID it has shown.
        let in_box = get_all_uids(&user, Some(&account_to_box(hello)), false, None).await;
        assert_eq!(in_box.len(), 4);
        assert_eq!(in_box[2..], [box_next, box_next + 1]);
        // Still in Sent, under the UIDs it had there.
        assert_eq!(get_all_uids(&user, None, true, None).await.len(), 5);
        assert!(get_all_uids(&user, None, true, None).await.contains(&filed_at_send.uid_domain.unwrap()));

        // Run again, it files nothing.
        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(0, 1));
        assert_eq!(get_all_uids(&user, None, false, None).await, vec![returned, o4, o1, o3]);
    })
}

#[test]
fn a_starred_mail_shows_in_starred_under_a_fresh_uid_once_filed() {
    with_database(|| async {
        let user = new_owner("starred.test").await;
        let me = "me@starred.test";
        let note = send(&user, &sent_id("note", "starred.test"), me, me, None, false).await;
        // Starred while it was in Sent alone: a pivot Starred did not show.
        sync_mailbox_pivot(&user, STARRED_MAILBOX, &note.id, true).await.unwrap();
        let received = receive(&user, "<in@starred.test>", me).await;
        sync_mailbox_pivot(&user, STARRED_MAILBOX, &received.id, true).await.unwrap();
        let starred = || get_all_uids(&user, Some(STARRED_MAILBOX), false, None);
        let shown = starred().await;
        assert_eq!(shown.len(), 1);
        let next = get_uid_next(&user, &UidScope::Mailbox { mailbox: STARRED_MAILBOX.into() }).await.unwrap();
        assert!(next > shown[0]);

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(1, 0));
        assert_eq!(starred().await, vec![shown[0], next]);
    })
}

#[test]
fn a_run_files_every_owner_and_passes_over_the_rest() {
    with_database(|| async {
        let first = new_owner("first.test").await;
        let second = new_owner("second.test").await;
        send(&first, &sent_id("f1", "first.test"), "me@first.test", "me@first.test", None, false).await;
        // To another owner's address: not the sender's own.
        send(&first, &sent_id("f2", "first.test"), "me@first.test", "me@second.test", None, false).await;
        send(&second, &sent_id("s1", "second.test"), "me@second.test", "me@second.test", None, false).await;
        // Every other test leaves nothing of its own unfiled but mail a run
        // passes over: a mail app's copy, one whose returned copy is stored,
        // or one sent through the earlier provider.
        let dry = file_sent_to_self(true).await.unwrap();
        assert_eq!((dry.filed, dry.failed_owners.len()), (2, 0));
        assert_eq!(uid_inbox(&first, &sent_id("f1", "first.test")).await, 0);

        let run = file_sent_to_self(false).await.unwrap();
        assert_eq!(run, Repair { returned: dry.returned, earlier: dry.earlier, ..repaired(2, 0) });
        assert!(uid_inbox(&first, &sent_id("f1", "first.test")).await > 0);
        assert_eq!(uid_inbox(&first, &sent_id("f2", "first.test")).await, 0);
        assert!(uid_inbox(&second, &sent_id("s1", "second.test")).await > 0);
        assert_eq!(file_sent_to_self(false).await.unwrap().filed, 0);
    })
}

/// An owner whose mail could not be filed is named, and the other owners'
/// mail is filed all the same. The failed filing leaves nothing behind, and
/// the next run files the mail under UIDs of its own.
#[test]
fn an_owner_whose_mail_could_not_be_filed_is_named_and_the_next_run_files_it() {
    with_database(|| async {
        let stuck = new_owner("stuck.test").await;
        let fine = new_owner("fine.test").await;
        let stuck_id = sent_id("k1", "stuck.test");
        send(&stuck, &stuck_id, "me@stuck.test", "me@stuck.test", None, false).await;
        send(&fine, &sent_id("n1", "fine.test"), "me@fine.test", "me@fine.test", None, false).await;
        // Another mail already holds the INBOX UID the filing will reserve.
        let outgoing = send(&stuck, "<out@stuck.test>", "me@stuck.test", "you@outside.test", None, false).await;
        let taken = get_uid_next(&stuck, &UidScope::Domain { sent: false }).await.unwrap();
        write_mailbox_uid(&stuck, INBOX_VIEW, &outgoing.id, taken).await.unwrap();

        let run = file_sent_to_self(false).await.unwrap();
        assert_eq!((run.filed, run.failed_owners.clone()), (1, vec![stuck.clone()]));
        assert!(uid_inbox(&fine, &sent_id("n1", "fine.test")).await > 0);
        assert_eq!(uid_inbox(&stuck, &stuck_id).await, 0);
        let me = account_to_box("me@stuck.test");
        assert_eq!(get_all_uids(&stuck, Some(&me), false, None).await, Vec::<i64>::new());

        let again = file_sent_to_self(false).await.unwrap();
        assert_eq!((again.filed, again.failed_owners.len()), (1, 0));
        let filed = uid_inbox(&stuck, &stuck_id).await;
        assert!(filed > taken, "{filed} after {taken}");
        assert_eq!(get_all_uids(&stuck, Some(&me), false, None).await.len(), 1);
    })
}

#[test]
fn the_recipients_of_a_stored_mail_are_to_then_cc_then_bcc() {
    let to = json!([{ "address": "a@x.test", "name": "A" }, { "name": "no address" }]);
    let cc = json!({ "address": "not-a-list@x.test" });
    let bcc = json!([{ "address": "c@x.test" }]);
    assert_eq!(stored_recipients([Some(&to), Some(&cc), Some(&bcc)]), ["a@x.test", "c@x.test"]);
    assert!(stored_recipients([None, None, None]).is_empty());
    // A send before 2026-03-30 stored each list as one entry holding the
    // whole string: split, trimmed and lower-cased, as a send splits it.
    let joined = json!([{ "address": "a@x.test, B@X.test,, " }]);
    assert_eq!(stored_recipients([Some(&joined), None, Some(&bcc)]), ["a@x.test", "b@x.test", "c@x.test"]);
}

#[test]
fn a_recipient_list_stored_whole_is_split_as_a_send_splits_it() {
    with_database(|| async {
        let user = new_owner("joined.test").await;
        let me = "me@joined.test";
        let account_box = account_to_box(me);
        let in_box = || get_all_uids(&user, Some(&account_box), false, None);
        receive(&user, "<earlier@outside.test>", me).await;
        // Sent before sends split the list: one entry holding it whole.
        send(&user, &sent_id("j1", "joined.test"), me, "you@outside.test, me@joined.test", None, false).await;
        send(&user, &sent_id("j2", "joined.test"), me, "me@joined.test, you@outside.test", None, false).await;
        send(&user, &sent_id("j3", "joined.test"), me, "Me@Joined.test, hello@joined.test", None, false).await;

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(3, 0));
        for id in [&sent_id("j1", "joined.test"), &sent_id("j2", "joined.test"), &sent_id("j3", "joined.test")] {
            assert!(uid_inbox(&user, id).await > 0, "{id}");
        }
        // Each in the box of the owner's own address, under that box's own
        // sequence, and none in a box named after another recipient.
        assert!(get_all_uids(&user, Some(&account_to_box("you@outside.test")), false, None).await.is_empty());
        let filed = in_box().await;
        assert_eq!(filed.len(), 4);
        // A delivery to the address after the run takes the next UID there.
        let next = receive(&user, "<later@outside.test>", me).await.uid_mailbox.unwrap();
        assert!(next > *filed.last().unwrap());
        assert_eq!(in_box().await, [filed, vec![next]].concat());
    })
}

#[test]
fn a_mail_sent_through_the_earlier_provider_is_passed_over() {
    with_database(|| async {
        let user = new_owner("earlier.test").await;
        let me = "me@earlier.test";
        // Sent through the provider before Mailgun, under the bare id it
        // gave, to another address of one's own: it came back as a mail of
        // its own, under a Message-ID the stored id doesn't name.
        let earlier = "<9Xa6kB0wQZ2mYc1Mxf1Z1A@earlier.test>";
        send(&user, earlier, me, "hello@earlier.test", None, false).await;
        let came_back = receive(&user, "<9Xa6kB0wQZ2mYc1Mxf1Z1A.provider@outbound.test>", "hello@earlier.test").await;
        // Sent to one's own addresses alone since those stay on the server:
        // stored under a UUID, nothing came back.
        let stayed = "<0b7c8f1e-3c2a-4e1b-9f6d-2a5b8c9d0e1f@earlier.test>";
        send(&user, stayed, me, me, None, false).await;

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), Repair { earlier: 1, ..repaired(1, 0) });
        assert_eq!(uid_inbox(&user, earlier).await, 0);
        let stayed_uid = uid_inbox(&user, stayed).await;
        assert_eq!(get_all_uids(&user, None, false, None).await, [came_back.uid_domain.unwrap(), stayed_uid]);
    })
}

#[test]
fn a_sent_copy_tells_how_it_went_out_by_the_id_it_wraps() {
    // Mailgun: a bracketed Message-ID, wrapped.
    assert!(!went_out_through_an_earlier_provider(&sent_copy_message_id("<a.b@mailgun.test>", "alice.example")));
    // No provider's id: a UUID of its own.
    assert!(!went_out_through_an_earlier_provider("<0B7C8F1E-3C2A-4E1B-9F6D-2A5B8C9D0E1F@alice.example>"));
    // The earlier provider: its bare id, which may hold `-` and `_`.
    assert!(went_out_through_an_earlier_provider("<9Xa6kB0wQZ2mYc1Mxf1Z1A@alice.example>"));
    assert!(went_out_through_an_earlier_provider("<9Xa6kB0w-Z2mYc1Mxf1Z_A@alice.example>"));
    // Not a send's wrapped id at all.
    assert!(!went_out_through_an_earlier_provider("app-id@alice.example"));
    assert!(!went_out_through_an_earlier_provider("<@alice.example>"));
}

#[test]
fn a_sent_copy_went_out_under_the_id_it_wraps() {
    let stored = sent_copy_message_id("<20261210.abc@alice.example>", "alice.example");
    assert_eq!(outgoing_message_id(&stored), Some("<20261210.abc@alice.example>"));
    // A copy under an id of its own went out through no Mailgun send.
    assert_eq!(outgoing_message_id("<0b7c8f1e-uuid@alice.example>"), None);
    assert_eq!(outgoing_message_id("<<>@alice.example>"), None);
    assert_eq!(outgoing_message_id("no-brackets@alice.example"), None);
}

#[test]
fn the_unfiled_sent_mail_is_read_off_the_sent_uid_index_oldest_first() {
    let query = unfiled_sent_mail("11111111-1111-4111-8111-111111111111");
    match &query.access {
        hoie_database_client::Access::Index { index, reverse, .. } => {
            assert_eq!((index.as_str(), *reverse), (INDEX_MAILS_USER_SENT_UID, false));
        }
        other => panic!("an unexpected way in: {other:?}"),
    }
}

#[test]
fn an_expunged_mail_stays_unfiled() {
    with_database(|| async {
        let user = new_owner("gone.test").await;
        let me = "me@gone.test";
        let gone = send(&user, &sent_id("gone", "gone.test"), me, me, None, false).await;
        send(&user, &sent_id("kept", "gone.test"), me, me, None, false).await;
        let sent_uid = gone.uid_domain.unwrap();
        assert_eq!(expunge_mails_by_uid(&user, None, true, &[sent_uid], None).await.unwrap(), [sent_uid]);

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(1, 0));
        assert_eq!(uid_inbox(&user, &sent_id("gone", "gone.test")).await, 0);
        assert!(uid_inbox(&user, &sent_id("kept", "gone.test")).await > 0);
    })
}

#[test]
fn a_mail_apps_own_copy_in_sent_is_left_where_the_app_put_it() {
    with_database(|| async {
        let (user, username) = new_owner_named("app.test", Some(PASSWORD)).await;
        let me = "me@app.test";
        // A send's copy from before sends filed, and one since, filed then.
        send(&user, &sent_copy_message_id("<before@mailgun.test>", "app.test"), me, me, None, false).await;
        send(&user, &sent_copy_message_id("<after@mailgun.test>", "app.test"), me, me, None, true).await;
        let filed = uid_inbox(&user, &sent_copy_message_id("<after@mailgun.test>", "app.test")).await;
        // The copies a mail app kept of them in Sent, and a mail from outside
        // the user moved there from INBOX.
        let mut app = MailApp::signed_in(&username).await;
        app.append_sent_copy(SENT_MESSAGES_FOLDER, me, "<before.app@app.test>").await;
        app.append_sent_copy(&account_to_sent_box(me), me, "<after.app@app.test>").await;
        let moved = receive(&user, "<moved@outside.test>", me).await.uid_domain.unwrap();
        app.ok(b"SELECT INBOX").await;
        app.ok(format!("UID MOVE {moved} \"{SENT_MESSAGES_FOLDER}\"").as_bytes()).await;
        assert_eq!(get_all_uids(&user, None, false, None).await, [filed]);
        // Each is a sent row addressed to the user, filed nowhere on the
        // received side; only the send's copy was stored by a send.
        let rows = pool().rows(unfiled_sent_mail(&user)).await.unwrap();
        assert_eq!(rows.len(), 4, "{rows:?}");
        let owned = mail_server::domains::owned_domain_names(&user).await.unwrap();
        let by_a_send: Vec<String> = rows
            .iter()
            .inspect(|row| {
                let lists = [row.opt_json("to_address"), row.opt_json("cc_address"), row.opt_json("bcc_address")];
                assert!(own_recipient(stored_recipients(lists), &owned).is_some(), "{row:?}");
            })
            .filter(|row| stored_by_a_send(&row.text("message_id"), row.opt_json("envelope_from")))
            .map(|row| row.text("message_id"))
            .collect();
        assert_eq!(by_a_send, [sent_copy_message_id("<before@mailgun.test>", "app.test")]);

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(1, 0));
        let before = uid_inbox(&user, &sent_copy_message_id("<before@mailgun.test>", "app.test")).await;
        assert_eq!(get_all_uids(&user, None, false, None).await, [filed, before]);
        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(0, 0));
    })
}

#[test]
fn a_send_is_told_from_a_mail_apps_copy_by_its_wrapped_id_and_envelope_sender() {
    let me = json!([{ "address": "me@alice.example", "name": "Me" }]);
    let outside = json!([{ "address": "someone@outside.test" }]);
    let both = json!([{ "address": "me@alice.example" }, { "address": "me@alice.example" }]);
    // A send's copy: Mailgun's id, or an id of its own, wrapped on the sender's domain.
    assert!(stored_by_a_send("<<20261210.abc@mailgun.test>@alice.example>", Some(&me)));
    assert!(stored_by_a_send("<0b7c8f1e-uuid@Alice.Example>", Some(&me)));
    // APPEND: a bare id and no envelope sender.
    assert!(!stored_by_a_send("app-id@alice.example", None));
    assert!(!stored_by_a_send("<app-id@alice.example>", None));
    // COPY or MOVE: a bare derived id, the source's envelope sender.
    assert!(!stored_by_a_send("0123456789abcdef.copy@server", Some(&outside)));
    // A received mail's id wraps its own sender's domain, not the user's.
    assert!(!stored_by_a_send("<in@outside.test>", Some(&me)));
    assert!(!stored_by_a_send("<@alice.example>", Some(&me)));
    assert!(!stored_by_a_send("<x@alice.example>", Some(&both)));
    assert!(!stored_by_a_send("<x@alice.example>", Some(&json!({ "address": "me@alice.example" }))));
}

#[test]
fn a_returned_copy_in_junk_or_stored_as_sent_leaves_the_mail_to_file() {
    with_database(|| async {
        let user = new_owner("junk.test").await;
        let me = "me@junk.test";
        let junked = sent_copy_message_id("<junked@mailgun.test>", "junk.test");
        send(&user, &junked, me, me, None, false).await;
        // The copy Mailgun brought back, which the spam filter put in Junk:
        // INBOX never showed it.
        deliver(&user, "<junked@mailgun.test>", me, true).await;
        let resent = sent_copy_message_id("<resent@mailgun.test>", "junk.test");
        send(&user, &resent, me, me, None, false).await;
        // A sent row under the id that mail went out with is no copy that came back.
        send(&user, "<resent@mailgun.test>", "me@mailgun.test", "you@outside.test", None, false).await;

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(2, 0));
        assert!(uid_inbox(&user, &junked).await > 0);
        assert!(uid_inbox(&user, &resent).await > 0);
    })
}

#[test]
fn a_filing_files_a_sent_row_once_with_its_mapping_rows_or_not_at_all() {
    with_database(|| async {
        let user = new_owner("once.test").await;
        let me = "me@once.test";
        let note = send(&user, &sent_id("note", "once.test"), me, me, None, false).await;
        sync_mailbox_pivot(&user, STARRED_MAILBOX, &note.id, true).await.unwrap();
        let received = receive(&user, "<in@once.test>", me).await;
        sync_mailbox_pivot(&user, STARRED_MAILBOX, &received.id, true).await.unwrap();
        let account_box = account_to_box(me);
        let starred = || get_all_uids(&user, Some(STARRED_MAILBOX), false, None);
        let in_box = || get_all_uids(&user, Some(&account_box), false, None);
        let (shown_starred, shown_box) = (starred().await, in_box().await);
        assert_eq!((shown_starred.len(), shown_box.len()), (1, 1));

        // The account box's UID is taken: nothing of the filing stays.
        let taken = InboxFiling { uid_mailbox: received.uid_mailbox, ..reserve_inbox_filing(&user, me).await.unwrap() };
        assert!(file_sent_mail(&user, &note.id, &taken).await.is_err());
        assert_eq!(uid_inbox(&user, &sent_id("note", "once.test")).await, 0);
        assert_eq!((starred().await, in_box().await), (shown_starred.clone(), shown_box.clone()));

        // A received mail, or a filing under no UID, is not filed, and its
        // pivots are left as they are.
        let filing = reserve_inbox_filing(&user, me).await.unwrap();
        assert!(file_sent_mail(&user, &received.id, &filing).await.is_err());
        assert!(file_sent_mail(&user, &note.id, &InboxFiling { uid: 0, ..filing.clone() }).await.is_err());
        assert_eq!(uid_inbox(&user, &sent_id("note", "once.test")).await, 0);
        assert_eq!(starred().await, shown_starred);

        let uid = file_sent_mail(&user, &note.id, &filing).await.unwrap().expect("this call files it");
        assert_eq!(uid, filing.uid);
        let filed_starred = starred().await;
        assert_eq!((filed_starred.len(), filed_starred[0]), (2, shown_starred[0]));
        assert_eq!(in_box().await, [shown_box[0], filing.uid_mailbox.unwrap()]);

        // Filed again, as a second run beside the first would: it keeps the
        // UIDs it has, in every box.
        let again = reserve_inbox_filing(&user, "other@once.test").await.unwrap();
        assert_eq!(file_sent_mail(&user, &note.id, &again).await.unwrap(), None);
        assert_eq!(uid_inbox(&user, &sent_id("note", "once.test")).await, uid);
        assert_eq!(starred().await, filed_starred);
        assert!(get_all_uids(&user, Some(&account_to_box("other@once.test")), false, None).await.is_empty());
    })
}

#[test]
fn a_run_says_what_it_filed_and_passed_over() {
    assert_eq!(
        Repair { earlier: 2, ..repaired(3, 1) }.summary(false),
        "filed 3 mail(s) sent to oneself into INBOX; passed over 1 whose returned copy is a mail of its own \
         and 2 sent through the provider before Mailgun"
    );
    assert_eq!(
        repaired(3, 0).summary(true),
        "would file 3 mail(s) sent to oneself into INBOX; passed over 0 whose returned copy is a mail of its own \
         and 0 sent through the provider before Mailgun"
    );
}
