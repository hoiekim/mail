use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;

use super::*;

const KEY: &str = "key-not-real";

/// Mailgun's documented answer to `GET /v4/domains/{name}`, for a domain it
/// sends for.
fn active_answer() -> Value {
    json!({
        "domain": {
            "created_at": "Thu, 13 Oct 2011 18:02:00 GMT",
            "id": "123456789012345678901234",
            "name": "example.com",
            "require_tls": true,
            "smtp_login": "postmaster@example.com",
            "spam_action": "disabled",
            "state": "active",
            "type": "custom",
            "use_automatic_sender_security": true,
            "web_prefix": "email",
            "web_scheme": "http"
        },
        "receiving_dns_records": [
            { "is_active": true, "cached": [], "priority": "10", "record_type": "MX", "valid": "valid", "value": "mxa.mailgun.org" }
        ],
        "sending_dns_records": [
            { "is_active": true, "cached": [], "name": "example.com", "record_type": "TXT", "valid": "valid", "value": "v=spf1 include:mailgun.org ~all" },
            { "is_active": true, "cached": [], "name": "mx._domainkey.example.com", "record_type": "TXT", "valid": "valid", "value": "k=rsa; p=MIGf" },
            { "is_active": true, "cached": [], "name": "email.example.com", "record_type": "CNAME", "valid": "valid", "value": "mailgun.org" }
        ]
    })
}

/// A domain just added: Mailgun has found none of its records yet.
fn unverified_answer(name: &str) -> Value {
    json!({
        "message": "Domain DNS records have been created",
        "domain": { "name": name, "state": "unverified", "is_disabled": false },
        "sending_dns_records": [
            { "is_active": true, "cached": [], "name": name, "record_type": "TXT", "valid": "unknown", "value": "v=spf1 include:mailgun.org ~all" },
            { "is_active": true, "cached": [], "name": format!("pic._domainkey.{name}"), "record_type": "TXT", "valid": "unknown", "value": "k=rsa; p=MIIB" }
        ]
    })
}

fn record(record_type: &str, name: &str, value: &str, valid: RecordCheck) -> SendingRecord {
    SendingRecord { record_type: record_type.into(), name: name.into(), value: value.into(), valid }
}

#[test]
fn an_active_domain_lists_its_sending_records_and_never_the_receiving_ones() {
    assert_eq!(
        sending_status_of("example.com", &active_answer()),
        SendingStatus {
            name: "example.com".into(),
            state: SendingState::Active,
            records: vec![
                record("TXT", "example.com", "v=spf1 include:mailgun.org ~all", RecordCheck::Valid),
                record("TXT", "mx._domainkey.example.com", "k=rsa; p=MIGf", RecordCheck::Valid),
                record("CNAME", "email.example.com", "mailgun.org", RecordCheck::Valid),
            ],
        }
    );
}

#[test]
fn a_domain_is_disabled_when_mailgun_says_so_either_way() {
    let mut flagged = active_answer();
    flagged["domain"]["is_disabled"] = json!(true);
    assert_eq!(sending_status_of("example.com", &flagged).state, SendingState::Disabled);
    let mut detailed = active_answer();
    detailed["domain"]["disabled"] = json!({ "code": "blacklisted", "note": "", "permanently": true, "reason": "" });
    assert_eq!(sending_status_of("example.com", &detailed).state, SendingState::Disabled);
}

#[test]
fn any_state_but_active_waits_for_its_records() {
    for state in ["unverified", "pending", ""] {
        let mut answer = active_answer();
        answer["domain"]["state"] = json!(state);
        assert_eq!(sending_status_of("example.com", &answer).state, SendingState::Unverified, "{state}");
    }
    assert_eq!(sending_status_of("example.com", &json!({})).state, SendingState::Unverified);
}

#[test]
fn records_are_read_leniently_and_inactive_keys_are_left_out() {
    let answer = json!({
        "domain": { "state": "unverified" },
        "sending_dns_records": [
            { "record_type": "txt", "value": " v=spf1 include:mailgun.org ~all ", "valid": "invalid" },
            { "record_type": "TXT", "name": "Old._DomainKey.Example.org.", "value": "k=rsa; p=OLD", "is_active": false },
            { "record_type": "TXT", "name": "New._DomainKey.Example.org.", "value": "k=rsa; p=NEW", "valid": "surprise" },
            { "record_type": "TXT", "name": "no-value.example.org" },
            { "name": "no-type.example.org", "value": "x" }
        ]
    });
    assert_eq!(
        sending_status_of("example.org", &answer).records,
        vec![
            record("TXT", "example.org", "v=spf1 include:mailgun.org ~all", RecordCheck::Invalid),
            record("TXT", "new._domainkey.example.org", "k=rsa; p=NEW", RecordCheck::Unknown),
        ]
    );
}

#[test]
fn the_status_serializes_as_the_client_reads_it() {
    let status = sending_status_of("example.org", &unverified_answer("example.org"));
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        json!({
            "name": "example.org",
            "state": "unverified",
            "records": [
                { "type": "TXT", "name": "example.org", "value": "v=spf1 include:mailgun.org ~all", "valid": "unknown" },
                { "type": "TXT", "name": "pic._domainkey.example.org", "value": "k=rsa; p=MIIB", "valid": "unknown" }
            ]
        })
    );
    assert_eq!(serde_json::to_value(SendingState::NotAdded).unwrap(), json!("notAdded"));
}

#[test]
fn an_error_reads_the_message_field_a_text_body_or_the_reason() {
    assert_eq!(error_message(&json!({ "message": "Invalid private key" }), "Unauthorized"), "Invalid private key");
    assert_eq!(error_message(&json!("Forbidden"), "Unauthorized"), "Forbidden");
    assert_eq!(error_message(&json!({ "message": " " }), "Unauthorized"), "Unauthorized");
    assert_eq!(error_message(&json!(null), "Bad Gateway"), "Bad Gateway");
}

#[test]
fn only_a_refused_key_counts_as_one() {
    let refused = |status, message: &str| DomainApiError::Refused { status, message: message.into() };
    assert!(refused(401, "").is_key_refused());
    assert!(refused(401, "Invalid private key").is_key_refused());
    assert!(refused(403, "").is_key_refused());
    assert!(refused(403, "Forbidden").is_key_refused());
    assert!(refused(403, " forbidden ").is_key_refused());
    assert!(!refused(400, "").is_key_refused());
    assert!(!refused(404, "").is_key_refused());
    assert!(!DomainApiError::Unreachable("refused".into()).is_key_refused());
}

#[test]
fn a_403_with_a_reason_of_its_own_refused_the_request_not_the_key() {
    let limit = "Domain example.org can't be created. Domains limit of 1 has been exceeded for the account";
    assert!(!DomainApiError::Refused { status: 403, message: limit.into() }.is_key_refused());
}

#[test]
fn the_form_is_one_multipart_field() {
    assert_eq!(
        form_body("name", "example.org", "b0undary"),
        "--b0undary\r\nContent-Disposition: form-data; name=\"name\"\r\n\r\nexample.org\r\n--b0undary--\r\n"
    );
}

#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    authorization: Option<String>,
    content_type: Option<String>,
    body: String,
}

/// Stands in for Mailgun: answers each request with the next scripted
/// status and body (404 once the script runs out), and records it.
struct StandIn {
    api: MailgunApi,
    received: Arc<Mutex<Vec<Received>>>,
    script: Arc<Mutex<VecDeque<(u16, String)>>>,
}

impl StandIn {
    async fn start() -> StandIn {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}/", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let script = Arc::new(Mutex::new(VecDeque::new()));
        let (log, answers) = (Arc::clone(&received), Arc::clone(&script));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (log, answers) = (Arc::clone(&log), Arc::clone(&answers));
                let service = service_fn(move |request: Request<Incoming>| {
                    let (log, answers) = (Arc::clone(&log), Arc::clone(&answers));
                    async move {
                        let header =
                            |name: &str| request.headers().get(name).map(|value| value.to_str().unwrap().to_string());
                        let (authorization, content_type) = (header("authorization"), header("content-type"));
                        let (method, path) = (request.method().to_string(), request.uri().path().to_string());
                        let bytes = request.into_body().collect().await?.to_bytes();
                        let body = String::from_utf8(bytes.to_vec()).unwrap();
                        log.lock().unwrap().push(Received { method, path, authorization, content_type, body });
                        let (status, body) =
                            answers.lock().unwrap().pop_front().unwrap_or((404, r#"{"message":"Domain not found"}"#.into()));
                        Ok::<_, hyper::Error>(Response::builder().status(status).body(Full::new(Bytes::from(body))).unwrap())
                    }
                });
                tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service));
            }
        });
        StandIn { api: MailgunApi::new(&root, KEY), received, script }
    }

    fn answer(&self, status: u16, body: &Value) {
        self.script.lock().unwrap().push_back((status, body.to_string()));
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.received.lock().unwrap().iter().map(|r| (r.method.clone(), r.path.clone())).collect()
    }

    fn last(&self) -> Received {
        self.received.lock().unwrap().last().cloned().expect("a request")
    }
}

fn calls(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(method, path)| (method.to_string(), path.to_string())).collect()
}

#[tokio::test]
async fn a_domain_mailgun_lacks_is_not_added_rather_than_an_error() {
    let mailgun = StandIn::start().await;
    assert_eq!(
        mailgun.api.sending_status("example.org").await.unwrap(),
        SendingStatus { name: "example.org".into(), state: SendingState::NotAdded, records: vec![] }
    );
    let request = mailgun.last();
    assert_eq!((request.method.as_str(), request.path.as_str()), ("GET", "/v4/domains/example.org"));
    assert_eq!(request.authorization.as_deref(), Some(authorization(KEY).as_str()));
    assert_eq!(request.authorization.as_deref(), Some("Basic YXBpOmtleS1ub3QtcmVhbA=="));
}

#[tokio::test]
async fn adding_a_new_domain_creates_it_and_answers_its_records() {
    let mailgun = StandIn::start().await;
    mailgun.answer(404, &json!({ "message": "Domain not found" }));
    mailgun.answer(200, &unverified_answer("example.org"));
    let status = mailgun.api.add_domain("example.org").await.unwrap();
    assert_eq!(status.state, SendingState::Unverified);
    assert_eq!(status.records.len(), 2);
    assert_eq!(mailgun.requests(), calls(&[("GET", "/v4/domains/example.org"), ("POST", "/v4/domains")]));
    let create = mailgun.last();
    let content_type = create.content_type.unwrap();
    let boundary = content_type.strip_prefix("multipart/form-data; boundary=").expect("a multipart form");
    assert_eq!(create.body, form_body("name", "example.org", boundary));
    assert_eq!(create.authorization.as_deref(), Some(authorization(KEY).as_str()));
}

#[tokio::test]
async fn adding_a_domain_mailgun_has_creates_nothing() {
    let mailgun = StandIn::start().await;
    mailgun.answer(200, &active_answer());
    assert_eq!(mailgun.api.add_domain("example.com").await.unwrap().state, SendingState::Active);
    assert_eq!(mailgun.requests(), calls(&[("GET", "/v4/domains/example.com")]));
}

#[tokio::test]
async fn a_domain_added_meanwhile_is_read_back() {
    let mailgun = StandIn::start().await;
    mailgun.answer(404, &json!({ "message": "Domain not found" }));
    mailgun.answer(400, &json!({ "message": "This domain name is already taken" }));
    mailgun.answer(200, &unverified_answer("example.org"));
    assert_eq!(mailgun.api.add_domain("example.org").await.unwrap().state, SendingState::Unverified);
    assert_eq!(
        mailgun.requests(),
        calls(&[("GET", "/v4/domains/example.org"), ("POST", "/v4/domains"), ("GET", "/v4/domains/example.org")])
    );
}

#[tokio::test]
async fn a_refused_add_is_an_error_with_mailguns_message() {
    let mailgun = StandIn::start().await;
    mailgun.answer(404, &json!({ "message": "Domain not found" }));
    mailgun.answer(400, &json!({ "message": "You have reached the domain limit of your plan" }));
    assert_eq!(
        mailgun.api.add_domain("example.org").await.unwrap_err(),
        DomainApiError::Refused { status: 400, message: "You have reached the domain limit of your plan".into() }
    );
}

#[tokio::test]
async fn a_sending_key_is_refused_before_anything_is_created() {
    let mailgun = StandIn::start().await;
    mailgun.answer(401, &json!({ "message": "Invalid private key" }));
    let error = mailgun.api.add_domain("example.org").await.unwrap_err();
    assert_eq!(error, DomainApiError::Refused { status: 401, message: "Invalid private key".into() });
    assert!(error.is_key_refused());
    assert_eq!(mailgun.requests(), calls(&[("GET", "/v4/domains/example.org")]));
}

#[tokio::test]
async fn verifying_asks_mailgun_to_check_now() {
    let mailgun = StandIn::start().await;
    mailgun.answer(200, &active_answer());
    assert_eq!(mailgun.api.verify_domain("example.com").await.unwrap().state, SendingState::Active);
    assert_eq!(mailgun.requests(), calls(&[("PUT", "/v4/domains/example.com/verify")]));
    assert_eq!(mailgun.api.verify_domain("gone.example").await.unwrap().state, SendingState::NotAdded);
}

#[tokio::test]
async fn no_answer_is_unreachable_not_a_refusal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = MailgunApi::new(&root, KEY).sending_status("example.org").await.unwrap_err();
    assert!(matches!(error, DomainApiError::Unreachable(_)), "{error:?}");
}

#[tokio::test]
async fn a_verified_domain_is_added_and_one_in_the_zone_is_left_alone() {
    let mailgun = StandIn::start().await;
    mailgun.answer(404, &json!({ "message": "Domain not found" }));
    mailgun.answer(200, &unverified_answer("example.org"));
    let added = add_verified_domain(&mailgun.api, "example.org").await.expect("added");
    assert_eq!(added.state, SendingState::Unverified);
    assert_eq!(mailgun.requests(), calls(&[("GET", "/v4/domains/example.org"), ("POST", "/v4/domains")]));

    let zone = crate::domains::served_zone();
    assert_eq!(add_verified_domain(&mailgun.api, &zone).await, None);
    assert_eq!(add_verified_domain(&mailgun.api, &format!("bob.{zone}")).await, None);
    assert_eq!(mailgun.requests().len(), 2, "nothing asked for the zone");
}

#[tokio::test]
async fn a_failed_add_leaves_the_verification_alone() {
    let mailgun = StandIn::start().await;
    mailgun.answer(401, &json!({ "message": "Invalid private key" }));
    assert_eq!(add_verified_domain(&mailgun.api, "example.org").await, None);
}

#[tokio::test]
async fn removing_a_domain_deletes_it_and_one_mailgun_lacks_is_gone_already() {
    let mailgun = StandIn::start().await;
    mailgun.answer(200, &json!({ "message": "Domain has been deleted" }));
    assert_eq!(mailgun.api.remove_domain("example.org").await, Ok(()));
    let request = mailgun.last();
    assert_eq!((request.method.as_str(), request.path.as_str()), ("DELETE", "/v3/domains/example.org"));
    assert_eq!(request.authorization.as_deref(), Some(authorization(KEY).as_str()));
    assert_eq!(mailgun.api.remove_domain("gone.example").await, Ok(()), "the script's 404");
    mailgun.answer(401, &json!({ "message": "Invalid private key" }));
    assert_eq!(
        mailgun.api.remove_domain("example.org").await,
        Err(DomainApiError::Refused { status: 401, message: "Invalid private key".into() })
    );
}

#[tokio::test]
async fn a_released_domain_is_removed_and_one_in_the_zone_is_left_alone() {
    let mailgun = StandIn::start().await;
    mailgun.answer(200, &json!({ "message": "Domain has been deleted" }));
    assert!(remove_released_domain(&mailgun.api, "example.org").await);
    assert_eq!(mailgun.requests(), calls(&[("DELETE", "/v3/domains/example.org")]));

    let zone = crate::domains::served_zone();
    assert!(!remove_released_domain(&mailgun.api, &zone).await);
    assert!(!remove_released_domain(&mailgun.api, &format!("bob.{zone}")).await);
    assert_eq!(mailgun.requests().len(), 1, "nothing asked for the zone");

    mailgun.answer(500, &json!({ "message": "Internal error" }));
    assert!(!remove_released_domain(&mailgun.api, "example.org").await, "a failure is logged, not raised");
}
