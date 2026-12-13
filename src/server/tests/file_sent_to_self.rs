//! The one-off repair `examples/file_sent_to_self.rs` against a real
//! database: which mail it files into INBOX and the account box, under
//! which UIDs, what a dry run leaves, and that a second run files nothing.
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

use serde_json::{json, Value};
use tokio::runtime::Runtime;

use common::database::{TestDatabase, SKIPPED};
use mail_server::imap::util::{account_to_box, account_to_sent_box};
use mail_server::postgres::repositories::mails::imap::get_all_uids;
use mail_server::postgres::repositories::mails::inbox_filing::{own_recipient, reserve_inbox_filing, sent_copy_message_id};
use mail_server::postgres::repositories::mails::pivot_decisions::STARRED_MAILBOX;
use mail_server::postgres::repositories::mails::{
    get_account_uid_next, get_domain_uid_next, get_mail_by_message_id, get_uid_next, save_mail, sync_mailbox_pivot,
    SaveMailInput, SavedMail, UidScope, INBOX_VIEW,
};
use mail_server::postgres::schema::{self, INDEX_MAILS_USER_SENT_UID};
use mail_server::postgres::{pool, Executor};
use repair::{file_owner_mail, file_sent_to_self, outgoing_message_id, stored_recipients, unfiled_sent_mail, Repair};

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
    let username = format!("file-sent-{}", uuid::Uuid::new_v4());
    let user = pool()
        .first(schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]))
        .await
        .expect("the user is created")
        .expect("the new row")
        .text("user_id");
    let insert = schema::table("domains").insert(&[("name", domain.into()), ("user_id", user.as_str().into())]);
    pool().insert(insert).await.expect("the domain is created");
    user
}

fn party(address: &str) -> Value {
    json!([{ "address": address }])
}

/// A mail delivered to `to`, saved as the SMTP lane saves it.
async fn receive(user_id: &str, message_id: &str, to: &str) -> SavedMail {
    let input = SaveMailInput {
        user_id: user_id.to_string(),
        message_id: message_id.to_string(),
        subject: Some(format!("received {message_id}")),
        from_address: Some(party("someone@outside.test")),
        to_address: Some(party(to)),
        envelope_to: Some(party(to)),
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

/// The `uid_inbox` of a stored mail.
async fn uid_inbox(user_id: &str, message_id: &str) -> i64 {
    get_mail_by_message_id(user_id, message_id).await.unwrap().expect("the mail is stored").uid_inbox
}

fn repaired(filed: usize, returned: usize) -> Repair {
    Repair { filed, returned, failed_owners: vec![] }
}

#[test]
fn files_the_mail_sent_to_oneself_oldest_first_once() {
    with_database(|| async {
        let user = new_owner("oldest.test").await;
        let me = "me@oldest.test";
        let hello = "hello@oldest.test";
        let returned_id = sent_copy_message_id("<returned@mailgun.test>", "oldest.test");
        send(&user, "<o1@oldest.test>", me, hello, None, false).await;
        send(&user, "<o2@oldest.test>", me, "you@outside.test", None, false).await;
        send(&user, &returned_id, me, hello, None, false).await;
        // The copy Mailgun brought back of the last, stored on its own.
        let returned = receive(&user, "<returned@mailgun.test>", hello).await.uid_domain.unwrap();
        send(&user, "<o3@oldest.test>", me, "you@outside.test", Some("Hello@Oldest.TEST"), false).await;
        // Sent since sends file: filed already, and kept as it is.
        let filed_at_send = send(&user, "<o4@oldest.test>", me, hello, None, true).await;
        let o4 = uid_inbox(&user, "<o4@oldest.test>").await;
        assert!(o4 > returned);
        let inbox_next = get_uid_next(&user, &UidScope::Domain { sent: false }).await.unwrap();
        let box_next = get_uid_next(&user, &UidScope::Account { account: hello.into(), sent: false }).await.unwrap();

        // A dry run counts and writes nothing.
        assert_eq!(file_owner_mail(&user, true).await.unwrap(), repaired(2, 1));
        assert_eq!(uid_inbox(&user, "<o1@oldest.test>").await, 0);
        assert_eq!(get_uid_next(&user, &UidScope::Domain { sent: false }).await.unwrap(), inbox_next);

        assert_eq!(file_owner_mail(&user, false).await.unwrap(), repaired(2, 1));
        let o1 = uid_inbox(&user, "<o1@oldest.test>").await;
        let o3 = uid_inbox(&user, "<o3@oldest.test>").await;
        // Oldest first, above every UID INBOX has shown.
        assert_eq!((o1, o3), (inbox_next, inbox_next + 1));
        assert_eq!(uid_inbox(&user, "<o2@oldest.test>").await, 0);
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
        let note = send(&user, "<note@starred.test>", me, me, None, false).await;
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
        send(&first, "<f1@first.test>", "me@first.test", "me@first.test", None, false).await;
        // To another owner's address: not the sender's own.
        send(&first, "<f2@first.test>", "me@first.test", "me@second.test", None, false).await;
        send(&second, "<s1@second.test>", "me@second.test", "me@second.test", None, false).await;
        // Every other test leaves nothing of its own unfiled but a mail whose
        // returned copy is stored, which a run passes over.
        let dry = file_sent_to_self(true).await.unwrap();
        assert_eq!((dry.filed, dry.failed_owners.len()), (2, 0));
        assert_eq!(uid_inbox(&first, "<f1@first.test>").await, 0);

        let run = file_sent_to_self(false).await.unwrap();
        assert_eq!(run, Repair { returned: dry.returned, ..repaired(2, 0) });
        assert!(uid_inbox(&first, "<f1@first.test>").await > 0);
        assert_eq!(uid_inbox(&first, "<f2@first.test>").await, 0);
        assert!(uid_inbox(&second, "<s1@second.test>").await > 0);
        assert_eq!(file_sent_to_self(false).await.unwrap().filed, 0);
    })
}

#[test]
fn the_recipients_of_a_stored_mail_are_to_then_cc_then_bcc() {
    let to = json!([{ "address": "a@x.test", "name": "A" }, { "name": "no address" }]);
    let cc = json!({ "address": "not-a-list@x.test" });
    let bcc = json!([{ "address": "c@x.test" }]);
    assert_eq!(stored_recipients([Some(&to), Some(&cc), Some(&bcc)]), ["a@x.test", "c@x.test"]);
    assert!(stored_recipients([None, None, None]).is_empty());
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
    let filter = format!("{:?}", query.filter);
    for column in ["expunged", "uid_inbox"] {
        assert!(filter.contains(column), "{column}: {filter}");
    }
}

#[test]
fn a_run_says_what_it_filed_and_passed_over() {
    assert_eq!(
        repaired(3, 1).summary(false),
        "filed 3 mail(s) sent to oneself into INBOX; passed over 1 whose returned copy is a mail of its own"
    );
    assert_eq!(
        repaired(3, 0).summary(true),
        "would file 3 mail(s) sent to oneself into INBOX; passed over 0 whose returned copy is a mail of its own"
    );
}
