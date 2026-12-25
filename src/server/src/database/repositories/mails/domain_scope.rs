//! Which of an owner's mail rows belong to one of their domains.
//!
//! A domain's mail is stored with its owner, beside the mail of the owner's
//! other domains, so reading one domain (a viewer of it, or a login scoped to
//! it) filters the owner's rows to that domain:
//!
//! - a received mail belongs to the domains it was delivered to: its envelope
//!   recipients. The `To`/`Cc`/`Bcc` headers stand in only for a row stored
//!   before envelopes were recorded.
//! - a sent mail belongs to the domain of its `From` address.
//!
//! An address's domain is what follows its last `@`, without case (the
//! whole address when it has none). The database has no regular
//! expressions, so "the domain is `d`" is said as "the address ends with
//! `@d`, or is `d`", without case: the same test for a domain name, which
//! holds no `@`.

use hoie_database_client::{any, call, col, concat, exists, like_escape, val, when, Expr, Func, KeyRange, Query};

use crate::database::schema::{self, INDEX_DOMAINS_USER, INDEX_DOMAIN_ROLES_USER, INDEX_MAILS_USER_DATE};
use crate::database::{pool, DbResult, Executor};

/// The addresses of one party list of the mail being read: the `address` of
/// each entry, none when the column is NULL or not a list.
fn addresses(column: &str) -> Expr {
    col(column).json_pluck("address")
}

/// Whether some address of `parties` is on a domain `on_domain` accepts.
/// `on_domain` is given the address, as the column `party`.
fn some_party(parties: Expr, on_domain: impl Fn(Expr) -> Expr) -> Expr {
    exists(Query::row().each("party", parties).filter(on_domain(col("party"))))
}

/// Whether the mail being read belongs to a domain `on_domain` accepts: a
/// sent mail by its sender, a received one by its envelope recipients, or by
/// its header recipients where it has no envelope.
fn mail_on_domain(on_domain: impl Fn(Expr) -> Expr) -> Expr {
    when(col("sent"), some_party(addresses("from_address"), &on_domain), some_party(received_addresses(), &on_domain))
}

/// The addresses a mail was delivered to: its envelope recipients, or its
/// `To`/`Cc`/`Bcc` where it has no envelope.
fn received_addresses() -> Expr {
    when(
        col("envelope_to").is_not_null(),
        addresses("envelope_to"),
        addresses("to_address").list_concat(addresses("cc_address")).list_concat(addresses("bcc_address")),
    )
}

/// Whether `address` is on the domain `name` (a lower-case domain name).
pub(super) fn address_on(address: Expr, name: &str) -> Expr {
    address.clone().ilike(format!("%@{}", like_escape(name))).or(address.lower().eq(val(name)))
}

/// `text` made literal for a `like` pattern, as `like_escape` makes a
/// constant: for a domain name read from a row.
fn escaped(text: Expr) -> Expr {
    let replace = |text: Expr, from: &str, to: &str| call(Func::Replace, [text, val(from), val(to)]);
    replace(replace(replace(text, "\\", "\\\\"), "%", "\\%"), "_", "\\_")
}

/// Whether `address` is on the domain whose name is `name`, an expression.
fn address_on_named(address: Expr, name: Expr) -> Expr {
    address.clone().ilike(concat([val("%@"), escaped(name.clone())])).or(address.lower().eq(name))
}

/// Whether a `mails` row belongs to one of `domains` (lower-case domain
/// names). Its columns are unqualified (`sent`, `from_address`, …): in a
/// query that joins `mails` with a table of none of those columns they still
/// name the mail's.
pub fn mail_in_domains(domains: &[String]) -> Expr {
    let domains = domains.to_vec();
    mail_on_domain(move |address| any(domains.iter().map(|name| address_on(address.clone(), name))))
}

/// Whether a `mails` row was delivered to one of `domains`, read as a
/// received mail whatever its `sent`: by its envelope recipients, or its
/// header recipients where it has no envelope.
pub fn mail_delivered_to_domains(domains: &[String]) -> Expr {
    let domains = domains.to_vec();
    some_party(received_addresses(), move |address| any(domains.iter().map(|name| address_on(address.clone(), name))))
}

/// The domain scope of a view of one side. The sent side is
/// [`mail_in_domains`]. The received side is that and
/// [`mail_delivered_to_domains`] together, which is the same for a received
/// mail; a sent mail filed into INBOX shows there only when both its sender
/// and the address it was delivered to are on `domains`. So a login scoped to
/// some domains, a viewer's included, never reads a sent mail (its Bcc
/// among it) that it could not read in Sent, nor finds in its INBOX one that
/// was not delivered to its domains.
pub fn mail_in_domains_on_side(sent: bool, domains: &[String]) -> Expr {
    if sent {
        mail_in_domains(domains)
    } else {
        mail_in_domains(domains).and(mail_delivered_to_domains(domains))
    }
}

/// Where a mail a person may read is stored, and which of its domains let them.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewableMail {
    pub owner_id: String,
    /// The domains the person views that the mail belongs to.
    pub domains: Vec<String>,
}

/// The mail with this id that is not expunged, with each domain of its
/// owner's that `viewer_id` has a role on and the mail belongs to: one row
/// per such domain, `user_id` and `name`.
pub fn build_find_viewable_mail_query(viewer_id: &str, mail_id: &str) -> Query {
    let roles = schema::table("domain_roles");
    Query::table("mails")
        .alias("m")
        .key(schema::table("mails").key([mail_id]))
        .filter(col("m.expunged").eq(false))
        .join(
            Query::table("domains")
                .alias("d")
                .index(INDEX_DOMAINS_USER, KeyRange::eq([col("m.user_id")]))
                .filter(mail_on_domain(|address| address_on_named(address, col("d.name")))),
        )
        .join(Query::table("domain_roles").alias("r").key([col("d.domain_id"), val(roles.value("user_id", viewer_id))]))
        .select("user_id", col("m.user_id"))
        .select("name", col("d.name"))
}

/// The owner a viewer reads `mail_id` from, or `None` when it belongs to no
/// domain they view.
pub async fn find_viewable_mail(viewer_id: &str, mail_id: &str) -> DbResult<Option<ViewableMail>> {
    let rows = pool().rows(build_find_viewable_mail_query(viewer_id, mail_id)).await?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    let mut domains: Vec<String> = rows.iter().filter_map(|row| row.opt_text("name")).collect();
    domains.sort();
    Ok(Some(ViewableMail { owner_id: first.text("user_id"), domains }))
}

/// A mail carrying `attachment_id`, of a domain `viewer_id` has a role on:
/// from the viewer's roles, through each domain to its owner's mails.
pub fn build_find_viewable_attachment_query(viewer_id: &str, attachment_id: &str) -> Query {
    let roles = schema::table("domain_roles");
    let attachments = serde_json::json!([{ "content": { "data": attachment_id } }]);
    Query::table("domain_roles")
        .alias("r")
        .index(INDEX_DOMAIN_ROLES_USER, KeyRange::eq([roles.val("user_id", viewer_id)]))
        .join(Query::table("domains").alias("d").key([col("r.domain_id")]))
        .join(
            // No index finds a mail by its attachments: the owner's mails
            // are read and filtered, the first match ending the read.
            Query::table("mails")
                .alias("m")
                .index(INDEX_MAILS_USER_DATE, KeyRange::eq([col("d.user_id")]))
                .filter(col("m.attachments").json_contains(val(attachments)))
                .filter(col("m.expunged").eq(false))
                .filter(mail_on_domain(|address| address_on_named(address, col("d.name"))))
                .limit(1),
        )
        .select("mail_id", col("m.mail_id"))
        .limit(1)
}

/// Whether a viewer may download `attachment_id`: a mail of a domain they view carries it.
pub async fn can_view_attachment(viewer_id: &str, attachment_id: &str) -> DbResult<bool> {
    Ok(pool().query(build_find_viewable_attachment_query(viewer_id, attachment_id)).await?.any())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use hoie_database_client::Update;

    use super::*;
    use crate::database::pool::test_database;
    use crate::database::Param;

    async fn new_user(username: &str) -> String {
        let users = schema::table("users");
        let row = pool().first(users.insert(&[("username", username.into())]).returning(["user_id"])).await.unwrap();
        row.unwrap().text("user_id")
    }

    async fn new_domain(owner: &str, name: &str) -> String {
        let insert = schema::table("domains").insert(&[("name", name.into()), ("user_id", owner.into())]);
        pool().first(insert.returning(["domain_id"])).await.unwrap().unwrap().text("domain_id")
    }

    async fn grant(domain: &str, viewer: &str) {
        let role = [("domain_id", domain.into()), ("user_id", viewer.into()), ("role", "viewer".into())];
        pool().insert(schema::table("domain_roles").insert(&role)).await.unwrap();
    }

    /// A party list as stored: SQL NULL for none.
    fn parties(list: Value) -> Param {
        if list.is_null() {
            Param::Null
        } else {
            Param::json(&list)
        }
    }

    /// What the predicate and the viewer reads say of rows in a real database.
    #[test]
    fn received_mail_belongs_to_its_envelope_and_headers_only_stand_in() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let mails = schema::table("mails");
            let owner = new_user("domain-scope-owner").await;
            let viewer = new_user("domain-scope-viewer").await;
            let rows = [
                // (Message-ID, sent, from, to, envelope_to)
                ("<1>", false, json!(null), json!([{ "address": "ann@Example.ORG" }]), json!(null)),
                ("<2>", false, json!(null), json!([{ "address": "ann@sub.example.org" }]), json!(null)),
                ("<3>", true, json!([{ "address": "me@a@example.org" }]), json!([{ "address": "b@other.test" }]), json!(null)),
                // The envelope decides: the header recipient does not stand in.
                ("<4>", false, json!(null), json!([{ "address": "ann@example.org" }]), json!([{ "address": "x@other.test" }])),
                (
                    "<5>",
                    false,
                    json!([{ "address": "x@example.org" }]),
                    json!([{ "address": "a@other.test" }]),
                    json!([{ "address": "a@other.test" }, { "address": "b@EXAMPLE.org" }]),
                ),
                // A recipient list that is not a list holds no address.
                ("<6>", false, json!(null), json!({ "address": "ann@example.org" }), json!(null)),
                // A domain name's `_` is no wildcard.
                ("<7>", false, json!(null), json!([{ "address": "u@axb.test" }]), json!(null)),
                ("<8>", false, json!(null), json!([{ "address": "u@A_B.test" }]), json!(null)),
            ];
            let mut ids = Vec::new();
            for (message_id, sent, from, to, envelope) in rows {
                let attachments = json!([{ "content": { "data": format!("file{message_id}") } }]);
                let insert = mails
                    .insert(&[
                        ("user_id", owner.as_str().into()),
                        ("message_id", message_id.into()),
                        ("sent", sent.into()),
                        ("from_address", parties(from)),
                        ("to_address", parties(to)),
                        ("envelope_to", parties(envelope)),
                        ("attachments", Param::json(&attachments)),
                        // The key of its empty subject, as a writer stores it.
                        ("thread_subject_key", schema::thread_subject_key("").into()),
                    ])
                    .returning(["mail_id"]);
                ids.push(pool().first(insert).await.unwrap().unwrap().text("mail_id"));
            }
            let matching = |domains: &[&str], scope: fn(&[String]) -> Expr| {
                let domains: Vec<String> = domains.iter().map(|d| d.to_string()).collect();
                let query = Query::table("mails")
                    .index(INDEX_MAILS_USER_DATE, KeyRange::eq([mails.val("user_id", owner.as_str())]))
                    .filter(scope(&domains))
                    .columns(["message_id"]);
                async move {
                    let rows = pool().rows(query).await.unwrap();
                    let mut found: Vec<String> = rows.iter().map(|row| row.text("message_id")).collect();
                    found.sort();
                    found
                }
            };
            let in_domains = |domains: &[&str]| matching(domains, mail_in_domains);
            assert_eq!(in_domains(&["example.org"]).await, ["<1>", "<3>", "<5>"]);
            assert_eq!(in_domains(&["other.test", "sub.example.org"]).await, ["<2>", "<4>", "<5>"]);
            assert_eq!(in_domains(&["a_b.test"]).await, ["<8>"]);
            assert!(in_domains(&["ample.org"]).await.is_empty());
            assert!(in_domains(&[]).await.is_empty());

            // Read as received, the sent <3> belongs to the domain it was
            // sent to, not to its sender's; the received rows read as they
            // do above.
            let delivered = |domains: &[&str]| matching(domains, mail_delivered_to_domains);
            assert_eq!(delivered(&["example.org"]).await, ["<1>", "<5>"]);
            assert_eq!(delivered(&["other.test"]).await, ["<3>", "<4>", "<5>"]);
            assert_eq!(delivered(&["a_b.test"]).await, ["<8>"]);
            // The received side holds a sent mail only when both its sender
            // and the address it was delivered to are in scope: <3>, sent
            // from example.org to other.test, is on neither domain's
            // received side alone. The received rows read as they do above.
            let received_side = |domains: &[&str]| matching(domains, |domains| mail_in_domains_on_side(false, domains));
            assert_eq!(received_side(&["other.test"]).await, ["<4>", "<5>"]);
            assert_eq!(received_side(&["example.org"]).await, ["<1>", "<5>"]);
            assert_eq!(received_side(&["example.org", "other.test"]).await, ["<1>", "<3>", "<4>", "<5>"]);
            assert_eq!(
                matching(&["other.test"], |domains| mail_in_domains_on_side(true, domains)).await,
                in_domains(&["other.test"]).await
            );

            // A viewer reads the mail of the domains they have a role on,
            // through its owner.
            let example = new_domain(&owner, "example.org").await;
            grant(&new_domain(&owner, "a_b.test").await, &viewer).await;
            grant(&new_domain(&owner, "other.test").await, &viewer).await;
            let viewable = |domains: &[&str]| {
                Some(ViewableMail { owner_id: owner.clone(), domains: domains.iter().map(|d| d.to_string()).collect() })
            };
            assert_eq!(find_viewable_mail(&viewer, &ids[0]).await.unwrap(), None);
            assert_eq!(find_viewable_mail(&viewer, &ids[3]).await.unwrap(), viewable(&["other.test"]));
            assert_eq!(find_viewable_mail(&viewer, &ids[6]).await.unwrap(), None);
            assert_eq!(find_viewable_mail(&viewer, &ids[7]).await.unwrap(), viewable(&["a_b.test"]));
            assert_eq!(find_viewable_mail(&owner, &ids[3]).await.unwrap(), None);
            // A mail of two of the viewer's domains names both, in order.
            grant(&example, &viewer).await;
            assert_eq!(find_viewable_mail(&viewer, &ids[4]).await.unwrap(), viewable(&["example.org", "other.test"]));

            assert!(can_view_attachment(&viewer, "file<4>").await.unwrap());
            assert!(can_view_attachment(&viewer, "file<8>").await.unwrap());
            assert!(!can_view_attachment(&viewer, "file<2>").await.unwrap());
            assert!(!can_view_attachment(&viewer, "file<7>").await.unwrap());
            assert!(!can_view_attachment(&owner, "file<4>").await.unwrap());

            // An expunged mail is no one's to view.
            let expunge = mails.assign(Update::rows(Query::table("mails").key(mails.key([ids[3].as_str()]))), &[("expunged", true.into())]);
            pool().update(expunge).await.unwrap();
            assert_eq!(find_viewable_mail(&viewer, &ids[3]).await.unwrap(), None);
            assert!(!can_view_attachment(&viewer, "file<4>").await.unwrap());
        })
    }
}
