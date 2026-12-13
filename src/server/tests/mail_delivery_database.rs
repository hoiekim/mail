//! Storing mail against a real database: a parsed message handed to
//! `save_mail_handler` with its envelope, the way the SMTP server delivers,
//! and the sender's copy written by `save_mail`. What each leaves behind is
//! what `e2e/smtp/delivery.e2e.ts` pins for the server.
//!
//! Runs when `TEST_DATABASE_URL` names the database server's administrator,
//! and reports itself skipped otherwise:
//!
//! ```bash
//! TEST_DATABASE_URL='database://:admin@127.0.0.1:5454' cargo test --manifest-path src/server/Cargo.toml --test mail_delivery_database
//! ```
//!
//! The database `mail_delivery_<pid>_<random>` is created with the server's
//! schema and dropped at the end.

mod common;

use std::panic::{resume_unwind, AssertUnwindSafe};

use futures_util::FutureExt;
use hoie_database_client::{col, KeyRange, Query};
use serde_json::{json, Value};

use common::database::{TestDatabase, SKIPPED};
use mail_server::imap::util::{account_to_box, account_to_sent_box};
use mail_server::mails::receive::{
    incoming_mail_from_parsed, save_mail, save_mail_handler, IncomingMail, IncomingMailAddressValue, Mail,
    MailAddress, MailAddressValue, MailUid, SaveMailHandlerOptions,
};
use mail_server::mails::thread::{get_thread, own_addresses_of};
use mail_server::mime::parser::{parse_message, ParseOptions};
use mail_server::models::SignedUser;
use mail_server::postgres::repositories::mails::core::{fit_address, fit_message_id};
use mail_server::postgres::schema::{self, INDEX_MAILS_USER_DATE, INDEX_MAIL_MAILBOX_UID_BOX_UID, INDEX_MAIL_MAILBOX_UID_MAIL};
use mail_server::postgres::{pool, Executor, Row};

async fn rows(query: Query) -> Vec<Row> {
    pool().rows(query).await.expect("the query runs")
}

async fn new_user(username: &str) -> String {
    let insert = schema::table("users").insert(&[("username", username.into()), ("password", "not-a-digest".into())]);
    pool().first(insert.returning(["user_id"])).await.expect("the user is stored").expect("a row").text("user_id")
}

async fn parse(message: &str, attachment_dir: &std::path::Path) -> IncomingMail {
    let options = ParseOptions { attachment_dir: attachment_dir.to_path_buf() };
    let parsed = parse_message(message.as_bytes(), &options).await.expect("the message parses");
    incoming_mail_from_parsed(&parsed)
}

fn envelope(mail: &mut IncomingMail, from: Option<&str>, to: &[&str]) {
    mail.envelope_from = from.map(|address| vec![IncomingMailAddressValue::address(address)]);
    mail.envelope_to = Some(to.iter().map(|address| IncomingMailAddressValue::address(*address)).collect());
}

async fn mails_of(user_id: &str) -> Vec<Row> {
    let mails = schema::table("mails");
    rows(
        Query::table("mails")
            .index(INDEX_MAILS_USER_DATE, KeyRange::eq([mails.val("user_id", user_id)]))
            .order_by(col("date").asc())
            .order_by(col("message_id").asc()),
    )
    .await
}

async fn mail_row(mail_id: &str) -> Row {
    let mails = schema::table("mails");
    rows(Query::table("mails").key(mails.key([mail_id]))).await.remove(0)
}

async fn mailboxes_of(user_id: &str, mail_id: &str) -> Vec<String> {
    let mappings = schema::table("mail_mailbox_uid");
    rows(
        Query::table("mail_mailbox_uid")
            .index(INDEX_MAIL_MAILBOX_UID_MAIL, KeyRange::eq([mappings.val("mail_id", mail_id)]))
            .filter(mappings.eq("user_id", user_id))
            .order_by(col("mailbox").asc())
            .columns(["mailbox"]),
    )
    .await
    .iter()
    .map(|row| row.text("mailbox"))
    .collect()
}

fn signed(user_id: &str, username: &str) -> SignedUser {
    SignedUser {
        id: user_id.to_string(),
        email: String::new(),
        username: username.to_string(),
        token: None,
        expiry: None,
        password_version: None,
    }
}

/// The `mail_id`s of a conversation, oldest first.
async fn thread_of(user_id: &str, mail_id: &str) -> Vec<String> {
    let own = own_addresses_of(&["bob.mail.test"]);
    let thread = get_thread(&signed(user_id, "bob"), mail_id, &own).await.expect("the thread is read");
    thread.iter().map(|header| header["id"].as_str().unwrap_or_default().to_string()).collect()
}

async fn scenario(attachment_dir: &std::path::Path) {
    let bob = new_user("bob").await;
    let alice = new_user("alice").await;
    let options = SaveMailHandlerOptions { remote_address: Some("127.0.0.1".into()) };

    // A text-only message to two local users, a foreign address and a
    // local address nobody owns.
    let message = "From: Sender <Sender@Remote.Example>\r\nTo: Bob <BOB@bob.mail.test>\r\nSubject: Hello\r\nMessage-ID: <m1@remote.example>\r\nDate: Tue, 03 Feb 2026 04:05:06 +0000\r\n\r\nHi there\r\n";
    let mut mail = parse(message, attachment_dir).await;
    let recipients = ["BOB@bob.mail.test", "alice@alice.mail.test", "x@remote.example", "nobody@ghost.mail.test"];
    envelope(&mut mail, Some("sender@remote.example"), &recipients);
    assert_eq!(save_mail_handler(&mail, &options).await.expect("the delivery is stored"), 2);

    let stored = mails_of(&bob).await;
    assert_eq!(stored.len(), 1);
    let row = &stored[0];
    assert_eq!(row.text("message_id"), "<m1@remote.example>");
    assert_eq!(row.text("subject"), "Hello");
    assert_eq!(row.text("text"), "Hi there\n");
    // A text-only message keeps its text as the HTML.
    assert_eq!(row.text("html"), "Hi there\n");
    assert_eq!(row.text("date"), "2026-02-03T04:05:06.000Z");
    assert!(!row.bool("read") && !row.bool("sent") && !row.bool("is_spam"));
    assert_eq!(row.get("attachments"), &json!([]));
    assert_eq!(row.get("spam_reasons"), &json!([]));
    assert_eq!(row.get("from_address"), &json!([{ "name": "Sender", "address": "sender@remote.example" }]));
    // The text is the parser's rendering of the header.
    assert_eq!(row.text("from_text"), "\"Sender\" <Sender@Remote.Example>");
    assert_eq!(row.get("to_address"), &json!([{ "name": "Bob", "address": "bob@bob.mail.test" }]));
    assert_eq!(row.get("envelope_from"), &json!([{ "address": "sender@remote.example" }]));
    // The whole envelope, foreign and unknown recipients included, lower-cased.
    let expected_envelope: Vec<Value> =
        recipients.iter().map(|address| json!({ "address": address.to_lowercase() })).collect();
    assert_eq!(row.get("envelope_to"), &Value::Array(expected_envelope));
    assert_eq!(row.get("reference_ids"), &Value::Null);
    let bob_mail = row.text("mail_id");
    assert_eq!(mailboxes_of(&bob, &bob_mail).await, vec!["INBOX".to_string(), account_to_box("bob@bob.mail.test")]);

    // Every copy is filed under the first envelope recipient's account.
    let alice_rows = mails_of(&alice).await;
    assert_eq!(alice_rows.len(), 1);
    let alice_mail = alice_rows[0].text("mail_id");
    assert_eq!(mailboxes_of(&alice, &alice_mail).await, vec!["INBOX".to_string(), account_to_box("bob@bob.mail.test")]);

    // The same Message-ID again keeps the first row and merges the envelope.
    let mut again = parse(message, attachment_dir).await;
    envelope(&mut again, Some("sender@remote.example"), &["other@bob.mail.test"]);
    assert_eq!(save_mail_handler(&again, &options).await.expect("the repeat is stored"), 1);
    let stored = mails_of(&bob).await;
    assert_eq!(stored.len(), 1);
    let merged: Vec<&str> =
        stored[0].get("envelope_to").as_array().unwrap().iter().map(|e| e["address"].as_str().unwrap()).collect();
    assert!(merged.contains(&"other@bob.mail.test") && merged.contains(&"bob@bob.mail.test"));

    // No Message-ID, no Date, an attachment, a reply.
    let before = mail_server::js::now_ms();
    let message = "From: a@remote.example\r\nTo: bob@bob.mail.test\r\nSubject: Re: Hello\r\nIn-Reply-To: <m1@remote.example>\r\nReferences: <root@remote.example> <m1@remote.example>\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=XX\r\n\r\n--XX\r\nContent-Type: text/html\r\n\r\n<p>See <b>attached</b></p>\r\n--XX\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"notes.txt\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8=\r\n--XX--\r\n";
    let mut mail = parse(message, attachment_dir).await;
    envelope(&mut mail, None, &["bob@bob.mail.test"]);
    assert_eq!(save_mail_handler(&mail, &options).await.expect("the delivery is stored"), 1);
    let stored = mails_of(&bob).await;
    let row = stored.iter().find(|row| row.text("subject") == "Re: Hello").expect("the reply is stored");
    let message_id = row.text("message_id");
    assert_eq!(message_id.len(), 8);
    assert!(message_id.bytes().all(|b| b.is_ascii_hexdigit()));
    let dated = mail_server::js::date_parse(&row.text("date")).unwrap();
    assert!(dated >= before - 1000 && dated <= mail_server::js::now_ms() + 1000);
    assert_eq!(row.get("envelope_from"), &Value::Null);
    assert_eq!(row.text("in_reply_to"), "<m1@remote.example>");
    assert_eq!(row.get("reference_ids"), &json!(["<root@remote.example>", "<m1@remote.example>"]));
    assert_eq!(row.text("html"), "<p>See <b>attached</b></p>");
    let attachments = row.get("attachments").as_array().expect("a list").clone();
    assert_eq!(attachments.len(), 1);
    assert_eq!(attachments[0]["filename"], json!("notes.txt"));
    assert_eq!(attachments[0]["contentType"], json!("text/plain"));
    assert_eq!(attachments[0]["size"], json!(5));
    let id = attachments[0]["content"]["data"].as_str().unwrap();
    assert_eq!(std::fs::read(format!("./attachments/{id}")).expect("the file is stored"), b"hello");

    // No local recipient, or none with an account: nothing is stored.
    let mut nowhere = parse("Subject: x\r\n\r\nx\r\n", attachment_dir).await;
    envelope(&mut nowhere, Some("a@remote.example"), &["x@remote.example"]);
    assert_eq!(save_mail_handler(&nowhere, &options).await.unwrap(), 0);
    envelope(&mut nowhere, Some("a@remote.example"), &["x@ghost.mail.test"]);
    assert_eq!(save_mail_handler(&nowhere, &options).await.unwrap(), 0);

    hostile_mail_is_stored_and_threads(&bob, attachment_dir).await;
    one_local_part_on_two_domains_files_into_one_box(&bob, attachment_dir).await;

    // The sender's copy of a sent mail lands in its Sent account.
    let sender = MailAddressValue::new("box@bob.mail.test", Some(json!("Box")));
    let sent = Mail {
        message_id: "<s1@bob.mail.test>".into(),
        subject: "Out".into(),
        html: "<p>out</p>".into(),
        text: "out".into(),
        date: mail_server::js::now_iso(),
        from: Some(MailAddress { value: vec![sender.clone()], text: "Box <box@bob.mail.test>".into() }),
        to: Some(MailAddress { value: vec![MailAddressValue::new("x@remote.example", None)], text: "x@remote.example".into() }),
        envelope_from: Some(vec![sender]),
        envelope_to: vec![MailAddressValue::new("x@remote.example", None)],
        read: true,
        sent: true,
        uid: MailUid { domain: 1, account: 1 },
        ..Default::default()
    };
    let saved = save_mail(&sent, Some(&bob), None).await.expect("the copy is stored").expect("a row");
    assert_eq!(mailboxes_of(&bob, &saved.id).await, vec![account_to_sent_box("box@bob.mail.test")]);
    let row = mail_row(&saved.id).await;
    assert!(row.bool("sent") && row.bool("read"));
    assert_eq!(row.get("spam_reasons"), &Value::Null);
    assert_eq!(row.get("from_address"), &json!([{ "name": "Box", "address": "box@bob.mail.test" }]));

    // Without a user nothing is written.
    assert!(save_mail(&sent, None, None).await.unwrap().is_none());
}

/// A mail carrying the longest values the parser lets through where the
/// mail's indexes hold them, against the database's limit on an index key
/// (1,900 bytes):
///
/// - a Message-ID of 512 UTF-16 units (the parser's bound), here 495
///   three-byte characters: 1,502 bytes, which the index holds as it is;
/// - a References entry of 5,000 characters, which the parser drops, as it
///   drops any id past 512 units;
/// - an address of 3,000 characters, which nothing bounds: the writer fits
///   it to the key (`fit_address`).
///
/// It is stored, its repeat merges into it, and a reply naming it threads
/// with it.
async fn hostile_mail_is_stored_and_threads(bob: &str, attachment_dir: &std::path::Path) {
    let options = SaveMailHandlerOptions { remote_address: Some("127.0.0.1".into()) };
    let hostile_id = format!("<{}@remote.example>", "\u{20ac}".repeat(495));
    assert_eq!(hostile_id.encode_utf16().count(), 512);
    let long_reference = format!("<{}@remote.example>", "r".repeat(5000));
    let long_address = format!("{}@remote.example", "a".repeat(3000));
    let message = format!(
        "From: {long_address}\r\nTo: bob@bob.mail.test, {long_address}\r\nSubject: Hostile\r\nMessage-ID: {hostile_id}\r\nReferences: {long_reference}\r\nDate: Wed, 04 Feb 2026 04:05:06 +0000\r\n\r\nLong values\r\n"
    );
    let mut mail = parse(&message, attachment_dir).await;
    envelope(&mut mail, Some(&long_address), &["bob@bob.mail.test"]);
    assert_eq!(save_mail_handler(&mail, &options).await.expect("the hostile mail is stored"), 1);
    let hostile = mails_of(bob).await.into_iter().find(|row| row.text("subject") == "Hostile").expect("the hostile mail");
    assert_eq!(hostile.text("message_id"), hostile_id);
    assert_eq!(fit_message_id(&hostile_id), hostile_id);
    assert_eq!(hostile.get("from_address")[0]["address"], json!(fit_address(&long_address)));
    assert!(hostile.get("to_address").to_string().contains(&fit_address(&long_address)));
    assert_eq!(hostile.get("reference_ids"), &Value::Null);
    // Delivered again, it merges into the row it is.
    let mut again = parse(&message, attachment_dir).await;
    envelope(&mut again, Some(&long_address), &["bob@bob.mail.test"]);
    assert_eq!(save_mail_handler(&again, &options).await.expect("the repeat is stored"), 1);
    let stored = mails_of(bob).await;
    assert_eq!(stored.iter().filter(|row| row.text("subject") == "Hostile").count(), 1);

    let reply = format!(
        "From: bob@bob.mail.test\r\nTo: {long_address}\r\nSubject: Re: Hostile\r\nMessage-ID: <hostile-reply@bob.mail.test>\r\nIn-Reply-To: {hostile_id}\r\nReferences: {long_reference} {hostile_id}\r\nDate: Wed, 04 Feb 2026 05:05:06 +0000\r\n\r\nA reply\r\n"
    );
    let mut reply = parse(&reply, attachment_dir).await;
    envelope(&mut reply, Some("x@remote.example"), &["bob@bob.mail.test"]);
    assert_eq!(save_mail_handler(&reply, &options).await.expect("the reply is stored"), 1);
    let reply = mails_of(bob).await.into_iter().find(|row| row.text("subject") == "Re: Hostile").expect("the reply");
    assert_eq!(reply.text("in_reply_to"), hostile_id);
    assert_eq!(reply.get("reference_ids"), &json!([hostile_id]));

    let both = vec![hostile.text("mail_id"), reply.text("mail_id")];
    assert_eq!(thread_of(bob, &hostile.text("mail_id")).await, both);
    assert_eq!(thread_of(bob, &reply.text("mail_id")).await, both);
}

/// Mail to one local part on two of its owner's domains lands in the one
/// box the local part names, `INBOX/accounts/me`, each under a UID of its
/// own: the second domain's first delivery is not handed the UID the first
/// domain's took.
async fn one_local_part_on_two_domains_files_into_one_box(bob: &str, attachment_dir: &std::path::Path) {
    let insert = schema::table("domains").insert(&[("name", "bob.example.test".into()), ("user_id", bob.into())]);
    pool().insert(insert).await.expect("the second domain is bob's");
    let options = SaveMailHandlerOptions { remote_address: Some("127.0.0.1".into()) };
    for (number, to) in ["me@bob.mail.test", "me@bob.example.test", "me@bob.mail.test"].into_iter().enumerate() {
        let message = format!("From: a@remote.example\r\nTo: {to}\r\nSubject: Me {number}\r\nMessage-ID: <me{number}@remote.example>\r\n\r\nx\r\n");
        let mut mail = parse(&message, attachment_dir).await;
        envelope(&mut mail, Some("a@remote.example"), &[to]);
        assert_eq!(save_mail_handler(&mail, &options).await.expect("the delivery is stored"), 1, "{to}");
    }
    let mappings = schema::table("mail_mailbox_uid");
    let me = account_to_box("me@bob.example.test");
    assert_eq!(me, account_to_box("me@bob.mail.test"));
    let range = KeyRange::eq([mappings.val("user_id", bob), mappings.val("mailbox", me.as_str())]);
    let uids: Vec<i64> = rows(Query::table("mail_mailbox_uid").index(INDEX_MAIL_MAILBOX_UID_BOX_UID, range).columns(["uid"]))
        .await
        .iter()
        .map(|row| row.i64("uid"))
        .collect();
    assert_eq!(uids, vec![1, 2, 3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliveries_and_sent_copies_are_stored_as_pinned() {
    let Some(database) = TestDatabase::create("mail_delivery").await else {
        eprintln!("{SKIPPED}");
        return;
    };
    // The pool and the domain helpers read these on first use.
    database.install();
    std::env::set_var("EMAIL_DOMAIN", "mail.test");
    std::env::set_var("LOG_LEVEL", "error");

    // Attachments are stored under `./attachments`.
    let work_directory = tempfile::tempdir().expect("a temporary directory");
    std::env::set_current_dir(work_directory.path()).expect("the working directory");
    let attachment_dir = work_directory.path().join("incoming");

    let outcome = AssertUnwindSafe(async {
        common::database::migrate().await;
        scenario(&attachment_dir).await
    })
    .catch_unwind()
    .await;

    pool().end();
    database.drop_now().await;
    if let Err(panic) = outcome {
        resume_unwind(panic);
    }
}
