//! Delivery straight to each recipient's mail server over SMTP: for a domain
//! whose owner chose it in Settings › Domains, and for mail Mailgun won't
//! send (its domain isn't set up there, or the key can't send for it). Off
//! unless `SMTP_FALLBACK` is `true`.
//!
//! Each message gets one attempt and there is no queue: a server that defers
//! the mail (a 4xx answer) or can't be reached fails it for its recipients,
//! and the person sending is told why.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;

use super::dkim::DkimKey;
use super::mailgun::{split_addresses, MailgunMessage, MailgunResponse};
use super::outgoing_mime::{compose, split_mailbox, written_bound, Framing};
use crate::alarm::Alarm;
use crate::domains::{domain_of_address, mail_exchangers, mail_servers_of, normalize_domain_name, served_zone};
use crate::{env, logger};

const SMTP_PORT: u16 = 25;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a reply may take. RFC 5321 §4.5.3.2 allows minutes; a person is
/// waiting on this one.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the reply to the end of the message may take: the server checks
/// the whole message before it answers.
const DATA_END_TIMEOUT: Duration = Duration::from_secs(60);
/// The largest message this server delivers itself, as written out with
/// its attachments in base64: Mailgun's own limit, so the fallback carries
/// no mail Mailgun wouldn't have.
pub const MESSAGE_MAX_BYTES: usize = 25 * 1024 * 1024;
/// How much of the messages it delivers itself this server holds at once,
/// in KiB. Each is held whole until every recipient's server has answered,
/// which can take minutes, so this is one message of the largest size or
/// many smaller ones; the rest wait their turn. The server's memory is
/// small (128 MB in the stack it runs in), and the SMTP server may hold
/// incoming messages at the same time.
const HELD_BUDGET_KIB: usize = MESSAGE_MAX_BYTES / 1024;
/// How long a message waits for its turn before its send fails.
const DELIVERY_WAIT: Duration = Duration::from_secs(30);
/// The longest reply line read. RFC 5321 §4.5.3.1.5 sets 512 octets.
const MAX_REPLY_LINE: u64 = 2048;
/// The most lines one reply may have.
const MAX_REPLY_LINES: usize = 100;
/// How much of a server's answer a reason carries.
const REASON_MAX_CHARS: usize = 300;

/// Where every message goes instead of the recipients' own mail servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relay {
    pub host: String,
    pub port: u16,
}

/// `host` or `host:port`; port 25 when none is given.
fn parse_relay(value: &str) -> Result<Relay, String> {
    let value = value.trim();
    let (host, port) = match value.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| format!("SMTP_RELAY {value:?} has no valid port"))?),
        None => (value, SMTP_PORT),
    };
    if host.is_empty() || host.contains(|c: char| c.is_whitespace() || c == ':') {
        return Err(format!("SMTP_RELAY {value:?} is not a host name"));
    }
    Ok(Relay { host: host.to_lowercase(), port })
}

/// How this server delivers mail itself.
#[derive(Debug)]
pub struct DirectDelivery {
    /// The name it greets each server with.
    helo: String,
    relay: Option<Relay>,
    dkim: Option<DkimKey>,
}

impl DirectDelivery {
    /// The settings: `None` unless `SMTP_FALLBACK` is `true`, and an error
    /// when it is and another setting can't be used.
    ///
    /// - `SMTP_HELO_NAME`: the name to greet with. By default the served
    ///   zone's own mail server, as its MX record names it, which is the
    ///   name the address's PTR record should give back.
    /// - `SMTP_RELAY`: `host[:port]` to hand every message to instead.
    /// - `DKIM_SELECTOR` and `DKIM_PRIVATE_KEY`: the key that signs.
    pub async fn from_env() -> Result<Option<DirectDelivery>, String> {
        if !DirectDelivery::enabled() {
            return Ok(None);
        }
        let relay = env::non_empty("SMTP_RELAY").map(|value| parse_relay(&value)).transpose()?;
        let dkim = DkimKey::from_env()?;
        let helo = match env::non_empty("SMTP_HELO_NAME") {
            Some(name) => normalize_domain_name(&name).ok_or(format!("SMTP_HELO_NAME {name:?} is not a host name"))?,
            None => own_host_name().await,
        };
        Ok(Some(DirectDelivery { helo, relay, dkim }))
    }

    /// [`DirectDelivery::from_env`], with a setting that can't be used
    /// logged and alarmed, as only whoever runs the server can fix it:
    /// `None` then, as when `SMTP_FALLBACK` is off.
    pub async fn from_env_or_alarm() -> Option<DirectDelivery> {
        match DirectDelivery::from_env().await {
            Ok(direct) => direct,
            Err(reason) => {
                logger::error("SMTP_FALLBACK is on but can't be used", json!({ "reason": reason }));
                unusable_alarm(&reason).spawn();
                None
            }
        }
    }

    /// Whether this server delivers mail itself at all: `SMTP_FALLBACK` is
    /// `true`. Reads no other setting, so a setting that can't be used only
    /// shows when a send reads them ([`DirectDelivery::from_env`]).
    pub fn enabled() -> bool {
        env::var("SMTP_FALLBACK").as_deref() == Some("true")
    }

    /// The name this server greets with, which the SPF record of a domain it
    /// delivers for names as `a:<helo>`.
    pub fn helo(&self) -> &str {
        &self.helo
    }

    pub fn dkim(&self) -> Option<&DkimKey> {
        self.dkim.as_ref()
    }

    /// The SPF mechanism naming where this server's mail reaches the
    /// recipients' servers from: the relay when `SMTP_RELAY` names one, and
    /// this server by its HELO name otherwise. An IPv4 address is named as
    /// one, a host name by its A records.
    pub fn spf_term(&self) -> String {
        let host = self.relay.as_ref().map_or(self.helo.as_str(), |relay| relay.host.as_str());
        match host.parse::<std::net::Ipv4Addr>() {
            Ok(address) => format!("ip4:{address}"),
            Err(_) => format!("a:{host}"),
        }
    }

    /// Delivers `message` to each of its recipients' mail servers, signed
    /// for `sending_domain`. Succeeds when any recipient took it; the rest
    /// are logged and alarmed. Fails with [`DirectDeliveryError`] when none
    /// did.
    pub async fn deliver(&self, sending_domain: &str, message: &MailgunMessage) -> anyhow::Result<MailgunResponse> {
        let sender = split_mailbox(&message.from).1.to_string();
        let (recipients, unaddressable): (Vec<String>, Vec<String>) =
            envelope_recipients(message).into_iter().partition(|address| is_envelope_address(address));
        let mut undelivered: Vec<Undelivered> = unaddressable
            .into_iter()
            .map(|address| Undelivered { address, reason: "this is not an address mail can go to".to_string() })
            .collect();
        if !is_envelope_address(&sender) {
            let reason = format!("{sender:?} is not an address mail can come from");
            undelivered.extend(recipients.into_iter().map(|address| Undelivered { address, reason: reason.clone() }));
            return Err(DirectDeliveryError { undelivered }.into());
        }
        let size = written_bound(message).await?;
        if size > MESSAGE_MAX_BYTES {
            return Err(MessageTooLargeError { size }.into());
        }
        let _held = hold(held_budget(), size, DELIVERY_WAIT).await?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let message_id = format!("<{id}@{sending_domain}>");
        let now = chrono::Utc::now();
        let date = now.to_rfc2822();
        let boundary = format!("=_{id}");
        let framing = Framing { message_id: &message_id, date: &date, boundary: &boundary };
        let signing = self.dkim.as_ref().map(|key| (key, sending_domain, now.timestamp()));
        let data = smtp_data(message, &framing, signing).await?;

        let routes = self.routes(recipients);
        let attempts = routes.iter().map(|(domain, recipients)| self.deliver_to_domain(domain, recipients, &sender, &data));
        let outcomes: Vec<Outcome> = futures_util::future::join_all(attempts).await.into_iter().flatten().collect();
        let (delivered, refused): (Vec<Outcome>, Vec<Outcome>) =
            outcomes.into_iter().partition(|outcome| outcome.refusal.is_none());
        undelivered.extend(
            refused
                .into_iter()
                .map(|outcome| Undelivered { address: outcome.address, reason: outcome.refusal.unwrap_or_default() }),
        );
        let (response, alarm) = settle(&message_id, delivered.len(), undelivered)?;
        if let Some(alarm) = alarm {
            logger::error("Some recipients were not delivered over SMTP", json!({ "domain": sending_domain }));
            alarm.spawn();
        }
        logger::info("Delivered over SMTP", json!({ "domain": sending_domain, "recipients": delivered.len() }));
        Ok(response)
    }

    /// The recipients by the domain whose mail servers take them, or all
    /// together when a relay takes everything.
    fn routes(&self, recipients: Vec<String>) -> BTreeMap<String, Vec<String>> {
        let mut routes: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for recipient in recipients {
            let domain = if self.relay.is_some() { String::new() } else { domain_of_address(&recipient) };
            routes.entry(domain).or_default().push(recipient);
        }
        routes
    }

    /// Delivers to `recipients`, whose addresses are all at `domain`.
    async fn deliver_to_domain(&self, domain: &str, recipients: &[String], sender: &str, data: &[u8]) -> Vec<Outcome> {
        match self.hosts_for(domain).await {
            Ok(hosts) => self.deliver_through(domain, &hosts, recipients, sender, data).await,
            Err(reason) => refuse_all(recipients, &reason),
        }
    }

    /// The servers that take mail for `domain`, most preferred first, or
    /// why there are none.
    async fn hosts_for(&self, domain: &str) -> Result<Vec<(String, u16)>, String> {
        if let Some(relay) = &self.relay {
            return Ok(vec![(relay.host.clone(), relay.port)]);
        }
        if domain.is_empty() {
            return Err("this is not an email address".to_string());
        }
        match mail_exchangers(domain).await {
            None => Err(format!("DNS could not say which server takes mail for {domain}")),
            Some(hosts) if hosts.is_empty() => Err(format!("{domain} takes no mail")),
            Some(hosts) => Ok(hosts.into_iter().map(|host| (host, SMTP_PORT)).collect()),
        }
    }

    /// Delivers through the first of `hosts` that can take the mail now.
    async fn deliver_through(
        &self,
        domain: &str,
        hosts: &[(String, u16)],
        recipients: &[String],
        sender: &str,
        data: &[u8],
    ) -> Vec<Outcome> {
        let mut last = String::new();
        for (host, port) in hosts {
            let attempt = match self.transaction(host, *port, true, sender, recipients, data).await {
                // A server whose TLS this client can't speak still takes
                // mail in the clear.
                Err(Failed::Tls(_)) => self.transaction(host, *port, false, sender, recipients, data).await,
                attempt => attempt,
            };
            let reason = match attempt {
                Ok(outcomes) => {
                    log_outcomes(domain, host, &outcomes);
                    return outcomes;
                }
                Err(Failed::Refused(reason)) => return refuse_all(recipients, &reason),
                Err(Failed::TryNext(reason) | Failed::Tls(reason)) => reason,
            };
            logger::warn("A mail server could not take mail", json!({ "domain": domain, "host": host, "reason": reason }));
            last = reason;
        }
        refuse_all(recipients, &last)
    }

    /// One SMTP session with `host`, with STARTTLS when it offers it and
    /// `tls` allows. Answers per recipient once the server has answered for
    /// each, and fails when the session ended before that.
    async fn transaction(
        &self,
        host: &str,
        port: u16,
        tls: bool,
        sender: &str,
        recipients: &[String],
        data: &[u8],
    ) -> Result<Vec<Outcome>, Failed> {
        let stream = match timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port))).await {
            Err(_) => return Err(Failed::TryNext(format!("{host} did not answer"))),
            Ok(Err(error)) => return Err(Failed::TryNext(format!("couldn't connect to {host}: {error}"))),
            Ok(Ok(stream)) => stream,
        };
        let mut session = Session::new(Box::new(stream), host);
        session.reply(REPLY_TIMEOUT).await?.expect(220, host)?;
        let extensions = session.greet(&self.helo).await?;
        let offers_tls = extensions.iter().any(|extension| extension.eq_ignore_ascii_case("STARTTLS"));
        // A server that offers TLS and then won't start it still takes mail
        // in the clear.
        if tls && offers_tls && session.command("STARTTLS").await?.code == 220 {
            session = session.start_tls().await?;
            session.greet(&self.helo).await?;
        }

        session.command(&format!("MAIL FROM:<{sender}>")).await?.expect(250, host)?;
        let mut outcomes = Vec::with_capacity(recipients.len());
        let mut accepted = Vec::new();
        for recipient in recipients {
            let answer = session.command(&format!("RCPT TO:<{recipient}>")).await?;
            if matches!(answer.code, 250 | 251) {
                accepted.push(recipient.clone());
            } else {
                outcomes.push(Outcome { address: recipient.clone(), refusal: Some(answer.reason(host)) });
            }
        }
        if accepted.is_empty() {
            session.quit().await;
            return Ok(outcomes);
        }

        // Past this point another server could deliver a second copy: a
        // failure is the recipients' answer, not a reason to try the next.
        let accepted_with = |refusal: Option<String>| {
            accepted.iter().map(move |address| Outcome { address: address.clone(), refusal: refusal.clone() })
        };
        let answer = match session.command("DATA").await {
            Ok(answer) => answer,
            Err(failed) => {
                outcomes.extend(accepted_with(Some(failed.reason())));
                return Ok(outcomes);
            }
        };
        if answer.code != 354 {
            outcomes.extend(accepted_with(Some(answer.reason(host))));
            session.quit().await;
            return Ok(outcomes);
        }
        let ended = match session.write(data).await {
            Ok(()) => session.reply(DATA_END_TIMEOUT).await,
            Err(failed) => Err(failed),
        };
        match ended {
            Ok(answer) if answer.code == 250 => outcomes.extend(accepted_with(None)),
            Ok(answer) => outcomes.extend(accepted_with(Some(answer.reason(host)))),
            Err(_) => outcomes.extend(accepted_with(Some(format!("{host} stopped answering before it took the mail")))),
        }
        session.quit().await;
        Ok(outcomes)
    }
}

/// Whether `address` can go in `MAIL FROM:<…>` or `RCPT TO:<…>` as it is:
/// `local@domain`, with nothing that would end the command or the brackets.
fn is_envelope_address(address: &str) -> bool {
    let Some((local, domain)) = address.rsplit_once('@') else { return false };
    !local.is_empty()
        && !domain.is_empty()
        && address.len() <= 254
        && !address.chars().any(|c| c.is_control() || c.is_whitespace() || c == '<' || c == '>')
}

/// Every address the message goes to, To, Cc and Bcc, each once.
fn envelope_recipients(message: &MailgunMessage) -> Vec<String> {
    let listed = message.to.iter().cloned().chain(split_addresses(message.cc.as_deref())).chain(split_addresses(message.bcc.as_deref()));
    let mut recipients: Vec<String> = Vec::new();
    for entry in listed {
        let address = split_mailbox(&entry).1.to_string();
        if !address.is_empty() && !recipients.iter().any(|known| known.eq_ignore_ascii_case(&address)) {
            recipients.push(address);
        }
    }
    recipients
}

/// `message` as SMTP's DATA carries it: composed, signed with the key for
/// the domain at the time when `signing` has them, dot-stuffed and ended.
/// One buffer holds it from the first part composed to the end of data.
async fn smtp_data(
    message: &MailgunMessage,
    framing: &Framing<'_>,
    signing: Option<(&DkimKey, &str, i64)>,
) -> std::io::Result<Vec<u8>> {
    let composed = compose(message, framing).await?;
    let signature =
        signing.map(|(key, domain, timestamp)| key.sign(domain, &composed.headers, &composed.body, timestamp));
    Ok(dot_stuffed(composed.into_bytes(signature.as_deref())))
}

/// The message as DATA sends it: a line that starts with a dot gets a
/// second one (RFC 5321 §4.5.2), and a line with a lone dot ends it.
fn dot_stuffed(mut message: Vec<u8>) -> Vec<u8> {
    // Base64 never starts a line with a dot: a message is usually ended in
    // place, without a second copy.
    if message.first() == Some(&b'.') || message.windows(2).any(|pair| pair == b"\n.") {
        let mut out = Vec::with_capacity(message.len() + 64);
        let mut line_start = true;
        for byte in message {
            if line_start && byte == b'.' {
                out.push(b'.');
            }
            out.push(byte);
            line_start = byte == b'\n';
        }
        message = out;
    }
    if !message.ends_with(b"\r\n") {
        message.extend_from_slice(b"\r\n");
    }
    message.extend_from_slice(b".\r\n");
    message
}

/// What became of one recipient: `refusal` is why it wasn't delivered.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    address: String,
    refusal: Option<String>,
}

fn refuse_all(recipients: &[String], reason: &str) -> Vec<Outcome> {
    recipients.iter().map(|address| Outcome { address: address.clone(), refusal: Some(reason.to_string()) }).collect()
}

fn log_outcomes(domain: &str, host: &str, outcomes: &[Outcome]) {
    let refused = outcomes.iter().filter(|outcome| outcome.refusal.is_some()).count();
    let context = json!({ "domain": domain, "host": host, "delivered": outcomes.len() - refused, "refused": refused });
    if refused == 0 {
        logger::info("A mail server took the mail", context);
    } else {
        logger::warn("A mail server refused recipients", context);
    }
}

/// A recipient the mail did not reach, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undelivered {
    pub address: String,
    pub reason: String,
}

impl std::fmt::Display for Undelivered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.address, self.reason)
    }
}

/// The KiB of [`HELD_BUDGET_KIB`] not held now. Tokio's semaphore grants
/// in order of asking, a large request included, so a large message is
/// never passed over by smaller ones forever.
fn held_budget() -> &'static Semaphore {
    static BUDGET: OnceLock<Semaphore> = OnceLock::new();
    BUDGET.get_or_init(|| Semaphore::new(HELD_BUDGET_KIB))
}

/// Holds `size` bytes of `budget` (whole KiB, at least one) until the permit
/// is dropped, however the delivery ends. Waits up to `wait` for them; a
/// message larger than the whole budget must be refused before this.
async fn hold(budget: &Semaphore, size: usize, wait: Duration) -> anyhow::Result<SemaphorePermit<'_>> {
    let kib = u32::try_from(size.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
    match timeout(wait, budget.acquire_many(kib)).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(closed)) => Err(closed.into()),
        Err(_) => anyhow::bail!("other mail delivered over SMTP took the memory this message needs for {}s", wait.as_secs()),
    }
}

/// The message is larger than this server delivers itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageTooLargeError {
    /// How many bytes it comes to written out, at most.
    pub size: usize,
}

impl MessageTooLargeError {
    /// What the person sending sees.
    pub fn user_message(&self) -> String {
        const MEGABYTE: usize = 1024 * 1024;
        // Tenths rounded up, so that a mail just over the most never reads
        // as the most itself.
        let tenths = self.size.saturating_mul(10).div_ceil(MEGABYTE);
        format!(
            "This mail is too large for this server to send: with its attachments encoded it comes to {}.{} MB, \
             and the most is {} MB. Send it with smaller or fewer attachments.",
            tenths / 10,
            tenths % 10,
            MESSAGE_MAX_BYTES / MEGABYTE
        )
    }
}

impl std::fmt::Display for MessageTooLargeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for MessageTooLargeError {}

/// What a delivery that reached `delivered` recipients comes to: when none,
/// the error naming each and why; otherwise the send's response, and when
/// some missed it, the alarm naming them, as the send itself succeeds.
fn settle(
    message_id: &str,
    delivered: usize,
    undelivered: Vec<Undelivered>,
) -> Result<(MailgunResponse, Option<Alarm>), DirectDeliveryError> {
    if delivered == 0 {
        return Err(DirectDeliveryError { undelivered });
    }
    let alarm = (!undelivered.is_empty()).then(|| {
        let list = undelivered.iter().map(Undelivered::to_string).collect::<Vec<_>>().join("\n");
        Alarm::error("send.direct_partial", "Mail Send Partially Failed", format!("**Undelivered:**\n{list}"))
            .field("count", undelivered.len())
    });
    let response = MailgunResponse {
        status: 250,
        id: Some(json!(message_id)),
        message: Some(json!("Delivered over SMTP")),
    };
    Ok((response, alarm))
}

/// No recipient took the mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectDeliveryError {
    pub undelivered: Vec<Undelivered>,
}

impl DirectDeliveryError {
    /// What the person sending sees.
    pub fn user_message(&self) -> String {
        if self.undelivered.is_empty() {
            return "Couldn't deliver this mail: it has no recipient.".to_string();
        }
        let reasons: Vec<String> = self.undelivered.iter().map(Undelivered::to_string).collect();
        format!("Couldn't deliver this mail to {}", reasons.join("; "))
    }
}

impl std::fmt::Display for DirectDeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.user_message())
    }
}

impl std::error::Error for DirectDeliveryError {}

/// Why a session ended before every recipient had an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Failed {
    /// The server can't take mail now; the domain's next server may.
    TryNext(String),
    /// The TLS handshake failed; the same server may take it in the clear.
    Tls(String),
    /// The server refused the sender for good.
    Refused(String),
}

impl Failed {
    fn reason(self) -> String {
        match self {
            Failed::TryNext(reason) | Failed::Tls(reason) | Failed::Refused(reason) => reason,
        }
    }
}

/// A server's reply: its code, and the text of each line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Reply {
    code: u16,
    lines: Vec<String>,
}

impl Reply {
    /// The reply as a reason the sender is shown, cut short.
    fn reason(&self, host: &str) -> String {
        let text = self.lines.iter().map(|line| line.trim()).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" ");
        let reason = format!("{host} answered {} {text}", self.code);
        let reason = reason.trim_end();
        match reason.char_indices().nth(REASON_MAX_CHARS) {
            Some((cut, _)) => format!("{}…", &reason[..cut]),
            None => reason.to_string(),
        }
    }

    /// The reply when it has the code wanted; a failure otherwise: one to
    /// try the next server on for a 4xx, final for a 5xx.
    fn expect(self, code: u16, host: &str) -> Result<Reply, Failed> {
        match self.code {
            wanted if wanted == code => Ok(self),
            500..=599 => Err(Failed::Refused(self.reason(host))),
            _ => Err(Failed::TryNext(self.reason(host))),
        }
    }
}

/// One line of a reply: its code, whether more lines follow, and its text.
fn parse_reply_line(line: &str) -> Option<(u16, bool, &str)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let code = line.get(..3)?;
    if !code.bytes().all(|byte| byte.is_ascii_digit()) || !(b'2'..=b'5').contains(&code.as_bytes()[0]) {
        return None;
    }
    let (more, text) = match line.as_bytes().get(3) {
        None => (false, ""),
        Some(b' ') => (false, &line[4..]),
        Some(b'-') => (true, &line[4..]),
        Some(_) => return None,
    };
    Some((code.parse().ok()?, more, text))
}

trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

/// A connection to one server.
struct Session {
    stream: BufReader<Box<dyn Stream>>,
    host: String,
}

impl Session {
    fn new(stream: Box<dyn Stream>, host: &str) -> Session {
        Session { stream: BufReader::new(stream), host: host.to_string() }
    }

    fn lost(host: &str) -> Failed {
        Failed::TryNext(format!("{host} closed the connection"))
    }

    async fn reply(&mut self, wait: Duration) -> Result<Reply, Failed> {
        let host = self.host.as_str();
        let stream = &mut self.stream;
        let read = async {
            let mut lines = Vec::new();
            loop {
                let mut line = Vec::new();
                let read = (&mut *stream).take(MAX_REPLY_LINE).read_until(b'\n', &mut line).await;
                if read.map_err(|_| Session::lost(host))? == 0 {
                    return Err(Session::lost(host));
                }
                let text = String::from_utf8_lossy(&line);
                let Some((code, more, text)) = parse_reply_line(&text) else {
                    return Err(Failed::TryNext(format!("{host} answered in a way this server can't read")));
                };
                lines.push(text.to_string());
                if !more {
                    return Ok(Reply { code, lines });
                }
                if lines.len() >= MAX_REPLY_LINES {
                    return Err(Failed::TryNext(format!("{host} answered at too great a length")));
                }
            }
        };
        match timeout(wait, read).await {
            Ok(reply) => reply,
            Err(_) => Err(Failed::TryNext(format!("{host} stopped answering"))),
        }
    }

    async fn write(&mut self, bytes: &[u8]) -> Result<(), Failed> {
        let stream = self.stream.get_mut();
        let written = async {
            stream.write_all(bytes).await?;
            stream.flush().await
        };
        match timeout(DATA_END_TIMEOUT, written).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(Session::lost(&self.host)),
        }
    }

    async fn command(&mut self, command: &str) -> Result<Reply, Failed> {
        self.write(format!("{command}\r\n").as_bytes()).await?;
        self.reply(REPLY_TIMEOUT).await
    }

    /// EHLO, or HELO for a server that doesn't know EHLO; the extensions it
    /// names.
    async fn greet(&mut self, helo: &str) -> Result<Vec<String>, Failed> {
        let answer = self.command(&format!("EHLO {helo}")).await?;
        if answer.code == 250 {
            return Ok(answer.lines.into_iter().skip(1).map(|line| line.trim().to_string()).collect());
        }
        self.command(&format!("HELO {helo}")).await?.expect(250, &self.host.clone())?;
        Ok(Vec::new())
    }

    /// Turns the connection into TLS. The server's certificate isn't
    /// checked: mail servers rarely hold one for the name an MX record
    /// gives, and encrypting without checking still beats sending in the
    /// clear (RFC 7435).
    async fn start_tls(self) -> Result<Session, Failed> {
        let host = self.host;
        if !self.stream.buffer().is_empty() {
            // Anything sent before the handshake could have been injected.
            return Err(Failed::TryNext(format!("{host} answered out of turn")));
        }
        let name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| Failed::Tls(format!("{host} is not a name TLS can check")))?;
        let handshake = crate::tls::insecure_connector().connect(name, self.stream.into_inner());
        match timeout(REPLY_TIMEOUT, handshake).await {
            Ok(Ok(stream)) => Ok(Session::new(Box::new(stream), &host)),
            Ok(Err(error)) => Err(Failed::Tls(format!("TLS with {host} failed: {error}"))),
            Err(_) => Err(Failed::Tls(format!("TLS with {host} did not finish"))),
        }
    }

    /// Ends the session politely, without waiting long for the answer.
    async fn quit(mut self) {
        let _ = timeout(Duration::from_secs(5), self.command("QUIT")).await;
    }
}

/// The name of this server's own mail host: the served zone's most
/// preferred MX host, or the zone itself when DNS doesn't name one.
async fn own_host_name() -> String {
    let zone = served_zone();
    let named = mail_servers_of(&zone).await.and_then(|servers| servers.into_iter().next());
    named.and_then(|server| normalize_domain_name(&server.host)).unwrap_or(zone)
}

/// The alarm for a setting of mail this server delivers itself that can't
/// be used: until it is fixed, a domain set to SMTP sends through Mailgun,
/// and a send Mailgun refuses fails.
fn unusable_alarm(reason: &str) -> Alarm {
    Alarm::error(
        "send.direct_unusable",
        "SMTP Delivery Can't Be Used",
        format!(
            "**Reason:** {reason}\n\nSMTP_FALLBACK is on, but this server can't deliver mail itself. \
             Until this is fixed, domains set to SMTP send through Mailgun, \
             and a send Mailgun refuses fails."
        ),
    )
    .detail(reason.to_string())
}

#[cfg(test)]
#[path = "smtp_delivery_tests.rs"]
mod tests;
