//! Tests of the pure half of the IMAP server.
//!
//! `golden` replays the fixtures in `tests/golden/imap`, which record what the
//! code returns for a large corpus and are edited by hand. The other modules
//! are unit tests of the same code.

mod fetch;
mod golden;
mod misc;
mod parsers;
mod sequence_resolver;
mod support;
mod util;
