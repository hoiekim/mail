//! A domain proved by a DNS record keeps that record. Every
//! [`RECHECK_EVERY`] each verified domain's record is looked for again: one
//! missing for [`RECORD_MISSING_DAYS`] releases its domain, as its owner
//! removing it would, so a name its owner no longer holds does not stay
//! theirs. DNS that can't be asked changes nothing. A domain this server or
//! its operator assigned was never proved, and is never looked at.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;

use crate::alarm::Alarm;
use crate::domains::{
    check_verification_record_using, current_resolver, is_in_served_zone, new_verification_token, token_in_record,
    verification_record, DnsLookupError, DnsResolver, VerificationCheck,
};
use crate::mails::mailgun_domains::{remove_released_domain, MailgunApi};
use crate::database::repositories::domains::{
    claim_tokens_of_others, keep_record_token, list_verified_domains, record_check, release_lapsed_domain,
    VerifiedDomain, RECORD_MISSING_DAYS,
};
use crate::{js, logger};

/// How often every verified domain's record is looked for.
pub const RECHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
/// The first look after a start, once the server has settled.
const FIRST_RECHECK_AFTER: Duration = Duration::from_secs(5 * 60);

/// What looking for a domain's record again came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recheck {
    /// The record is in place.
    Found,
    /// The record is missing, as it has been since `since`; `first` when
    /// this look is the first to miss it.
    Missing { since: String, first: bool },
    /// The record was missing for [`RECORD_MISSING_DAYS`]: the domain was
    /// released.
    Released,
    /// DNS could not be asked: nothing changed.
    Unavailable,
    /// The domain moved on while it was looked at (to another owner, another
    /// record, or away): nothing was written.
    Moved,
}

/// Starts looking for every verified domain's record, now and then.
pub fn start_recheck_scheduler() {
    tokio::spawn(async {
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + FIRST_RECHECK_AFTER, RECHECK_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            recheck_all().await;
        }
    });
}

/// Looks for every verified domain's record again, one domain at a time. A
/// run that fails, wholly or for some domains, alarms once: the database is
/// failing, as DNS that can't be asked is no failure.
pub async fn recheck_all() {
    let domains = match list_verified_domains().await {
        Ok(domains) => domains,
        Err(error) => {
            logger::error_with("Failed to list the verified domains to re-check", json!({}), &error);
            recheck_failed_alarm(None, &error.to_string()).spawn();
            return;
        }
    };
    let (resolver, mailgun) = (current_resolver(), MailgunApi::from_env());
    let mut failed: Vec<(String, String)> = Vec::new();
    for domain in domains.iter().filter(|domain| !is_in_served_zone(&domain.name)) {
        if let Err(error) = recheck_and_remove(resolver.as_ref(), &mailgun, domain).await {
            let error = format!("{error:#}");
            logger::error_with("Failed to re-check a domain's verification record", json!({ "domain": domain.name }), &error);
            failed.push((domain.name.clone(), error));
        }
    }
    if let Some((name, error)) = failed.first() {
        recheck_failed_alarm(Some((failed.len(), name)), error).spawn();
    }
}

/// [`recheck_domain`], then the Mailgun domain of one it released removed,
/// waited for: the job has no one waiting on it.
pub async fn recheck_and_remove(
    resolver: &dyn DnsResolver,
    mailgun: &MailgunApi,
    domain: &VerifiedDomain,
) -> anyhow::Result<Recheck> {
    let outcome = recheck_domain(resolver, domain).await?;
    if outcome == Recheck::Released {
        remove_released_domain(mailgun, &domain.name).await;
    }
    Ok(outcome)
}

/// Looks for `domain`'s record and writes down what was found. A domain
/// verified before its token was kept is given one first: the token in its
/// record, or else a new one, which is then missing. A domain this releases
/// is still in Mailgun: the caller removes it ([`remove_released_domain`]).
pub async fn recheck_domain(resolver: &dyn DnsResolver, domain: &VerifiedDomain) -> anyhow::Result<Recheck> {
    let token = match &domain.token {
        Some(token) => token.clone(),
        None => match token_to_keep(resolver, domain).await? {
            Some(token) => {
                if !keep_record_token(&domain.domain_id, &domain.owner_id, &token).await? {
                    return Ok(Recheck::Moved);
                }
                token
            }
            None => return Ok(Recheck::Unavailable),
        },
    };
    let found = match check_verification_record_using(resolver, &domain.name, &token).await {
        VerificationCheck::Found => true,
        VerificationCheck::Missing => false,
        VerificationCheck::Unavailable => return Ok(Recheck::Unavailable),
    };
    let Some(missing_since) = record_check(&domain.domain_id, &domain.owner_id, &token, found).await? else {
        return Ok(Recheck::Moved);
    };
    let Some(since) = missing_since else {
        return Ok(Recheck::Found);
    };
    let first = domain.missing_since.is_none();
    if first {
        missing_alarm(&domain.name).spawn();
        logger::warn(
            "A verified domain's verification record is missing",
            json!({ "domain": domain.name, "ownerId": domain.owner_id }),
        );
    }
    if is_lapsed(&since, Utc::now()) && release_lapsed_domain(&domain.domain_id, &domain.owner_id, &domain.name).await?
    {
        logger::info(
            "Released a domain whose verification record was missing",
            json!({ "domain": domain.name, "ownerId": domain.owner_id, "missingSince": since }),
        );
        released_alarm(&domain.name).spawn();
        return Ok(Recheck::Released);
    }
    Ok(Recheck::Missing { since, first })
}

/// The token in the domain's record, unless it is the token of someone
/// else's claim on the name, whose record may stand beside the owner's; a
/// new one when there is none. `None` when DNS could not be asked.
async fn token_to_keep(resolver: &dyn DnsResolver, domain: &VerifiedDomain) -> anyhow::Result<Option<String>> {
    let host = verification_record(&domain.name, "").host;
    let values: Vec<String> = match resolver.resolve_txt(&host).await {
        Ok(records) => records.into_iter().map(|chunks| chunks.concat()).collect(),
        Err(DnsLookupError::NoRecord) => Vec::new(),
        Err(DnsLookupError::Unavailable) => return Ok(None),
    };
    let others = claim_tokens_of_others(&domain.name, &domain.owner_id).await?;
    let found = values.iter().filter_map(|value| token_in_record(value)).find(|token| !others.iter().any(|other| other == token));
    Ok(Some(found.map_or_else(new_verification_token, str::to_string)))
}

/// When a domain whose record has been missing since `missing_since` is
/// released, should it stay missing.
pub fn release_time(missing_since: &str) -> Option<DateTime<Utc>> {
    let since = DateTime::parse_from_rfc3339(missing_since).ok()?.with_timezone(&Utc);
    since.checked_add_signed(chrono::Duration::days(RECORD_MISSING_DAYS))
}

/// [`release_time`] as the client reads times.
pub fn release_at(missing_since: &str) -> Option<String> {
    release_time(missing_since).map(|time| js::iso_string(&time))
}

fn is_lapsed(missing_since: &str, now: DateTime<Utc>) -> bool {
    release_time(missing_since).is_some_and(|release| release <= now)
}

fn missing_alarm(name: &str) -> Alarm {
    let host = verification_record(name, "").host;
    Alarm::warning(
        "domain.record_missing",
        "Domain Verification Record Missing",
        format!(
            "**Domain:** {name}\n**Record:** TXT {host}\nUnless it is back within {RECORD_MISSING_DAYS} days, the domain is released."
        ),
    )
    .key(format!("domain.record_missing:{name}"))
    .field("domain", name)
}

/// A re-check run that failed: the listing (`None`), or `count` domains, the
/// first of them `name`. One key, so a database failing for hours alarms
/// within the monitor's cooldown rather than for every run.
fn recheck_failed_alarm(failed: Option<(usize, &str)>, error: &str) -> Alarm {
    let what = match failed {
        None => "The verified domains could not be listed, so none was re-checked.".to_string(),
        Some((1, name)) => format!("**Domain:** {name}\nIts verification record could not be re-checked."),
        Some((count, name)) => {
            format!("**Domains:** {name} and {} more\nTheir verification records could not be re-checked.", count - 1)
        }
    };
    Alarm::error("domain.recheck_failed", "Domain Re-check Failed", format!("{what}\n**Error:** {error}"))
        .key("domain.recheck_failed")
        .detail(error)
        .field("failed", failed.map(|(count, _)| count))
}

fn released_alarm(name: &str) -> Alarm {
    Alarm::warning(
        "domain.released",
        "Domain Released",
        format!(
            "**Domain:** {name}\nIts verification record was missing for {RECORD_MISSING_DAYS} days, so it no longer belongs to its owner."
        ),
    )
    .key(format!("domain.released:{name}"))
    .field("domain", name)
}

#[cfg(test)]
#[path = "domain_recheck_tests.rs"]
pub(crate) mod tests;
