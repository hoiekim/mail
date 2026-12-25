//! Sending a mail and recording it in Sent.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use serde_json::{json, Map, Value};

use super::mailgun::{send_mailgun_mail, MailgunApiError, MailgunResponse};
use super::smtp_delivery::{DirectDeliveryError, MessageTooLargeError};
use super::receive::{save_buffer, save_mail, Attachment, AttachmentContent, Mail, MailAddress, MailAddressValue, MailUid};
use super::threading::{bare_message_id, stored_id_forms};
use super::util::get_text;
use super::validation::{validate_mail_data, MailValidationError};
use crate::alarm::Alarm;
use crate::domains::{default_domain, is_in_served_zone, owned_domain_names};
use crate::http::upload::UploadedFile;
use crate::mime::header::MAX_REFERENCE_IDS;
use crate::models::SignedUser;
use crate::imap::idle_manager;
use crate::database::repositories::mails::inbox_filing::{own_recipient, reserve_inbox_filing};
use crate::database::repositories::mails::thread::get_reference_ids_by_message_id;
use crate::database::repositories::mails::{get_account_uid_next, get_domain_uid_next};
use crate::users::AuthenticationMail;
use crate::util::get_domain;
use crate::{js, logger};

/// What the client asked to send. Each field keeps the JSON value it
/// arrived as, since what the server does with a value of the wrong type is
/// part of the behaviour; the shared model's defaults are applied.
#[derive(Debug, Clone, PartialEq)]
pub struct MailDataToSend {
    /// The local part of the From address; `""` when falsy.
    pub sender: Value,
    /// The domain of that address: one the sender owns. Absent, the sender's
    /// default domain. `send_mail` settles it to a string.
    pub sender_domain: Option<Value>,
    /// The From display name; `""` when falsy.
    pub sender_full_name: Value,
    /// `""` when falsy.
    pub to: Value,
    /// `None` when absent.
    pub cc: Option<Value>,
    pub bcc: Option<Value>,
    /// `"No Subject"` when falsy.
    pub subject: Value,
    /// `""` when falsy.
    pub html: Value,
    /// The plain-text part, when the sender wrote one: a mail written as
    /// plain text (the MCP connector's `send_mail`) keeps its line breaks and
    /// links. Absent, the text is read from `html`.
    pub text: Option<String>,
    pub in_reply_to: Option<Value>,
    /// Message-IDs of the conversation, oldest first, for `References`.
    pub references: Option<Vec<String>>,
}

fn or_default(value: Option<&Value>, default: &str) -> Value {
    match value {
        Some(value) if js::is_truthy(value) => value.clone(),
        _ => Value::String(default.to_string()),
    }
}

impl MailDataToSend {
    /// The fields of a request body. `references` is never read: the server
    /// works them out from the stored conversation.
    pub fn from_json(fields: &Map<String, Value>) -> MailDataToSend {
        MailDataToSend {
            sender: or_default(fields.get("sender"), ""),
            sender_domain: fields.get("senderDomain").cloned(),
            sender_full_name: or_default(fields.get("senderFullName"), ""),
            to: or_default(fields.get("to"), ""),
            cc: fields.get("cc").cloned(),
            bcc: fields.get("bcc").cloned(),
            subject: or_default(fields.get("subject"), "No Subject"),
            html: or_default(fields.get("html"), ""),
            text: None,
            in_reply_to: fields.get("inReplyTo").cloned(),
            references: None,
        }
    }

    pub fn to_list(&self) -> Option<&str> {
        self.to.as_str()
    }

    pub fn cc_list(&self) -> Option<&str> {
        self.cc.as_ref().and_then(Value::as_str)
    }

    pub fn bcc_list(&self) -> Option<&str> {
        self.bcc.as_ref().and_then(Value::as_str)
    }

    /// The plain-text part to send and store: the one written, else the text
    /// of `html`.
    pub fn plain_text(&self) -> anyhow::Result<String> {
        match &self.text {
            Some(text) => Ok(text.clone()),
            None => text_of_html(&self.html),
        }
    }

    /// The In-Reply-To to send and store: a non-empty string, else nothing.
    pub fn in_reply_to_text(&self) -> Option<String> {
        match &self.in_reply_to {
            Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
            _ => None,
        }
    }
}

impl From<AuthenticationMail> for MailDataToSend {
    fn from(mail: AuthenticationMail) -> MailDataToSend {
        let mut fields = Map::new();
        fields.insert("senderFullName".into(), json!(mail.sender_full_name));
        fields.insert("sender".into(), json!(mail.sender));
        fields.insert("to".into(), json!(mail.to));
        fields.insert("subject".into(), json!(mail.subject));
        fields.insert("html".into(), json!(mail.html));
        MailDataToSend::from_json(&fields)
    }
}

/// `String(value)` as JavaScript writes it.
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(_) => js::json_number_to_string(value).unwrap_or_default(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(|item| if item.is_null() { String::new() } else { js_string(item) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// The text a value of the `html` field is stored and sent as: a list as a
/// PostgreSQL array literal, an object as JSON. Kept as is: stored rows hold
/// it.
pub fn pg_text(value: &Value) -> String {
    fn element(value: &Value) -> String {
        match value {
            Value::Null => "NULL".to_string(),
            Value::Array(items) => format!("{{{}}}", items.iter().map(element).collect::<Vec<_>>().join(",")),
            other => {
                let text = match other {
                    Value::Object(_) => js::json_stringify(other),
                    _ => js_string(other),
                };
                format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
            }
        }
    }
    match value {
        Value::Array(_) => element(value),
        Value::Object(_) => js::json_stringify(value),
        other => js_string(other),
    }
}

/// The plain text of an `html` field. A non-empty list breaks the HTML
/// reader; any other non-string reads as empty.
pub fn text_of_html(html: &Value) -> anyhow::Result<String> {
    match html {
        Value::String(html) => Ok(get_text(html)),
        Value::Array(items) if !items.is_empty() => Err(anyhow::anyhow!(
            "html.substring is not a function. (In 'html.substring(sectionStart, i)', 'html.substring' is undefined)"
        )),
        _ => Ok(get_text("")),
    }
}

/// A send that failed after validation; the message is shown to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailSendingError(pub String);

impl std::fmt::Display for MailSendingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MailSendingError {}

/// Why [`send_mail`] did not send.
#[derive(Debug)]
pub enum SendMailError {
    /// Refused before anything went out (answered as a `failed` body).
    Validation(MailValidationError),
    /// Mailgun refused or could not be reached (answered as a `failed` body).
    Sending(MailSendingError),
    /// Anything else: a 500.
    Internal(anyhow::Error),
}

impl std::fmt::Display for SendMailError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendMailError::Validation(error) => error.fmt(f),
            SendMailError::Sending(error) => error.fmt(f),
            SendMailError::Internal(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SendMailError {}

/// Options of [`send_mail`].
#[derive(Debug, Clone, Copy)]
pub struct SendMailOptions {
    /// Whether the mail is also written to the sender's Sent mailbox. Off for
    /// transactional mail whose body carries a live credential.
    pub persist_to_sent_mailbox: bool,
}

impl Default for SendMailOptions {
    fn default() -> SendMailOptions {
        SendMailOptions { persist_to_sent_mailbox: true }
    }
}

/// What a failed send says about whose setup is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendingFailure {
    /// Mailgun has no sending domain of this name (404), for a domain outside
    /// the served zone: a user verified it here before the operator added it
    /// to Mailgun.
    DomainNotAdded,
    /// Mailgun refused to send for a domain outside the served zone (401 or
    /// 403): the domain isn't verified there yet, or `MAILGUN_KEY` can't send
    /// for it (a domain sending key sends for its own domain only).
    DomainNotAllowed,
    /// Any other failure, and every failure for the served zone or a name
    /// under it (every account's own domain, and every system mail): the
    /// operator's own Mailgun setup, or Mailgun itself.
    Fault,
}

fn classify_failure(status: Option<u16>, in_served_zone: bool) -> SendingFailure {
    match status {
        _ if in_served_zone => SendingFailure::Fault,
        Some(404) => SendingFailure::DomainNotAdded,
        Some(401 | 403) => SendingFailure::DomainNotAllowed,
        _ => SendingFailure::Fault,
    }
}

/// How often one domain's [`SendingFailure::DomainNotAllowed`] alarms at most.
const DOMAIN_ALARM_EVERY_MS: i64 = 24 * 60 * 60 * 1000;
/// How much of Mailgun's answer a log line or an alarm carries.
const FAILURE_DETAILS_MAX: usize = 300;

/// When each domain last alarmed as not allowed. In memory, so a restart may
/// alarm once more.
fn domain_alarms() -> &'static Mutex<HashMap<String, i64>> {
    static ALARMS: OnceLock<Mutex<HashMap<String, i64>>> = OnceLock::new();
    ALARMS.get_or_init(Default::default)
}

/// Whether `domain`'s alarm is due at `now_ms`: the first time, then once
/// [`DOMAIN_ALARM_EVERY_MS`] has passed. A due alarm is recorded, and
/// records older than that are dropped.
fn domain_alarm_due(last: &mut HashMap<String, i64>, domain: &str, now_ms: i64) -> bool {
    last.retain(|_, at| now_ms - *at < DOMAIN_ALARM_EVERY_MS);
    if last.contains_key(domain) {
        return false;
    }
    last.insert(domain.to_string(), now_ms);
    true
}

/// The log context of a failed send: the domain, and what Mailgun answered.
/// Neither the request nor its key is in it: Mailgun's answer is all that
/// [`MailgunApiError`] holds.
fn failure_context(error: &anyhow::Error, domain: &str) -> Value {
    match error.downcast_ref::<MailgunApiError>() {
        Some(api) => json!({
            "domain": domain,
            "status": api.status,
            "message": api.message,
            "details": js::utf16_truncate(&api.details, FAILURE_DETAILS_MAX),
        }),
        None => json!({ "domain": domain }),
    }
}

/// The "Mail Send Failed" alarm's text for the monitor: the error, then the
/// domain and what Mailgun answered.
fn failure_detail(error: &anyhow::Error, domain: &str) -> String {
    let mut detail = format!("{error}\nSending domain: {domain}");
    if let Some(api) = error.downcast_ref::<MailgunApiError>() {
        detail.push_str(&format!("\nStatus: {}", api.status));
        if !api.details.is_empty() {
            detail.push_str(&format!("\nDetails: {}", js::utf16_truncate(&api.details, FAILURE_DETAILS_MAX)));
        }
    }
    detail
}

/// The domain and what Mailgun answered, one line each, as an alarm's text
/// starts.
fn refusal_text(error: &anyhow::Error, domain: &str) -> String {
    let api = error.downcast_ref::<MailgunApiError>();
    let mut text = format!("**Domain:** {domain}\n**Error:** ");
    if let Some(api) = api {
        text.push_str(&format!("{} ", api.status));
    }
    text.push_str(&error.to_string());
    if let Some(api) = api.filter(|api| !api.details.is_empty()) {
        text.push_str(&format!("\n**Details:** {}", js::utf16_truncate(&api.details, FAILURE_DETAILS_MAX)));
    }
    text
}

/// The "Mail Domain Can't Send" alarm's whole text: the domain, what Mailgun
/// answered and what to check. The monitor and the webhook each carry one
/// text of an alarm (its detail and its description), so both get this one.
fn domain_refused_text(error: &anyhow::Error, domain: &str) -> String {
    refusal_text(error, domain)
        + "\nMailgun refused to send for this domain. Add and verify it in Mailgun, and check that \
           `MAILGUN_KEY` can send for it: a domain sending key sends for its own domain only. \
           This alarm repeats at most once a day per domain."
}

/// The alarm a failed send raises, if any. `alarmed` holds when each refused
/// custom domain last alarmed; one that is due is recorded in it at `now_ms`.
fn failure_alarm(
    error: &anyhow::Error,
    domain: &str,
    failure: SendingFailure,
    alarmed: &mut HashMap<String, i64>,
    now_ms: i64,
) -> Option<Alarm> {
    let status = error.downcast_ref::<MailgunApiError>().map(|api| api.status);
    match failure {
        SendingFailure::DomainNotAdded => None,
        SendingFailure::DomainNotAllowed => {
            if !domain_alarm_due(alarmed, domain, now_ms) {
                return None;
            }
            let text = domain_refused_text(error, domain);
            let alarm = Alarm::warning("send.domain_refused", "Mail Domain Can't Send", text.as_str())
                .key(format!("send.domain_refused:{domain}"))
                .detail(text)
                .field("domain", domain)
                .field("status", status);
            Some(alarm)
        }
        SendingFailure::Fault => {
            let alarm = Alarm::error("send.failed", "Mail Send Failed", format!("**Error:** {error}"))
                .detail(failure_detail(error, domain))
                .field("domain", domain)
                .field("status", status);
            Some(alarm)
        }
    }
}

/// Logs and alarms a failed send, and words it for the person who sent it.
///
/// Any user can verify a domain outside the served zone and send from it
/// before the operator has set it up in Mailgun, so Mailgun refusing that
/// domain is the domain's setup to finish, not an outage. A 404 (Mailgun has
/// no such domain) is logged at warn and never alarms. A 401 or 403 (Mailgun
/// has it but won't send for it, or the key can't) is logged at warn and
/// alarms as a warning once a day per domain, so a key that can't send for
/// custom domains still reaches the operator without paging on every send.
/// Every failure for the served zone alarms as an error, as does any other
/// failure.
fn sending_failure(error: &anyhow::Error, domain: &str) -> MailSendingError {
    if let Some(direct) = error.downcast_ref::<DirectDeliveryError>() {
        return undelivered_failure(direct, domain);
    }
    if let Some(too_large) = error.downcast_ref::<MessageTooLargeError>() {
        // The sender's to change. When Mailgun refused it first, that refusal
        // has alarmed already.
        logger::warn("Mail too large to deliver over SMTP", json!({ "domain": domain, "size": too_large.size }));
        return MailSendingError(too_large.user_message());
    }
    let status = error.downcast_ref::<MailgunApiError>().map(|api| api.status);
    let failure = classify_failure(status, is_in_served_zone(domain));
    let context = failure_context(error, domain);
    match failure {
        SendingFailure::DomainNotAdded => logger::warn_with("Mailgun has no sending domain for this send", context, error),
        SendingFailure::DomainNotAllowed => logger::warn_with("Mailgun refused to send for this domain", context, error),
        SendingFailure::Fault => logger::error_with("Email sending request failed", context, error),
    }
    let alarm = {
        let mut alarmed = domain_alarms().lock().unwrap_or_else(PoisonError::into_inner);
        failure_alarm(error, domain, failure, &mut alarmed, js::now_ms())
    };
    if let Some(alarm) = alarm {
        alarm.spawn();
    }
    match failure {
        SendingFailure::Fault => MailSendingError(sending_message(error)),
        SendingFailure::DomainNotAdded | SendingFailure::DomainNotAllowed => {
            MailSendingError(domain_not_ready_message(domain))
        }
    }
}

/// The alarm for mail that Mailgun refused and this server is delivering
/// itself (`SMTP_FALLBACK`), at most once a day per domain. The mail goes
/// out, but what made Mailgun refuse it (a revoked key, a domain dropped from
/// the account) is still the operator's to fix, and mail this server sends
/// itself is likelier to land in spam. A custom domain Mailgun doesn't have
/// alarms no more than when nothing delivers it ([`sending_failure`]); a
/// refusal for the served zone is an error, as it is there.
fn fallback_alarm(
    error: &anyhow::Error,
    domain: &str,
    failure: SendingFailure,
    alarmed: &mut HashMap<String, i64>,
    now_ms: i64,
) -> Option<Alarm> {
    if failure == SendingFailure::DomainNotAdded || !domain_alarm_due(alarmed, &format!("fallback:{domain}"), now_ms) {
        return None;
    }
    let text = refusal_text(error, domain)
        + "\nMailgun refused this mail, so this server is delivering it over SMTP itself. Check that the \
           domain is added and verified in Mailgun and that `MAILGUN_KEY` can send for it: mail this server \
           sends itself is likelier to land in spam. This alarm repeats at most once a day per domain.";
    let (title, kind) = ("Mail Sent Without Mailgun", "send.mailgun_bypassed");
    let alarm = match failure {
        SendingFailure::Fault => Alarm::error(kind, title, text.as_str()),
        _ => Alarm::warning(kind, title, text.as_str()),
    };
    let status = error.downcast_ref::<MailgunApiError>().map(|api| api.status);
    Some(alarm.key(format!("{kind}:{domain}")).detail(text).field("domain", domain).field("status", status))
}

/// Alarms that Mailgun refused `error` for good and this server is about to
/// deliver the mail itself; see [`fallback_alarm`]. The caller logs it.
pub(crate) fn alarm_fallback(error: &anyhow::Error, domain: &str) {
    let status = error.downcast_ref::<MailgunApiError>().map(|api| api.status);
    let failure = classify_failure(status, is_in_served_zone(domain));
    let alarm = {
        let mut alarmed = domain_alarms().lock().unwrap_or_else(PoisonError::into_inner);
        fallback_alarm(error, domain, failure, &mut alarmed, js::now_ms())
    };
    if let Some(alarm) = alarm {
        alarm.spawn();
    }
}

/// The alarm for mail this server delivered itself, because its domain's
/// owner chose SMTP or Mailgun refused it, that no recipient's server took,
/// at most once a day per domain: a server that turns this one away
/// may be the operator's DNS to fix, but a mistyped address is the sender's.
fn undelivered_alarm(
    direct: &DirectDeliveryError,
    domain: &str,
    alarmed: &mut HashMap<String, i64>,
    now_ms: i64,
) -> Option<Alarm> {
    if !domain_alarm_due(alarmed, &format!("direct:{domain}"), now_ms) {
        return None;
    }
    let reasons: Vec<String> = direct.undelivered.iter().map(ToString::to_string).collect();
    let text = format!(
        "**Domain:** {domain}\n**Undelivered:**\n{}\nThis server delivered this mail itself over SMTP, but no \
         recipient's server took it. Check the server's PTR record, and the SPF and DKIM \
         records under Settings › Domains. This alarm repeats at most once a day per domain.",
        reasons.join("\n")
    );
    let alarm = Alarm::warning("send.direct_undelivered", "Mail Not Delivered", text.as_str())
        .key(format!("send.direct_undelivered:{domain}"))
        .detail(text)
        .field("domain", domain)
        .field("count", direct.undelivered.len());
    Some(alarm)
}

/// Logs and alarms mail that no recipient's server took, and words it with
/// what each server answered: the sender may have mistyped an address.
fn undelivered_failure(direct: &DirectDeliveryError, domain: &str) -> MailSendingError {
    logger::warn(
        "No recipient's server took mail delivered over SMTP",
        json!({ "domain": domain, "count": direct.undelivered.len() }),
    );
    let alarm = {
        let mut alarmed = domain_alarms().lock().unwrap_or_else(PoisonError::into_inner);
        undelivered_alarm(direct, domain, &mut alarmed, js::now_ms())
    };
    if let Some(alarm) = alarm {
        alarm.spawn();
    }
    MailSendingError(direct.user_message())
}

/// What the sender sees when their domain isn't set up in Mailgun yet.
fn domain_not_ready_message(domain: &str) -> String {
    format!("This server can't send from {domain} yet. Finish its sending setup in Settings › Domains.")
}

/// Sends mail from this server itself rather than from a user: the sign-up
/// and password-reset links. It goes out from `<sender>@<EMAIL_DOMAIN>` and is
/// stored nowhere, so the link it carries is readable only by its recipient.
/// Any failure is an error (the route's 500).
pub async fn send_system_mail(mail: AuthenticationMail) -> anyhow::Result<()> {
    let mut mail = MailDataToSend::from(mail);
    validate_mail_data(&mail).map_err(anyhow::Error::new)?;
    let domain = get_domain();
    mail.sender_domain = Some(Value::String(domain.clone()));
    match send_mailgun_mail(&domain, &mail, &[]).await {
        Ok(_) => Ok(()),
        Err(error) => Err(anyhow::Error::new(sending_failure(&error, &domain))),
    }
}

/// The message the user sees for a failed delivery.
fn sending_message(error: &anyhow::Error) -> String {
    let generic = "Failed to send email. Please try again.".to_string();
    let Some(api) = error.downcast_ref::<MailgunApiError>() else {
        return generic;
    };
    match api.status {
        401 | 403 => "Email service not configured correctly".to_string(),
        400 if api.message.is_empty() => "Invalid email request".to_string(),
        400 => api.message.clone(),
        429 => "Too many requests. Please try again later.".to_string(),
        _ if api.details == "socket hang up" && !api.message.is_empty() => api.message.clone(),
        _ => generic,
    }
}

/// The domain a send names: `senderDomain` trimmed and lower-cased, `None`
/// when it is absent or empty. A value of another type fails, worded as
/// JavaScript's `.trim()` fails on it.
fn named_sender_domain(mail: &MailDataToSend) -> Result<Option<String>, SendMailError> {
    match &mail.sender_domain {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(domain)) => Ok(Some(js::trim(domain).to_lowercase()).filter(|domain| !domain.is_empty())),
        Some(_) => Err(SendMailError::Internal(anyhow::anyhow!("mailToSend.senderDomain?.trim is not a function"))),
    }
}

/// Sends `mail` from `user` through Mailgun and, unless told otherwise,
/// stores the sender's copy in Sent. A failure to store the copy is logged
/// and alarmed, never reported: the recipients already have the mail.
pub async fn send_mail(
    user: &SignedUser,
    mut mail: MailDataToSend,
    files: &[UploadedFile],
    options: SendMailOptions,
) -> Result<Option<MailgunResponse>, SendMailError> {
    validate_mail_data(&mail).map_err(SendMailError::Validation)?;

    // A user sends only from a domain they own: a viewer reads a domain and
    // never sends as it, and nobody sends as a domain they hold no role on.
    let owned = owned_domain_names(&user.id).await.map_err(|error| SendMailError::Internal(error.into()))?;
    let domain = match named_sender_domain(&mail)? {
        Some(domain) => Some(domain),
        None => default_domain(&owned, &user.username),
    };
    let domain = match domain {
        Some(domain) if owned.contains(&domain) => domain,
        Some(domain) => {
            return Err(SendMailError::Validation(MailValidationError(format!("You can't send from {domain}."))))
        }
        None => {
            return Err(SendMailError::Validation(MailValidationError("You have no domain to send from.".into())))
        }
    };
    mail.sender_domain = Some(Value::String(domain.clone()));

    if let Some(in_reply_to) = mail.in_reply_to.clone().filter(js::is_truthy) {
        // Mail appended over IMAP stores its Message-ID without brackets, and
        // a bare id isn't a valid msg-id in a header.
        let Value::String(in_reply_to) = in_reply_to else {
            return Err(SendMailError::Internal(anyhow::anyhow!("inReplyTo.trim is not a function")));
        };
        let bracketed = bracketed_message_id(&in_reply_to);
        mail.references = match mail.references.take().filter(|ids| !ids.is_empty()) {
            Some(ids) => Some(ids.iter().map(|id| bracketed_message_id(id)).collect()),
            None => Some(thread_references(&user.id, &bracketed).await),
        };
        mail.in_reply_to = Some(Value::String(bracketed));
    }

    let response = match send_mailgun_mail(&domain, &mail, files).await {
        Ok(response) => response,
        Err(error) => return Err(SendMailError::Sending(sending_failure(&error, &domain))),
    };
    if !options.persist_to_sent_mailbox {
        return Ok(response);
    }

    let mailgun_id = response.as_ref().and_then(|response| response.id.clone()).filter(js::is_truthy);
    let provider_id = mailgun_id.as_ref().map(js_string);
    let mailgun_id_json = mailgun_id.clone().unwrap_or(Value::Null);
    let sent_mail = match get_sent_mail(user, &mail, provider_id.as_deref(), files, &owned).await {
        Ok(sent_mail) => sent_mail,
        Err(error) => {
            logger::error_with(
                "Mailgun accepted the send but building the local Sent record failed",
                json!({ "mailgunMessageId": mailgun_id_json }),
                &error,
            );
            let shown = mailgun_id.as_ref().map(js_string).unwrap_or_else(|| "unknown".to_string());
            Alarm::error(
                "send.save_failed",
                "Mail Send Save Failed",
                format!("**Error:** {error}\n**Mailgun message-id:** {shown}"),
            )
            .detail(error.to_string())
            .field("mailgun_message_id", mailgun_id.as_ref().map(js_string))
            .spawn();
            return Ok(response);
        }
    };
    match save_mail(&sent_mail, Some(&user.id), None).await {
        Ok(Some(_)) => notify_inbox_filing(user, &sent_mail),
        Ok(None) => {}
        Err(error) => {
            // save_mail already alarmed and dumped the mail.
            logger::error_with(
                "Mailgun accepted the send but local Sent-record save failed — recipient got the mail, per-mailbox mapping missing",
                json!({ "mailgunMessageId": mailgun_id_json }),
                &error,
            );
        }
    }
    Ok(response)
}

/// Tells the sender's IDLE sessions on INBOX and on the account box of a mail
/// they addressed to themselves that it arrived there, as a delivery would.
/// A send is no news to a session on a Sent view, as before. Spawned: each
/// session re-reads its mailbox in its turn, and the send's answer does not
/// wait for that.
fn notify_inbox_filing(user: &SignedUser, sent_mail: &Mail) {
    let Some(filing) = &sent_mail.inbox_filing else {
        return;
    };
    let usernames = vec![user.username.clone()];
    let mailboxes: Vec<String> = filing.mailbox.iter().cloned().collect();
    tokio::spawn(async move {
        idle_manager::notify_new_mail(&usernames, Some(&mailboxes)).await;
    });
}

/// A comma-separated address list as stored: trimmed, empty items dropped,
/// each address lower-cased.
pub fn parse_address_list(list: &str) -> Vec<MailAddressValue> {
    list.split(',')
        .map(js::trim)
        .filter(|address| !address.is_empty())
        .map(|address| MailAddressValue::new(address.to_lowercase(), None))
        .collect()
}

/// A stored recipient header, or `None` for an empty list so the column
/// stays NULL.
pub fn address_field(list: Option<&str>) -> Option<MailAddress> {
    let list = list.filter(|list| !list.is_empty())?;
    Some(MailAddress { value: parse_address_list(list), text: list.to_string() })
}

/// Every address the submission was delivered to, across To, Cc and Bcc.
pub fn envelope_recipients(lists: &[Option<&str>]) -> Vec<MailAddressValue> {
    let joined: Vec<&str> = lists.iter().flatten().copied().filter(|list| !list.is_empty()).collect();
    parse_address_list(&joined.join(","))
}

/// A Message-ID in the `<id>` form headers require.
pub fn bracketed_message_id(id: &str) -> String {
    format!("<{}>", bare_message_id(id))
}

/// The Message-ID stored on the Sent copy. Mailgun's id already names a domain
/// and is the one recipients see, so it is kept as given; a bare token, or no
/// id at all, gets one minted on the user's domain.
pub fn sent_message_id(provider_id: Option<&str>, user_domain: &str) -> String {
    let bare = provider_id.map(bare_message_id).unwrap_or_default();
    if bare.contains('@') {
        return format!("<{bare}>");
    }
    if bare.is_empty() {
        return format!("<{}@{user_domain}>", uuid::Uuid::new_v4());
    }
    format!("<{bare}@{user_domain}>")
}

/// The `References` of a reply from the given earlier References: those ids
/// bracketed, without the answered id, then the answered id, the last 50.
pub fn build_references(earlier: &[String], answered: &str) -> Vec<String> {
    let answered = bracketed_message_id(answered);
    let mut ids: Vec<String> =
        earlier.iter().map(|id| bracketed_message_id(id)).filter(|id| *id != answered).collect();
    ids.push(answered);
    let skip = ids.len().saturating_sub(MAX_REFERENCE_IDS);
    ids.split_off(skip)
}

/// The `References` for a reply: the answered message's own References plus
/// its Message-ID, so the reply stays in the conversation. A failed lookup
/// still threads the reply under the message it answers.
pub async fn thread_references(user_id: &str, in_reply_to: &str) -> Vec<String> {
    let answered = bracketed_message_id(in_reply_to);
    let earlier = match get_reference_ids_by_message_id(user_id, &stored_id_forms([answered.as_str()])).await {
        Ok(ids) => ids.unwrap_or_default(),
        Err(error) => {
            logger::warn_with("Couldn't read the answered mail's References", json!({}), &error);
            Vec::new()
        }
    };
    build_references(&earlier, &answered)
}

async fn attachments_to_save(files: &[UploadedFile]) -> anyhow::Result<Vec<Attachment>> {
    let mut attachments = Vec::with_capacity(files.len());
    for file in files {
        let bytes = tokio::fs::read(&file.temp_file_path).await?;
        attachments.push(Attachment {
            content: AttachmentContent { data: save_buffer(&bytes).await? },
            filename: file.name.clone(),
            content_type: file.mimetype.clone(),
            size: file.size,
        });
    }
    Ok(attachments)
}

/// The sender's copy of a sent mail, under the Message-ID Mailgun gave it.
/// A mail addressed to one of the sender's own addresses, on the domains
/// they own (`owned`), is filed into INBOX too ([`own_recipient`]).
async fn get_sent_mail(
    user: &SignedUser,
    mail: &MailDataToSend,
    provider_id: Option<&str>,
    files: &[UploadedFile],
    owned: &[String],
) -> anyhow::Result<Mail> {
    let text = mail.plain_text()?;
    // `send_mail` has already settled the domain to one the user owns.
    let user_domain = mail.sender_domain.as_ref().and_then(Value::as_str).unwrap_or_default().to_string();
    let from_email = format!("{}@{user_domain}", js_string(&mail.sender)).to_lowercase();
    let attachments = attachments_to_save(files).await?;
    let envelope_to = envelope_recipients(&[mail.to_list(), mail.cc_list(), mail.bcc_list()]);
    let own_address = own_recipient(envelope_to.iter().map(|recipient| recipient.address.as_str()), owned);
    let filing = async {
        match &own_address {
            Some(address) => reserve_inbox_filing(&user.id, address).await.map(Some),
            None => Ok(None),
        }
    };
    let (domain_uid, account_uid, inbox_filing) =
        tokio::join!(get_domain_uid_next(&user.id, true), get_account_uid_next(&user.id, &from_email, true), filing);
    let uid = MailUid { domain: domain_uid?, account: account_uid? };

    let name = Some(mail.sender_full_name.clone()).filter(js::is_truthy);
    let sender = MailAddressValue::new(from_email.clone(), name.clone());
    let from_text = match &name {
        Some(name) => format!("{} <{from_email}>", js_string(name)),
        None => from_email.clone(),
    };
    Ok(Mail {
        subject: pg_text(&mail.subject),
        text,
        html: pg_text(&mail.html),
        date: js::now_iso(),
        attachments,
        message_id: sent_message_id(provider_id, &user_domain),
        from: Some(MailAddress { value: vec![sender.clone()], text: from_text }),
        to: address_field(mail.to_list()),
        cc: address_field(mail.cc_list()),
        bcc: address_field(mail.bcc_list()),
        envelope_from: Some(vec![sender.clone()]),
        envelope_to,
        reply_to: Some(MailAddress { value: vec![sender], text: from_email }),
        read: true,
        sent: true,
        saved: false,
        in_reply_to: mail.in_reply_to_text(),
        references: mail.references.clone(),
        uid,
        inbox_filing: inbox_filing?,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_model_defaults_fill_falsy_fields() {
        let mail = MailDataToSend::from_json(json!({ "sender": 0, "to": null, "subject": "", "html": false }).as_object().unwrap());
        assert_eq!(mail.sender, json!(""));
        assert_eq!(mail.to, json!(""));
        assert_eq!(mail.subject, json!("No Subject"));
        assert_eq!(mail.html, json!(""));
        assert_eq!(mail.cc, None);
        let mail = MailDataToSend::from_json(json!({ "cc": null, "references": ["<x>"] }).as_object().unwrap());
        assert_eq!(mail.cc, Some(Value::Null));
        assert_eq!(mail.references, None);
    }

    #[test]
    fn the_text_part_is_the_written_text_else_the_text_of_the_html() {
        let mut mail = MailDataToSend::from_json(json!({ "html": "<p>Hi there</p>" }).as_object().unwrap());
        assert_eq!(mail.text, None);
        assert_eq!(mail.plain_text().unwrap(), "Hi there");
        mail.text = Some("Hi\nthere https://a.example/b".into());
        assert_eq!(mail.plain_text().unwrap(), "Hi\nthere https://a.example/b");
    }

    #[test]
    fn values_coerce_to_strings_as_javascript_does() {
        assert_eq!(js_string(&json!(5)), "5");
        assert_eq!(js_string(&json!(1.5)), "1.5");
        assert_eq!(js_string(&json!(true)), "true");
        assert_eq!(js_string(&json!(["A", null, ["b", 1]])), "A,,b,1");
        assert_eq!(js_string(&json!({ "a": 1 })), "[object Object]");
        assert_eq!(pg_text(&json!(["a", "b\"c"])), r#"{"a","b\"c"}"#);
        assert_eq!(pg_text(&json!({ "a": 1 })), r#"{"a":1}"#);
        assert_eq!(pg_text(&json!(5)), "5");
    }

    #[test]
    fn only_a_non_empty_list_breaks_the_text_of_the_html() {
        assert!(text_of_html(&json!(["<p>x</p>"])).is_err());
        assert_eq!(text_of_html(&json!([])).unwrap(), get_text(""));
        assert_eq!(text_of_html(&json!(5)).unwrap(), get_text(""));
        assert_eq!(text_of_html(&json!("<p>Hello</p>")).unwrap(), get_text("<p>Hello</p>"));
    }

    #[test]
    fn stored_addresses_are_lower_cased_and_the_text_kept_as_typed() {
        let field = address_field(Some(" A@X.Example , ,b@y.example")).unwrap();
        assert_eq!(field.text, " A@X.Example , ,b@y.example");
        let values: Vec<Value> = field.value.iter().map(MailAddressValue::to_json).collect();
        assert_eq!(values, vec![json!({ "address": "a@x.example" }), json!({ "address": "b@y.example" })]);
        assert_eq!(address_field(Some("")), None);
        assert_eq!(address_field(None), None);
        // A list of only separators is kept as an empty list.
        assert_eq!(address_field(Some(" , ")).unwrap().value, vec![]);
        let envelope = envelope_recipients(&[Some("a@x"), None, Some(""), Some("B@y, c@z")]);
        let addresses: Vec<&str> = envelope.iter().map(|v| v.address.as_str()).collect();
        assert_eq!(addresses, vec!["a@x", "b@y", "c@z"]);
    }

    #[test]
    fn references_end_with_the_answered_id_once_and_keep_the_last_fifty() {
        assert_eq!(bracketed_message_id(" a@x "), "<a@x>");
        assert_eq!(bracketed_message_id("<a@x>"), "<a@x>");
        let earlier = vec!["root@x".to_string(), "<a@x>".to_string(), "<mid@x>".to_string()];
        assert_eq!(build_references(&earlier, "a@x"), vec!["<root@x>", "<mid@x>", "<a@x>"]);
        assert_eq!(build_references(&[], "<a@x>"), vec!["<a@x>"]);
        let long: Vec<String> = (0..60).map(|i| format!("id{i}@x")).collect();
        let built = build_references(&long, "last@x");
        assert_eq!(built.len(), 50);
        assert_eq!(built[0], "<id11@x>");
        assert_eq!(built[49], "<last@x>");
    }

    #[test]
    fn the_sent_copy_keeps_mailguns_id_and_mints_one_only_without_a_domain() {
        assert_eq!(sent_message_id(Some("<abc@mail.test>"), "u.mail.test"), "<abc@mail.test>");
        assert_eq!(sent_message_id(Some(" abc@mail.test "), "u.mail.test"), "<abc@mail.test>");
        assert_eq!(sent_message_id(Some("bare-id"), "u.mail.test"), "<bare-id@u.mail.test>");
        for missing in [None, Some(""), Some("  ")] {
            let minted = sent_message_id(missing, "u.mail.test");
            let token = minted.strip_prefix('<').and_then(|m| m.strip_suffix("@u.mail.test>")).unwrap();
            assert!(uuid::Uuid::parse_str(token).is_ok(), "{minted}");
        }
    }

    #[test]
    fn delivery_failures_are_worded_for_the_user() {
        let wording = |status: u16, message: &str| {
            sending_message(&anyhow::Error::new(MailgunApiError { status, message: message.into(), details: String::new() }))
        };
        assert_eq!(wording(401, "Unauthorized"), "Email service not configured correctly");
        assert_eq!(wording(403, "Forbidden"), "Email service not configured correctly");
        assert_eq!(wording(400, "custom"), "custom");
        assert_eq!(wording(400, "ECONNREFUSED"), "ECONNREFUSED");
        assert_eq!(wording(429, "x"), "Too many requests. Please try again later.");
        assert_eq!(wording(500, "x"), "Failed to send email. Please try again.");
        assert_eq!(sending_message(&anyhow::anyhow!("other")), "Failed to send email. Please try again.");
    }

    fn api_error(status: u16, message: &str, details: &str) -> anyhow::Error {
        anyhow::Error::new(MailgunApiError { status, message: message.into(), details: details.into() })
    }

    #[test]
    fn a_refusal_is_the_custom_domains_setup_only_outside_the_served_zone() {
        use SendingFailure::*;
        assert_eq!(classify_failure(Some(404), false), DomainNotAdded);
        assert_eq!(classify_failure(Some(401), false), DomainNotAllowed);
        assert_eq!(classify_failure(Some(403), false), DomainNotAllowed);
        for status in [401, 403, 404, 500] {
            assert_eq!(classify_failure(Some(status), true), Fault, "{status} in the zone");
        }
        for status in [Some(400), Some(402), Some(429), Some(500), Some(503), None] {
            assert_eq!(classify_failure(status, false), Fault, "{status:?} outside the zone");
        }
    }

    #[test]
    fn a_refused_domain_alarms_once_a_day() {
        let day = DOMAIN_ALARM_EVERY_MS;
        let mut last = HashMap::new();
        assert!(domain_alarm_due(&mut last, "a.example.org", 1_000));
        assert!(!domain_alarm_due(&mut last, "a.example.org", 1_000 + day - 1));
        assert!(domain_alarm_due(&mut last, "b.example.org", 2_000), "each domain has its own day");
        assert!(domain_alarm_due(&mut last, "a.example.org", 1_000 + day));
        // b's record is a day old by then and is dropped, so the map stays small.
        assert!(domain_alarm_due(&mut last, "c.example.org", 2_000 + day));
        assert_eq!(last.keys().cloned().collect::<std::collections::BTreeSet<_>>(), ["a.example.org", "c.example.org"].map(String::from).into());
    }

    #[test]
    fn a_failure_is_logged_with_its_domain_and_mailguns_answer() {
        let long = "x".repeat(FAILURE_DETAILS_MAX + 50);
        let context = failure_context(&api_error(401, "Unauthorized", &long), "custom.example.org");
        assert_eq!(
            context,
            json!({ "domain": "custom.example.org", "status": 401, "message": "Unauthorized", "details": "x".repeat(FAILURE_DETAILS_MAX) })
        );
        assert_eq!(failure_context(&anyhow::anyhow!("other"), "custom.example.org"), json!({ "domain": "custom.example.org" }));
    }

    #[test]
    fn a_failures_alarm_text_names_the_domain_and_mailguns_answer() {
        assert_eq!(
            failure_detail(&api_error(401, "Unauthorized", "Invalid private key"), "custom.example.org"),
            "Unauthorized\nSending domain: custom.example.org\nStatus: 401\nDetails: Invalid private key"
        );
        assert_eq!(failure_detail(&api_error(500, "oops", ""), "mydomain"), "oops\nSending domain: mydomain\nStatus: 500");
        assert_eq!(failure_detail(&anyhow::anyhow!("other"), "mydomain"), "other\nSending domain: mydomain");
    }

    const REMEDY: &str = "Mailgun refused to send for this domain. Add and verify it in Mailgun, and check that \
                          `MAILGUN_KEY` can send for it: a domain sending key sends for its own domain only. \
                          This alarm repeats at most once a day per domain.";

    #[test]
    fn a_refused_custom_domain_alarms_a_warning_whose_monitor_and_webhook_texts_are_whole() {
        let error = api_error(401, "Unauthorized", "Invalid private key");
        let mut alarmed = HashMap::new();
        let alarm = failure_alarm(&error, "refused.example.org", SendingFailure::DomainNotAllowed, &mut alarmed, 1_000)
            .expect("a first refusal alarms");
        let text = format!(
            "**Domain:** refused.example.org\n**Error:** 401 Unauthorized\n**Details:** Invalid private key\n{REMEDY}"
        );
        assert_eq!(
            alarm.event_json(),
            json!({
                "id": "test",
                "kind": "send.domain_refused",
                "severity": "warning",
                "title": "Mail Domain Can't Send",
                "detail": text,
                "key": "send.domain_refused:refused.example.org",
                "fields": { "domain": "refused.example.org", "status": 401 },
                "threshold": ">0",
            })
        );
        // The webhook, when the monitor doesn't take it, carries the same text.
        assert_eq!(alarm.webhook_description(), text);
        // With no details from Mailgun, the line is left out.
        let alarm = failure_alarm(&api_error(403, "Forbidden", ""), "other.example.org", SendingFailure::DomainNotAllowed, &mut alarmed, 1_000)
            .expect("each domain alarms on its own");
        assert_eq!(alarm.webhook_description(), format!("**Domain:** other.example.org\n**Error:** 403 Forbidden\n{REMEDY}"));
    }

    #[test]
    fn a_refused_custom_domain_alarms_again_only_after_a_day() {
        let error = api_error(401, "Unauthorized", "");
        let mut alarmed = HashMap::new();
        let alarm = |alarmed: &mut HashMap<String, i64>, now_ms| {
            failure_alarm(&error, "refused.example.org", SendingFailure::DomainNotAllowed, alarmed, now_ms).is_some()
        };
        assert!(alarm(&mut alarmed, 1_000));
        assert!(!alarm(&mut alarmed, 1_000 + 60_000), "a minute later");
        assert!(!alarm(&mut alarmed, 1_000 + DOMAIN_ALARM_EVERY_MS - 1), "just short of a day later");
        assert!(alarm(&mut alarmed, 1_000 + DOMAIN_ALARM_EVERY_MS));
    }

    #[tokio::test]
    async fn mail_no_recipient_took_is_worded_with_each_answer_and_alarms_once_a_day() {
        use super::super::smtp_delivery::Undelivered;
        let direct = DirectDeliveryError {
            undelivered: vec![Undelivered { address: "a@x.example".into(), reason: "mx.x.example answered 550 No".into() }],
        };
        let error = anyhow::Error::new(direct.clone());
        assert_eq!(sending_failure(&error, "never.example.org").0, "Couldn't deliver this mail to a@x.example: mx.x.example answered 550 No");

        let mut alarmed = HashMap::new();
        let event = undelivered_alarm(&direct, "custom.example.org", &mut alarmed, 1_000).expect("the first alarms").event_json();
        assert_eq!(
            (event["kind"].as_str(), event["severity"].as_str(), event["key"].as_str()),
            (Some("send.direct_undelivered"), Some("warning"), Some("send.direct_undelivered:custom.example.org"))
        );
        assert!(event["detail"].as_str().unwrap().starts_with(
            "**Domain:** custom.example.org\n**Undelivered:**\na@x.example: mx.x.example answered 550 No\n"
        ));
        assert!(undelivered_alarm(&direct, "custom.example.org", &mut alarmed, 2_000).is_none());
        // A Mailgun refusal of the same domain keeps a day of its own.
        assert!(domain_alarm_due(&mut alarmed, "custom.example.org", 2_000));
        assert!(undelivered_alarm(&direct, "custom.example.org", &mut alarmed, 1_000 + DOMAIN_ALARM_EVERY_MS).is_some());
    }

    const FALLBACK: &str = "Mailgun refused this mail, so this server is delivering it over SMTP itself. Check \
                            that the domain is added and verified in Mailgun and that `MAILGUN_KEY` can send for \
                            it: mail this server sends itself is likelier to land in spam. This alarm repeats at \
                            most once a day per domain.";

    #[test]
    fn mail_delivered_without_mailgun_alarms_whole_once_a_day_per_domain() {
        let error = api_error(401, "Unauthorized", "Invalid private key");
        let mut alarmed = HashMap::new();
        let alarm = fallback_alarm(&error, "custom.example.org", SendingFailure::DomainNotAllowed, &mut alarmed, 1_000)
            .expect("the first alarms");
        let text = format!(
            "**Domain:** custom.example.org\n**Error:** 401 Unauthorized\n**Details:** Invalid private key\n{FALLBACK}"
        );
        assert_eq!(
            alarm.event_json(),
            json!({
                "id": "test",
                "kind": "send.mailgun_bypassed",
                "severity": "warning",
                "title": "Mail Sent Without Mailgun",
                "detail": text,
                "key": "send.mailgun_bypassed:custom.example.org",
                "fields": { "domain": "custom.example.org", "status": 401 },
                "threshold": ">0",
            })
        );
        assert_eq!(alarm.webhook_description(), text);
        let again = |alarmed: &mut HashMap<String, i64>, now_ms| {
            fallback_alarm(&error, "custom.example.org", SendingFailure::DomainNotAllowed, alarmed, now_ms).is_some()
        };
        assert!(!again(&mut alarmed, 1_000 + DOMAIN_ALARM_EVERY_MS - 1), "just short of a day later");
        // Mailgun refusing outright, and nobody taking it, keep days of their own.
        assert!(domain_alarm_due(&mut alarmed, "custom.example.org", 2_000));
        assert!(domain_alarm_due(&mut alarmed, "direct:custom.example.org", 2_000));
        assert!(again(&mut alarmed, 1_000 + DOMAIN_ALARM_EVERY_MS));
    }

    #[test]
    fn mail_for_the_zone_delivered_without_mailgun_is_an_error_and_a_domain_mailgun_lacks_none() {
        let mut alarmed = HashMap::new();
        let revoked = api_error(401, "Unauthorized", "");
        let event = fallback_alarm(&revoked, "mydomain", SendingFailure::Fault, &mut alarmed, 1_000)
            .expect("a revoked key alarms")
            .event_json();
        assert_eq!((event["kind"].as_str(), event["severity"].as_str()), (Some("send.mailgun_bypassed"), Some("error")));
        assert_eq!(event["fields"], json!({ "domain": "mydomain", "status": 401 }));
        assert_eq!(event["detail"], format!("**Domain:** mydomain\n**Error:** 401 Unauthorized\n{FALLBACK}"));

        let missing = api_error(404, "Not Found", "Domain not found");
        assert!(fallback_alarm(&missing, "new.example.org", SendingFailure::DomainNotAdded, &mut alarmed, 1_000).is_none());
        // ...nor does it count towards the day.
        assert!(fallback_alarm(&revoked, "new.example.org", SendingFailure::DomainNotAllowed, &mut alarmed, 2_000).is_some());
    }

    #[test]
    fn mail_too_large_to_deliver_itself_is_the_senders_to_trim() {
        let error = anyhow::Error::new(MessageTooLargeError { size: 30 * 1024 * 1024 + 300 * 1024 });
        assert_eq!(
            sending_failure(&error, "custom.example.org").0,
            "This mail is too large for this server to send: with its attachments encoded it comes to 30.3 MB, \
             and the most is 25 MB. Send it with smaller or fewer attachments."
        );
    }

    #[test]
    fn a_custom_domain_mailgun_lacks_never_alarms_nor_counts_towards_the_day() {
        let mut alarmed = HashMap::new();
        let error = api_error(404, "Not Found", "Domain not found");
        assert!(failure_alarm(&error, "absent.example.org", SendingFailure::DomainNotAdded, &mut alarmed, 1_000).is_none());
        assert!(alarmed.is_empty());
    }

    #[test]
    fn every_other_failure_alarms_as_an_error_each_time() {
        let mut alarmed = HashMap::new();
        let error = api_error(401, "Unauthorized", "Invalid private key");
        for _ in 0..2 {
            let alarm = failure_alarm(&error, "box.mydomain", SendingFailure::Fault, &mut alarmed, 1_000).expect("a fault alarms");
            let event = alarm.event_json();
            assert_eq!(
                (event["kind"].as_str(), event["severity"].as_str(), event["title"].as_str(), event["key"].as_str()),
                (Some("send.failed"), Some("error"), Some("Mail Send Failed"), Some("Mail Send Failed"))
            );
            assert_eq!(event["detail"], "Unauthorized\nSending domain: box.mydomain\nStatus: 401\nDetails: Invalid private key");
            assert_eq!(event["fields"], json!({ "domain": "box.mydomain", "status": 401 }));
            assert_eq!(alarm.webhook_description(), "**Error:** Unauthorized");
        }
        assert!(alarmed.is_empty(), "a fault's alarm isn't held to the day");
        let event = failure_alarm(&anyhow::anyhow!("other"), "box.mydomain", SendingFailure::Fault, &mut alarmed, 1_000)
            .expect("a fault alarms")
            .event_json();
        assert_eq!(event["fields"], json!({ "domain": "box.mydomain" }), "no status without Mailgun's answer");
    }

    #[tokio::test]
    async fn a_custom_domain_mailgun_refuses_is_worded_as_not_set_up_and_only_401_and_403_alarm() {
        let not_ready = |domain: &str| format!("This server can't send from {domain} yet. Finish its sending setup in Settings › Domains.");
        for (status, domain) in [(401, "unauthorized.custom-domain.example"), (403, "forbidden.custom-domain.example"), (404, "absent.custom-domain.example")] {
            let failure = sending_failure(&api_error(status, "refused", ""), domain);
            assert_eq!(failure.0, not_ready(domain), "{status}");
        }
        let alarmed = domain_alarms().lock().unwrap().clone();
        assert!(alarmed.contains_key("unauthorized.custom-domain.example"));
        assert!(alarmed.contains_key("forbidden.custom-domain.example"));
        assert!(!alarmed.contains_key("absent.custom-domain.example"), "a 404 never alarms");
        // The served zone's own refusal is still the operator's fault, worded as before.
        let own = format!("box.{}", crate::domains::served_zone());
        let failure = sending_failure(&api_error(401, "Unauthorized", ""), &own);
        assert_eq!(failure.0, "Email service not configured correctly");
        assert!(!domain_alarms().lock().unwrap().contains_key(&own));
    }

    #[test]
    fn the_authentication_mail_is_sent_as_its_fields() {
        let mail = MailDataToSend::from(AuthenticationMail {
            sender_full_name: "Administrator".into(),
            sender: "admin".into(),
            to: "x@y.example".into(),
            subject: "S".into(),
            html: "<p>h</p>".into(),
        });
        assert_eq!(mail.sender, json!("admin"));
        assert_eq!(mail.to_list(), Some("x@y.example"));
        assert_eq!(mail.cc, None);
        assert_eq!(mail.in_reply_to, None);
    }
}
