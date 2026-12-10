//! With the monitor configured, a panic's alarm is pushed to it from the
//! panic hook, and goes to the webhook when the monitor does not take it.
//!
//! Its own test binary: it installs a process-wide panic hook and points
//! `MONITOR_EVENTS_URL` and `DISCORD_ALARM_WEBHOOK` at local listeners.

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const WAIT: Duration = Duration::from_secs(10);

/// One request off `listener`: its head and body. The connection is
/// answered with the status and body `answer` gives for the request's body,
/// and closed.
async fn take_request(listener: &TcpListener, answer: impl FnOnce(&str) -> (&'static str, String)) -> (String, String) {
    let accepted = tokio::time::timeout(WAIT, listener.accept()).await.expect("a request");
    let (mut socket, _) = accepted.expect("a connection");
    let (head, body) = read_request(&mut socket).await;
    let (status, said) = answer(&body);
    let length = said.len();
    let reply = format!("HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{said}");
    socket.write_all(reply.as_bytes()).await.expect("an answer");
    (head, body)
}

/// The error the monitor answers 400 with to a push it refuses whole: an
/// event with `notify`, which it no longer reads, or with a `threshold` that
/// is not `>N` or `>N/<window>` (N and the window's count 1 to 7 digits, the
/// window in `s`, `m`, `h` or `d`), where `>N` above 0 needs the window.
fn monitor_refusal(body: &str) -> Option<String> {
    let refused = |error: &str| Some(json!({ "error": error }).to_string());
    let Ok(event) = serde_json::from_str::<Value>(body) else {
        return refused("the body is not JSON");
    };
    if event.get("notify").is_some() {
        return refused("notify is no longer read: send threshold \">0\" to alarm on every event");
    }
    let digits = |text: &str| (1..=7).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit());
    let well_formed = |threshold: &str| {
        let Some(rest) = threshold.strip_prefix('>') else { return false };
        match rest.split_once('/') {
            Some((count, window)) => digits(count) && window.strip_suffix(['s', 'm', 'h', 'd']).is_some_and(digits),
            None => digits(rest) && rest.bytes().all(|byte| byte == b'0'),
        }
    };
    match event.get("threshold") {
        Some(threshold) if !threshold.as_str().is_some_and(well_formed) => {
            refused("threshold must be \">0\" or \">N/<window>\"")
        }
        _ => None,
    }
}

/// Answers a push as the monitor does: a 400 to one it refuses, else `status`.
fn as_the_monitor(status: &'static str) -> impl FnOnce(&str) -> (&'static str, String) {
    move |body| match monitor_refusal(body) {
        Some(error) => ("400 Bad Request", error),
        None => (status, String::new()),
    }
}

async fn read_request(socket: &mut TcpStream) -> (String, String) {
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&request[..end]).into_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body = &request[end + 4..];
            if body.len() >= length {
                return (head, String::from_utf8_lossy(&body[..length]).into_owned());
            }
        }
        let read = tokio::time::timeout(WAIT, socket.read(&mut chunk)).await.expect("the request arrives");
        let read = read.expect("a read");
        assert!(read > 0, "the request ended early: {}", String::from_utf8_lossy(&request));
        request.extend_from_slice(&chunk[..read]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_is_pushed_to_the_monitor_and_falls_back_to_the_webhook() {
    let monitor = TcpListener::bind("127.0.0.1:0").await.expect("a monitor listener");
    let webhook = TcpListener::bind("127.0.0.1:0").await.expect("a webhook listener");
    std::env::set_var("MONITOR_EVENTS_URL", format!("http://{}/events", monitor.local_addr().unwrap()));
    std::env::set_var("MONITOR_EVENTS_TOKEN", "fake-token-12345");
    std::env::set_var("DISCORD_ALARM_WEBHOOK", format!("http://{}/alarm", webhook.local_addr().unwrap()));
    mail_server::alarm::install_panic_alarm();

    let (line, task) = (line!(), tokio::spawn(async { panic!("boom in a connection task") }));
    assert!(task.await.is_err(), "the task panicked");

    let mut events = Vec::new();
    for _ in 0..2 {
        let (head, body) = take_request(&monitor, as_the_monitor("503 Service Unavailable")).await;
        assert!(head.starts_with("POST /events "), "{head}");
        assert_eq!(monitor_refusal(&body), None, "{body}");
        let authorization = head.lines().find_map(|line| line.strip_prefix("authorization: "));
        assert_eq!(authorization, Some("Bearer fake-token-12345"), "{head}");
        events.push(serde_json::from_str::<Value>(&body).expect("a JSON event"));
    }
    assert_eq!(events[0], events[1], "the retry repeats the event, its id included");
    let mut event = events.remove(0);
    event.as_object_mut().unwrap().remove("id").expect("an id");
    let location = event["fields"]["location"].take();
    assert!(location.as_str().unwrap().starts_with(&format!("tests/panic_alarm_monitor.rs:{line}:")), "{location}");
    assert_eq!(
        event,
        json!({
            "kind": "panic",
            "severity": "error",
            "title": "Uncaught Exception",
            "detail": "boom in a connection task",
            "key": "Uncaught Exception",
            "fields": { "location": null },
            "threshold": ">0",
        })
    );

    let (head, body) = take_request(&webhook, |_| ("204 No Content", String::new())).await;
    assert!(head.starts_with("POST /alarm "), "{head}");
    assert!(body.contains(r#""title":"🚨 Mail Server Error: Uncaught Exception""#), "{body}");
    let description = r#""description":"**Message:** boom in a connection task\n```\ntests/panic_alarm_monitor.rs:"#;
    assert!(body.contains(description), "{body}");
}
