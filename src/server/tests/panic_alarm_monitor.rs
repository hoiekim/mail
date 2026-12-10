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
/// answered with `status` and closed.
async fn take_request(listener: &TcpListener, status: &str) -> (String, String) {
    let accepted = tokio::time::timeout(WAIT, listener.accept()).await.expect("a request");
    let (mut socket, _) = accepted.expect("a connection");
    let (head, body) = read_request(&mut socket).await;
    let answer = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    socket.write_all(answer.as_bytes()).await.expect("an answer");
    (head, body)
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
        let (head, body) = take_request(&monitor, "503 Service Unavailable").await;
        assert!(head.starts_with("POST /events "), "{head}");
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
            "notify": true,
        })
    );

    let (head, body) = take_request(&webhook, "204 No Content").await;
    assert!(head.starts_with("POST /alarm "), "{head}");
    assert!(body.contains(r#""title":"🚨 Mail Server Error: Uncaught Exception""#), "{body}");
    let description = r#""description":"**Message:** boom in a connection task\n```\ntests/panic_alarm_monitor.rs:"#;
    assert!(body.contains(description), "{body}");
}
