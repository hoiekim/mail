//! Alarms for server errors.
//!
//! With `MONITOR_EVENTS_URL` and `MONITOR_EVENTS_TOKEN` set, every alarm is
//! pushed to the monitor's event API, which keeps and counts it and posts it
//! to Discord under its own cooldown; at most [`MAX_PUSHES`] pushes are in
//! flight at once. An alarm the monitor did not take goes to
//! `DISCORD_ALARM_WEBHOOK`, as every alarm does without the monitor: one POST
//! per alarm key per minute, so a burst from one source cannot flood the
//! channel or starve another source. An event alarms alone when its
//! `threshold` is `>0`: the monitor alarms on each one, under its per-key
//! cooldown, where a windowed threshold (`>N/<window>`) alarms only once more
//! than N of the key came within the window. A 503 (the monitor over its rate
//! or its day cap for an event that alarms alone) is retried once like any
//! 5xx, without waiting for its `Retry-After`, and then goes to the webhook. A
//! 429 holds back events that do not alarm alone: nothing is pushed until its
//! `Retry-After` has passed, an event that does not alarm alone is dropped,
//! and one that does goes to the webhook. Every alarm here alarms alone, so
//! none is dropped.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use futures_util::FutureExt;
use reqwest::header::{CONTENT_TYPE, RETRY_AFTER};
use reqwest::StatusCode;
use serde_json::{json, Map, Value};
use tokio::sync::Semaphore;

use crate::sync::LockUnpoisoned;
use crate::util::is_http_url;
use crate::{env, js, logger};

const COOLDOWN_MS: i64 = 60_000;
/// How often a monitor that fails, or holds pushes back, is logged at most.
const REPORT_EVERY_MS: i64 = 60_000;
const MAX_PUSHES: usize = 32;
const PUSH_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long a 429 without a readable `Retry-After` holds pushes back, and
/// the longest any 429 does: a day, the furthest the monitor's day cap asks.
const DEFAULT_HOLD_S: u64 = 60;
const MAX_HOLD_S: u64 = 86_400;
/// What the monitor keeps of a detail and of a field's text, in UTF-16 units;
/// cut here too, so a long one cannot push the body over its size limit.
const DETAIL_MAX: usize = 4_000;
const FIELD_TEXT_MAX: usize = 500;
/// The `threshold` that alarms on every event of a key.
const EVERY_EVENT: &str = ">0";

/// The longest a push to the monitor takes, its retry included, before the
/// alarm goes to the webhook.
pub const MONITOR_PUSH_LIMIT: Duration =
    Duration::from_millis(2 * PUSH_TIMEOUT.as_millis() as u64 + RETRY_DELAY.as_millis() as u64);

/// The HTTP client every outbound request of this process shares.
pub fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .expect("the HTTP client builds")
    })
}

#[derive(Clone, Copy)]
enum Severity {
    Warning,
    Error,
}

impl Severity {
    fn name(self) -> &'static str {
        match self {
            Severity::Warning => "warning",
            Severity::Error => "error",
        }
    }
}

/// The text under the webhook post's title, in UTF-16 code units: text cut
/// the way JavaScript's `slice` cuts it can end in half a character, which
/// travels as the `\udXXX` escape `JSON.stringify` writes.
pub struct Description(Vec<u16>);

impl From<&str> for Description {
    fn from(text: &str) -> Description {
        Description(text.encode_utf16().collect())
    }
}

impl From<String> for Description {
    fn from(text: String) -> Description {
        Description::from(text.as_str())
    }
}

impl From<Vec<u16>> for Description {
    fn from(units: Vec<u16>) -> Description {
        Description(units)
    }
}

/// One alarm: an event for the monitor, and the post the webhook gets when
/// the monitor does not take it.
pub struct Alarm {
    kind: &'static str,
    severity: Severity,
    title: String,
    description: Vec<u16>,
    key: Option<String>,
    detail: Option<String>,
    fields: Map<String, Value>,
    /// The event's `threshold` at the monitor. Every alarm here has
    /// [`EVERY_EVENT`], as each posted when the webhook was the only way; a
    /// warning too, which without a threshold the monitor would only keep.
    threshold: &'static str,
}

impl Alarm {
    /// `kind` is the event's stable name for the place that alarms
    /// (`send.failed`); `title` heads both the event and the webhook post.
    pub fn error(kind: &'static str, title: impl Into<String>, description: impl Into<Description>) -> Alarm {
        Alarm::new(kind, Severity::Error, title.into(), description.into())
    }

    /// See [`Alarm::error`].
    pub fn warning(kind: &'static str, title: impl Into<String>, description: impl Into<Description>) -> Alarm {
        Alarm::new(kind, Severity::Warning, title.into(), description.into())
    }

    fn new(kind: &'static str, severity: Severity, title: String, description: Description) -> Alarm {
        let description = description.0;
        let threshold = EVERY_EVENT;
        Alarm { kind, severity, title, description, key: None, detail: None, fields: Map::new(), threshold }
    }

    /// The cooldown bucket, on the webhook and at the monitor. The title by
    /// default.
    pub fn key(mut self, key: impl Into<String>) -> Alarm {
        self.key = Some(key.into());
        self
    }

    /// The event's text under its title.
    pub fn detail(mut self, detail: impl Into<String>) -> Alarm {
        self.detail = Some(detail.into());
        self
    }

    /// One of the event's fields: text, a number, a boolean, or `None` to
    /// leave it out.
    pub fn field(mut self, name: &'static str, value: impl Into<Value>) -> Alarm {
        let value = match value.into() {
            Value::Null => return self,
            Value::String(text) => Value::String(js::utf16_truncate(&text, FIELD_TEXT_MAX)),
            value => value,
        };
        self.fields.insert(name.to_string(), value);
        self
    }

    fn cooldown_key(&self) -> &str {
        self.key.as_deref().unwrap_or(&self.title)
    }

    /// Whether the monitor alarms on this event by itself, not only once more
    /// of its key come within a window: on a 429 such an event goes to the
    /// webhook, and any other is dropped.
    fn alarms_alone(&self) -> bool {
        self.threshold == EVERY_EVENT
    }

    fn event_body(&self, id: &str) -> String {
        json!({
            "id": id,
            "kind": self.kind,
            "severity": self.severity.name(),
            "title": self.title,
            "detail": self.detail.as_deref().map(|detail| js::utf16_truncate(detail, DETAIL_MAX)),
            "key": self.cooldown_key(),
            "fields": self.fields,
            "threshold": self.threshold,
        })
        .to_string()
    }

    /// Sends the alarm and waits until the monitor took it or the webhook
    /// answered. Never fails: a delivery problem is logged.
    pub async fn send(self) {
        shared_outbox().deliver(&Settings::from_env(), self).await;
    }

    /// Sends the alarm without waiting: the caller's work does not depend on
    /// the delivery.
    pub fn spawn(self) {
        tokio::spawn(self.send());
    }
}

/// What tests elsewhere in the crate read of an alarm they built.
#[cfg(test)]
impl Alarm {
    /// The event the monitor gets.
    pub(crate) fn event_json(&self) -> Value {
        serde_json::from_str(&self.event_body("test")).expect("the event is JSON")
    }

    /// The text the webhook post carries under its title.
    pub(crate) fn webhook_description(&self) -> String {
        String::from_utf16_lossy(&self.description)
    }
}

/// The webhook's JSON body: one embed whose description is the first 4000
/// UTF-16 units of the detail.
fn alarm_body(title: &str, detail: &[u16], now_ms: i64) -> String {
    let title = json!(format!("🚨 Mail Server Error: {title}"));
    let description = js::json_quote_utf16(&detail[..detail.len().min(4000)]);
    let timestamp = json!(js::iso_from_ms(now_ms));
    format!(
        r#"{{"embeds":[{{"title":{title},"description":{description},"color":{color},"timestamp":{timestamp}}}]}}"#,
        color = 0xff0000
    )
}

struct Monitor {
    url: String,
    token: String,
}

impl Monitor {
    /// The monitor when both of its settings are given: with either missing,
    /// alarms go to the webhook alone.
    fn of(url: Option<String>, token: Option<String>) -> Option<Monitor> {
        Some(Monitor { url: url?, token: token? })
    }
}

struct Settings {
    webhook: Option<String>,
    monitor: Option<Monitor>,
}

impl Settings {
    fn from_env() -> Settings {
        Settings {
            webhook: env::non_empty("DISCORD_ALARM_WEBHOOK"),
            monitor: Monitor::of(env::non_empty("MONITOR_EVENTS_URL"), env::non_empty("MONITOR_EVENTS_TOKEN")),
        }
    }
}

/// What became of a push.
enum Pushed {
    Taken,
    /// Answered 429, or not sent while an earlier 429 holds pushes back.
    HeldBack,
    Failed(String),
}

/// One attempt's answer.
enum Answer {
    Taken,
    TooMany { retry_after_s: u64 },
    /// A network error, a timeout or a 5xx: worth one retry, made without
    /// waiting for a 503's `Retry-After`, which can be hours.
    Unavailable(String),
    Refused(String),
}

/// Counts something worth a log line and says when one is due: the first
/// time, then at most once per [`REPORT_EVERY_MS`].
#[derive(Default)]
struct Report {
    count: AtomicU64,
    reported_at: AtomicI64,
}

impl Report {
    /// Counts one; `Some` with the count since the last report when one is due.
    fn count(&self, now_ms: i64) -> Option<u64> {
        self.count.fetch_add(1, Ordering::Relaxed);
        let last = self.reported_at.load(Ordering::Relaxed);
        if now_ms - last < REPORT_EVERY_MS {
            return None;
        }
        self.reported_at.compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed).ok()?;
        Some(self.count.swap(0, Ordering::Relaxed))
    }
}

struct Outbox {
    push_timeout: Duration,
    retry_delay: Duration,
    pushes: Semaphore,
    held_back_until_ms: AtomicI64,
    webhook_posted_at: Mutex<HashMap<String, i64>>,
    failures: Report,
    dropped: Report,
}

fn shared_outbox() -> &'static Outbox {
    static OUTBOX: OnceLock<Outbox> = OnceLock::new();
    OUTBOX.get_or_init(|| Outbox::new(PUSH_TIMEOUT, RETRY_DELAY, MAX_PUSHES))
}

impl Outbox {
    fn new(push_timeout: Duration, retry_delay: Duration, max_pushes: usize) -> Outbox {
        Outbox {
            push_timeout,
            retry_delay,
            pushes: Semaphore::new(max_pushes),
            held_back_until_ms: AtomicI64::new(0),
            webhook_posted_at: Mutex::new(HashMap::new()),
            failures: Report::default(),
            dropped: Report::default(),
        }
    }

    async fn deliver(&self, settings: &Settings, alarm: Alarm) {
        if let Some(monitor) = &settings.monitor {
            match self.push(monitor, &alarm).await {
                Pushed::Taken => return,
                Pushed::HeldBack if !alarm.alarms_alone() => {
                    self.report_dropped();
                    return;
                }
                Pushed::HeldBack => {
                    let until = js::iso_from_ms(self.held_back_until_ms.load(Ordering::Relaxed));
                    self.report_failure(settings, &alarm, &format!("held back by a 429 until {until}"));
                }
                Pushed::Failed(reason) => {
                    self.report_failure(settings, &alarm, &reason);
                }
            }
        }
        if let Some(webhook) = &settings.webhook {
            self.post_to_webhook(webhook, &alarm).await;
        }
    }

    async fn push(&self, monitor: &Monitor, alarm: &Alarm) -> Pushed {
        if js::now_ms() < self.held_back_until_ms.load(Ordering::Relaxed) {
            return Pushed::HeldBack;
        }
        if !is_http_url(&monitor.url) {
            return Pushed::Failed("MONITOR_EVENTS_URL is not an http(s) URL".to_string());
        }
        let Ok(_permit) = self.pushes.try_acquire() else {
            return Pushed::Failed("too many pushes in flight".to_string());
        };
        // The retry carries the same id, so the monitor keeps one copy should
        // the first attempt have arrived after all.
        let body = alarm.event_body(&uuid::Uuid::new_v4().to_string());
        let mut answer = self.push_once(monitor, &body).await;
        if matches!(answer, Answer::Unavailable(_)) {
            tokio::time::sleep(self.retry_delay).await;
            answer = self.push_once(monitor, &body).await;
        }
        match answer {
            Answer::Taken => Pushed::Taken,
            Answer::TooMany { retry_after_s } => {
                let until = js::now_ms() + 1000 * retry_after_s.min(MAX_HOLD_S) as i64;
                self.held_back_until_ms.fetch_max(until, Ordering::Relaxed);
                Pushed::HeldBack
            }
            Answer::Unavailable(reason) | Answer::Refused(reason) => Pushed::Failed(reason),
        }
    }

    async fn push_once(&self, monitor: &Monitor, body: &str) -> Answer {
        let request = http_client()
            .post(&monitor.url)
            .bearer_auth(&monitor.token)
            .header(CONTENT_TYPE, "application/json")
            .timeout(self.push_timeout)
            .body(body.to_string());
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => return Answer::Unavailable(error_chain(&error)),
        };
        let status = response.status();
        if status.is_success() {
            return Answer::Taken;
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after_s = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(DEFAULT_HOLD_S);
            return Answer::TooMany { retry_after_s };
        }
        let said = response.text().await.unwrap_or_default();
        let reason = format!("answered {}: {}", status.as_u16(), js::utf16_truncate(js::trim(&said), 200));
        if status.is_server_error() {
            Answer::Unavailable(reason)
        } else {
            Answer::Refused(reason)
        }
    }

    /// Logs a push the monitor did not take, saying where the alarm goes,
    /// at most once per [`REPORT_EVERY_MS`]; returns the line when it logs one.
    fn report_failure(&self, settings: &Settings, alarm: &Alarm, reason: &str) -> Option<&'static str> {
        let failures = self.failures.count(js::now_ms())?;
        let line = if settings.webhook.is_some() {
            "Monitor push failed; the alarm goes to DISCORD_ALARM_WEBHOOK"
        } else {
            "Monitor push failed; with no DISCORD_ALARM_WEBHOOK set, the alarm is lost"
        };
        logger::warn(line, json!({ "reason": reason, "kind": alarm.kind, "failuresSinceLastReport": failures }));
        Some(line)
    }

    fn report_dropped(&self) {
        if let Some(dropped) = self.dropped.count(js::now_ms()) {
            let until = js::iso_from_ms(self.held_back_until_ms.load(Ordering::Relaxed));
            logger::warn(
                "The monitor holds back events whose threshold is not >0; they are dropped until it takes them again",
                json!({ "until": until, "droppedSinceLastReport": dropped }),
            );
        }
    }

    async fn post_to_webhook(&self, webhook_url: &str, alarm: &Alarm) {
        let now = js::now_ms();
        {
            let mut posted_at = self.webhook_posted_at.lock_unpoisoned();
            let key = alarm.cooldown_key();
            if now - posted_at.get(key).copied().unwrap_or(0) < COOLDOWN_MS {
                return;
            }
            posted_at.insert(key.to_string(), now);
        }

        let request = http_client()
            .post(webhook_url)
            .header("Content-Type", "application/json")
            .body(alarm_body(&alarm.title, &alarm.description, now));
        if let Err(error) = request.send().await {
            eprintln!("Failed to send Discord alarm: {error}");
        }
    }
}

/// The error with its causes, which say what went wrong (`Connection
/// refused`, `operation timed out`).
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        text.push_str(": ");
        text.push_str(&next.to_string());
        cause = next.source();
    }
    text
}

/// Pages a panic: an "Uncaught Exception" alarm with the message and where it
/// happened, and an error line in the log format operators query. A panic
/// ends only the task it happens in (usually one connection), so without this
/// it reaches nothing but a plain-text line on stderr. The default hook still
/// prints afterwards.
pub fn install_panic_alarm() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_message(info.payload());
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        crate::logger::error_with("Uncaught exception", json!({ "location": location }), &message);
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let description = format!("**Message:** {message}\n```\n{location}\n```");
            let alarm =
                Alarm::error("panic", "Uncaught Exception", description).detail(message).field("location", location);
            // Only spawned: a lock taken or a request made here could wait on
            // the very thread that panicked.
            runtime.spawn(alarm.send());
        }
        default_hook(info);
    }));
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|message| message.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// What a start that failed with `error` reports: the line printed on stderr
/// and the "Startup Failed" alarm. Both name every cause, since the outermost
/// context alone ("IMAP could not listen on port 993") leaves out why
/// ("Address already in use").
pub fn startup_failure(error: &anyhow::Error) -> (String, Alarm) {
    let message = format!("{error:#}");
    let trace = format!("{error:?}");
    let description = format!("**Message:** {message}\n```\n{trace}\n```");
    let alarm = Alarm::error("startup.failed", "Startup Failed", description).detail(trace);
    (format!("Fatal error during startup: {message}"), alarm)
}

/// How long a process that is about to exit waits for its alarm to go out:
/// the monitor push with its retry, then 5 s for the webhook.
const EXIT_ALARM_TIMEOUT: Duration = Duration::from_secs(MONITOR_PUSH_LIMIT.as_secs() + 5);

/// Set by the first essential task to panic, so a second one cannot exit
/// before the first one's alarm has gone out.
static EXITING: AtomicBool = AtomicBool::new(false);

/// Spawns a task the server cannot do its job without: a listener's accept
/// loop. A panic there would leave the port open but unanswered, and the
/// process up, so the container's restart policy would never act. Instead the
/// panic pages and the process exits, and the restart brings up a fresh one:
/// what the Bun server does on an uncaught exception.
pub fn spawn_essential<F>(name: &'static str, task: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(async move {
        match AssertUnwindSafe(task).catch_unwind().await {
            Ok(output) => output,
            Err(payload) => exit_after_essential_panic(name, panic_message(payload.as_ref())).await,
        }
    })
}

async fn exit_after_essential_panic(name: &str, message: String) -> ! {
    if EXITING.swap(true, Ordering::SeqCst) {
        loop {
            std::future::pending::<()>().await;
        }
    }
    crate::logger::error_with("Essential task panicked, exiting", json!({ "task": name }), &message);
    let description = format!("**Task:** {name}\n**Message:** {message}\nThe server exits so that it is restarted.");
    let alarm = Alarm::error("server.restarting", "Server Restarting", description).detail(message).field("task", name);
    let _ = tokio::time::timeout(EXIT_ALARM_TIMEOUT, alarm.send()).await;
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::time::Instant;

    use bytes::Bytes;
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response};
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    use super::*;

    const EXIT_CHILD: &str = "MAIL_TEST_ESSENTIAL_PANIC_CHILD";

    /// Runs `test` again in a child process with `EXIT_CHILD` set, and a
    /// webhook that answers after 300 ms; returns the child's exit status and
    /// the bodies the webhook received.
    fn run_child(test: &str, webhook: bool) -> (Option<i32>, Vec<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let bodies = std::sync::Arc::new(Mutex::new(Vec::new()));
        let received = std::sync::Arc::clone(&bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                while !request.ends_with(b"}]}") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                std::thread::sleep(Duration::from_millis(300));
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n");
                received.lock().unwrap().push(String::from_utf8_lossy(&request).into_owned());
            }
        });
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", test])
            .env(EXIT_CHILD, "1")
            .env_remove("MONITOR_EVENTS_URL")
            .env_remove("MONITOR_EVENTS_TOKEN");
        if webhook {
            child.env("DISCORD_ALARM_WEBHOOK", format!("http://{address}/alarm"));
        } else {
            child.env_remove("DISCORD_ALARM_WEBHOOK");
        }
        let output = child.output().unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let bodies = bodies.lock().unwrap().clone();
        (output.status.code(), bodies)
    }

    #[test]
    fn a_panic_in_an_essential_task_exits_the_process_with_status_1() {
        if std::env::var_os(EXIT_CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _ = runtime.block_on(async { spawn_essential("test task", async { panic!("fault in an essential task") }).await });
            panic!("the process should have exited before the task was joined");
        }
        let (status, bodies) = run_child("alarm::tests::a_panic_in_an_essential_task_exits_the_process_with_status_1", false);
        assert_eq!(status, Some(1));
        assert!(bodies.is_empty());
    }

    #[test]
    fn two_essential_tasks_panicking_together_send_one_alarm_with_the_message_before_exiting() {
        if std::env::var_os(EXIT_CHILD).is_some() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                let first = spawn_essential("first task", async { panic!("fault in the first task") });
                let second = spawn_essential("second task", async { panic!("fault in the second task") });
                let _ = tokio::join!(first, second);
            });
            panic!("the process should have exited before the tasks were joined");
        }
        let (status, bodies) = run_child(
            "alarm::tests::two_essential_tasks_panicking_together_send_one_alarm_with_the_message_before_exiting",
            true,
        );
        assert_eq!(status, Some(1));
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        assert!(bodies[0].contains("Server Restarting"), "{}", bodies[0]);
        assert!(bodies[0].contains("fault in the first task") || bodies[0].contains("fault in the second task"), "{}", bodies[0]);
    }

    #[tokio::test]
    async fn an_essential_task_that_finishes_hands_back_its_output() {
        assert_eq!(spawn_essential("test task", async { 7 }).await.unwrap(), 7);
    }

    #[test]
    fn the_body_is_one_embed_in_a_fixed_field_order() {
        let detail: Vec<u16> = "**Message:** \"quoted\"\nline".encode_utf16().collect();
        assert_eq!(
            alarm_body("Client JS Error", &detail, 0),
            "{\"embeds\":[{\"title\":\"🚨 Mail Server Error: Client JS Error\",\"description\":\"**Message:** \\\"quoted\\\"\\nline\",\"color\":16711680,\"timestamp\":\"1970-01-01T00:00:00.000Z\"}]}"
        );
    }

    #[test]
    fn the_description_is_cut_at_4000_units_even_through_a_character() {
        let mut detail: Vec<u16> = "x".repeat(3999).encode_utf16().collect();
        detail.extend("😀 and more".encode_utf16());
        let body = alarm_body("t", &detail, 0);
        let description = format!("\"{}\\ud83d\"", "x".repeat(3999));
        assert!(body.contains(&description), "{}", &body[body.len() - 80..]);
    }

    #[test]
    fn the_event_carries_kind_severity_title_detail_key_and_fields() {
        let alarm = Alarm::warning("mailgun.event", "Mailgun: complained", "**Event:** complained")
            .key("mailgun-complained")
            .detail("detail")
            .field("recipient", "bob@example.test")
            .field("count", 3)
            .field("absent", None::<String>);
        let event: Value = serde_json::from_str(&alarm.event_body("id-1")).unwrap();
        assert_eq!(
            event,
            json!({
                "id": "id-1",
                "kind": "mailgun.event",
                "severity": "warning",
                "title": "Mailgun: complained",
                "detail": "detail",
                "key": "mailgun-complained",
                "fields": { "recipient": "bob@example.test", "count": 3 },
                "threshold": ">0",
            })
        );
    }

    #[test]
    fn the_event_key_is_the_title_by_default_and_long_text_is_cut() {
        let alarm = Alarm::error("send.failed", "Mail Send Failed", "")
            .detail(format!("{}😀tail", "d".repeat(3999)))
            .field("list", "f".repeat(600));
        let event: Value = serde_json::from_str(&alarm.event_body("id-1")).unwrap();
        assert_eq!(event["key"], "Mail Send Failed");
        assert_eq!(event["severity"], "error");
        assert_eq!(event["detail"], "d".repeat(3999));
        assert_eq!(event["fields"]["list"], "f".repeat(500));
    }

    #[test]
    fn a_failed_start_names_every_cause_in_its_line_and_its_alarm() {
        let cause = std::io::Error::new(std::io::ErrorKind::AddrInUse, "Address already in use");
        let error = anyhow::Error::new(cause).context("IMAP could not listen on port 143");
        let (line, alarm) = startup_failure(&error);
        assert_eq!(line, "Fatal error during startup: IMAP could not listen on port 143: Address already in use");
        let description = String::from_utf16(&alarm.description).unwrap();
        assert!(
            description.starts_with("**Message:** IMAP could not listen on port 143: Address already in use\n"),
            "{description}"
        );
        let event: Value = serde_json::from_str(&alarm.event_body("id-1")).unwrap();
        assert_eq!(event["kind"], "startup.failed");
        assert_eq!(event["title"], "Startup Failed");
        assert!(event["detail"].as_str().unwrap().contains("Caused by:"), "{event}");
    }

    #[test]
    fn the_monitor_is_used_only_with_both_settings() {
        let given = |value: &str| Some(value.to_string());
        assert!(Monitor::of(given("http://monitor/events"), given("token")).is_some());
        assert!(Monitor::of(given("http://monitor/events"), None).is_none());
        assert!(Monitor::of(None, given("token")).is_none());
        assert!(Monitor::of(None, None).is_none());
    }

    /// A request a stand-in received.
    #[derive(Debug, Clone)]
    struct Received {
        method: String,
        path: String,
        authorization: Option<String>,
        content_type: Option<String>,
        body: String,
    }

    /// Statuses to answer with, each with its `Retry-After`.
    type Script = VecDeque<(u16, Option<&'static str>)>;

    /// The monitor's 400 body to a push with `notify`.
    const NOTIFY_REFUSED: &str =
        r#"{"error":"notify is no longer read: send threshold \">0\" to alarm on every event"}"#;

    /// The error the monitor answers 400 with to a push it refuses whole: an
    /// event with `notify`, which it no longer reads, or with a `threshold` it
    /// can't read. A `null` threshold is none.
    fn monitor_refusal(body: &str) -> Option<String> {
        let refused = |error: &str| Some(json!({ "error": error }).to_string());
        let Ok(event) = serde_json::from_str::<Value>(body) else {
            return refused("the body is not JSON");
        };
        if event.get("notify").is_some() {
            return Some(NOTIFY_REFUSED.to_string());
        }
        match event.get("threshold") {
            None | Some(Value::Null) => None,
            Some(Value::String(threshold)) => threshold_refusal(threshold).and_then(|error| refused(&error)),
            Some(_) => refused("threshold must be a string"),
        }
    }

    /// Why the monitor refuses a threshold, in its order and words: it reads
    /// `>0`, or `>N/<window>` with N at most 100000 and the window a count of
    /// `s`, `m`, `h` or `d` from 1s to 7d, N and the count 1 to 7 digits.
    fn threshold_refusal(threshold: &str) -> Option<String> {
        const SHAPE: &str = "threshold must be \">0\", or \">N/<window>\" such as \">20/1h\"";
        let digits = |text: &str| (1..=7).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_digit());
        let Some(rest) = threshold.strip_prefix('>') else { return Some(SHAPE.into()) };
        let (count, window) = match rest.split_once('/') {
            Some((count, window)) => (count, Some(window)),
            None => (rest, None),
        };
        if !digits(count) {
            return Some(SHAPE.into());
        }
        let over: u64 = count.parse().ok()?;
        if over > 100_000 {
            return Some("a threshold's N is at most 100000".into());
        }
        let Some(window) = window else {
            return (over > 0).then(|| format!("a threshold over 0 needs a window: \">{over}/1h\" alarms once more than {over} come within an hour"));
        };
        let unit_ms: u64 = match window.bytes().last() {
            Some(b's') => 1_000,
            Some(b'm') => 60_000,
            Some(b'h') => 3_600_000,
            Some(b'd') => 86_400_000,
            _ => return Some(SHAPE.into()),
        };
        let count = &window[..window.len() - 1];
        if !digits(count) {
            return Some(SHAPE.into());
        }
        let window_ms = count.parse::<u64>().ok()? * unit_ms;
        (!(1_000..=7 * 86_400_000).contains(&window_ms)).then(|| "a threshold's window is 1s to 7d".into())
    }

    /// A local HTTP server standing in for the monitor or the webhook: it
    /// records every request and answers from its script, then with
    /// `otherwise`. The monitor's, at `/events`, first refuses what the
    /// monitor refuses (see [`monitor_refusal`]).
    struct StandIn {
        url: String,
        received: Arc<Mutex<Vec<Received>>>,
        script: Arc<Mutex<Script>>,
    }

    impl StandIn {
        async fn start(path: &str, otherwise: u16) -> StandIn {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}{path}", listener.local_addr().unwrap());
            let received = Arc::new(Mutex::new(Vec::new()));
            let script = Arc::new(Mutex::new(VecDeque::new()));
            let (log, answers) = (Arc::clone(&received), Arc::clone(&script));
            let monitor = path == "/events";
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let (log, answers) = (Arc::clone(&log), Arc::clone(&answers));
                    let service = service_fn(move |request: Request<Incoming>| {
                        let (log, answers) = (Arc::clone(&log), Arc::clone(&answers));
                        async move {
                            let header = |name: &str| {
                                request.headers().get(name).map(|value| value.to_str().unwrap().to_string())
                            };
                            let (authorization, content_type) = (header("authorization"), header("content-type"));
                            let (method, path) = (request.method().to_string(), request.uri().path().to_string());
                            let bytes = request.into_body().collect().await?.to_bytes();
                            let body = String::from_utf8(bytes.to_vec()).unwrap();
                            let refused = if monitor { monitor_refusal(&body) } else { None };
                            log.lock().unwrap().push(Received { method, path, authorization, content_type, body });
                            let (status, retry_after, said) = match refused {
                                Some(error) => (400, None, error),
                                None => {
                                    let next = answers.lock().unwrap().pop_front();
                                    let (status, retry_after) = next.unwrap_or((otherwise, None));
                                    (status, retry_after, "{}".to_string())
                                }
                            };
                            let mut response = Response::builder().status(status);
                            if let Some(seconds) = retry_after {
                                response = response.header("Retry-After", seconds);
                            }
                            Ok::<_, hyper::Error>(response.body(Full::new(Bytes::from(said))).unwrap())
                        }
                    });
                    let connection =
                        hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                    tokio::spawn(connection);
                }
            });
            StandIn { url, received, script }
        }

        fn answer(&self, status: u16, retry_after: Option<&'static str>) {
            self.script.lock().unwrap().push_back((status, retry_after));
        }

        fn received(&self) -> Vec<Received> {
            self.received.lock().unwrap().clone()
        }

        fn descriptions(&self) -> Vec<String> {
            self.received()
                .iter()
                .map(|post| {
                    let body: Value = serde_json::from_str(&post.body).unwrap();
                    body["embeds"][0]["description"].as_str().unwrap().to_string()
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn the_monitor_stand_in_refuses_notify_and_a_malformed_threshold_as_the_monitor_does() {
        let monitor = StandIn::start("/events", 202).await;
        let answer = |event: Value| {
            let request = http_client().post(&monitor.url).body(event.to_string());
            async move {
                let response = request.send().await.unwrap();
                (response.status().as_u16(), response.text().await.unwrap())
            }
        };
        let notify = answer(json!({ "kind": "panic", "notify": true, "threshold": ">0" })).await;
        assert_eq!(notify, (400, NOTIFY_REFUSED.to_string()));
        assert_eq!(answer(json!({ "kind": "panic" })).await.0, 202, "no threshold");
        assert_eq!(answer(json!({ "threshold": null })).await.0, 202, "a null threshold is none");
        for threshold in [">0", ">00", ">20/1h", ">0/7d", ">100000/1s", ">0100000/0000001h", ">1/168h", ">1/10080m", ">1/604800s"] {
            assert_eq!(answer(json!({ "threshold": threshold })).await.0, 202, "{threshold}");
        }
        let shape = "threshold must be \">0\", or \">N/<window>\" such as \">20/1h\"";
        let window = "a threshold's window is 1s to 7d";
        for (threshold, error) in [
            (">12345678/1h", shape),
            (">1/1w", shape),
            (">1/h", shape),
            (">/1h", shape),
            ("> 0", shape),
            (">0 ", shape),
            ("0", shape),
            ("", shape),
            (">1/1é", shape),
            (">1", "a threshold over 0 needs a window: \">1/1h\" alarms once more than 1 come within an hour"),
            (">5", "a threshold over 0 needs a window: \">5/1h\" alarms once more than 5 come within an hour"),
            (">100000", "a threshold over 0 needs a window: \">100000/1h\" alarms once more than 100000 come within an hour"),
            (">100001/1h", "a threshold's N is at most 100000"),
            (">1234567/1234567s", "a threshold's N is at most 100000"),
            (">1/0s", window),
            (">1/8d", window),
            (">1/169h", window),
            (">1/10081m", window),
            (">1/1234567s", window),
        ] {
            let refused = answer(json!({ "threshold": threshold })).await;
            assert_eq!(refused, (400, json!({ "error": error }).to_string()), "{threshold}");
        }
        assert_eq!(answer(json!({ "threshold": 0 })).await, (400, json!({ "error": "threshold must be a string" }).to_string()));
    }

    /// A listener that takes connections and never answers.
    async fn silent_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        url
    }

    /// A port nothing listens on.
    async fn closed_url() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/events", listener.local_addr().unwrap());
        drop(listener);
        url
    }

    const TOKEN: &str = "fake-token-12345";

    fn quick_outbox() -> Outbox {
        Outbox::new(Duration::from_millis(500), Duration::from_millis(50), MAX_PUSHES)
    }

    fn settings(monitor_url: &str, webhook: &StandIn) -> Settings {
        Settings {
            webhook: Some(webhook.url.clone()),
            monitor: Some(Monitor { url: monitor_url.to_string(), token: TOKEN.to_string() }),
        }
    }

    async fn monitor_and_webhook() -> (StandIn, StandIn) {
        (StandIn::start("/events", 202).await, StandIn::start("/alarm", 204).await)
    }

    fn send_failed(error: &str) -> Alarm {
        Alarm::error("send.failed", "Mail Send Failed", format!("**Error:** {error}")).detail(error)
    }

    fn event_of(request: &Received) -> Value {
        serde_json::from_str(&request.body).unwrap()
    }

    #[tokio::test]
    async fn an_alarm_the_monitor_takes_is_pushed_as_an_event_and_not_posted_to_the_webhook() {
        let (monitor, webhook) = monitor_and_webhook().await;
        let alarm = Alarm::error("smtp.server_error", "SMTP Server Error", "**Port:** 25\n**Error:** Error: boom")
            .detail("boom")
            .field("port", 25);
        quick_outbox().deliver(&settings(&monitor.url, &webhook), alarm).await;

        let received = monitor.received();
        assert_eq!(received.len(), 1);
        let push = &received[0];
        assert_eq!((push.method.as_str(), push.path.as_str()), ("POST", "/events"));
        assert_eq!(push.authorization.as_deref(), Some("Bearer fake-token-12345"));
        assert_eq!(push.content_type.as_deref(), Some("application/json"));
        let mut event = event_of(push);
        let id = event.as_object_mut().unwrap().remove("id").unwrap();
        assert!(crate::util::is_uuid(id.as_str().unwrap()), "{id}");
        assert_eq!(
            event,
            json!({
                "kind": "smtp.server_error",
                "severity": "error",
                "title": "SMTP Server Error",
                "detail": "boom",
                "key": "SMTP Server Error",
                "fields": { "port": 25 },
                "threshold": ">0",
            })
        );
        assert!(webhook.received().is_empty());
    }

    #[tokio::test]
    async fn an_unreachable_monitor_falls_back_to_the_webhook() {
        let webhook = StandIn::start("/alarm", 204).await;
        quick_outbox().deliver(&settings(&closed_url().await, &webhook), send_failed("boom")).await;

        let posts = webhook.received();
        assert_eq!(posts.len(), 1);
        let body: Value = serde_json::from_str(&posts[0].body).unwrap();
        assert_eq!(body["embeds"][0]["title"], "🚨 Mail Server Error: Mail Send Failed");
        assert_eq!(body["embeds"][0]["description"], "**Error:** boom");
    }

    #[tokio::test]
    async fn a_monitor_refusal_falls_back_to_the_webhook_without_a_retry() {
        for status in [400, 401, 404] {
            let (monitor, webhook) = monitor_and_webhook().await;
            monitor.answer(status, None);
            quick_outbox().deliver(&settings(&monitor.url, &webhook), send_failed("boom")).await;
            let seen = (status, monitor.received().len(), webhook.descriptions());
            assert_eq!(seen, (status, 1, vec!["**Error:** boom".to_string()]));
        }
    }

    #[tokio::test]
    async fn a_5xx_is_retried_once_with_the_same_id_then_falls_back() {
        let (monitor, webhook) = monitor_and_webhook().await;
        monitor.answer(500, None);
        monitor.answer(500, None);
        quick_outbox().deliver(&settings(&monitor.url, &webhook), send_failed("boom")).await;

        let pushes = monitor.received();
        assert_eq!(pushes.len(), 2);
        assert_eq!(event_of(&pushes[0]), event_of(&pushes[1]));
        assert_eq!(webhook.descriptions(), ["**Error:** boom"]);
    }

    #[tokio::test]
    async fn a_503_is_retried_at_once_and_its_retry_after_holds_nothing_back() {
        let (monitor, webhook) = monitor_and_webhook().await;
        monitor.answer(503, Some("3600"));
        monitor.answer(503, Some("3600"));
        let outbox = quick_outbox();
        let settings = settings(&monitor.url, &webhook);
        outbox.deliver(&settings, send_failed("over the cap")).await;
        outbox.deliver(&settings, send_failed("taken").key("taken")).await;

        let details: Vec<Value> = monitor.received().iter().map(|push| event_of(push)["detail"].clone()).collect();
        assert_eq!(details, [json!("over the cap"), json!("over the cap"), json!("taken")]);
        assert_eq!(webhook.descriptions(), ["**Error:** over the cap"]);
    }

    #[tokio::test]
    async fn a_retry_the_monitor_takes_is_not_posted_to_the_webhook() {
        let (monitor, webhook) = monitor_and_webhook().await;
        monitor.answer(503, None);
        quick_outbox().deliver(&settings(&monitor.url, &webhook), send_failed("boom")).await;

        assert_eq!(monitor.received().len(), 2);
        assert!(webhook.received().is_empty());
    }

    #[tokio::test]
    async fn a_monitor_that_does_not_answer_is_given_up_on_after_the_retry() {
        let webhook = StandIn::start("/alarm", 204).await;
        let outbox = Outbox::new(Duration::from_millis(300), Duration::from_millis(100), MAX_PUSHES);

        let started = Instant::now();
        outbox.deliver(&settings(&silent_url().await, &webhook), send_failed("boom")).await;
        let elapsed = started.elapsed();
        assert!(elapsed >= Duration::from_millis(700), "two timeouts and the delay: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert_eq!(webhook.descriptions(), ["**Error:** boom"]);
    }

    /// An alarm whose event does not alarm alone (a windowed threshold), with
    /// a cooldown key of its own.
    fn quiet(error: &str) -> Alarm {
        let mut alarm = send_failed(error).key(error);
        alarm.threshold = ">20/1h";
        alarm
    }

    #[tokio::test]
    async fn a_429_holds_pushes_back_for_its_retry_after_and_drops_only_what_does_not_alarm_alone() {
        let (monitor, webhook) = monitor_and_webhook().await;
        monitor.answer(429, Some("1"));
        let outbox = quick_outbox();
        let settings = settings(&monitor.url, &webhook);

        let started = Instant::now();
        outbox.deliver(&settings, quiet("refused")).await;
        outbox.deliver(&settings, quiet("held back")).await;
        outbox.deliver(&settings, send_failed("alarms alone")).await;
        assert_eq!(monitor.received().len(), 1, "nothing is pushed while held back");
        assert_eq!(webhook.descriptions(), ["**Error:** alarms alone"]);

        tokio::time::sleep(Duration::from_millis(1100).saturating_sub(started.elapsed())).await;
        outbox.deliver(&settings, quiet("after")).await;
        let pushes = monitor.received();
        assert_eq!(pushes.len(), 2);
        let event = event_of(&pushes[1]);
        assert_eq!((&event["detail"], &event["threshold"]), (&json!("after"), &json!(">20/1h")));
        assert_eq!(webhook.descriptions(), ["**Error:** alarms alone"]);
    }

    #[tokio::test]
    async fn a_429_without_a_readable_retry_after_holds_a_minute_and_none_holds_past_a_day() {
        for (retry_after, held_s) in [
            (None, DEFAULT_HOLD_S),
            (Some("Wed, 21 Oct 2026 07:28:00 GMT"), DEFAULT_HOLD_S),
            (Some("99999999999999999999999"), DEFAULT_HOLD_S),
            (Some("86401"), MAX_HOLD_S),
            (Some("18446744073709551615"), MAX_HOLD_S),
        ] {
            let (monitor, webhook) = monitor_and_webhook().await;
            monitor.answer(429, retry_after);
            let outbox = quick_outbox();
            let before = js::now_ms();
            outbox.deliver(&settings(&monitor.url, &webhook), send_failed("boom")).await;
            let after = js::now_ms();
            let until = outbox.held_back_until_ms.load(Ordering::Relaxed);
            let held = 1000 * held_s as i64;
            assert!((before + held..=after + held).contains(&until), "{retry_after:?}: {}", until - before);
        }
    }

    #[tokio::test]
    async fn a_monitor_url_that_is_not_http_falls_back_at_once_without_a_retry() {
        let webhook = StandIn::start("/alarm", 204).await;
        let outbox = Outbox::new(Duration::from_secs(10), Duration::from_secs(10), MAX_PUSHES);

        let started = Instant::now();
        for url in ["ftp://monitor.example/events", "monitor.example/events"] {
            outbox.deliver(&settings(url, &webhook), send_failed(url).key(url)).await;
        }
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(
            webhook.descriptions(),
            ["**Error:** ftp://monitor.example/events", "**Error:** monitor.example/events"]
        );
    }

    #[test]
    fn a_failed_push_is_logged_once_a_minute_saying_where_the_alarm_goes() {
        let outbox = quick_outbox();
        let monitor = || Some(Monitor { url: "http://monitor/events".to_string(), token: TOKEN.to_string() });
        let with_webhook = Settings { webhook: Some("http://webhook/alarm".to_string()), monitor: monitor() };
        let without = Settings { webhook: None, monitor: monitor() };
        let alarm = send_failed("boom");
        assert_eq!(
            outbox.report_failure(&with_webhook, &alarm, "answered 500"),
            Some("Monitor push failed; the alarm goes to DISCORD_ALARM_WEBHOOK")
        );
        assert_eq!(outbox.report_failure(&without, &alarm, "answered 500"), None, "logged a minute ago");
        assert_eq!(
            quick_outbox().report_failure(&without, &alarm, "answered 500"),
            Some("Monitor push failed; with no DISCORD_ALARM_WEBHOOK set, the alarm is lost")
        );
    }

    #[test]
    fn a_report_is_due_at_first_then_once_a_minute_with_the_count_since_the_last() {
        let report = Report::default();
        let start = 1_000_000_000_000;
        assert_eq!(report.count(start), Some(1));
        assert_eq!(report.count(start + 1), None);
        assert_eq!(report.count(start + REPORT_EVERY_MS - 1), None);
        assert_eq!(report.count(start + REPORT_EVERY_MS), Some(3));
        assert_eq!(report.count(start + REPORT_EVERY_MS + 1), None);
        assert_eq!(report.count(start + 2 * REPORT_EVERY_MS), Some(2));
    }

    #[tokio::test]
    async fn a_429_to_an_alarm_that_alarms_alone_goes_to_the_webhook() {
        let (monitor, webhook) = monitor_and_webhook().await;
        monitor.answer(429, Some("60"));
        quick_outbox().deliver(&settings(&monitor.url, &webhook), send_failed("boom")).await;

        assert_eq!(monitor.received().len(), 1);
        assert_eq!(webhook.descriptions(), ["**Error:** boom"]);
    }

    #[tokio::test]
    async fn the_webhook_fallback_keeps_one_post_per_key_a_minute() {
        let (monitor, webhook) = monitor_and_webhook().await;
        let outbox = quick_outbox();
        let settings = settings(&monitor.url, &webhook);
        for _ in 0..3 {
            monitor.answer(404, None);
        }
        outbox.deliver(&settings, send_failed("first")).await;
        outbox.deliver(&settings, send_failed("second")).await;
        outbox.deliver(&settings, send_failed("other key").key("another")).await;

        assert_eq!(monitor.received().len(), 3, "every alarm is pushed");
        assert_eq!(webhook.descriptions(), ["**Error:** first", "**Error:** other key"]);
    }

    #[tokio::test]
    async fn a_push_past_the_in_flight_bound_goes_to_the_webhook_at_once() {
        let webhook = StandIn::start("/alarm", 204).await;
        let outbox = Arc::new(Outbox::new(Duration::from_secs(10), Duration::from_millis(50), 1));
        let settings = Arc::new(settings(&silent_url().await, &webhook));

        let (first_outbox, first_settings) = (Arc::clone(&outbox), Arc::clone(&settings));
        let first = tokio::spawn(async move { first_outbox.deliver(&first_settings, send_failed("stuck")).await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        outbox.deliver(&settings, send_failed("second").key("second")).await;
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(webhook.descriptions(), ["**Error:** second"]);
        first.abort();
    }

    #[tokio::test]
    async fn without_the_monitor_settings_the_webhook_gets_the_alarm_as_before() {
        let webhook = StandIn::start("/alarm", 204).await;
        let outbox = quick_outbox();
        let settings = Settings { webhook: Some(webhook.url.clone()), monitor: None };
        let description: Vec<u16> = "**Message:** half ".encode_utf16().chain([0xd83d]).collect();
        outbox.deliver(&settings, Alarm::error("client.js_error", "Client JS Error", description.clone())).await;
        outbox.deliver(&settings, Alarm::error("client.js_error", "Client JS Error", "again")).await;

        let posts = webhook.received();
        assert_eq!(posts.len(), 1, "one post per key a minute");
        let (method, path, content_type) = (&posts[0].method, &posts[0].path, posts[0].content_type.as_deref());
        assert_eq!((method.as_str(), path.as_str(), content_type), ("POST", "/alarm", Some("application/json")));
        // A lone surrogate is no JSON serde_json reads, so the time is found as text.
        let stamp = posts[0].body.split("\"timestamp\":\"").nth(1).and_then(|rest| rest.split('"').next()).unwrap();
        assert_eq!(posts[0].body, alarm_body("Client JS Error", &description, js::date_parse(stamp).unwrap()));
    }
}
