# Mail server

The Mail backend in Rust: the HTTP API, the IMAP server and the SMTP server,
on PostgreSQL.

It replaced the original Bun server without anything else noticing: the same
environment variables (`.env.example`), ports, database schema, session
cookies, password digests and attachment directory. The black-box suite in
`e2e/` pins that behaviour.

## Run

```bash
cd src/server
cargo run --release
```

Run cargo from this directory: `rust-toolchain.toml` here pins Rust 1.97.0,
and rustup only reads it from the working directory. The pin is load-bearing.
Lowercasing follows the compiler's Unicode tables, which must match Bun
1.4.4's, and `tests/spam_golden.rs` fails when they drift.

The SMTP and IMAP listeners terminate TLS with the system OpenSSL 3, linked
dynamically. Building needs its headers and `pkg-config`
(`apt-get install libssl-dev pkg-config` on Debian and Ubuntu; GitHub's
Ubuntu runners have both), and the server needs `libssl.so.3` at run time
(`libssl3`). Outbound HTTPS (Mailgun, the OpenID provider) stays on rustls.

It reads its settings from the environment (`.env.example` lists them). Two
paths depend on the working directory:

- `CLIENT_DIR` — where the built web client is (`bun run build-client`).
  Defaults to `./build/client` under the working directory.
- Attachments are stored in `./attachments` under the working directory.

`bun run start-server` and `bun run dev-server` run it from the repository
root, so both resolve there.

## Docker

`Dockerfile`, at the repository root, builds the server's image with the
repository root as the context. CI builds it on every pull request.

```bash
docker build -t mail .
```

It is the image production runs: working directory `/app`, ports 3004, 25,
465, 587, 143 and 993, and attachments in `/app/attachments`. It runs as root,
as the Bun image it replaced did, so an attachments volume that image wrote
stays writable. Its Bun stage runs `bun run typecheck` and `bun test` and
builds the web client and the account script. CD runs the Rust tests in a job
of its own before it builds the image.

- **Configuration** comes from the process environment only: the server reads
  no `.env` file. Pass `--env-file`, or compose's `env_file`.
- **Health.** `/app/healthcheck.sh` checks that `/api/health` answers 200
  with every check `ok`, and that `/` serves the web client. Without a TLS
  certificate the TLS ports report `not_configured`, and the container stays
  unhealthy.
- **Stopping.** The server is PID 1 and shuts down on SIGTERM: HTTP drains for
  up to 10 s, then SMTP gives an open DATA up to 5 s. Give it more than
  Docker's 10 s default: `docker stop -t 20`, or `stop_grace_period: 20s`.
- **Accounts.** Bun is in the image for the account script only:
  `bun ./build/cli/user.js` (see `docs/how_to_setup.md`).

## Test

```bash
cargo test                # unit tests, from src/server
bun run test:e2e          # black-box suite
```

See `e2e/README.md` for what the black-box suite needs.

## Layout

The module tree follows the Bun server's `lib/` it was ported from, file for
file where that made sense; module docs name the TypeScript file each one
came from.

| Module | What it holds |
| --- | --- |
| `http/` | Request pipeline, sessions, rate limits, uploads, static files, every `/api` route |
| `imap/` | IMAP server: parsers, session state, mailbox and message operations |
| `smtp/` | SMTP server: inbound delivery and authenticated submission |
| `mails/` | Storing, listing, searching, threading and sending mail |
| `mime/` | MIME parser |
| `spam/` | Rules, per-user classifier, DNS blocklists |
| `sso/`, `auth_client.rs` | Optional OpenID Connect sign-in |
| `postgres/` | Pool, boot-time schema work, repositories |
| `js.rs` | JavaScript built-ins the wire format depends on |

## Schema

`schema.json` is the DDL the server issues at boot: each table's
`CREATE TABLE` and its columns (a boot adds the ones an existing table lacks),
the search trigger, the indexes and the maintenance statements, with a hash
for each half. It was recorded from the Bun server's table definitions and is
edited by hand now. This crate embeds it, and the account script
(`scripts/user.ts`) applies the same file.

A changed table (edit its `createSql` and its `columns` together) or search
trigger needs a new 16-character `schemaHash` (`openssl rand -hex 8`): a
database still marked with the old value takes the slow path at its next boot.
A changed index or maintenance statement needs a new `maintenanceHash` the
same way. `e2e/http/boot.e2e.ts` checks that a first boot creates what the file
lists.

## Conventions

These exist because the server has to agree byte for byte, in places, with
the Bun server it replaced: its clients, cookies and stored data expect it.

**Database.** Use `postgres::pool()` and the `params!` macro. Every parameter
is bound as text and typed by the statement, exactly as the Bun pool did, so
SQL carried over unchanged. Rows come back as `postgres::Row` with each
column already in its API shape: BIGINT and NUMERIC as numbers, `timestamptz`
as an ISO string in milliseconds, JSONB as `serde_json::Value`.

```rust
let result = pool()
    .query("SELECT mail_id, read FROM mails WHERE user_id = $1", &params![user_id])
    .await?;
for row in &result.rows {
    let (id, read) = (row.text("mail_id"), row.bool("read"));
}
```

Bind a JSONB value with `Param::json(&value)` and a list for `= ANY($1)` with
`Param::array(&items)`. For a transaction or an advisory lock, check out one
connection with `pool().connect()`.

**JSON.** `serde_json` is built with `preserve_order`. Response fields are
written in the order the Bun server wrote them: the `ETag` is a hash of the
body.

**Strings.** A JavaScript `length` or `slice` counts UTF-16 code units. Where
a limit is observable, use `js::utf16_len` and `js::utf16_slice`, not
`str::len`.

**Regular expressions.** The `regex` crate is Unicode-aware where JavaScript
is not: `\d`, `\w` and `\b` are ASCII-only in JavaScript (without the `u`
flag), and `\s` is a fixed list. Write `[0-9]`, `[A-Za-z0-9_]` and
`(?-u:\b)`, or disable Unicode for the group. `regex` has no look-around or
back-references; use `fancy-regex` for a pattern that needs them. Compile a
pattern once, in a `OnceLock` or `LazyLock`.

**Dates.** `js::date_parse`, `js::iso_string` and `js::utc_string` reproduce
`Date.parse`, `toISOString()` and `toUTCString()`.

**Errors.** Fallible functions return `anyhow::Result`. A route answers a
client mistake with a `failed` body; an `Err` becomes the generic 500.

**Logging and alarms.** `logger::info("message", json!({ "key": value }))`,
`logger::error_with("message", json!({}), &error)`, and
`alarm::spawn_alarm(title, detail)` for a Discord alarm nobody waits on.

**Environment.** Read settings through `env::var` / `env::non_empty` when they
are needed, not once at start, and name the variable with a string literal at
the call. `scripts/env-example.test.ts`, part of `bun test`, finds those calls
and fails on a variable `.env.example` does not list, on an entry nothing
reads, and on a read whose name it cannot see. A function that reads the
variable its caller names, as `port_setting` does, is declared in its
`NAME_TAKING_READERS`; code under `#[cfg(test)]` and in `tests/` is not
scanned.

## Known differences from the Bun server

Everything the black-box suite pins was identical in both. These differences
from the Bun server it replaced are deliberate or unavoidable, and no test
pins them:

- **TLS certificate.** The certificate and key are read at every handshake
  rather than once at boot, so a renewed certificate is served without a
  restart. They are parsed again only when the files change.
- **TLS handshake.** OpenSSL is set up (`tls.rs`) to take what Bun's
  BoringSSL takes, listener by listener: the same versions, suites, groups,
  signature algorithms and suite order. What OpenSSL 3.0 does differently,
  with no handshake that succeeds on one failing on the other in practice: it
  has no X25519MLKEM768 (a client offering it gets X25519); at TLS 1.3 it uses
  a key share the client sent where Bun may first ask for its preferred
  group; it honours `max_fragment_length`; it refuses a client's
  renegotiation with a warning alert, not a fatal one; sessions also resume
  on IMAP's STARTTLS; and a TLS 1.2 client that lists only signature
  algorithms the server does not sign with (SHA-224 alone, say) is refused
  where Bun falls back to RSA key exchange.
- **HTTP parsing.** A `#` inside a request target is dropped by the HTTP
  library before the server sees it. Answers given by the parser itself
  differ in their headers: the 400 for an HTTP/1.1 request without `Host`, a
  431 for oversized headers, the 413 for a body over the 589 MiB the server
  reads (a JSON one from Rust when the body was streamed past it), and an
  unknown method containing digits or `_` (Bun answers 400, Rust closes the
  connection).
- **Panics.** A panic pages "Uncaught Exception", as an uncaught exception
  does on Bun, but ends only the command or connection it happened in, where
  Bun exits and Docker restarts it. A panic while a shared lock is held (rate
  limits, the IMAP session registry) poisons that lock, and everything that
  takes it afterwards fails too: restart the server on a repeated page.
- **Passwords.** Only bcrypt digests are verified. Bun would also verify an
  argon2 digest, which nothing in the app ever writes.
- **Ordering where Bun's is a race.** A FETCH over several comma-separated
  ranges answers in range order; Bun's order depends on which concurrent read
  finishes first.
- **Deep nesting.** SEARCH and UID nesting are bounded by fixed limits
  (22,000 and 27,000 levels) instead of the JavaScript stack, and JSON bodies
  are kept to 4,096 levels. Inside the protocols' own size limits both
  servers accept the same input.
- **Wire chunking.** Base64 bodies are written in different chunk sizes; the
  octets are the same.
- **Timing and logs.** An IMAP client that disconnects mid-command is noticed
  once the command finishes. Some log lines differ in wording (socket and TLS
  errors, the IMAP per-command diagnostic has no heap fields); alarm titles
  and the warn-versus-page split are the same.
- **Time zone.** Dates without an offset are read as UTC, the zone the server
  runs in.
- **One posture.** The Bun server had a development mode, chosen by its
  environment, with plain cookies, no HSTS, forwarding headers ignored,
  coloured logs and a published fallback `SECRET`. This server has only the
  production one; the upgrade note in `docs/how_to_setup.md` lists what that
  changes for a deployment that ran in the development mode.
