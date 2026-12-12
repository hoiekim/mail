use serde_json::json;

use super::*;

fn found(records: &[&str]) -> Result<Vec<String>, DnsLookupError> {
    Ok(records.iter().map(|record| record.to_string()).collect())
}

#[test]
fn a_dkim_record_is_found_when_it_publishes_the_same_key() {
    let expected = "v=DKIM1; k=rsa; p=MIIBIjANBgkq";
    assert_eq!(dkim_check(found(&["v=DKIM1;k=rsa; p=MIIBIjAN Bgkq"]), expected), RecordCheck::Valid);
    assert_eq!(dkim_check(found(&["unrelated", "v=DKIM1; p=MIIBIjANBgkq"]), expected), RecordCheck::Valid);
    assert_eq!(dkim_check(found(&["v=DKIM1; k=rsa; p=OTHER"]), expected), RecordCheck::Invalid);
    assert_eq!(dkim_check(found(&["v=DKIM1; k=rsa"]), expected), RecordCheck::Invalid);
    assert_eq!(dkim_check(Err(DnsLookupError::NoRecord), expected), RecordCheck::Invalid);
    assert_eq!(dkim_check(Err(DnsLookupError::Unavailable), expected), RecordCheck::Unknown);
}

#[test]
fn an_spf_record_is_found_when_it_names_this_server() {
    let term = "a:mail.example.com";
    for record in ["v=spf1 a:mail.example.com ~all", "V=SPF1 include:mailgun.org +A:Mail.Example.com -all"] {
        assert_eq!(spf_check(found(&["google-site-verification=x", record]), term), RecordCheck::Valid, "{record}");
    }
    for record in ["v=spf1 include:mailgun.org ~all", "v=spf1 a:mail.example.com.evil ~all", "a:mail.example.com"] {
        assert_eq!(spf_check(found(&[record]), term), RecordCheck::Invalid, "{record}");
    }
    assert_eq!(spf_check(Err(DnsLookupError::NoRecord), term), RecordCheck::Invalid);
    assert_eq!(spf_check(Err(DnsLookupError::Unavailable), term), RecordCheck::Unknown);
}

#[test]
fn the_records_serialize_as_the_client_reads_them() {
    let records = DirectRecords {
        dkim: Some(SendingRecord {
            record_type: "TXT".into(),
            name: "mail._domainkey.example.com".into(),
            value: "v=DKIM1; k=rsa; p=x".into(),
            valid: RecordCheck::Invalid,
        }),
        spf_term: "a:mail.example.org".into(),
        spf: RecordCheck::Unknown,
    };
    assert_eq!(
        serde_json::to_value(records).unwrap(),
        json!({
            "dkim": { "type": "TXT", "name": "mail._domainkey.example.com", "value": "v=DKIM1; k=rsa; p=x", "valid": "invalid" },
            "spfTerm": "a:mail.example.org",
            "spf": "unknown",
        })
    );
}
