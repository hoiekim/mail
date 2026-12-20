//! Domains as resources: which domain an address belongs to, who may read and
//! send for it, and how a person proves they control a domain they add.
//!
//! The coarse "may use mail at all" decision stays with the identity provider
//! when single sign-on is on; everything here is mail's own, keyed by mail's
//! user ids, and works the same with no provider at all.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock, RwLock};

use futures_util::future::BoxFuture;

use crate::database::repositories::domains::{
    assign_domain, find_domain, list_domain_access, list_former_domains, readers_of_domain, DomainAccess,
    DomainRole, DOMAIN_NAME_MAX_LENGTH,
};
use crate::database::repositories::users::find_user_by_username;
use crate::database::DbResult;
use crate::util::{get_domain, is_routable_username};

/// The zone `EMAIL_DOMAIN` names, lower-cased: every account's own name sits under it.
pub fn served_zone() -> String {
    get_domain().to_lowercase()
}

/// Whether `name` is the served zone or a name under it.
pub fn is_in_served_zone(name: &str) -> bool {
    let zone = served_zone();
    let target = name.to_lowercase();
    target == zone || target.ends_with(&format!(".{zone}"))
}

/// The account's own name under the served zone, e.g. `bob.example.com`.
pub fn account_domain(username: &str) -> String {
    format!("{}.{}", username.to_lowercase(), served_zone())
}

/// The lower-cased domain part of an address, or "" when it has none.
pub fn domain_of_address(address: &str) -> String {
    match address.rfind('@') {
        Some(at) => address[at + 1..].trim().to_lowercase(),
        None => String::new(),
    }
}

fn is_label(label: &str) -> bool {
    is_routable_username(label)
}

/// The canonical spelling of a domain name someone typed, or `None` when it is
/// not one: lower-case ASCII labels, at least two of them, no trailing dot, at
/// most 253 characters, and a top-level label that is not all digits.
pub fn normalize_domain_name(input: &str) -> Option<String> {
    let lowered = input.trim().to_lowercase();
    let name = lowered.strip_suffix('.').unwrap_or(&lowered);
    if name.is_empty() || name.chars().count() > DOMAIN_NAME_MAX_LENGTH {
        return None;
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|label| is_label(label)) {
        return None;
    }
    if labels.last().is_some_and(|label| label.bytes().all(|b| b.is_ascii_digit())) {
        return None;
    }
    Some(name.to_string())
}

/// The DNS label a verification record goes under, ahead of the domain.
pub const VERIFICATION_LABEL: &str = "_mail-verification";

/// The TXT record that proves control of a domain for a claim.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VerificationRecord {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub host: String,
    pub value: String,
}

/// The TXT record that proves control of `name` for the claim holding `token`.
pub fn verification_record(name: &str, token: &str) -> VerificationRecord {
    VerificationRecord {
        kind: "TXT",
        host: format!("{VERIFICATION_LABEL}.{name}"),
        value: format!("mail-verification={token}"),
    }
}

/// The token a verification record's value holds, as
/// [`verification_record`] writes it: `None` for any other value.
pub fn token_in_record(value: &str) -> Option<&str> {
    let token = value.trim().strip_prefix("mail-verification=")?;
    let well_formed = (1..=64).contains(&token.len())
        && token.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    well_formed.then_some(token)
}

pub fn new_verification_token() -> String {
    let bytes: [u8; 24] = rand::random();
    hex::encode(bytes)
}

/// What a DNS lookup can end in, short of records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DnsLookupError {
    /// The name has no such record.
    NoRecord,
    /// DNS could not be asked.
    Unavailable,
}

/// The DNS lookups domains make; replaceable for tests.
pub trait DnsResolver: Send + Sync {
    fn resolve_txt<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<Vec<String>>, DnsLookupError>>;
    /// `host`'s MX records, as (preference, exchange) pairs.
    fn resolve_mx<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<(u16, String)>, DnsLookupError>>;
}

struct SystemDnsResolver;

fn system_resolver() -> Result<hickory_resolver::TokioAsyncResolver, DnsLookupError> {
    hickory_resolver::TokioAsyncResolver::tokio_from_system_conf().map_err(|_| DnsLookupError::Unavailable)
}

/// Only an answer that the name or the record doesn't exist means "no record":
/// hickory reports SERVFAIL, REFUSED and the other error codes as
/// `NoRecordsFound` too, and those are DNS failing to answer.
fn lookup_error(error: &hickory_resolver::error::ResolveError) -> DnsLookupError {
    use hickory_resolver::error::ResolveErrorKind;
    use hickory_resolver::proto::op::ResponseCode;
    match error.kind() {
        ResolveErrorKind::NoRecordsFound {
            response_code: ResponseCode::NXDomain | ResponseCode::NoError,
            ..
        } => DnsLookupError::NoRecord,
        _ => DnsLookupError::Unavailable,
    }
}

impl DnsResolver for SystemDnsResolver {
    fn resolve_txt<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<Vec<String>>, DnsLookupError>> {
        Box::pin(async move {
            let lookup = system_resolver()?.txt_lookup(host).await.map_err(|error| lookup_error(&error))?;
            Ok(lookup
                .iter()
                .map(|txt| txt.txt_data().iter().map(|chunk| String::from_utf8_lossy(chunk).into_owned()).collect())
                .collect())
        })
    }

    fn resolve_mx<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<Vec<(u16, String)>, DnsLookupError>> {
        Box::pin(async move {
            let lookup = system_resolver()?.mx_lookup(host).await.map_err(|error| lookup_error(&error))?;
            Ok(lookup.iter().map(|mx| (mx.preference(), mx.exchange().to_utf8())).collect())
        })
    }
}

fn resolver_slot() -> &'static RwLock<Arc<dyn DnsResolver>> {
    static SLOT: OnceLock<RwLock<Arc<dyn DnsResolver>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(Arc::new(SystemDnsResolver)))
}

/// The DNS lookups in use: the system's, or a test's.
pub fn current_resolver() -> Arc<dyn DnsResolver> {
    resolver_slot().read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
}

/// Replaces the DNS lookups; for tests. Returns the previous resolver.
pub fn set_dns_resolver(resolver: Arc<dyn DnsResolver>) -> Arc<dyn DnsResolver> {
    let mut slot = resolver_slot().write().unwrap_or_else(|poisoned| poisoned.into_inner());
    std::mem::replace(&mut *slot, resolver)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationCheck {
    Found,
    Missing,
    Unavailable,
}

/// Looks up the verification record for a claim. A TXT record may come back
/// split into several strings, which DNS joins, so each record's chunks are
/// joined before comparing.
pub async fn check_verification_record(name: &str, token: &str) -> VerificationCheck {
    check_verification_record_using(current_resolver().as_ref(), name, token).await
}

/// [`check_verification_record`] with these lookups.
pub async fn check_verification_record_using(resolver: &dyn DnsResolver, name: &str, token: &str) -> VerificationCheck {
    let record = verification_record(name, token);
    match resolver.resolve_txt(&record.host).await {
        Ok(records) => {
            if records.iter().any(|chunks| chunks.concat().trim() == record.value) {
                VerificationCheck::Found
            } else {
                VerificationCheck::Missing
            }
        }
        Err(DnsLookupError::NoRecord) => VerificationCheck::Missing,
        Err(DnsLookupError::Unavailable) => VerificationCheck::Unavailable,
    }
}

/// The TXT records at `host`, each one's strings joined as DNS means them.
pub async fn txt_records(host: &str) -> Result<Vec<String>, DnsLookupError> {
    Ok(current_resolver().resolve_txt(host).await?.into_iter().map(|chunks| chunks.concat()).collect())
}

/// A host that takes a domain's mail, as an MX record names it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MailServer {
    pub priority: u16,
    pub host: String,
}

/// The most preferred of the mail servers `zone`'s MX records name: those at
/// its lowest priority number, which is this server. A domain added here
/// points its own MX records at the same hosts, so the page that adds one can
/// say which. A backup at a higher number, such as a mail provider's inbound
/// host, is left out: mail that lands there never reaches this server, and a
/// backup that doesn't know the added domain refuses its mail, which bounces
/// it where the sender would otherwise have retried. `None` when DNS could
/// not be asked; empty when the zone has no MX record, or only the null MX
/// that refuses all mail (RFC 7505).
pub async fn mail_servers_of(zone: &str) -> Option<Vec<MailServer>> {
    mail_servers_using(current_resolver().as_ref(), zone).await
}

async fn mail_servers_using(resolver: &dyn DnsResolver, zone: &str) -> Option<Vec<MailServer>> {
    let records = match resolver.resolve_mx(zone).await {
        Ok(records) => records,
        Err(DnsLookupError::NoRecord) => Vec::new(),
        Err(DnsLookupError::Unavailable) => return None,
    };
    let mut servers: Vec<MailServer> = records
        .into_iter()
        .map(|(priority, host)| MailServer { priority, host: host.trim_end_matches('.').to_lowercase() })
        .filter(|server| !server.host.is_empty())
        .collect();
    servers.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.host.cmp(&b.host)));
    servers.dedup();
    if let Some(preferred) = servers.first().map(|server| server.priority) {
        servers.retain(|server| server.priority == preferred);
    }
    Some(servers)
}

/// Where mail to `domain` goes: the hosts its MX records name, most
/// preferred first, or the domain itself when it has no MX record (RFC 5321
/// §5.1). Empty for the null MX, which refuses all mail (RFC 7505). `None`
/// when DNS could not be asked.
pub async fn mail_exchangers(domain: &str) -> Option<Vec<String>> {
    exchangers_using(current_resolver().as_ref(), domain).await
}

async fn exchangers_using(resolver: &dyn DnsResolver, domain: &str) -> Option<Vec<String>> {
    match resolver.resolve_mx(domain).await {
        Ok(records) => Some(exchangers_from(records)),
        Err(DnsLookupError::NoRecord) => Some(vec![domain.to_lowercase()]),
        Err(DnsLookupError::Unavailable) => None,
    }
}

fn exchangers_from(mut records: Vec<(u16, String)>) -> Vec<String> {
    records.sort_by_key(|(preference, _)| *preference);
    let mut hosts: Vec<String> = Vec::new();
    for (_, host) in records {
        let host = host.trim_end_matches('.').to_lowercase();
        if host.is_empty() {
            // The null MX: the domain takes no mail at all.
            return Vec::new();
        }
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// The domain an address is delivered into, and the owner whose rows hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryDomain {
    pub domain: String,
    pub owner_id: String,
}

/// The domain this server delivers `address` into, or `None` when it
/// delivers nowhere for it.
///
/// A domain row decides. An account's own name under the served zone that has
/// no row yet gets its row here, the same one the boot backfill gives it.
pub async fn resolve_delivery_domain(address: &str) -> DbResult<Option<DeliveryDomain>> {
    let domain = domain_of_address(address);
    if domain.is_empty() {
        return Ok(None);
    }
    if let Some(row) = find_domain(&domain).await? {
        // A soft-deleted account has no mailbox, and its name stays taken.
        return Ok((!row.owner_deleted).then(|| DeliveryDomain { domain: row.name, owner_id: row.owner_id }));
    }

    let zone = served_zone();
    let Some(label) = domain.strip_suffix(&format!(".{zone}")) else { return Ok(None) };
    if !is_routable_username(label) {
        return Ok(None);
    }
    let Some(account) = find_user_by_username(label).await? else { return Ok(None) };
    // A sign-up still setting its password counts, as in the boot backfill.
    if account.is_deleted == Some(true) {
        return Ok(None);
    }
    if !assign_domain(&account.user_id, &domain).await? {
        let raced = find_domain(&domain).await?;
        return Ok(raced.map(|row| DeliveryDomain { domain: row.name, owner_id: row.owner_id }));
    }
    Ok(Some(DeliveryDomain { domain, owner_id: account.user_id }))
}

/// Whether anyone but `account_id` can read mail delivered to `address`: its
/// domain's owner or a viewer of it. With no `account_id`, whether anyone can
/// read it at all.
pub async fn others_can_read_address(address: &str, account_id: Option<&str>) -> DbResult<bool> {
    let Some(delivery) = resolve_delivery_domain(address).await? else { return Ok(false) };
    let readers = readers_of_domain(&delivery.domain).await?;
    Ok(readers.iter().any(|reader| Some(reader.as_str()) != account_id))
}

/// The names of the domains `user_id` owns.
pub async fn owned_domain_names(user_id: &str) -> DbResult<Vec<String>> {
    Ok(list_domain_access(user_id)
        .await?
        .into_iter()
        .filter(|access| access.role == DomainRole::Owner)
        .map(|access| access.name)
        .collect())
}

/// The domains whose addresses are `user_id`'s own: the ones they own, and
/// the ones they used to own, whose mail stayed with them.
pub async fn own_address_domains(user_id: &str) -> DbResult<Vec<String>> {
    let owned = owned_domain_names(user_id).await?;
    let former = list_former_domains(user_id).await?;
    let mut seen = BTreeSet::new();
    Ok(owned.into_iter().chain(former).filter(|name| seen.insert(name.clone())).collect())
}

/// Whether an address is on one of a set of domains.
#[derive(Debug, Clone, Default)]
pub struct AddressOnDomains {
    names: BTreeSet<String>,
}

impl AddressOnDomains {
    pub fn new<S: AsRef<str>>(domains: &[S]) -> AddressOnDomains {
        AddressOnDomains { names: domains.iter().map(|domain| domain.as_ref().to_lowercase()).collect() }
    }

    pub fn matches(&self, address: &str) -> bool {
        self.names.contains(&domain_of_address(address))
    }
}

/// The domains `user_id` holds the viewer role on.
pub async fn viewed_domains(user_id: &str) -> DbResult<Vec<DomainAccess>> {
    Ok(list_domain_access(user_id).await?.into_iter().filter(|access| access.role == DomainRole::Viewer).collect())
}

/// The domain a send goes out from when the sender names none: the served
/// zone itself when the account owns it, then the account's own name, then
/// the first domain it owns.
pub fn default_domain(owned: &[String], username: &str) -> Option<String> {
    let zone = served_zone();
    if owned.contains(&zone) {
        return Some(zone);
    }
    let own = account_domain(username);
    if owned.contains(&own) {
        return Some(own);
    }
    owned.first().cloned()
}

/// The Mailgun sending domain for mail from `domain`: the served zone for any
/// name under it, and the domain itself otherwise.
pub fn mailgun_domain_for(domain: &str) -> String {
    if is_in_served_zone(domain) {
        get_domain()
    } else {
        domain.to_string()
    }
}

/// An IMAP or SMTP login split into the person and the domain it is scoped
/// to: `bob` signs bob in to everything bob owns, `bob@example.com` to the
/// one domain `example.com`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedLogin {
    pub username: String,
    pub domain: Option<String>,
}

pub fn parse_scoped_login(login: &str) -> ScopedLogin {
    match login.rfind('@') {
        None => ScopedLogin { username: login.to_string(), domain: None },
        Some(at) => ScopedLogin { username: login[..at].to_string(), domain: Some(login[at + 1..].to_lowercase()) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn domain_names_are_normalized_or_refused() {
        assert_eq!(normalize_domain_name(" Example.NET. ").as_deref(), Some("example.net"));
        assert_eq!(normalize_domain_name("a.b.example").as_deref(), Some("a.b.example"));
        assert_eq!(normalize_domain_name("xn--bcher-kva.example").as_deref(), Some("xn--bcher-kva.example"));
        for bad in [
            "",
            "example",
            "localhost",
            "-a.example",
            "a-.example",
            "a_b.example",
            "1.2.3.4",
            "a..example",
            "white space.example",
            "quote'.example",
            &format!("{}.example", "a".repeat(64)),
            &format!("{}example", "a.".repeat(127)),
            &"a.".repeat(130),
        ] {
            assert_eq!(normalize_domain_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_account_owns_its_lower_cased_name_under_the_served_zone() {
        assert_eq!(account_domain("Bob"), format!("bob.{}", served_zone()));
    }

    #[test]
    fn addresses_split_on_their_last_at() {
        assert_eq!(domain_of_address("A@B@Example.ORG "), "example.org");
        assert_eq!(domain_of_address("nobody"), "");
        assert_eq!(
            parse_scoped_login("bob@Example.com"),
            ScopedLogin { username: "bob".into(), domain: Some("example.com".into()) }
        );
        assert_eq!(parse_scoped_login("bob"), ScopedLogin { username: "bob".into(), domain: None });
    }

    #[test]
    fn the_default_domain_prefers_the_zone_then_the_own_name() {
        let zone = served_zone();
        let own = account_domain("bob");
        assert_eq!(default_domain(&["x.example".into(), own.clone()], "bob"), Some(own.clone()));
        assert_eq!(default_domain(&[own.clone(), zone.clone()], "bob"), Some(zone));
        assert_eq!(default_domain(&["x.example".into()], "bob").as_deref(), Some("x.example"));
        assert_eq!(default_domain(&[], "bob"), None);
    }

    #[test]
    fn verification_records_name_the_label_and_token() {
        let record = verification_record("example.net", "abc");
        assert_eq!(record.host, "_mail-verification.example.net");
        assert_eq!(record.value, "mail-verification=abc");
        assert_eq!(new_verification_token().len(), 48);
    }

    /// Answers every MX lookup with the same result.
    struct FixedMx(Result<Vec<(u16, String)>, DnsLookupError>);

    impl DnsResolver for FixedMx {
        fn resolve_txt<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<Vec<String>>, DnsLookupError>> {
            Box::pin(async { Err(DnsLookupError::NoRecord) })
        }

        fn resolve_mx<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Result<Vec<(u16, String)>, DnsLookupError>> {
            Box::pin(async move { self.0.clone() })
        }
    }

    async fn mail_servers(answer: Result<Vec<(u16, &str)>, DnsLookupError>) -> Option<Vec<MailServer>> {
        let answer = answer.map(|records| records.into_iter().map(|(p, host)| (p, host.to_string())).collect());
        mail_servers_using(&FixedMx(answer), "example.com").await
    }

    fn server(priority: u16, host: &str) -> MailServer {
        MailServer { priority, host: host.to_string() }
    }

    #[tokio::test]
    async fn mail_servers_are_the_zones_most_preferred_mx_hosts() {
        assert_eq!(
            mail_servers(Ok(vec![
                (20, "Backup.Example.com."),
                (10, "mx-b.example.com."),
                (10, "mx-a.example.com."),
                (10, "MX-B.example.com."),
            ]))
            .await,
            // Hosts that share the lowest priority come in one order whatever
            // order DNS answered in, and a host listed twice comes once.
            Some(vec![server(10, "mx-a.example.com"), server(10, "mx-b.example.com")])
        );
    }

    #[tokio::test]
    async fn mail_servers_leave_out_a_backup_mx() {
        // The served zone's own server first, and a provider's inbound host as
        // a backup: only the first is this server.
        assert_eq!(
            mail_servers(Ok(vec![(10, "inbound.provider.example."), (1, "mail.example.com.")])).await,
            Some(vec![server(1, "mail.example.com")])
        );
    }

    #[tokio::test]
    async fn mail_servers_are_empty_without_an_mx_record_or_with_a_null_mx() {
        assert_eq!(mail_servers(Err(DnsLookupError::NoRecord)).await, Some(vec![]));
        assert_eq!(mail_servers(Ok(vec![(0, ".")])).await, Some(vec![]));
    }

    #[tokio::test]
    async fn mail_servers_are_unknown_when_dns_cannot_be_asked() {
        assert_eq!(mail_servers(Err(DnsLookupError::Unavailable)).await, None);
    }

    async fn exchangers(answer: Result<Vec<(u16, &str)>, DnsLookupError>) -> Option<Vec<String>> {
        let answer = answer.map(|records| records.into_iter().map(|(p, host)| (p, host.to_string())).collect());
        exchangers_using(&FixedMx(answer), "Example.com").await
    }

    #[tokio::test]
    async fn exchangers_are_every_mx_host_most_preferred_first() {
        assert_eq!(
            exchangers(Ok(vec![(20, "Backup.Example.com."), (10, "mx.example.com."), (10, "MX.example.com")])).await,
            Some(vec!["mx.example.com".to_string(), "backup.example.com".to_string()])
        );
    }

    #[tokio::test]
    async fn a_domain_without_mx_takes_its_own_mail_and_a_null_mx_takes_none() {
        assert_eq!(exchangers(Err(DnsLookupError::NoRecord)).await, Some(vec!["example.com".to_string()]));
        assert_eq!(exchangers(Ok(vec![(0, ".")])).await, Some(vec![]));
        assert_eq!(exchangers(Err(DnsLookupError::Unavailable)).await, None);
    }

    #[tokio::test]
    async fn mail_servers_of_asks_the_replaceable_resolver() {
        let answer = Ok(vec![(10, "mail.example.com.".to_string())]);
        let previous = set_dns_resolver(Arc::new(FixedMx(answer)));
        let servers = mail_servers_of("example.com").await;
        set_dns_resolver(previous);
        assert_eq!(servers, Some(vec![server(10, "mail.example.com")]));
    }

    #[test]
    fn only_a_name_or_record_that_does_not_exist_is_no_record() {
        use hickory_resolver::error::{ResolveError, ResolveErrorKind};
        use hickory_resolver::proto::op::{Query, ResponseCode};
        let answered = |response_code| {
            lookup_error(&ResolveError::from(ResolveErrorKind::NoRecordsFound {
                query: Box::new(Query::default()),
                soa: None,
                negative_ttl: None,
                response_code,
                trusted: false,
            }))
        };
        assert_eq!(answered(ResponseCode::NXDomain), DnsLookupError::NoRecord);
        assert_eq!(answered(ResponseCode::NoError), DnsLookupError::NoRecord);
        assert_eq!(answered(ResponseCode::ServFail), DnsLookupError::Unavailable);
        assert_eq!(answered(ResponseCode::Refused), DnsLookupError::Unavailable);
        assert_eq!(lookup_error(&ResolveError::from("timed out")), DnsLookupError::Unavailable);
    }

    #[test]
    fn address_predicates_ignore_case() {
        let own = AddressOnDomains::new(&["Example.org"]);
        assert!(own.matches("Info@EXAMPLE.org"));
        assert!(!own.matches("info@other.example"));
    }
}
