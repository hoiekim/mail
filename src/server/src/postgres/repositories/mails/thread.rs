//! The reads behind the conversation view and reply threading.

use futures_util::future::try_join_all;
use hoie_database_client::{col, KeyRange, Query};
use serde_json::Value;

use super::core::fit_message_id;
use super::table::{run, Record};
use crate::mails::threading::{normalize_subject, ThreadCandidate};
use crate::postgres::schema::{
    self, INDEX_MAILS_REFERENCE, INDEX_MAILS_THREAD_SUBJECT, INDEX_MAILS_USER_IN_REPLY_TO, INDEX_MAILS_USER_MESSAGE,
};
use crate::postgres::DbResult;

/// The columns a thread view needs: the header fields of each message and
/// its threading headers. A bounded body prefix, `text_prefix`, follows them
/// for the collapsed preview.
const THREAD_COLUMNS: [&str; 20] = [
    "mail_id",
    "message_id",
    "in_reply_to",
    "reference_ids",
    "subject",
    "date",
    "from_address",
    "from_text",
    "to_address",
    "to_text",
    "cc_address",
    "cc_text",
    "bcc_address",
    "bcc_text",
    "envelope_to",
    "read",
    "saved",
    "sent",
    "is_spam",
    "insight",
];

/// Rows fetched by header links per round; a thread is never this long.
pub const THREAD_CANDIDATE_LIMIT: usize = 300;

/// Rows fetched by subject; the newest are the likeliest conversation.
pub const THREAD_SUBJECT_LIMIT: usize = 100;

/// The Message-ID suffix IMAP COPY/MOVE gives a copy.
pub const COPY_MESSAGE_ID_SUFFIX: &str = ".copy@server";

/// `rows` projected to what a thread view reads.
fn thread_columns(rows: Query) -> Query {
    rows.columns(THREAD_COLUMNS).select("text_prefix", col("text").left(400))
}

/// The rows a thread may hold: not expunged, not a draft, not an IMAP copy,
/// and not spam unless the thread is spam itself.
fn in_a_thread(rows: Query, include_spam: bool) -> Query {
    let rows = rows
        .filter(col("expunged").eq(false))
        .filter(col("draft").eq(false))
        .filter(col("message_id").not_like(format!("%{COPY_MESSAGE_ID_SUFFIX}")));
    if include_spam {
        rows
    } else {
        rows.filter(col("is_spam").eq(false))
    }
}

/// One range per id, each `(user, id)`. The ids are fitted as the writer
/// fitted them (`fit_message_id`).
fn id_ranges(user_id: &str, ids: &[String]) -> Vec<KeyRange> {
    let mails = schema::table("mails");
    let mut fitted: Vec<String> = ids.iter().map(|id| fit_message_id(id)).collect();
    fitted.sort();
    fitted.dedup();
    fitted.into_iter().map(|id| KeyRange::eq([mails.val("user_id", user_id), mails.val("message_id", id)])).collect()
}

/// One mail of a conversation, as the thread queries select it.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadRow {
    /// Every selected column, by name, in select order.
    pub record: Record,
    mail_id: String,
    message_id: String,
    in_reply_to: Option<String>,
    reference_ids: Option<Vec<String>>,
    subject: String,
}

impl ThreadRow {
    pub fn from_record(record: Record) -> ThreadRow {
        let text = |key: &str| record.get(key).and_then(Value::as_str).map(str::to_string);
        let reference_ids = match record.get("reference_ids") {
            Some(Value::Array(ids)) => Some(ids.iter().filter_map(Value::as_str).map(str::to_string).collect()),
            _ => None,
        };
        ThreadRow {
            mail_id: text("mail_id").unwrap_or_default(),
            message_id: text("message_id").unwrap_or_default(),
            in_reply_to: text("in_reply_to"),
            reference_ids,
            subject: text("subject").unwrap_or_default(),
            record,
        }
    }

    pub fn is_spam(&self) -> bool {
        self.record.get("is_spam").and_then(Value::as_bool).unwrap_or(false)
    }

    /// The stored date, as the ISO string the pool returns.
    pub fn date(&self) -> &str {
        self.record.get("date").and_then(Value::as_str).unwrap_or("")
    }
}

impl ThreadCandidate for ThreadRow {
    fn mail_id(&self) -> &str {
        &self.mail_id
    }

    fn message_id(&self) -> &str {
        &self.message_id
    }

    fn in_reply_to(&self) -> Option<&str> {
        self.in_reply_to.as_deref()
    }

    fn reference_ids(&self) -> Option<&[String]> {
        self.reference_ids.as_deref()
    }

    fn subject(&self) -> &str {
        &self.subject
    }

    fn from_address(&self) -> Option<&Value> {
        self.record.get("from_address").filter(|value| !value.is_null())
    }

    fn to_address(&self) -> Option<&Value> {
        self.record.get("to_address").filter(|value| !value.is_null())
    }

    fn cc_address(&self) -> Option<&Value> {
        self.record.get("cc_address").filter(|value| !value.is_null())
    }
}

pub fn build_thread_seed_query(user_id: &str, mail_id: &str) -> Query {
    let mails = schema::table("mails");
    thread_columns(
        Query::table("mails")
            .key(mails.key([mail_id]))
            .filter(mails.eq("user_id", user_id))
            .filter(col("expunged").eq(false)),
    )
}

/// Mails whose own id, In-Reply-To or References names one of `ids` (pass
/// both spellings of each id): one read per index, each the newest
/// [`THREAD_CANDIDATE_LIMIT`] of its matches. Spam stays out unless the
/// thread is spam itself. No statement when `ids` is empty.
pub fn build_thread_candidates_query(user_id: &str, ids: &[String], include_spam: bool) -> Vec<Query> {
    if ids.is_empty() {
        return Vec::new();
    }
    let ranges = id_ranges(user_id, ids);
    [INDEX_MAILS_USER_MESSAGE, INDEX_MAILS_USER_IN_REPLY_TO, INDEX_MAILS_REFERENCE]
        .into_iter()
        .map(|index| {
            let rows = in_a_thread(Query::table("mails").index_ranges(index, ranges.clone()), include_spam);
            thread_columns(rows).order_by(col("date").desc()).limit(THREAD_CANDIDATE_LIMIT as u64)
        })
        .collect()
}

/// The seed's subject, read first: the subject read needs its key.
pub fn build_thread_subject_seed_query(user_id: &str, seed_mail_id: &str) -> Query {
    let mails = schema::table("mails");
    Query::table("mails").key(mails.key([seed_mail_id])).filter(mails.eq("user_id", user_id)).columns(["subject"])
}

/// Header-less mails with the seed subject's key, newest first: the index
/// holds only header-less mails, in date order.
pub fn build_thread_subject_query(user_id: &str, seed_subject: &str, include_spam: bool) -> Query {
    let mails = schema::table("mails");
    let key = KeyRange::eq([mails.val("user_id", user_id), mails.val("thread_subject_key", schema::thread_subject_key(seed_subject))]);
    let rows = in_a_thread(Query::table("mails").index(INDEX_MAILS_THREAD_SUBJECT, key), include_spam);
    thread_columns(rows).limit(THREAD_SUBJECT_LIMIT as u64)
}

/// The References of the user's mail with this Message-ID, either spelling.
pub async fn get_reference_ids_by_message_id(user_id: &str, message_ids: &[String]) -> DbResult<Option<Vec<String>>> {
    if message_ids.is_empty() {
        return Ok(None);
    }
    let query = Query::table("mails")
        .index_ranges(INDEX_MAILS_USER_MESSAGE, id_ranges(user_id, message_ids))
        .filter(col("expunged").eq(false))
        .columns(["reference_ids"])
        .limit(1);
    let rows = run(query).await?.rows;
    Ok(rows.first().and_then(|row| match row.get("reference_ids") {
        Some(Value::Array(ids)) => Some(ids.iter().map(|id| id.as_str().unwrap_or("").to_string()).collect()),
        _ => None,
    }))
}

pub async fn get_thread_seed(user_id: &str, mail_id: &str) -> DbResult<Option<ThreadRow>> {
    let rows = run(build_thread_seed_query(user_id, mail_id)).await?.rows;
    Ok(rows.into_iter().next().map(ThreadRow::from_record))
}

/// The newest [`THREAD_CANDIDATE_LIMIT`] mails that name one of `ids`, newest
/// first, each once.
pub async fn get_thread_candidates(user_id: &str, ids: &[String], include_spam: bool) -> DbResult<Vec<ThreadRow>> {
    let reads = build_thread_candidates_query(user_id, ids, include_spam).into_iter().map(run);
    let mut rows: Vec<ThreadRow> = Vec::new();
    for found in try_join_all(reads).await? {
        for row in found.rows.into_iter().map(ThreadRow::from_record) {
            if !rows.iter().any(|seen| seen.mail_id == row.mail_id) {
                rows.push(row);
            }
        }
    }
    // Dates are ISO strings in milliseconds, which sort as the times do.
    rows.sort_by(|a, b| b.date().cmp(a.date()));
    rows.truncate(THREAD_CANDIDATE_LIMIT);
    Ok(rows)
}

/// Header-less mails whose normalized subject equals the seed's. The index
/// finds them by the subject's digest; the subject itself is compared here,
/// so a digest collision is not taken for the same subject.
pub async fn get_thread_subject_candidates(
    user_id: &str,
    seed_mail_id: &str,
    include_spam: bool,
) -> DbResult<Vec<ThreadRow>> {
    let Some(seed) = run(build_thread_subject_seed_query(user_id, seed_mail_id)).await?.rows.into_iter().next() else {
        return Ok(Vec::new());
    };
    let seed_subject = seed.get("subject").and_then(Value::as_str).unwrap_or("").to_string();
    let normalized = normalize_subject(&seed_subject);
    let rows = run(build_thread_subject_query(user_id, &seed_subject, include_spam)).await?.rows;
    Ok(rows.into_iter().map(ThreadRow::from_record).filter(|row| normalize_subject(&row.subject) == normalized).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::postgres::pool::test_database;
    use crate::postgres::{pool, Executor, Param};

    async fn new_user(username: &str) -> String {
        let insert = schema::table("users").insert(&[("username", username.into())]).returning(["user_id"]);
        pool().first(insert).await.unwrap().unwrap().text("user_id")
    }

    /// A mail as a writer stores it, its subject keyed; `extra` overrides.
    async fn new_mail(user_id: &str, message_id: &str, subject: &str, date: &str, extra: &[(&str, Param)]) -> String {
        let mut data: Vec<(&str, Param)> = vec![
            ("user_id", user_id.into()),
            ("message_id", message_id.into()),
            ("subject", subject.into()),
            ("thread_subject_key", schema::thread_subject_key(subject).into()),
            ("date", date.into()),
            ("text", "x".repeat(500).into()),
        ];
        for (column, value) in extra {
            data.retain(|(name, _)| name != column);
            data.push((column, value.clone()));
        }
        let insert = schema::table("mails").insert(&data).returning(["mail_id"]);
        pool().first(insert).await.unwrap().unwrap().text("mail_id")
    }

    fn ids(rows: &[ThreadRow]) -> Vec<&str> {
        rows.iter().map(|row| row.message_id()).collect()
    }

    #[test]
    fn candidates_are_the_newest_mails_naming_an_id_and_spam_only_when_asked() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("thread-candidates").await;
            let other = new_user("thread-candidates-other").await;
            let refs = |ids: &[&str]| Param::json(&json!(ids));
            new_mail(&user, "<a@x>", "Plan", "2024-01-01T00:00:00Z", &[]).await;
            new_mail(&user, "b@x", "Re: Plan", "2024-01-03T00:00:00Z", &[("in_reply_to", "<a@x>".into())]).await;
            new_mail(&user, "<c@x>", "Re: Plan", "2024-01-02T00:00:00Z", &[("reference_ids", refs(&["a@x", "<b@x>"]))]).await;
            new_mail(&user, "<d@x>", "Re: Plan", "2024-01-04T00:00:00Z", &[("in_reply_to", "a@x".into()), ("is_spam", true.into())]).await;
            new_mail(&user, "<e@x>", "Re: Plan", "2024-01-05T00:00:00Z", &[("in_reply_to", "<a@x>".into()), ("draft", true.into())]).await;
            new_mail(&user, "<f@x>", "Re: Plan", "2024-01-06T00:00:00Z", &[("in_reply_to", "<a@x>".into()), ("expunged", true.into())]).await;
            // An IMAP copy: a Message-ID of its own, the original's References.
            let copy = format!("0123456789abcdef{COPY_MESSAGE_ID_SUFFIX}");
            new_mail(&user, &copy, "Plan", "2024-01-07T00:00:00Z", &[("reference_ids", refs(&["<a@x>"]))]).await;
            new_mail(&other, "<a@x>", "Plan", "2024-01-08T00:00:00Z", &[]).await;

            let forms = vec!["a@x".to_string(), "<a@x>".to_string()];
            let found = get_thread_candidates(&user, &forms, false).await.unwrap();
            // Each mail once, newest first: by id, by In-Reply-To, by References.
            assert_eq!(ids(&found), ["b@x", "<c@x>", "<a@x>"]);
            assert_eq!(found[0].record["text_prefix"], json!("x".repeat(400)));
            let found = get_thread_candidates(&user, &forms, true).await.unwrap();
            assert_eq!(ids(&found), ["<d@x>", "b@x", "<c@x>", "<a@x>"]);
            assert!(get_thread_candidates(&user, &[], false).await.unwrap().is_empty());

            let seed = get_thread_seed(&user, found[1].mail_id()).await.unwrap().unwrap();
            assert_eq!(seed.in_reply_to(), Some("<a@x>"));
            assert_eq!(get_thread_seed(&other, found[1].mail_id()).await.unwrap(), None);

            // The References of a mail found by either spelling of its id.
            let c_forms = vec!["c@x".to_string(), "<c@x>".to_string()];
            let references = get_reference_ids_by_message_id(&user, &c_forms).await.unwrap();
            assert_eq!(references, Some(vec!["a@x".to_string(), "<b@x>".to_string()]));
            assert_eq!(get_reference_ids_by_message_id(&user, &["<a@x>".to_string()]).await.unwrap(), None);
            assert_eq!(get_reference_ids_by_message_id(&user, &["<z@x>".to_string()]).await.unwrap(), None);
        })
    }

    #[test]
    fn subject_candidates_are_header_less_mails_of_the_same_subject() {
        test_database::run(async {
            if !test_database::ready().await {
                return;
            }
            let user = new_user("thread-subjects").await;
            let seed = new_mail(&user, "<s1@x>", "Quarterly  report", "2024-02-01T00:00:00Z", &[]).await;
            new_mail(&user, "<s2@x>", "RE: quarterly report", "2024-02-03T00:00:00Z", &[]).await;
            new_mail(&user, "<s3@x>", "Fwd: Quarterly report", "2024-02-02T00:00:00Z", &[]).await;
            // With a threading header: found by its links, not its subject.
            new_mail(&user, "<s4@x>", "Re: Quarterly report", "2024-02-04T00:00:00Z", &[("in_reply_to", "<s0@x>".into())]).await;
            new_mail(&user, "<s5@x>", "Quarterly report", "2024-02-05T00:00:00Z", &[("is_spam", true.into())]).await;
            // The seed's key on another subject, as a digest collision would
            // have it: the subject comparison leaves it out.
            let key = schema::thread_subject_key("quarterly report");
            new_mail(&user, "<s6@x>", "Something else", "2024-02-06T00:00:00Z", &[("thread_subject_key", key.into())]).await;

            let found = get_thread_subject_candidates(&user, &seed, false).await.unwrap();
            assert_eq!(ids(&found), ["<s2@x>", "<s3@x>", "<s1@x>"]);
            let found = get_thread_subject_candidates(&user, &seed, true).await.unwrap();
            assert_eq!(ids(&found), ["<s5@x>", "<s2@x>", "<s3@x>", "<s1@x>"]);
            let stranger = new_user("thread-subjects-other").await;
            assert!(get_thread_subject_candidates(&stranger, &seed, false).await.unwrap().is_empty());
        })
    }

    #[test]
    fn a_row_reads_its_threading_columns() {
        let mut record = Record::new();
        record.insert("mail_id".into(), json!("m"));
        record.insert("message_id".into(), json!("<m@x>"));
        record.insert("in_reply_to".into(), Value::Null);
        record.insert("reference_ids".into(), json!(["<a@x>"]));
        record.insert("subject".into(), json!("Re: hi"));
        record.insert("is_spam".into(), json!(true));
        record.insert("from_address".into(), Value::Null);
        let row = ThreadRow::from_record(record);
        assert_eq!(row.mail_id(), "m");
        assert_eq!(row.in_reply_to(), None);
        assert_eq!(row.reference_ids(), Some(&["<a@x>".to_string()][..]));
        assert!(row.is_spam());
        assert_eq!(row.from_address(), None);
    }
}
