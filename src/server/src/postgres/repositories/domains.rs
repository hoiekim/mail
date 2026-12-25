//! The domains, domain_claims, domain_roles and former_domains tables.
//!
//! A domain is a resource with one owner, the row's `user_id`, which also
//! keys the domain's mail rows. Other people hold roles on it through
//! `domain_roles`.

use hoie_database_client::{
    coalesce, col, count, days, exists, now, null, scalar, val, when, Batch, Delete, ErrorCode, Expr, Insert, KeyRange,
    Query, Update, PRIMARY,
};
use serde_json::Value;

use crate::postgres::schema::{
    self, INDEX_DOMAINS_NAME, INDEX_DOMAINS_USER, INDEX_DOMAIN_CLAIMS_NAME_USER, INDEX_DOMAIN_CLAIMS_USER,
    INDEX_DOMAIN_ROLES_USER,
};
use crate::postgres::{not_deleted, pool, with_transaction, DbError, DbResult, Executor, QueryResult, Row};

/// Ceiling on domains per account, counting claims not verified yet.
pub const DOMAIN_COUNT_MAX: i64 = 100;
/// Ceiling on viewers per domain.
pub const DOMAIN_VIEWER_COUNT_MAX: i64 = 100;
/// The longest DNS name.
pub const DOMAIN_NAME_MAX_LENGTH: usize = 253;
/// How many days a verified domain's verification record may be missing
/// from DNS before the domain is released.
pub const RECORD_MISSING_DAYS: i64 = 14;

/// The role a person holds on a domain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainRole {
    Owner,
    Viewer,
}

impl DomainRole {
    pub fn as_str(self) -> &'static str {
        match self {
            DomainRole::Owner => "owner",
            DomainRole::Viewer => "viewer",
        }
    }

    fn parse(value: &str) -> DomainRole {
        if value == "owner" {
            DomainRole::Owner
        } else {
            DomainRole::Viewer
        }
    }
}

/// A domain as one person sees it: its owner and the role they hold on it.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainAccess {
    pub domain_id: String,
    pub name: String,
    /// The owner, whose `user_id` keys the domain's mail rows.
    pub owner_id: String,
    pub owner_username: String,
    pub role: DomainRole,
    pub verified_at: Option<String>,
    /// How mail from the domain goes out.
    pub sends_via: SendsVia,
    /// The verification record a verified domain keeps in DNS, and what its
    /// last checks found; see [`KeptRecord`].
    pub record: Option<KeptRecord>,
}

/// The token of the verification record a verified domain keeps in DNS,
/// when it was last looked for, and since when it has been missing.
#[derive(Debug, Clone, PartialEq)]
pub struct KeptRecord {
    pub token: String,
    pub checked_at: Option<String>,
    pub missing_since: Option<String>,
}

fn kept_record(row: &Row) -> Option<KeptRecord> {
    Some(KeptRecord {
        token: row.opt_text("token").filter(|token| !token.is_empty())?,
        checked_at: row.opt_text("record_checked_at"),
        missing_since: row.opt_text("record_missing_since"),
    })
}

fn to_access(row: &Row) -> DomainAccess {
    DomainAccess {
        domain_id: row.text("domain_id"),
        name: row.text("name"),
        owner_id: row.text("owner_id"),
        owner_username: row.text("owner_username"),
        role: DomainRole::parse(&row.text("role")),
        verified_at: row.opt_text("verified_at"),
        sends_via: SendsVia::stored(row.opt_text("sends_via").as_deref()),
        record: kept_record(row),
    }
}

/// Runs statements as one batch: one round trip, atomic, and a batch of
/// queries alone reads one moment of the database. `writes` says which
/// statements are writes, whose count is the rows they wrote.
async fn run_batch(batch: Batch, writes: &[bool]) -> DbResult<Vec<QueryResult>> {
    let answers = pool().raw()?.batch(batch).await?;
    Ok(answers.into_iter().zip(writes).map(|(rows, write)| QueryResult::of(rows, *write)).collect())
}

/// What `to_access` reads, from a query on `domains d` joined to its owner
/// `o`, with the role the person holds.
fn access_columns(query: Query, role: impl Into<Expr>) -> Query {
    query
        .select("domain_id", col("d.domain_id"))
        .select("name", col("d.name"))
        .select("owner_id", col("d.user_id"))
        .select("owner_username", col("o.username"))
        .select("verified_at", col("d.verified_at"))
        .select("sends_via", col("d.sends_via"))
        .select("token", col("d.token"))
        .select("record_checked_at", col("d.record_checked_at"))
        .select("record_missing_since", col("d.record_missing_since"))
        .select("role", role)
}

/// Every domain the person owns or holds a role on, by name. The domains
/// they own and the ones they hold a role on are two indexes, read in one
/// batch and merged here; a domain in both is theirs as its owner.
pub async fn list_domain_access(user_id: &str) -> DbResult<Vec<DomainAccess>> {
    let domains = schema::table("domains");
    let roles = schema::table("domain_roles");
    let owned = access_columns(
        Query::table("domains")
            .alias("d")
            .index(INDEX_DOMAINS_USER, KeyRange::eq([domains.val("user_id", user_id)]))
            .join(Query::table("users").alias("o").key([col("d.user_id")])),
        val(DomainRole::Owner.as_str()),
    );
    let held = access_columns(
        Query::table("domain_roles")
            .alias("r")
            .index(INDEX_DOMAIN_ROLES_USER, KeyRange::eq([roles.val("user_id", user_id)]))
            .join(Query::table("domains").alias("d").key([col("r.domain_id")]))
            .join(Query::table("users").alias("o").key([col("d.user_id")])),
        when(col("d.user_id").eq(domains.val("user_id", user_id)), DomainRole::Owner.as_str(), col("r.role")),
    );
    let answers = run_batch(Batch::new().add(owned).add(held), &[false, false]).await?;
    let mut access: Vec<DomainAccess> = Vec::new();
    for row in answers.iter().flat_map(|answer| answer.rows.iter()) {
        let entry = to_access(row);
        if !access.iter().any(|seen| seen.domain_id == entry.domain_id) {
            access.push(entry);
        }
    }
    access.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Ok(access)
}

/// The person's role on `name`, or `None` when they hold none. The owner is
/// the row's `user_id`; anyone else holds the role their `domain_roles` row
/// names.
pub async fn get_domain_access(user_id: &str, name: &str) -> DbResult<Option<DomainAccess>> {
    let domains = schema::table("domains");
    let roles = schema::table("domain_roles");
    let person = domains.val("user_id", user_id);
    let query = access_columns(
        Query::table("domains")
            .alias("d")
            .index(INDEX_DOMAINS_NAME, KeyRange::eq([name.to_lowercase()]))
            .join(Query::table("users").alias("o").key([col("d.user_id")]))
            .left_join(Query::table("domain_roles").alias("r").key([col("d.domain_id"), roles.val("user_id", user_id)]))
            .filter(col("d.user_id").eq(person.clone()).or(col("r.user_id").is_not_null())),
        when(col("d.user_id").eq(person), DomainRole::Owner.as_str(), col("r.role")),
    );
    Ok(pool().first(query).await?.as_ref().map(to_access))
}

/// A domain row, whoever owns it.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainRow {
    pub domain_id: String,
    pub name: String,
    pub owner_id: String,
    /// The owner's account is soft-deleted: the name stays taken, and nothing
    /// is delivered to it.
    pub owner_deleted: bool,
}

/// The domain row for `name`, whoever owns it.
pub async fn find_domain(name: &str) -> DbResult<Option<DomainRow>> {
    let query = Query::table("domains")
        .alias("d")
        .index(INDEX_DOMAINS_NAME, KeyRange::eq([name.to_lowercase()]))
        .join(Query::table("users").alias("u").key([col("d.user_id")]))
        .select("domain_id", col("d.domain_id"))
        .select("name", col("d.name"))
        .select("user_id", col("d.user_id"))
        .select("owner_deleted", col("u.is_deleted"));
    Ok(pool().first(query).await?.map(|row| DomainRow {
        domain_id: row.text("domain_id"),
        name: row.text("name"),
        owner_id: row.text("user_id"),
        // `is_deleted IS TRUE`: NULL is not deleted.
        owner_deleted: row.opt_bool("owner_deleted") == Some(true),
    }))
}

/// How mail from a domain goes out: through Mailgun, or delivered by this
/// server itself over SMTP. Kept on the domain's row as `sends_via`; no
/// value is Mailgun, as every domain sent before the choice existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendsVia {
    #[default]
    Mailgun,
    Smtp,
}

impl SendsVia {
    pub fn as_str(self) -> &'static str {
        match self {
            SendsVia::Mailgun => "mailgun",
            SendsVia::Smtp => "smtp",
        }
    }

    /// The choice a request names, or `None` for anything else.
    pub fn parse(value: &str) -> Option<SendsVia> {
        match value {
            "mailgun" => Some(SendsVia::Mailgun),
            "smtp" => Some(SendsVia::Smtp),
            _ => None,
        }
    }

    /// The stored value: only `smtp` is SMTP, so a row the column was added
    /// to, with none, sends as it did.
    fn stored(value: Option<&str>) -> SendsVia {
        if value == Some("smtp") {
            SendsVia::Smtp
        } else {
            SendsVia::Mailgun
        }
    }
}

/// How mail from the domain `name` goes out; Mailgun when no row has the
/// name.
pub async fn sends_via_of(name: &str) -> DbResult<SendsVia> {
    let query = Query::table("domains")
        .index(INDEX_DOMAINS_NAME, KeyRange::eq([name.to_lowercase()]))
        .columns(["sends_via"]);
    Ok(pool().first(query).await?.map_or(SendsVia::Mailgun, |row| SendsVia::stored(row.opt_text("sends_via").as_deref())))
}

/// Sets how mail from the domain goes out, while `owner_id` still owns it.
/// Mailgun is stored as no value, as it reads. Returns whether the row was
/// theirs: `false` when the domain is gone or moved to another owner.
pub async fn set_sends_via(domain_id: &str, owner_id: &str, via: SendsVia) -> DbResult<bool> {
    let domains = schema::table("domains");
    let value: Option<&str> = match via {
        SendsVia::Mailgun => None,
        SendsVia::Smtp => Some(SendsVia::Smtp.as_str()),
    };
    let update = domains.assign(
        Update::table("domains").key(domains.key([domain_id])).filter(domains.eq("user_id", owner_id)),
        &[("sends_via", value.into())],
    );
    Ok(pool().update(update).await?.any())
}

/// The user ids of everyone who can read mail delivered to `name`: the
/// owner, then each role holder, each once.
pub async fn readers_of_domain(name: &str) -> DbResult<Vec<String>> {
    let query = Query::table("domains")
        .alias("d")
        .index(INDEX_DOMAINS_NAME, KeyRange::eq([name.to_lowercase()]))
        .left_join(Query::table("domain_roles").alias("r").range(KeyRange::eq([col("d.domain_id")])))
        .select("owner_id", col("d.user_id"))
        .select("reader_id", col("r.user_id"));
    let rows = pool().rows(query).await?;
    let mut readers: Vec<String> = Vec::new();
    for row in &rows {
        for reader in [row.opt_text("owner_id"), row.opt_text("reader_id")].into_iter().flatten() {
            if !readers.contains(&reader) {
                readers.push(reader);
            }
        }
    }
    Ok(readers)
}

/// Assigns `name` to `user_id` without a DNS check, unless the name is taken.
/// Only for names this server answers for itself and for the operator.
/// True when the name now belongs to `user_id`.
pub async fn assign_domain(user_id: &str, name: &str) -> DbResult<bool> {
    let normalized = name.to_lowercase();
    let domains = schema::table("domains");
    let insert = domains
        .insert(&[("name", normalized.as_str().into()), ("user_id", user_id.into())])
        .on_conflict_do_nothing_on(INDEX_DOMAINS_NAME)
        .returning(["user_id"]);
    let owner = Query::table("domains").index(INDEX_DOMAINS_NAME, KeyRange::eq([normalized.as_str()])).columns(["user_id"]);
    let answers = run_batch(Batch::new().add(insert).add(owner), &[true, false]).await?;
    Ok(answers.iter().flat_map(|answer| answer.rows.iter()).any(|row| row.text("user_id") == user_id))
}

/// Gives every account that is not deleted, and whose username is a DNS
/// label, its own name under `zone`. Idempotent; a taken name stays taken.
pub async fn backfill_account_domains(zone: &str) -> DbResult<u64> {
    let zone = zone.to_lowercase();
    with_transaction(|tx| {
        Box::pin(async move {
            let accounts = tx
                .rows_unindexed(Query::table("users").whole().filter(not_deleted()).columns(["user_id", "username"]))
                .await?;
            let domains = schema::table("domains");
            // The label test `username ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'` was.
            let names: Vec<(String, String)> = accounts
                .iter()
                .map(|row| (row.text("username"), row.text("user_id")))
                .filter(|(username, _)| crate::util::is_routable_username(username))
                .map(|(username, user_id)| (format!("{username}.{zone}"), user_id))
                .collect();
            let mut added = 0;
            for chunk in names.chunks(500) {
                let insert = chunk.iter().fold(Insert::into("domains").columns(["name", "user_id"]), |insert, (name, user_id)| {
                    insert.values([domains.val("name", name.as_str()), domains.val("user_id", user_id.as_str())])
                });
                added += tx.insert(insert.on_conflict_do_nothing_on(INDEX_DOMAINS_NAME)).await?.row_count.unwrap_or(0);
            }
            Ok::<_, DbError>(added)
        })
    })
    .await
}

/// Removes a domain its owner no longer wants, remembering it as a former
/// one of theirs. Its mail stays with the owner.
pub async fn delete_owned_domain(user_id: &str, name: &str) -> DbResult<bool> {
    let normalized = name.to_lowercase();
    let domains = schema::table("domains");
    let former = schema::table("former_domains");
    // The record of the former domain is written only if the delete removed
    // the row: a batch stops, undone, at an unmet expectation.
    let batch = Batch::new()
        .add(
            Delete::from("domains")
                .index(INDEX_DOMAINS_NAME, KeyRange::eq([normalized.as_str()]))
                .filter(domains.eq("user_id", user_id)),
        )
        .expect(1)
        .add(
            former
                .insert(&[("user_id", user_id.into()), ("name", normalized.as_str().into())])
                .on_conflict_do_nothing_on(PRIMARY),
        );
    match run_batch(batch, &[true, true]).await {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind, Some(ErrorCode::Unmet)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// The domains an account owned and no longer does, whose mail it still holds.
pub async fn list_former_domains(user_id: &str) -> DbResult<Vec<String>> {
    let former = schema::table("former_domains");
    // The primary key is (user_id, name): its order is the names' order.
    let rows = pool()
        .rows(Query::table("former_domains").range(KeyRange::eq([former.val("user_id", user_id)])).columns(["name"]))
        .await?;
    Ok(rows.iter().map(|row| row.text("name")).collect())
}

/// A pending claim on a domain, proved by its DNS record.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainClaim {
    pub name: String,
    pub token: String,
    pub created_at: String,
}

fn to_claim(row: &Row) -> DomainClaim {
    DomainClaim {
        name: row.text("name"),
        token: row.text("token"),
        created_at: match row.get("created_at") {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        },
    }
}

const CLAIM_COLUMNS: [&str; 3] = ["name", "token", "created_at"];

pub async fn list_claims(user_id: &str) -> DbResult<Vec<DomainClaim>> {
    let claims = schema::table("domain_claims");
    let rows = pool()
        .rows(
            Query::table("domain_claims")
                .index(INDEX_DOMAIN_CLAIMS_USER, KeyRange::eq([claims.val("user_id", user_id)]))
                .columns(CLAIM_COLUMNS)
                .order_by(col("name")),
        )
        .await?;
    Ok(rows.iter().map(to_claim).collect())
}

/// The claim `user_id` holds on `name`.
fn claim_query(user_id: &str, name: &str) -> Query {
    let claims = schema::table("domain_claims");
    Query::table("domain_claims")
        .index(INDEX_DOMAIN_CLAIMS_NAME_USER, KeyRange::eq([claims.val("name", name.to_lowercase()), claims.val("user_id", user_id)]))
        .columns(CLAIM_COLUMNS)
}

pub async fn get_claim(user_id: &str, name: &str) -> DbResult<Option<DomainClaim>> {
    Ok(pool().first(claim_query(user_id, name)).await?.as_ref().map(to_claim))
}

#[derive(Debug, Clone, PartialEq)]
pub enum AddClaimResult {
    Created(DomainClaim),
    Exists(DomainClaim),
    AtLimit,
}

/// Records a claim on `name`, or returns the one the person already has.
/// The count and the insert are one exclusive transaction, so concurrent
/// claims cannot pass the ceiling together.
pub async fn add_claim(user_id: &str, name: &str, token: &str) -> DbResult<AddClaimResult> {
    let (user_id, name, token) = (user_id.to_string(), name.to_lowercase(), token.to_string());
    with_transaction(|tx| {
        Box::pin(async move {
            let claims = schema::table("domain_claims");
            let domains = schema::table("domains");
            let held = |table: &str, index: &str, user: Expr| {
                scalar(Query::table(table).index(index, KeyRange::eq([user])).select("n", count()))
            };
            let taken = tx
                .first(Query::row().select(
                    "taken",
                    held("domain_claims", INDEX_DOMAIN_CLAIMS_USER, claims.val("user_id", user_id.as_str()))
                        .add(held("domains", INDEX_DOMAINS_USER, domains.val("user_id", user_id.as_str()))),
                ))
                .await?
                .map_or(0, |row| row.i64("taken"));
            if taken < DOMAIN_COUNT_MAX {
                let insert = claims
                    .insert(&[
                        ("name", name.as_str().into()),
                        ("user_id", user_id.as_str().into()),
                        ("token", token.as_str().into()),
                    ])
                    .on_conflict_do_nothing_on(INDEX_DOMAIN_CLAIMS_NAME_USER)
                    .returning(CLAIM_COLUMNS);
                if let Some(row) = tx.first(insert).await? {
                    return Ok(AddClaimResult::Created(to_claim(&row)));
                }
            }
            Ok::<_, DbError>(match tx.first(claim_query(&user_id, &name)).await? {
                Some(existing) => AddClaimResult::Exists(to_claim(&existing)),
                None => AddClaimResult::AtLimit,
            })
        })
    })
    .await
}

pub async fn delete_claim(user_id: &str, name: &str) -> DbResult<bool> {
    let claims = schema::table("domain_claims");
    let delete = Delete::from("domain_claims")
        .index(INDEX_DOMAIN_CLAIMS_NAME_USER, KeyRange::eq([claims.val("name", name.to_lowercase()), claims.val("user_id", user_id)]));
    Ok(pool().delete(delete).await?.row_count.unwrap_or(0) > 0)
}

#[derive(Debug, Clone, PartialEq)]
pub enum PromoteClaimResult {
    Verified { previous_owner_id: Option<String> },
    Missing,
}

/// Turns a claim whose DNS record was just proved into the domain, in one
/// transaction. A name someone else owns moves to the claimant, its roles are
/// dropped, and it is remembered as one of the previous owner's former domains.
pub async fn promote_claim(user_id: &str, name: &str, token: &str) -> DbResult<PromoteClaimResult> {
    let (user_id, normalized, token) = (user_id.to_string(), name.to_lowercase(), token.to_string());
    with_transaction(|tx| {
        Box::pin(async move {
            let (user_id, token) = (user_id.as_str(), token.as_str());
            let claims = schema::table("domain_claims");
            let domains = schema::table("domains");
            let claimed = tx
                .delete(
                    Delete::from("domain_claims")
                        .index(
                            INDEX_DOMAIN_CLAIMS_NAME_USER,
                            KeyRange::eq([claims.val("name", normalized.as_str()), claims.val("user_id", user_id)]),
                        )
                        .filter(claims.eq("token", token)),
                )
                .await?;
            if !claimed.any() {
                // Nothing was written: committing leaves everything as it was.
                return Ok(PromoteClaimResult::Missing);
            }
            // No `FOR UPDATE`: the transaction is the only writer until it ends.
            let existing = tx
                .first(
                    Query::table("domains")
                        .index(INDEX_DOMAINS_NAME, KeyRange::eq([normalized.as_str()]))
                        .columns(["domain_id", "user_id"]),
                )
                .await?;
            let mut previous_owner_id = None;
            match existing {
                None => {
                    tx.insert(
                        domains
                            .insert(&[
                                ("name", normalized.as_str().into()),
                                ("user_id", user_id.into()),
                                ("token", token.into()),
                            ])
                            .set("verified_at", now())
                            .set("record_checked_at", now()),
                    )
                    .await?;
                }
                Some(row) if row.text("user_id") == user_id => {
                    let domain = Update::table("domains").key(domains.key([row.text("domain_id")]));
                    tx.update(proved(domain, token)).await?;
                }
                Some(row) => {
                    let domain_id = row.text("domain_id");
                    let previous = row.text("user_id");
                    let roles = schema::table("domain_roles");
                    let domain_roles = KeyRange::eq([roles.val("domain_id", domain_id.as_str())]);
                    tx.delete(Delete::from("domain_roles").range(domain_roles)).await?;
                    tx.insert(
                        schema::table("former_domains")
                            .insert(&[("user_id", previous.as_str().into()), ("name", normalized.as_str().into())])
                            .on_conflict_do_nothing_on(PRIMARY),
                    )
                    .await?;
                    tx.update(proved(
                        domains.assign(
                            Update::table("domains").key(domains.key([domain_id.as_str()])),
                            // The previous owner's choice of how it sends is theirs.
                            &[("user_id", user_id.into()), ("sends_via", Option::<&str>::None.into())],
                        ),
                        token,
                    ))
                    .await?;
                    previous_owner_id = Some(previous);
                }
            }
            Ok(PromoteClaimResult::Verified { previous_owner_id })
        })
    })
    .await
}

/// `update` marking its domain verified just now with the record holding
/// `token`, found just now.
fn proved(update: Update, token: &str) -> Update {
    schema::table("domains")
        .assign(update, &[("token", token.into())])
        .set("verified_at", now())
        .set("record_checked_at", now())
        .set("record_missing_since", null())
}

/// A domain proved by a DNS record, whose record is looked for again.
#[derive(Debug, Clone, PartialEq)]
pub struct VerifiedDomain {
    pub domain_id: String,
    pub name: String,
    pub owner_id: String,
    /// `None` for a domain verified before the token was kept.
    pub token: Option<String>,
    pub missing_since: Option<String>,
}

impl VerifiedDomain {
    pub fn of(access: &DomainAccess) -> VerifiedDomain {
        VerifiedDomain {
            domain_id: access.domain_id.clone(),
            name: access.name.clone(),
            owner_id: access.owner_id.clone(),
            token: access.record.as_ref().map(|record| record.token.clone()),
            missing_since: access.record.as_ref().and_then(|record| record.missing_since.clone()),
        }
    }
}

/// Every domain proved by a DNS record, by name. A domain this server or its
/// operator assigned was never proved, and is not listed.
pub async fn list_verified_domains() -> DbResult<Vec<VerifiedDomain>> {
    let rows = pool()
        .rows_unindexed(
            Query::table("domains")
                .whole()
                .filter(col("verified_at").is_not_null())
                .columns(["domain_id", "name", "user_id", "token", "record_missing_since"])
                .order_by(col("name")),
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| VerifiedDomain {
            domain_id: row.text("domain_id"),
            name: row.text("name"),
            owner_id: row.text("user_id"),
            token: row.opt_text("token").filter(|token| !token.is_empty()),
            missing_since: row.opt_text("record_missing_since"),
        })
        .collect())
}

/// The domain row, while `owner_id` still owns it.
fn owned_row(domain_id: &str, owner_id: &str) -> Update {
    let domains = schema::table("domains");
    Update::table("domains").key(domains.key([domain_id])).filter(domains.eq("user_id", owner_id))
}

/// Gives a domain verified before tokens were kept the token its record is
/// looked for by from now on. False when the domain has one already, or
/// has moved to someone else.
pub async fn keep_record_token(domain_id: &str, owner_id: &str, token: &str) -> DbResult<bool> {
    let domains = schema::table("domains");
    let update = domains.assign(owned_row(domain_id, owner_id).filter(col("token").is_null()), &[("token", token.into())]);
    Ok(pool().update(update).await?.any())
}

/// The tokens of the claims others hold on `name`, whose records may stand
/// beside its owner's.
pub async fn claim_tokens_of_others(name: &str, owner_id: &str) -> DbResult<Vec<String>> {
    let claims = schema::table("domain_claims");
    let rows = pool()
        .rows(
            Query::table("domain_claims")
                .index(INDEX_DOMAIN_CLAIMS_NAME_USER, KeyRange::eq([claims.val("name", name.to_lowercase())]))
                .filter(col("user_id").ne(claims.val("user_id", owner_id)))
                .columns(["token"]),
        )
        .await?;
    Ok(rows.iter().map(|row| row.text("token")).collect())
}

/// Records that the domain's record holding `token` was looked for just now,
/// and found or not: a record found clears its missing time, one missing
/// keeps the time it was first missed. The time it has been missing since,
/// or `None` when the domain has moved on (another owner or another token)
/// and nothing was written.
pub async fn record_check(domain_id: &str, owner_id: &str, token: &str, found: bool) -> DbResult<Option<Option<String>>> {
    let domains = schema::table("domains");
    let missing_since = if found { null() } else { coalesce([col("record_missing_since"), now()]) };
    let update = owned_row(domain_id, owner_id)
        .filter(domains.eq("token", token))
        .set("record_checked_at", now())
        .set("record_missing_since", missing_since)
        .returning(["record_missing_since"]);
    Ok(pool().first(update).await?.map(|row| row.opt_text("record_missing_since")))
}

/// Releases a domain whose record has been missing for
/// [`RECORD_MISSING_DAYS`], as its owner removing it would: the row goes,
/// with its roles, and the name is remembered as one of the owner's former
/// domains, whose mail stays theirs. Nothing happens unless `owner_id`
/// still owns it and its record is still missing that long.
pub async fn release_lapsed_domain(domain_id: &str, owner_id: &str, name: &str) -> DbResult<bool> {
    let domains = schema::table("domains");
    let former = schema::table("former_domains");
    let batch = Batch::new()
        .add(
            Delete::from("domains")
                .key(domains.key([domain_id]))
                .filter(domains.eq("user_id", owner_id))
                .filter(col("record_missing_since").le(now().sub(days(RECORD_MISSING_DAYS)))),
        )
        .expect(1)
        .add(
            former
                .insert(&[("user_id", owner_id.into()), ("name", name.to_lowercase().into())])
                .on_conflict_do_nothing_on(PRIMARY),
        );
    match run_batch(batch, &[true, true]).await {
        Ok(_) => Ok(true),
        Err(error) if matches!(error.kind, Some(ErrorCode::Unmet)) => Ok(false),
        Err(error) => Err(error),
    }
}

/// A person holding a role on a domain, the owner excluded.
#[derive(Debug, Clone, PartialEq)]
pub struct DomainMember {
    pub user_id: String,
    pub username: String,
    pub role: DomainRole,
}

pub async fn list_domain_viewers(domain_id: &str) -> DbResult<Vec<DomainMember>> {
    let roles = schema::table("domain_roles");
    let rows = pool()
        .rows(
            Query::table("domain_roles")
                .alias("r")
                .range(KeyRange::eq([roles.val("domain_id", domain_id)]))
                .join(Query::table("users").alias("u").key([col("r.user_id")]))
                .select("user_id", col("r.user_id"))
                .select("username", col("u.username"))
                .select("role", col("r.role"))
                .order_by(col("u.username")),
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| DomainMember {
            user_id: row.text("user_id"),
            username: row.text("username"),
            role: DomainRole::parse(&row.text("role")),
        })
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantViewerResult {
    Granted,
    Exists,
    AtLimit,
    NotOwner,
}

/// Makes `user_id` a viewer of the domain while `granter_id` owns it, unless
/// they are the owner or the domain has its ceiling of viewers. The checks and
/// the insert are one exclusive transaction, so a grant racing a takeover
/// either lands before it (and its role is dropped with the move) or sees the
/// new owner and is refused.
pub async fn grant_viewer(domain_id: &str, granter_id: &str, user_id: &str) -> DbResult<GrantViewerResult> {
    let (domain_id, granter_id, user_id) = (domain_id.to_string(), granter_id.to_string(), user_id.to_string());
    with_transaction(|tx| {
        Box::pin(async move {
            let domains = schema::table("domains");
            let roles = schema::table("domain_roles");
            let probe = Query::row()
                .select(
                    "owns",
                    exists(
                        Query::table("domains")
                            .key(domains.key([domain_id.as_str()]))
                            .filter(domains.eq("user_id", granter_id.as_str())),
                    ),
                )
                .select(
                    "viewers",
                    scalar(
                        Query::table("domain_roles")
                            .range(KeyRange::eq([roles.val("domain_id", domain_id.as_str())]))
                            .select("n", count()),
                    ),
                );
            let probe = tx.first(probe).await?;
            let owns = probe.as_ref().is_some_and(|row| row.bool("owns"));
            if !owns {
                return Ok(GrantViewerResult::NotOwner);
            }
            let viewers = probe.as_ref().map_or(0, |row| row.i64("viewers"));
            if granter_id != user_id && viewers < DOMAIN_VIEWER_COUNT_MAX {
                let insert = roles
                    .insert(&[
                        ("domain_id", domain_id.as_str().into()),
                        ("user_id", user_id.as_str().into()),
                        ("role", DomainRole::Viewer.as_str().into()),
                    ])
                    .on_conflict_do_nothing_on(PRIMARY);
                if tx.insert(insert).await?.any() {
                    return Ok(GrantViewerResult::Granted);
                }
            }
            let held = tx
                .query(Query::table("domain_roles").key(roles.key([domain_id.as_str(), user_id.as_str()])))
                .await?;
            Ok::<_, DbError>(if held.any() { GrantViewerResult::Exists } else { GrantViewerResult::AtLimit })
        })
    })
    .await
}

pub async fn revoke_role(domain_id: &str, user_id: &str) -> DbResult<bool> {
    let roles = schema::table("domain_roles");
    let delete = Delete::from("domain_roles").key(roles.key([domain_id, user_id]));
    Ok(pool().delete(delete).await?.row_count.unwrap_or(0) > 0)
}

#[cfg(test)]
mod tests {
    use super::SendsVia;

    #[test]
    fn a_request_names_mailgun_or_smtp_and_nothing_else() {
        assert_eq!(SendsVia::parse("mailgun"), Some(SendsVia::Mailgun));
        assert_eq!(SendsVia::parse("smtp"), Some(SendsVia::Smtp));
        assert_eq!(SendsVia::parse("SMTP"), None);
        assert_eq!(SendsVia::parse(""), None);
        for via in [SendsVia::Mailgun, SendsVia::Smtp] {
            assert_eq!(SendsVia::parse(via.as_str()), Some(via));
        }
    }

    #[test]
    fn a_row_sends_through_mailgun_unless_it_says_smtp() {
        assert_eq!(SendsVia::stored(None), SendsVia::Mailgun);
        assert_eq!(SendsVia::stored(Some("mailgun")), SendsVia::Mailgun);
        assert_eq!(SendsVia::stored(Some("something else")), SendsVia::Mailgun);
        assert_eq!(SendsVia::stored(Some("smtp")), SendsVia::Smtp);
        assert_eq!(SendsVia::default(), SendsVia::Mailgun);
    }
}
