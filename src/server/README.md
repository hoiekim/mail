# Mail server

The Mail backend in Rust: the HTTP API, the IMAP server and the SMTP server,
on hoie-database.

Deployments depend on its environment variables (`.env.example`), ports,
database schema, session cookies, password digests and attachment directory.
The black-box suite in `e2e/` pins that behaviour.

## Run

```bash
cd src/server
cargo run --release
```

Run cargo from this directory: `rust-toolchain.toml` here pins Rust 1.97.0,
and rustup only reads it from the working directory. The pin is load-bearing.
Lowercasing follows the compiler's Unicode tables, which must match
JavaScript's `toLowerCase` as `tests/golden/spam` records it, and
`tests/spam_golden.rs` fails when they drift.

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

Run bare, the binary is the server. `mail-server user …` instead runs one
account command on the same settings and database, and exits:

```bash
mail-server user create <username> [--email <address>] [--domain <name>]...
mail-server user set-password <username>
mail-server user add-domain <username> <domain>
mail-server user disable <username>
```

It brings the schema to what the server expects first, as a boot does. The
password is read without echo on a terminal and as the first line of standard
input otherwise.

`mail-server migrate` only brings the schema up to date, prints what it
added and then `the schema is up to date`, and exits. It needs nothing but
`DATABASE_URL`. From the repository root, `bun run user …` runs it through
`cargo run` (`docs/how_to_setup.md` has the details).

## Docker

`Dockerfile`, at the repository root, builds the server's image with the
repository root as the context. CI builds it on every pull request.

```bash
docker build -t mail .
```

It is the image production runs: working directory `/app`, ports 3004, 25,
465, 587, 143 and 993, and attachments in `/app/attachments`. It runs as root,
so an existing attachments volume, written as root, stays writable. Its Bun
stage runs `bun run typecheck` and `bun test` and builds the web client; the
final image has no Bun. CD runs the Rust tests in a job of its own before it
builds the image.

- **Configuration** comes from the process environment only: the server reads
  no `.env` file. Pass `--env-file`, or compose's `env_file`.
- **Health.** `/app/healthcheck.sh` checks that `/api/health` answers 200
  with every check `ok`, and that `/` serves the web client. Without a TLS
  certificate the TLS ports report `not_configured`, and the container stays
  unhealthy.
- **Stopping.** The server is PID 1 and shuts down on SIGTERM: HTTP drains for
  up to 10 s, then SMTP gives an open DATA up to 5 s. Give it more than
  Docker's 10 s default: `docker stop -t 20`, or `stop_grace_period: 20s`.
- **Accounts.** `mail-server user …` (`/usr/local/bin/mail-server`, on the
  `PATH`), for example `docker-compose exec mail mail-server user create alice`
  (see `docs/how_to_setup.md`).

## Test

```bash
cargo test                # unit tests, from src/server
bun run test:e2e          # black-box suite
```

See `e2e/README.md` for what the black-box suite needs.

## Layout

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

`src/postgres/schema.rs` declares every table, column, key, check and index.
Every start, and `mail-server migrate`, brings the database up to it under
the named lock `mail.migrate`: it creates the tables, columns and indexes that
are missing and logs each one, and never drops or changes anything. A column
added to a table that exists needs a default or must be nullable; a foreign
key or a check can only be declared with a new table. An index build holds
every writer up for as long as it takes, so run `mail-server migrate` before
rolling out a release that adds an index to a large table.

## Conventions

These exist because the server has to agree byte for byte, in places, with
what its clients, cookies and stored data expect.

**Database.** Build statements with the client's `Query`, `Insert`,
`Update` and `Delete`, and run them through an `Executor`: `postgres::pool()`,
or the `Tx` of an exclusive transaction. Values are typed by their column with
`schema::table(..)` (`eq`, `val`, `insert`, `key`). Rows come back as
`postgres::Row` with each column already in its API shape: integers as
numbers, timestamps as ISO strings in milliseconds, json as
`serde_json::Value`.

```rust
let mails = schema::table("mails");
let rows = pool()
    .rows(
        Query::table("mails")
            .index(schema::INDEX_MAILS_USER_DATE, KeyRange::eq([mails.val("user_id", user_id)]))
            .columns(["mail_id", "read"]),
    )
    .await?;
for row in &rows {
    let (id, read) = (row.text("mail_id"), row.bool("read"));
}
```

Name the index a query reads: the `INDEX_*` constants in `schema.rs` say
which reads each one serves. A json value is `Param::json(&value)` and a list
for `in_list` is `Param::array(&items)`. `with_transaction` runs work as the
database's only writer, so it takes no row locks; inside it, write through
its `Tx` only.

**JSON.** `serde_json` is built with `preserve_order`. Response fields keep
the order they are written in: the `ETag` is a hash of the body.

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
`Alarm::error(kind, title, description).detail(text).field(name, value).spawn()`
for an alarm nobody waits on: an event of `kind` for the monitor, and the
`description` for the Discord webhook when the monitor does not take it.

**Environment.** Read settings through `env::var` / `env::non_empty` when they
are needed, not once at start, and name the variable with a string literal at
the call. `scripts/env-example.test.ts`, part of `bun test`, finds those calls
and fails on a variable `.env.example` does not list, on an entry nothing
reads, and on a read whose name it cannot see. A function that reads the
variable its caller names, as `port_setting` does, is declared in its
`NAME_TAKING_READERS`; code under `#[cfg(test)]` and in `tests/` is not
scanned.

## Deliberate behaviour

These behaviours are deliberate or unavoidable:

- **TLS certificate.** The certificate and key are read at every handshake
  rather than once at boot, so a renewed certificate is served without a
  restart. They are parsed again only when the files change.
- **TLS handshake.** OpenSSL is set up (`tls.rs`) to take a fixed set, listener
  by listener: the versions, suites, groups, signature algorithms and suite
  order deployed clients connect with. It has no X25519MLKEM768 (a client
  offering it gets X25519); at TLS 1.3 it uses a key share the client sent
  rather than first asking for its preferred group; it honours
  `max_fragment_length`; it refuses a client's renegotiation with a warning
  alert, not a fatal one; sessions also resume on IMAP's STARTTLS; and a TLS
  1.2 client that lists only signature algorithms the server does not sign
  with (SHA-224 alone, say) is refused.
- **HTTP parsing.** A `#` inside a request target is dropped by the HTTP
  library before the server sees it. Some answers are given by the parser
  itself, with its own headers: the 400 for an HTTP/1.1 request without
  `Host`, a 431 for oversized headers, and the 413 for a body over the 589 MiB
  the server reads (a JSON one when the body was streamed past it). A request
  with an unknown method containing digits or `_` has its connection closed.
- **Panics.** A panic pages "Uncaught Exception" and ends only the command or
  connection it happened in. A panic while a shared lock is held (rate
  limits, the IMAP session registry) poisons that lock, and everything that
  takes it afterwards fails too: restart the server on a repeated page.
- **Passwords.** Only bcrypt digests are verified; nothing in the app writes
  any other kind.
- **Ordering.** A FETCH over several comma-separated ranges answers in range
  order.
- **Deep nesting.** SEARCH and UID nesting are bounded by fixed limits
  (22,000 and 27,000 levels, kept as is), and JSON bodies are kept to 4,096
  levels.
- **Timing and logs.** An IMAP client that disconnects mid-command is noticed
  once the command finishes. Alarm titles and the warn-versus-page split are
  kept as is.
- **Time zone.** Dates without an offset are read as UTC, the zone the server
  runs in.
- **One posture.** There is no development mode: the server always runs with
  secure cookies, HSTS, forwarding headers read, plain logs and no fallback
  `SECRET`. The upgrade note in `docs/how_to_setup.md` lists what that changes
  for a deployment that ran in a development mode.
