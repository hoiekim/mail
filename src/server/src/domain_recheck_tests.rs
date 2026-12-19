use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use hoie_database_client::{col, days, now, KeyRange, Query, Update};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::domains::token_in_record;
use crate::postgres::pool::test_database;
use crate::postgres::repositories::domains::{
    add_claim, assign_domain, find_domain, list_former_domains, promote_claim, PromoteClaimResult,
};
use crate::postgres::schema::{self, INDEX_DOMAINS_NAME};
use crate::postgres::{pool, Executor, Row};

/// TXT records by host; any other host has none.
#[derive(Default)]
pub(crate) struct Txt(Mutex<HashMap<String, Result<Vec<String>, DnsLookupError>>>);

impl Txt {
    pub(crate) fn set(&self, name: &str, answer: Result<Vec<String>, DnsLookupError>) {
        self.0.lock().unwrap().insert(verification_record(name, "").host, answer);
    }

    pub(crate) fn values(&self, name: &str, tokens: &[&str]) {
        self.set(name, Ok(tokens.iter().map(|token| verification_record(name, token).value).collect()));
    }
}

impl DnsResolver for Txt {
    fn resolve_txt<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<Vec<String>>, DnsLookupError>> {
        let answer = self.0.lock().unwrap().get(host).cloned().unwrap_or(Err(DnsLookupError::NoRecord));
        // A long value comes back split into strings, which DNS joins.
        let answer = answer.map(|values| {
            values.into_iter().map(|value| value.as_bytes().chunks(20).map(|c| String::from_utf8_lossy(c).into_owned()).collect()).collect()
        });
        Box::pin(async move { answer })
    }

    fn resolve_mx<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<(u16, String)>, DnsLookupError>> {
        Box::pin(async { Err(DnsLookupError::NoRecord) })
    }
}

/// Stands in for Mailgun: answers every request 200 and records its
/// method and path.
pub(crate) async fn mailgun() -> (MailgunApi, Arc<Mutex<Vec<String>>>) {
    mailgun_answering(true).await
}

/// [`mailgun`], or one that records each request and never answers it.
pub(crate) async fn mailgun_answering(answers: bool) -> (MailgunApi, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}/", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&received);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1 {
                head.push(byte[0]);
            }
            let line = String::from_utf8_lossy(&head).lines().next().unwrap_or("").to_string();
            log.lock().unwrap().push(line.rsplit_once(' ').map_or(line.clone(), |(request, _)| request.to_string()));
            if !answers {
                // Held open, unanswered, until the test ends.
                tokio::spawn(async move { tokio::time::sleep(std::time::Duration::from_secs(60)).await; drop(stream) });
                continue;
            }
            let answer = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}";
            let _ = stream.write_all(answer.as_bytes()).await;
        }
    });
    (MailgunApi::new(&root, "key-not-real"), received)
}

#[test]
fn a_record_names_its_token_only_in_the_form_verification_writes() {
    assert_eq!(token_in_record("mail-verification=abc123"), Some("abc123"));
    assert_eq!(token_in_record("  mail-verification=a-b_C9 "), Some("a-b_C9"));
    assert_eq!(token_in_record("mail-verification="), None);
    assert_eq!(token_in_record("mail-verification=has space"), None);
    assert_eq!(token_in_record(&format!("mail-verification={}", "a".repeat(65))), None);
    assert_eq!(token_in_record("v=spf1 -all"), None);
    assert_eq!(token_in_record("google-site-verification=abc"), None);
}

#[test]
fn a_domain_is_released_fourteen_days_after_its_record_went_missing() {
    assert_eq!(release_at("2026-03-01T10:00:00.000Z").as_deref(), Some("2026-03-15T10:00:00.000Z"));
    let release = release_time("2026-03-01T10:00:00.000Z").unwrap();
    assert!(!is_lapsed("2026-03-01T10:00:00.000Z", release - chrono::Duration::seconds(1)));
    assert!(is_lapsed("2026-03-01T10:00:00.000Z", release));
    assert_eq!(release_at("not a time"), None);
    assert!(!is_lapsed("not a time", Utc::now()), "a time that can't be read releases nothing");
}

#[test]
fn the_operator_hears_when_a_record_goes_missing_and_when_its_domain_is_released() {
    let missing = missing_alarm("example.org").event_json();
    assert_eq!(missing["kind"], "domain.record_missing");
    assert_eq!(missing["severity"], "warning");
    assert_eq!(missing["key"], "domain.record_missing:example.org");
    assert_eq!(missing["fields"]["domain"], "example.org");
    let released = released_alarm("example.org").event_json();
    assert_eq!(released["kind"], "domain.released");
    assert_eq!(released["key"], "domain.released:example.org");
    let text = missing_alarm("example.org").webhook_description();
    assert!(text.contains("TXT _mail-verification.example.org"), "{text}");
    assert!(text.contains("14 days"), "{text}");
}

#[test]
fn a_rechecking_run_that_fails_alarms_once_under_one_key() {
    let listing = recheck_failed_alarm(None, "connection refused").event_json();
    assert_eq!(listing["kind"], "domain.recheck_failed");
    assert_eq!(listing["severity"], "error");
    assert_eq!(listing["key"], "domain.recheck_failed");
    assert_eq!(listing["detail"], "connection refused");
    assert!(listing["fields"].get("failed").is_none());
    assert!(recheck_failed_alarm(None, "x").webhook_description().contains("none was re-checked"));
    let one = recheck_failed_alarm(Some((1, "example.org")), "x");
    assert_eq!(one.event_json()["fields"]["failed"], 1);
    assert!(one.webhook_description().starts_with("**Domain:** example.org\n"), "{}", one.webhook_description());
    let three = recheck_failed_alarm(Some((3, "example.org")), "x").webhook_description();
    assert!(three.starts_with("**Domains:** example.org and 2 more\n"), "{three}");
    assert_eq!(recheck_failed_alarm(Some((3, "a.test")), "x").event_json()["key"], "domain.recheck_failed");
}

pub(crate) async fn new_user(username: &str) -> String {
    let users = schema::table("users");
    let row = pool().first(users.insert(&[("username", username.into())]).returning(["user_id"])).await.unwrap();
    row.unwrap().text("user_id")
}

/// The domain as the job reads it.
async fn listed(name: &str) -> Option<VerifiedDomain> {
    list_verified_domains().await.unwrap().into_iter().find(|domain| domain.name == name)
}

pub(crate) async fn row(name: &str) -> Option<Row> {
    let query = Query::table("domains")
        .index(INDEX_DOMAINS_NAME, KeyRange::eq([name]))
        .columns(["user_id", "token", "record_checked_at", "record_missing_since"]);
    pool().first(query).await.unwrap()
}

/// A domain `owner` proved with a claim holding `token`.
pub(crate) async fn proved(owner: &str, name: &str, token: &str) -> VerifiedDomain {
    add_claim(owner, name, token).await.unwrap();
    assert_eq!(promote_claim(owner, name, token).await.unwrap(), PromoteClaimResult::Verified { previous_owner_id: None });
    listed(name).await.expect("a proved domain is listed")
}

/// A domain verified before tokens were kept.
async fn verified_without_token(owner: &str, name: &str) -> VerifiedDomain {
    let insert = schema::table("domains").insert(&[("name", name.into()), ("user_id", owner.into())]).set("verified_at", now());
    pool().insert(insert).await.unwrap();
    listed(name).await.expect("a verified domain is listed")
}

pub(crate) async fn missing_for(name: &str, days_missing: i64) {
    let update = Update::table("domains")
        .index(INDEX_DOMAINS_NAME, KeyRange::eq([name]))
        .set("record_missing_since", now().sub(days(days_missing)));
    assert!(pool().update(update).await.unwrap().any());
}

#[test]
fn a_proved_domain_keeps_its_token_and_its_record_is_found_while_it_stands() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, _) = mailgun().await;
        let owner = new_user("recheck-found").await;
        let name = "found.recheck.test";
        let domain = proved(&owner, name, "found-token").await;
        assert_eq!(domain.token.as_deref(), Some("found-token"));
        let proved_row = row(name).await.unwrap();
        assert!(proved_row.opt_text("record_checked_at").is_some(), "verifying found the record just now");
        assert_eq!(proved_row.opt_text("record_missing_since"), None);

        let dns = Txt::default();
        dns.values(name, &["found-token"]);
        assert_eq!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Found);
        assert_eq!(row(name).await.unwrap().opt_text("record_missing_since"), None);
    })
}

#[test]
fn a_missing_record_is_dated_once_and_forgiven_when_it_is_back() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, mailgun_calls) = mailgun().await;
        let owner = new_user("recheck-missing").await;
        let name = "missing.recheck.test";
        let domain = proved(&owner, name, "missing-token").await;
        let dns = Txt::default();
        // Another record at the name proves nothing for this domain.
        dns.values(name, &["someone-elses"]);

        let Recheck::Missing { since, first: true } = recheck_and_remove(&dns, &api, &domain).await.unwrap() else {
            panic!("the first look misses the record");
        };
        assert_eq!(row(name).await.unwrap().opt_text("record_missing_since"), Some(since.clone()));
        let domain = listed(name).await.unwrap();
        assert_eq!(
            recheck_and_remove(&dns, &api, &domain).await.unwrap(),
            Recheck::Missing { since: since.clone(), first: false },
            "the time it went missing stays"
        );

        dns.values(name, &["someone-elses", "missing-token"]);
        assert_eq!(recheck_and_remove(&dns, &api, &listed(name).await.unwrap()).await.unwrap(), Recheck::Found);
        assert_eq!(row(name).await.unwrap().opt_text("record_missing_since"), None);
        assert!(mailgun_calls.lock().unwrap().is_empty(), "nothing was released");
    })
}

#[test]
fn a_record_missing_for_fourteen_days_releases_its_domain() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, mailgun_calls) = mailgun().await;
        let owner = new_user("recheck-release").await;
        let viewer = new_user("recheck-release-viewer").await;
        let name = "lapsed.recheck.test";
        proved(&owner, name, "lapsed-token").await;
        let domain_id = find_domain(name).await.unwrap().unwrap().domain_id;
        crate::postgres::repositories::domains::grant_viewer(&domain_id, &viewer).await.unwrap();
        let dns = Txt::default();

        missing_for(name, RECORD_MISSING_DAYS - 1).await;
        let domain = listed(name).await.unwrap();
        assert!(matches!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Missing { first: false, .. }));
        assert!(find_domain(name).await.unwrap().is_some(), "a day short of the grace, the domain stays");
        assert!(!release_lapsed_domain(&domain.domain_id, &owner, name).await.unwrap(), "the release itself waits too");

        missing_for(name, RECORD_MISSING_DAYS + 1).await;
        let domain = listed(name).await.unwrap();
        assert_eq!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Released);
        assert!(find_domain(name).await.unwrap().is_none());
        assert_eq!(list_former_domains(&owner).await.unwrap(), [name], "its mail stays with the owner");
        let roles = Query::table("domain_roles").range(KeyRange::eq([schema::table("domain_roles").val("domain_id", domain_id.as_str())]));
        assert!(pool().rows(roles).await.unwrap().is_empty(), "the viewer's role went with it");
        assert_eq!(*mailgun_calls.lock().unwrap(), [format!("DELETE /v3/domains/{name}")]);

        assert_eq!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Moved, "a released domain is gone");
    })
}

#[test]
fn dns_that_cant_be_asked_changes_nothing() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, mailgun_calls) = mailgun().await;
        let owner = new_user("recheck-unavailable").await;
        let name = "unavailable.recheck.test";
        proved(&owner, name, "unavailable-token").await;
        missing_for(name, RECORD_MISSING_DAYS + 1).await;
        let before = row(name).await.unwrap();
        let dns = Txt::default();
        dns.set(name, Err(DnsLookupError::Unavailable));
        assert_eq!(recheck_and_remove(&dns, &api, &listed(name).await.unwrap()).await.unwrap(), Recheck::Unavailable);
        assert_eq!(row(name).await.unwrap().as_map(), before.as_map());
        assert!(mailgun_calls.lock().unwrap().is_empty());

        let legacy_owner = new_user("recheck-unavailable-legacy").await;
        let legacy = verified_without_token(&legacy_owner, "unavailable-legacy.recheck.test").await;
        dns.set(&legacy.name, Err(DnsLookupError::Unavailable));
        assert_eq!(recheck_and_remove(&dns, &api, &legacy).await.unwrap(), Recheck::Unavailable);
        assert_eq!(row(&legacy.name).await.unwrap().opt_text("token"), None, "no token is made up meanwhile");
    })
}

#[test]
fn a_domain_verified_before_tokens_were_kept_takes_the_one_in_its_record() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, _) = mailgun().await;
        let owner = new_user("recheck-legacy").await;
        let claimant = new_user("recheck-legacy-claimant").await;
        let name = "legacy.recheck.test";
        let domain = verified_without_token(&owner, name).await;
        assert_eq!(domain.token, None);
        add_claim(&claimant, name, "claimants-token").await.unwrap();
        let dns = Txt::default();
        dns.values(name, &["claimants-token", "owners-token"]);

        assert_eq!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Found);
        let kept = row(name).await.unwrap();
        assert_eq!(kept.opt_text("token").as_deref(), Some("owners-token"), "never the token of someone else's claim");
        assert!(kept.opt_text("record_checked_at").is_some());
    })
}

#[test]
fn a_domain_verified_before_tokens_were_kept_with_no_record_of_its_own_gets_a_new_one_to_add() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, _) = mailgun().await;
        let owner = new_user("recheck-legacy-new").await;
        let claimant = new_user("recheck-legacy-new-claimant").await;
        let name = "legacy-new.recheck.test";
        let domain = verified_without_token(&owner, name).await;
        add_claim(&claimant, name, "claimants-token").await.unwrap();
        let dns = Txt::default();
        dns.values(name, &["claimants-token"]);

        assert!(matches!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Missing { first: true, .. }));
        let token = row(name).await.unwrap().opt_text("token").expect("a token to add");
        assert_eq!(token.len(), 48);
        assert_ne!(token, "claimants-token");

        let domain = listed(name).await.unwrap();
        assert_eq!(domain.token.as_deref(), Some(token.as_str()), "the next look holds the owner to the new token");
        dns.values(name, &["claimants-token", &token]);
        assert_eq!(recheck_and_remove(&dns, &api, &domain).await.unwrap(), Recheck::Found);
    })
}

#[test]
fn a_domain_that_moved_while_it_was_looked_at_is_left_alone() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let (api, mailgun_calls) = mailgun().await;
        let owner = new_user("recheck-moved").await;
        let next_owner = new_user("recheck-moved-next").await;
        let name = "moved.recheck.test";
        proved(&owner, name, "moved-token").await;
        missing_for(name, RECORD_MISSING_DAYS + 1).await;
        let looked_at = listed(name).await.unwrap();

        // Someone else proves it meanwhile, with a record of their own.
        add_claim(&next_owner, name, "next-token").await.unwrap();
        promote_claim(&next_owner, name, "next-token").await.unwrap();
        let dns = Txt::default();
        assert_eq!(recheck_and_remove(&dns, &api, &looked_at).await.unwrap(), Recheck::Moved);
        let after = row(name).await.unwrap();
        assert_eq!(after.text("user_id"), next_owner);
        assert_eq!(after.opt_text("token").as_deref(), Some("next-token"));
        assert_eq!(after.opt_text("record_missing_since"), None, "the new owner's record was found just now");
        assert!(!release_lapsed_domain(&looked_at.domain_id, &owner, name).await.unwrap());
        assert!(mailgun_calls.lock().unwrap().is_empty());
    })
}

#[test]
fn only_the_owner_a_release_names_loses_the_domain() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let owner = new_user("release-owner").await;
        let other = new_user("release-other").await;
        let name = "owner-only.recheck.test";
        proved(&owner, name, "owner-only-token").await;
        missing_for(name, RECORD_MISSING_DAYS + 1).await;
        let domain = listed(name).await.unwrap();

        // Lapsed, but released in someone else's name: nothing happens.
        assert!(!release_lapsed_domain(&domain.domain_id, &other, name).await.unwrap());
        assert_eq!(find_domain(name).await.unwrap().map(|row| row.owner_id), Some(owner.clone()));
        assert!(list_former_domains(&other).await.unwrap().is_empty());

        assert!(release_lapsed_domain(&domain.domain_id, &owner, name).await.unwrap());
        assert!(find_domain(name).await.unwrap().is_none());
    })
}

#[test]
fn an_assigned_domain_was_never_proved_and_is_never_looked_at() {
    test_database::run(async {
        if !test_database::ready().await {
            return;
        }
        let owner = new_user("recheck-assigned").await;
        assert!(assign_domain(&owner, "assigned.recheck.test").await.unwrap());
        assert_eq!(listed("assigned.recheck.test").await, None);
        let unverified = Query::table("domains").whole().filter(col("verified_at").is_null()).columns(["name"]);
        assert!(pool().rows_unindexed(unverified).await.unwrap().iter().any(|row| row.text("name") == "assigned.recheck.test"));
    })
}
