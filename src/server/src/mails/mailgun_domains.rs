//! Mailgun's sending domains: adding a domain a user has verified to the
//! Mailgun account, and reading back the DNS records Mailgun checks before
//! it sends for that domain.
//!
//! Mailgun takes these calls from the account's primary API key only: a
//! domain sending key may send messages and nothing else, so with one in
//! `MAILGUN_KEY` every call here is refused with 401 or 403.

use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};

use crate::alarm::http_client;
use crate::domains::is_in_served_zone;
use crate::{js, logger};

use super::mailgun::{api_root, authorization};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How far Mailgun is with a domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SendingState {
    /// Mailgun sends for it.
    Active,
    /// Mailgun has it and waits to find its DNS records.
    Unverified,
    /// Mailgun has it, and has disabled sending for it.
    Disabled,
    /// The Mailgun account has no such domain.
    NotAdded,
}

/// What Mailgun last found for one record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecordCheck {
    Valid,
    Invalid,
    Unknown,
}

/// A DNS record Mailgun needs before it sends for a domain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SendingRecord {
    #[serde(rename = "type")]
    pub record_type: String,
    /// The whole name, such as `mx._domainkey.example.com`.
    pub name: String,
    pub value: String,
    pub valid: RecordCheck,
}

/// A domain's sending setup as Mailgun reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SendingStatus {
    pub name: String,
    pub state: SendingState,
    pub records: Vec<SendingRecord>,
}

impl SendingStatus {
    fn not_added(name: &str) -> SendingStatus {
        SendingStatus { name: name.to_string(), state: SendingState::NotAdded, records: Vec::new() }
    }
}

/// A Mailgun request that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainApiError {
    /// Mailgun answered with this status, and its message.
    Refused { status: u16, message: String },
    /// No answer came: the connection failed or timed out.
    Unreachable(String),
}

impl DomainApiError {
    /// Whether Mailgun refused the key itself, as it does a domain sending
    /// key: a 401, or a 403 that gives no reason but "Forbidden". A 403 with
    /// a reason of its own, such as the account's limit on domains, refused
    /// the request and not the key, and its reason is the one to show.
    pub fn is_key_refused(&self) -> bool {
        match self {
            DomainApiError::Refused { status: 401, .. } => true,
            DomainApiError::Refused { status: 403, message } => {
                let message = message.trim();
                message.is_empty() || message.eq_ignore_ascii_case("forbidden")
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for DomainApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DomainApiError::Refused { status, message } => write!(f, "Mailgun answered {status}: {message}"),
            DomainApiError::Unreachable(reason) => write!(f, "Mailgun could not be reached: {reason}"),
        }
    }
}

impl std::error::Error for DomainApiError {}

/// The record's `valid` field: Mailgun writes `valid`, `invalid` or `unknown`.
fn record_check(value: Option<&str>) -> RecordCheck {
    match value {
        Some("valid") => RecordCheck::Valid,
        Some("invalid") => RecordCheck::Invalid,
        _ => RecordCheck::Unknown,
    }
}

/// The records of a domain answer's `sending_dns_records`, leaving out the
/// ones Mailgun marks inactive (a DKIM key it has rotated out). A record
/// with no name is named for the domain itself.
fn sending_records(name: &str, body: &Value) -> Vec<SendingRecord> {
    let records = body.get("sending_dns_records").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    records
        .iter()
        .filter(|record| record.get("is_active").and_then(Value::as_bool) != Some(false))
        .filter_map(|record| {
            let text = |field: &str| record.get(field).and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
            Some(SendingRecord {
                record_type: text("record_type")?.to_uppercase(),
                name: text("name").unwrap_or(name).trim_end_matches('.').to_lowercase(),
                value: text("value")?.to_string(),
                valid: record_check(text("valid")),
            })
        })
        .collect()
}

/// A domain answer (`GET`, `POST` or `PUT .../verify` on `/v4/domains`) as
/// the state and records the Domains page shows.
pub fn sending_status_of(name: &str, body: &Value) -> SendingStatus {
    let domain = body.get("domain");
    let field = |key: &str| domain.and_then(|domain| domain.get(key));
    let state = if field("is_disabled").and_then(Value::as_bool) == Some(true) || field("disabled").is_some_and(js::is_truthy)
    {
        SendingState::Disabled
    } else if field("state").and_then(Value::as_str) == Some("active") {
        SendingState::Active
    } else {
        SendingState::Unverified
    };
    SendingStatus { name: name.to_string(), state, records: sending_records(name, body) }
}

/// Mailgun's error text: the `message` field, a plain-text body, or else the
/// status's reason.
fn error_message(body: &Value, reason: &str) -> String {
    let text = match body {
        Value::String(text) => Some(text.as_str()),
        Value::Object(fields) => fields.get("message").and_then(Value::as_str),
        _ => None,
    };
    text.map(str::trim).filter(|text| !text.is_empty()).unwrap_or(reason).to_string()
}

/// One text field as `multipart/form-data`, the body Mailgun documents for
/// creating a domain. The value is a normalized domain name: no quote or
/// line break can end the part early.
fn form_body(field: &str, value: &str, boundary: &str) -> String {
    format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{field}\"\r\n\r\n{value}\r\n--{boundary}--\r\n")
}

/// Where Mailgun's API is and the key it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailgunApi {
    root: String,
    key: String,
}

/// A request to send: the method, the path under the API root, and a form.
struct Call<'a> {
    method: reqwest::Method,
    path: String,
    form: Option<(&'a str, &'a str)>,
}

impl MailgunApi {
    /// `MAILGUN_URL` and `MAILGUN_KEY`, read as sending reads them.
    pub fn from_env() -> MailgunApi {
        let (root, key) = api_root();
        MailgunApi { root, key }
    }

    #[cfg(test)]
    pub fn new(root: &str, key: &str) -> MailgunApi {
        MailgunApi { root: root.trim_end_matches('/').to_string(), key: key.to_string() }
    }

    /// The answer's status and body: JSON when it parses, the text
    /// otherwise. Fails only when no answer came within 30 seconds.
    async fn send(&self, call: Call<'_>) -> Result<(u16, Value), DomainApiError> {
        let mut request = http_client()
            .request(call.method, format!("{}{}", self.root, call.path))
            .header("Authorization", authorization(&self.key));
        if let Some((field, value)) = call.form {
            let boundary = format!("--------------------------{}", uuid::Uuid::new_v4().simple());
            request = request
                .header("Content-Type", format!("multipart/form-data; boundary={boundary}"))
                .body(form_body(field, value, &boundary));
        }
        let exchange = async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let text = response.text().await?;
            Ok::<_, reqwest::Error>((status, text))
        };
        match tokio::time::timeout(REQUEST_TIMEOUT, exchange).await {
            Err(_) => Err(DomainApiError::Unreachable(format!("no answer in {}s", REQUEST_TIMEOUT.as_secs()))),
            Ok(Err(error)) => Err(DomainApiError::Unreachable(error.to_string())),
            Ok(Ok((status, text))) => Ok((status, js::json_parse(&text).unwrap_or(Value::String(text)))),
        }
    }

    /// The body of a successful answer, or the refusal.
    async fn answer(&self, call: Call<'_>) -> Result<Value, DomainApiError> {
        let (status, body) = self.send(call).await?;
        if (200..300).contains(&status) {
            return Ok(body);
        }
        let reason = http::StatusCode::from_u16(status).ok().and_then(|code| code.canonical_reason()).unwrap_or("");
        Err(DomainApiError::Refused { status, message: error_message(&body, reason) })
    }

    /// The domain's state and records, or [`SendingState::NotAdded`] when
    /// the account has no such domain.
    pub async fn sending_status(&self, name: &str) -> Result<SendingStatus, DomainApiError> {
        let call = Call { method: reqwest::Method::GET, path: format!("/v4/domains/{name}"), form: None };
        match self.answer(call).await {
            Ok(body) => Ok(sending_status_of(name, &body)),
            Err(DomainApiError::Refused { status: 404, .. }) => Ok(SendingStatus::not_added(name)),
            Err(error) => Err(error),
        }
    }

    /// Adds the domain to the Mailgun account unless it is there already,
    /// and answers its state and the records Mailgun now asks for. When
    /// another request added it first, Mailgun refuses the second add and
    /// the domain is read back instead.
    pub async fn add_domain(&self, name: &str) -> Result<SendingStatus, DomainApiError> {
        let existing = self.sending_status(name).await?;
        if existing.state != SendingState::NotAdded {
            return Ok(existing);
        }
        let call = Call { method: reqwest::Method::POST, path: "/v4/domains".to_string(), form: Some(("name", name)) };
        match self.answer(call).await {
            Ok(body) => Ok(sending_status_of(name, &body)),
            Err(error @ DomainApiError::Refused { status: 400 | 409, .. }) => match self.sending_status(name).await? {
                status if status.state != SendingState::NotAdded => Ok(status),
                _ => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    /// Asks Mailgun to look up the domain's records now rather than at its
    /// next own check, and answers what it found.
    pub async fn verify_domain(&self, name: &str) -> Result<SendingStatus, DomainApiError> {
        let call = Call { method: reqwest::Method::PUT, path: format!("/v4/domains/{name}/verify"), form: None };
        match self.answer(call).await {
            Ok(body) => Ok(sending_status_of(name, &body)),
            Err(DomainApiError::Refused { status: 404, .. }) => Ok(SendingStatus::not_added(name)),
            Err(error) => Err(error),
        }
    }

    /// Removes the domain from the Mailgun account. A domain Mailgun
    /// doesn't have is removed already.
    pub async fn remove_domain(&self, name: &str) -> Result<(), DomainApiError> {
        let call = Call { method: reqwest::Method::DELETE, path: format!("/v3/domains/{name}"), form: None };
        match self.answer(call).await {
            Ok(_) | Err(DomainApiError::Refused { status: 404, .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Adds a domain its owner just verified to the Mailgun account, so that
/// Mailgun starts looking for its sending records while the owner adds
/// them. A name under the served zone sends through the zone's own Mailgun
/// domain and is left alone. The domain is the owner's either way: a
/// failure is logged, and the Domains page offers to add it again.
pub async fn add_verified_domain(api: &MailgunApi, name: &str) -> Option<SendingStatus> {
    if is_in_served_zone(name) {
        return None;
    }
    match api.add_domain(name).await {
        Ok(status) => {
            logger::info("Added a domain to Mailgun", json!({ "domain": name, "state": status.state }));
            Some(status)
        }
        Err(error) => {
            logger::warn_with("Mailgun did not add a verified domain", json!({ "domain": name }), &error);
            None
        }
    }
}

/// Removes a domain its owner just removed here from the Mailgun account,
/// the other half of [`add_verified_domain`]: nobody here can send from it
/// any more, and a Mailgun plan holds only so many domains. A name under the
/// served zone is the zone's and is left alone. A failure is logged and
/// answered as `false`: the domain is gone here either way.
pub async fn remove_released_domain(api: &MailgunApi, name: &str) -> bool {
    if is_in_served_zone(name) {
        return false;
    }
    match api.remove_domain(name).await {
        Ok(()) => {
            logger::info("Removed a domain from Mailgun", json!({ "domain": name }));
            true
        }
        Err(error) => {
            logger::warn_with("Mailgun did not remove a released domain", json!({ "domain": name }), &error);
            false
        }
    }
}

#[cfg(test)]
#[path = "mailgun_domains_tests.rs"]
mod tests;
