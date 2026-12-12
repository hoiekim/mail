//! The DNS records a domain needs before receiving servers trust the mail
//! this server delivers for it itself: the DKIM key it signs with, and this
//! server's name in the domain's SPF record.

use serde::Serialize;

use super::mailgun_domains::{RecordCheck, SendingRecord};
use super::smtp_delivery::DirectDelivery;
use crate::domains::{txt_records, DnsLookupError};

/// What a domain needs for mail this server delivers itself, and what DNS
/// has of it now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectRecords {
    /// The TXT record of the key the mail is signed with, when it is signed.
    pub dkim: Option<SendingRecord>,
    /// The mechanism the domain's SPF record needs, such as
    /// `a:mail.example.com`.
    pub spf_term: String,
    /// Whether the domain's SPF record holds it.
    pub spf: RecordCheck,
}

/// A record's tag, such as `p` of `v=DKIM1; k=rsa; p=…`, without the
/// whitespace a long value is split by.
fn tag_value(record: &str, name: &str) -> Option<String> {
    record.split(';').find_map(|tag| {
        let (tag, value) = tag.split_once('=')?;
        (tag.trim().eq_ignore_ascii_case(name)).then(|| value.split_whitespace().collect())
    })
}

/// Whether DNS publishes the key `expected` publishes.
fn dkim_check(found: Result<Vec<String>, DnsLookupError>, expected: &str) -> RecordCheck {
    let key = tag_value(expected, "p");
    match found {
        Ok(records) if records.iter().any(|record| tag_value(record, "p") == key) => RecordCheck::Valid,
        Ok(_) | Err(DnsLookupError::NoRecord) => RecordCheck::Invalid,
        Err(DnsLookupError::Unavailable) => RecordCheck::Unknown,
    }
}

/// Whether the domain's SPF record holds `term`, with or without the `+`
/// that is its default.
fn spf_check(found: Result<Vec<String>, DnsLookupError>, term: &str) -> RecordCheck {
    let holds_term = |record: &String| {
        let mut terms = record.split_whitespace();
        terms.next().is_some_and(|version| version.eq_ignore_ascii_case("v=spf1"))
            && terms.any(|found| found.strip_prefix('+').unwrap_or(found).eq_ignore_ascii_case(term))
    };
    match found {
        Ok(records) if records.iter().any(holds_term) => RecordCheck::Valid,
        Ok(_) | Err(DnsLookupError::NoRecord) => RecordCheck::Invalid,
        Err(DnsLookupError::Unavailable) => RecordCheck::Unknown,
    }
}

/// The records `domain` needs for mail `direct` delivers, each checked.
pub async fn direct_records(direct: &DirectDelivery, domain: &str) -> DirectRecords {
    let spf_term = format!("a:{}", direct.helo());
    let dkim_name = direct.dkim().map(|key| format!("{}._domainkey.{domain}", key.selector()));
    let (spf_found, dkim_found) = tokio::join!(txt_records(domain), async {
        match &dkim_name {
            Some(name) => Some(txt_records(name).await),
            None => None,
        }
    });
    let dkim = direct.dkim().zip(dkim_name).zip(dkim_found).map(|((key, name), found)| {
        let value = key.record_value();
        SendingRecord { record_type: "TXT".to_string(), name, valid: dkim_check(found, &value), value }
    });
    DirectRecords { dkim, spf: spf_check(spf_found, &spf_term), spf_term }
}

#[cfg(test)]
#[path = "direct_records_tests.rs"]
mod tests;
