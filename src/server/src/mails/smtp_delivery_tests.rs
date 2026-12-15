use std::sync::{Arc, Mutex, OnceLock};

use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::x509::{X509NameBuilder, X509};
use serde_json::json;
use tokio::net::TcpListener;

use super::*;
use crate::heap_peak::peak_during;
use crate::mails::mailgun::MailgunAttachment;
use crate::tls::{acceptor_for, TlsAcceptor};

/// A server's certificate, made once: the client takes any.
fn acceptor() -> TlsAcceptor {
    static FILES: OnceLock<(tempfile::TempDir, String, String)> = OnceLock::new();
    let (_, cert, key) = FILES.get_or_init(|| {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let mut name = X509NameBuilder::new().unwrap();
        name.append_entry_by_text("CN", "mx.test").unwrap();
        let name = name.build();
        let mut cert = X509::builder().unwrap();
        cert.set_version(2).unwrap();
        cert.set_subject_name(&name).unwrap();
        cert.set_issuer_name(&name).unwrap();
        cert.set_pubkey(&key).unwrap();
        cert.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
        cert.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
        cert.sign(&key, MessageDigest::sha256()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (cert_path, key_path) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
        std::fs::write(&cert_path, cert.build().to_pem().unwrap()).unwrap();
        std::fs::write(&key_path, key.private_key_to_pem_pkcs8().unwrap()).unwrap();
        (dir, cert_path.to_string_lossy().into_owned(), key_path.to_string_lossy().into_owned())
    });
    acceptor_for(cert, key).unwrap()
}

/// How the fake server answers.
#[derive(Clone)]
struct Script {
    greeting: &'static str,
    /// Offers STARTTLS in its EHLO answer.
    offers_tls: bool,
    /// The answer to STARTTLS: `220` starts the handshake.
    starttls: &'static str,
    /// Hangs up instead of the handshake.
    breaks_tls: bool,
    mail_from: &'static str,
    rcpt: fn(&str) -> &'static str,
    data_end: &'static str,
    /// Hangs up once the message is in instead of answering.
    hangs_up_after_data: bool,
}

impl Default for Script {
    fn default() -> Script {
        Script {
            greeting: "220 mx.test ESMTP",
            offers_tls: true,
            starttls: "220 Go ahead",
            breaks_tls: false,
            mail_from: "250 OK",
            rcpt: |_| "250 OK",
            data_end: "250 2.0.0 Queued as 1",
            hangs_up_after_data: false,
        }
    }
}

/// What the fake server saw, per connection.
#[derive(Debug, Default, Clone)]
struct Seen {
    commands: Vec<String>,
    tls: bool,
    data: Option<Vec<u8>>,
}

type Log = Arc<Mutex<Vec<Seen>>>;

/// Starts a fake mail server; its port, and what each connection saw.
async fn fake_server(script: Script) -> (u16, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log: Log = Arc::default();
    let seen = log.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let index = {
                let mut log = seen.lock().unwrap();
                log.push(Seen::default());
                log.len() - 1
            };
            tokio::spawn(serve(Box::new(stream), script.clone(), seen.clone(), index));
        }
    });
    (port, log)
}

async fn serve(stream: Box<dyn Stream>, script: Script, log: Log, index: usize) {
    let mut stream = BufReader::new(stream);
    let note = |update: &dyn Fn(&mut Seen)| update(&mut log.lock().unwrap()[index]);
    let _ = stream.get_mut().write_all(format!("{}\r\n", script.greeting).as_bytes()).await;
    let mut tls = false;
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let command = line.trim_end().to_string();
        note(&|seen| seen.commands.push(command.clone()));
        let verb = command.split([' ', ':']).next().unwrap_or("").to_uppercase();
        let answer: String = match verb.as_str() {
            "EHLO" if script.offers_tls && !tls => "250-mx.test\r\n250-PIPELINING\r\n250-STARTTLS\r\n250 8BITMIME".into(),
            "EHLO" => "250-mx.test\r\n250 8BITMIME".into(),
            "HELO" => "250 mx.test".into(),
            "STARTTLS" => {
                let _ = stream.get_mut().write_all(format!("{}\r\n", script.starttls).as_bytes()).await;
                if !script.starttls.starts_with("220") {
                    continue;
                }
                if script.breaks_tls {
                    return;
                }
                let Ok(secured) = acceptor().accept(stream.into_inner()).await else { return };
                stream = BufReader::new(Box::new(secured));
                tls = true;
                note(&|seen| seen.tls = true);
                continue;
            }
            "MAIL" => script.mail_from.into(),
            "RCPT" => {
                let address = command.split_once('<').and_then(|(_, rest)| rest.strip_suffix('>')).unwrap_or("");
                (script.rcpt)(address).into()
            }
            "DATA" => {
                let _ = stream.get_mut().write_all(b"354 End with <CRLF>.<CRLF>\r\n").await;
                let mut data = Vec::new();
                loop {
                    let mut line = Vec::new();
                    if stream.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    if line == b".\r\n" {
                        break;
                    }
                    // Undoes the dot-stuffing.
                    data.extend_from_slice(if line.starts_with(b".") { &line[1..] } else { &line });
                }
                note(&|seen| seen.data = Some(data.clone()));
                if script.hangs_up_after_data {
                    return;
                }
                script.data_end.into()
            }
            "QUIT" => {
                let _ = stream.get_mut().write_all(b"221 Bye\r\n").await;
                return;
            }
            _ => "502 Command not implemented".into(),
        };
        let _ = stream.get_mut().write_all(format!("{answer}\r\n").as_bytes()).await;
    }
}

fn through(port: u16) -> DirectDelivery {
    DirectDelivery { helo: "out.example.com".into(), relay: Some(Relay { host: "127.0.0.1".into(), port }), dkim: None }
}

fn message() -> MailgunMessage {
    MailgunMessage {
        from: "Ann <ann@example.com>".into(),
        to: vec!["bob@example.org".into()],
        cc: Some("Carol <carol@example.net>".into()),
        bcc: Some("hidden@example.net, BOB@example.org".into()),
        subject: json!("Hello"),
        html: json!("<p>Hi</p>"),
        text: Some("Hi".into()),
        ..Default::default()
    }
}

fn undelivered(error: anyhow::Error) -> Vec<(String, String)> {
    let error = error.downcast::<DirectDeliveryError>().unwrap();
    error.undelivered.into_iter().map(|entry| (entry.address, entry.reason)).collect()
}

fn commands(log: &Log, connection: usize) -> Vec<String> {
    log.lock().unwrap()[connection].commands.clone()
}

#[tokio::test]
async fn mail_goes_over_starttls_to_every_recipient_once() {
    let (port, log) = fake_server(Script::default()).await;
    let response = through(port).deliver("example.com", &message()).await.unwrap();
    assert_eq!(response.status, 250);
    let id = response.id.unwrap().as_str().unwrap().to_string();
    assert!(id.starts_with('<') && id.ends_with("@example.com>"), "{id}");
    assert_eq!(response.message, Some(json!("Delivered over SMTP")));

    let seen = log.lock().unwrap()[0].clone();
    assert!(seen.tls);
    assert_eq!(
        seen.commands,
        [
            "EHLO out.example.com",
            "STARTTLS",
            "EHLO out.example.com",
            "MAIL FROM:<ann@example.com>",
            "RCPT TO:<bob@example.org>",
            "RCPT TO:<carol@example.net>",
            "RCPT TO:<hidden@example.net>",
            "DATA",
            "QUIT",
        ]
    );
    let data = String::from_utf8(seen.data.unwrap()).unwrap();
    assert!(data.contains(&format!("\r\nMessage-ID: {id}\r\n")), "{data}");
    assert!(!data.contains("hidden@example.net"));
    assert!(!data.contains("DKIM-Signature"));
}

#[tokio::test]
async fn a_configured_key_signs_for_the_sending_domain() {
    let (port, log) = fake_server(Script::default()).await;
    let pem = PKey::from_rsa(Rsa::generate(1024).unwrap()).unwrap().private_key_to_pem_pkcs8().unwrap();
    let mut delivery = through(port);
    delivery.dkim = Some(DkimKey::parse("sel", std::str::from_utf8(&pem).unwrap()).unwrap());
    delivery.deliver("example.com", &message()).await.unwrap();
    let data = String::from_utf8(log.lock().unwrap()[0].data.clone().unwrap()).unwrap();
    assert!(data.starts_with("DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.com; s=sel;\r\n t="), "{data}");
}

#[tokio::test]
async fn refused_recipients_are_named_and_the_rest_still_get_the_mail() {
    let script = Script {
        rcpt: |address| if address.starts_with("carol") { "550 5.1.1 No such user" } else { "250 OK" },
        ..Script::default()
    };
    let (port, log) = fake_server(script).await;
    let response = through(port).deliver("example.com", &message()).await.unwrap();
    assert_eq!((response.status, response.message), (250, Some(json!("Delivered over SMTP"))));
    let seen = log.lock().unwrap()[0].clone();
    assert!(seen.commands.contains(&"RCPT TO:<carol@example.net>".to_string()));
    assert!(seen.data.is_some(), "bob and hidden still get it");
}

#[test]
fn mail_some_recipients_missed_succeeds_and_alarms_who_and_why() {
    let missed = |address: &str| Undelivered { address: address.into(), reason: "mx.test answered 550 No".into() };
    let Ok((response, alarm)) = settle("<1@example.com>", 2, vec![missed("a@x.example"), missed("b@x.example")]) else {
        panic!("two got it")
    };
    assert_eq!(
        response,
        MailgunResponse { status: 250, id: Some(json!("<1@example.com>")), message: Some(json!("Delivered over SMTP")) }
    );
    let Some(alarm) = alarm else { panic!("those who missed it are named") };
    let event = alarm.event_json();
    assert_eq!(
        (event["kind"].as_str(), event["severity"].as_str(), event["title"].as_str()),
        (Some("send.direct_partial"), Some("error"), Some("Mail Send Partially Failed"))
    );
    assert_eq!(
        alarm.webhook_description(),
        "**Undelivered:**\na@x.example: mx.test answered 550 No\nb@x.example: mx.test answered 550 No"
    );
    assert_eq!(event["fields"], json!({ "count": 2 }));

    let Ok((_, alarm)) = settle("<1@example.com>", 3, vec![]) else { panic!("everyone got it") };
    assert!(alarm.is_none());
    let Err(error) = settle("<1@example.com>", 0, vec![missed("a@x.example")]) else { panic!("nobody got it") };
    assert_eq!(error.undelivered, [missed("a@x.example")]);
}

#[tokio::test]
async fn when_every_recipient_is_refused_nothing_is_sent_and_each_reason_is_given() {
    let script = Script { rcpt: |_| "550-5.1.1 No such user\r\n550 5.1.1 Try again later", ..Script::default() };
    let (port, log) = fake_server(script).await;
    let error = through(port).deliver("example.com", &message()).await.unwrap_err();
    let reason = "127.0.0.1 answered 550 5.1.1 No such user 5.1.1 Try again later".to_string();
    assert_eq!(
        undelivered(error),
        [
            ("bob@example.org".to_string(), reason.clone()),
            ("carol@example.net".to_string(), reason.clone()),
            ("hidden@example.net".to_string(), reason)
        ]
    );
    let seen = commands(&log, 0);
    assert!(!seen.contains(&"DATA".to_string()));
    assert_eq!(seen.last().unwrap(), "QUIT");
}

#[test]
fn the_person_sending_reads_each_undelivered_address_and_why() {
    let error = DirectDeliveryError {
        undelivered: vec![
            Undelivered { address: "a@x.example".into(), reason: "x answered 550 no".into() },
            Undelivered { address: "b@y.example".into(), reason: "y.example takes no mail".into() },
        ],
    };
    assert_eq!(
        error.user_message(),
        "Couldn't deliver this mail to a@x.example: x answered 550 no; b@y.example: y.example takes no mail"
    );
    assert_eq!(DirectDeliveryError { undelivered: vec![] }.user_message(), "Couldn't deliver this mail: it has no recipient.");
}

#[tokio::test]
async fn a_refused_sender_fails_every_recipient() {
    let script = Script { mail_from: "550 5.7.1 Sender rejected", ..Script::default() };
    let (port, _) = fake_server(script).await;
    let error = through(port).deliver("example.com", &message()).await.unwrap_err();
    assert!(undelivered(error).iter().all(|(_, reason)| reason == "127.0.0.1 answered 550 5.7.1 Sender rejected"));
}

#[tokio::test]
async fn a_refused_message_fails_its_recipients() {
    let script = Script { data_end: "554 5.7.1 Message rejected as spam", ..Script::default() };
    let (port, _) = fake_server(script).await;
    let error = through(port).deliver("example.com", &message()).await.unwrap_err();
    assert!(undelivered(error).iter().all(|(_, reason)| reason == "127.0.0.1 answered 554 5.7.1 Message rejected as spam"));
}

#[tokio::test]
async fn a_server_that_hangs_up_on_the_message_is_not_tried_again() {
    let script = Script { hangs_up_after_data: true, ..Script::default() };
    let (port, log) = fake_server(script).await;
    let error = through(port).deliver("example.com", &message()).await.unwrap_err();
    assert!(undelivered(error).iter().all(|(_, reason)| reason == "127.0.0.1 stopped answering before it took the mail"));
    assert_eq!(log.lock().unwrap().len(), 1);

    // Nor is the domain's next server: the first may hold the mail already.
    let (next, next_log) = fake_server(Script::default()).await;
    let hosts = [("127.0.0.1".to_string(), port), ("127.0.0.1".to_string(), next)];
    let recipients = ["bob@example.org".to_string()];
    let outcomes = through(0).deliver_through("example.org", &hosts, &recipients, "ann@example.com", b"x\r\n.\r\n").await;
    let refusal = Some("127.0.0.1 stopped answering before it took the mail".to_string());
    assert_eq!(outcomes, [Outcome { address: "bob@example.org".into(), refusal }]);
    assert_eq!(log.lock().unwrap().len(), 2);
    assert!(next_log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_server_that_answers_out_of_turn_before_tls_is_left_for_the_next() {
    // Text that arrives with the go-ahead, before the handshake, could have
    // been put there by someone on the path: it would be read as the
    // server's once the session is encrypted.
    let script = Script { starttls: "220 Go ahead\r\n250 injected", ..Script::default() };
    let (injected, injected_log) = fake_server(script).await;
    let (open, open_log) = fake_server(Script::default()).await;
    let hosts = [("127.0.0.1".to_string(), injected), ("127.0.0.1".to_string(), open)];
    let recipients = ["bob@example.org".to_string()];
    let outcomes = through(0).deliver_through("example.org", &hosts, &recipients, "ann@example.com", b"x\r\n.\r\n").await;
    assert_eq!(outcomes, [Outcome { address: "bob@example.org".into(), refusal: None }]);
    let injected_log = injected_log.lock().unwrap();
    assert_eq!(injected_log.len(), 1, "not tried again in the clear");
    assert_eq!(injected_log[0].commands, ["EHLO out.example.com", "STARTTLS"]);
    let open_log = open_log.lock().unwrap();
    assert!(open_log[0].tls && open_log[0].data.is_some());
}

#[tokio::test]
async fn a_server_that_wont_start_tls_takes_the_mail_in_the_clear() {
    let script = Script { starttls: "454 4.7.0 TLS not available", ..Script::default() };
    let (port, log) = fake_server(script).await;
    through(port).deliver("example.com", &message()).await.unwrap();
    let seen = log.lock().unwrap()[0].clone();
    assert!(!seen.tls);
    assert_eq!(seen.commands[..3], ["EHLO out.example.com", "STARTTLS", "MAIL FROM:<ann@example.com>"]);
}

#[tokio::test]
async fn a_failed_handshake_is_tried_again_without_tls() {
    let script = Script { breaks_tls: true, ..Script::default() };
    let (port, log) = fake_server(script).await;
    through(port).deliver("example.com", &message()).await.unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].commands, ["EHLO out.example.com", "STARTTLS"]);
    assert_eq!(log[1].commands[..2], ["EHLO out.example.com", "MAIL FROM:<ann@example.com>"]);
    assert!(log[1].data.is_some());
}

#[tokio::test]
async fn a_server_that_cant_take_mail_now_passes_it_to_the_next() {
    let (busy, busy_log) = fake_server(Script { greeting: "421 4.3.2 Too busy", ..Script::default() }).await;
    let (open, open_log) = fake_server(Script::default()).await;
    let hosts = [("127.0.0.1".to_string(), busy), ("127.0.0.1".to_string(), open)];
    let recipients = ["bob@example.org".to_string()];
    let delivery = DirectDelivery { relay: None, ..through(0) };
    let outcomes = delivery.deliver_through("example.org", &hosts, &recipients, "ann@example.com", b"Subject: x\r\n\r\nx\r\n.\r\n").await;
    assert_eq!(outcomes, [Outcome { address: "bob@example.org".into(), refusal: None }]);
    assert_eq!(busy_log.lock().unwrap()[0].commands, Vec::<String>::new());
    assert!(open_log.lock().unwrap()[0].data.is_some());
}

#[tokio::test]
async fn a_server_that_refuses_for_good_ends_the_attempt() {
    let (refusing, _) = fake_server(Script { mail_from: "550 5.7.1 Go away", ..Script::default() }).await;
    let (open, open_log) = fake_server(Script::default()).await;
    let hosts = [("127.0.0.1".to_string(), refusing), ("127.0.0.1".to_string(), open)];
    let recipients = ["bob@example.org".to_string()];
    let outcomes = through(0).deliver_through("example.org", &hosts, &recipients, "ann@example.com", b"x\r\n.\r\n").await;
    assert_eq!(
        outcomes,
        [Outcome { address: "bob@example.org".into(), refusal: Some("127.0.0.1 answered 550 5.7.1 Go away".into()) }]
    );
    assert!(open_log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unreachable_server_fails_with_the_last_reason() {
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let error = through(closed).deliver("example.com", &message()).await.unwrap_err();
    let reasons = undelivered(error);
    assert!(reasons.iter().all(|(_, reason)| reason.starts_with("couldn't connect to 127.0.0.1: ")), "{reasons:?}");
}

#[test]
fn reply_lines_carry_a_code_and_whether_more_follow() {
    assert_eq!(parse_reply_line("250-mx.test\r\n"), Some((250, true, "mx.test")));
    assert_eq!(parse_reply_line("250 OK\r\n"), Some((250, false, "OK")));
    assert_eq!(parse_reply_line("354\r\n"), Some((354, false, "")));
    for broken in ["", "25", "abc OK", "250x", "150 OK", "650 OK"] {
        assert_eq!(parse_reply_line(broken), None, "{broken:?}");
    }
}

#[test]
fn a_reason_is_cut_short() {
    let reply = Reply { code: 550, lines: vec!["x".repeat(500)] };
    let reason = reply.reason("mx.test");
    assert_eq!(reason.chars().count(), REASON_MAX_CHARS + 1);
    assert!(reason.starts_with("mx.test answered 550 xxx") && reason.ends_with('…'));
}

#[test]
fn a_line_that_starts_with_a_dot_gets_a_second_and_a_lone_dot_ends_the_message() {
    assert_eq!(dot_stuffed(b".a\r\nb.\r\n..c\r\n".to_vec()), b"..a\r\nb.\r\n...c\r\n.\r\n");
    assert_eq!(dot_stuffed(b"a\r\n.b".to_vec()), b"a\r\n..b\r\n.\r\n");
    assert_eq!(dot_stuffed(b"no break".to_vec()), b"no break\r\n.\r\n");
    assert_eq!(dot_stuffed(b"a.\r\nb\r\n".to_vec()), b"a.\r\nb\r\n.\r\n");
}

#[tokio::test]
async fn an_address_that_could_end_a_command_is_never_sent() {
    let (port, log) = fake_server(Script::default()).await;
    let mut odd = message();
    odd.to = vec!["bob@example.org>\r\nRSET".into(), "carol@example.net".into(), "no-domain".into()];
    odd.cc = None;
    odd.bcc = None;
    through(port).deliver("example.com", &odd).await.unwrap();
    let seen = commands(&log, 0);
    assert_eq!(seen.iter().filter(|command| command.starts_with("RCPT")).collect::<Vec<_>>(), ["RCPT TO:<carol@example.net>"]);

    let mut forged = message();
    forged.from = "x@example.com>\r\nRCPT TO:<y@example.org".into();
    let error = through(port).deliver("example.com", &forged).await.unwrap_err();
    assert_eq!(undelivered(error).len(), 3);
    assert_eq!(log.lock().unwrap().len(), 1, "no second connection");
}

#[test]
fn an_envelope_address_is_local_at_domain_and_nothing_else() {
    assert!(is_envelope_address("a@example.org"));
    assert!(is_envelope_address("first.last+tag@sub.example.org"));
    for odd in ["", "a", "@example.org", "a@", "a b@example.org", "a@example.org\r\n", "<a@example.org>", "a\u{0}@x.org"] {
        assert!(!is_envelope_address(odd), "{odd:?}");
    }
    assert!(!is_envelope_address(&format!("{}@example.org", "a".repeat(250))));
}

#[test]
fn recipients_are_to_cc_and_bcc_each_once_without_their_names() {
    assert_eq!(envelope_recipients(&message()), ["bob@example.org", "carol@example.net", "hidden@example.net"]);
}

#[test]
fn a_relay_is_a_host_and_an_optional_port() {
    assert_eq!(parse_relay("Smtp.Example.com"), Ok(Relay { host: "smtp.example.com".into(), port: 25 }));
    assert_eq!(parse_relay(" 127.0.0.1:2525 "), Ok(Relay { host: "127.0.0.1".into(), port: 2525 }));
    for broken in ["", ":25", "host:", "host:port", "host:99999", "a b:25", "::1"] {
        assert!(parse_relay(broken).is_err(), "{broken:?}");
    }
}

#[test]
fn recipients_are_grouped_by_domain_unless_a_relay_takes_all() {
    let recipients = vec!["a@x.example".to_string(), "b@y.example".to_string(), "c@X.example".to_string()];
    let direct = DirectDelivery { relay: None, ..through(0) };
    let routes: Vec<(String, Vec<String>)> = direct.routes(recipients.clone()).into_iter().collect();
    assert_eq!(
        routes,
        [
            ("x.example".to_string(), vec!["a@x.example".to_string(), "c@X.example".to_string()]),
            ("y.example".to_string(), vec!["b@y.example".to_string()]),
        ]
    );
    assert_eq!(through(25).routes(recipients.clone()).into_values().collect::<Vec<_>>(), [recipients]);
}

#[test]
fn the_spf_term_names_where_mail_leaves_from() {
    assert_eq!(through(25).spf_term(), "ip4:127.0.0.1", "the relay, by its address");
    let named = DirectDelivery { relay: Some(Relay { host: "smtp.relay.example".into(), port: 587 }), ..through(0) };
    assert_eq!(named.spf_term(), "a:smtp.relay.example");
    assert_eq!(DirectDelivery { relay: None, ..through(0) }.spf_term(), "a:out.example.com", "this server");
}

#[tokio::test(start_paused = true)]
async fn large_messages_take_turns_and_give_their_memory_back_however_they_end() {
    let budget = Semaphore::new(100);
    let large = hold(&budget, 80 * 1024, DELIVERY_WAIT).await.unwrap();
    let small = hold(&budget, 1, DELIVERY_WAIT).await.expect("a small one fits beside it");
    let Err(error) = hold(&budget, 30 * 1024, DELIVERY_WAIT).await else { panic!("19 KiB are left") };
    assert_eq!(error.to_string(), "other mail delivered over SMTP took the memory this message needs for 30s");
    assert_eq!(budget.available_permits(), 19, "a send that gave up holds nothing");
    drop((large, small));
    assert_eq!(budget.available_permits(), 100);

    let failed: anyhow::Result<()> = async {
        let _held = hold(&budget, 100 * 1024, DELIVERY_WAIT).await?;
        anyhow::bail!("no recipient took it")
    }
    .await;
    assert!(failed.is_err());
    assert_eq!(budget.available_permits(), 100, "a failed delivery gives its memory back");
    assert_eq!(HELD_BUDGET_KIB * 1024, MESSAGE_MAX_BYTES, "one message of the largest size");
}

#[tokio::test]
async fn a_message_larger_than_mailgun_takes_is_refused_before_any_connection() {
    let (port, log) = fake_server(Script::default()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    // Sparse: only its size is read.
    std::fs::File::create(&path).unwrap().set_len(19 * 1024 * 1024).unwrap();
    let mut large = message();
    large.attachment = vec![MailgunAttachment {
        path: path.to_string_lossy().into_owned(),
        filename: "big.bin".into(),
        content_type: "application/octet-stream".into(),
    }];
    let error = through(port).deliver("example.com", &large).await.unwrap_err();
    let too_large = error.downcast_ref::<MessageTooLargeError>().expect("too large");
    assert!(too_large.size > MESSAGE_MAX_BYTES, "19 MiB in base64 is over 25 MiB: {}", too_large.size);
    assert!(log.lock().unwrap().is_empty());
    std::fs::File::create(&path).unwrap().set_len(18 * 1024 * 1024).unwrap();
    assert!(written_bound(&large).await.unwrap() <= MESSAGE_MAX_BYTES, "18 MiB in base64 is under it");
}

#[test]
fn the_size_a_mail_is_refused_at_is_rounded_up_never_down_to_the_most() {
    let reads = |size: usize| {
        let message = MessageTooLargeError { size }.user_message();
        let start = message.find("comes to ").unwrap() + "comes to ".len();
        message[start..message.find(" MB,").unwrap()].to_string()
    };
    assert_eq!(reads(MESSAGE_MAX_BYTES + 1), "25.1");
    assert_eq!(reads(MESSAGE_MAX_BYTES + 50_000), "25.1");
    assert_eq!(reads(26 * 1024 * 1024), "26.0");
    assert_eq!(reads(26 * 1024 * 1024 + 1), "26.1");
    assert_eq!(reads(30 * 1024 * 1024 + 300 * 1024), "30.3");
    assert!(MessageTooLargeError { size: MESSAGE_MAX_BYTES + 1 }.user_message().contains("and the most is 25 MB."));
}

#[tokio::test]
async fn a_large_signed_message_is_held_once_from_composing_to_the_end_of_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    std::fs::File::create(&path).unwrap().set_len(6 * 1024 * 1024).unwrap();
    let mut large = message();
    // Text and HTML near the most a mail may have, and an attachment.
    large.text = Some("Plain words, line after line.\r\n".repeat(100_000));
    large.html = json!("<p>Words in a paragraph.</p>\r\n".repeat(100_000));
    large.attachment = vec![MailgunAttachment {
        path: path.to_string_lossy().into_owned(),
        filename: "big.bin".into(),
        content_type: "application/octet-stream".into(),
    }];
    let pem = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap().private_key_to_pem_pkcs8().unwrap();
    let key = DkimKey::parse("sel", std::str::from_utf8(&pem).unwrap()).unwrap();
    let framing = Framing { message_id: "<id@example.com>", date: "Thu, 01 Jan 2026 00:00:00 +0000", boundary: "=_b" };

    let bound = written_bound(&large).await.unwrap();
    assert!(bound > 14 * 1024 * 1024, "{bound}");
    let (data, peak) = peak_during(smtp_data(&large, &framing, Some((&key, "example.com", 1_767_225_600)))).await;
    let data = data.unwrap();
    assert!(data.starts_with(b"DKIM-Signature: ") && data.ends_with(b"\r\n.\r\n"));
    assert!(data.len() <= bound, "{} > {bound}", data.len());
    // The message's own buffer, and little besides: no copy of the body to
    // sign it, nor of the text and HTML to encode them.
    assert!(peak < bound + 512 * 1024, "{peak} held for a message of at most {bound}");
}

#[test]
fn a_setting_that_cant_be_used_alarms_whoever_runs_the_server() {
    let alarm = unusable_alarm("SMTP_RELAY \"a:b:c\" is not host[:port]");
    let event = alarm.event_json();
    assert_eq!(
        (event["kind"].as_str(), event["severity"].as_str(), event["title"].as_str()),
        (Some("send.direct_unusable"), Some("error"), Some("SMTP Delivery Can't Be Used"))
    );
    assert_eq!(event["detail"].as_str(), Some("SMTP_RELAY \"a:b:c\" is not host[:port]"));
    assert_eq!(
        alarm.webhook_description(),
        "**Reason:** SMTP_RELAY \"a:b:c\" is not host[:port]\n\nSMTP_FALLBACK is on, but this server can't \
         deliver mail itself. Until this is fixed, domains set to SMTP send through Mailgun, \
         and a send Mailgun refuses fails."
    );
}
