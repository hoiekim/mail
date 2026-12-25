//! The Mail backend: an HTTP API, an IMAP server and an SMTP server over one
//! PostgreSQL database.
//!
//! Deployments depend on its environment variables, ports, database schema,
//! session cookies and attachment layout, which the black-box suite in `e2e/`
//! pins.

pub mod alarm;
pub mod auth_client;
pub mod auth_rate_limit;
pub mod concurrency_env;
pub mod domain_recheck;
pub mod domains;
pub mod env;
pub mod fifo_semaphore;
#[cfg(test)]
pub mod heap_peak;
pub mod http;
pub mod imap;
pub mod js;
pub mod logger;
pub mod mails;
pub mod mcp;
pub mod mime;
pub mod models;
pub mod net;
pub mod postgres;
pub mod proxy_protocol;
pub mod push;
pub mod push_validation;
pub mod smtp;
pub mod spam;
pub mod sso;
pub mod sync;
pub mod tls;
pub mod user_admin;
pub mod users;
pub mod util;
pub mod verify_password;
