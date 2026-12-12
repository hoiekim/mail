//! Mail storage, retrieval and delivery.

pub mod accounts;
pub mod body;
pub mod direct_records;
pub mod dkim;
pub mod entities;
pub mod headers;
pub mod mailgun;
pub mod mailgun_domains;
pub mod notifications;
pub mod outgoing_mime;
pub mod plain_text;
pub mod receive;
pub mod search;
pub mod send;
pub mod smtp_delivery;
pub mod snippet;
pub mod spam;
pub mod text_to_html;
pub mod thread;
pub mod threading;
pub mod update;
pub mod util;
pub mod validation;
