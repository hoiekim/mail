//! The `mailgun_events` table.

use hoie_database_client::{now, PRIMARY};
use serde_json::Value;

use crate::postgres::{pool, schema, DbError, Executor, Param};

/// One delivery-lifecycle event as Mailgun reported it.
pub struct MailgunEvent<'a> {
    pub event_id: &'a str,
    pub event: &'a str,
    pub message_id: Option<&'a str>,
    pub recipient: Option<&'a str>,
    pub severity: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub occurred_at: &'a str,
    pub received_at: &'a str,
    pub raw: &'a Value,
}

/// Inserts the event. Mailgun retries an event id after a failed delivery, so
/// a duplicate is the expected no-op.
pub async fn insert_mailgun_event(event: &MailgunEvent<'_>) -> Result<(), DbError> {
    let insert = schema::table("mailgun_events")
        .insert(&[
            ("event_id", event.event_id.into()),
            ("event", event.event.into()),
            ("message_id", event.message_id.into()),
            ("recipient", event.recipient.into()),
            ("severity", event.severity.into()),
            ("reason", event.reason.into()),
            ("occurred_at", event.occurred_at.into()),
            ("received_at", event.received_at.into()),
            ("raw", Param::json(event.raw)),
        ])
        .set("updated", now())
        .on_conflict_do_nothing_on(PRIMARY);
    pool().insert(insert).await?;
    Ok(())
}
