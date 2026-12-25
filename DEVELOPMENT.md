# Development Guide

## Quick Start

```bash
# Install dependencies
bun install

# Run tests
bun test                        # web client and scripts
(cd src/server && cargo test)   # server

# Run development server (requires a hoie-database server; loads .env.local)
bun --env-file=.env.local run dev

# Create an account (the server's `mail-server user` commands, from source)
bun --env-file=.env.local run user create alice

# Build the release server and the web client
bun run build

# Build and start the release server
bun run start
```

## Project Structure

```
src/
├── client/           # React frontend
│   ├── Box/          # Main email UI components
│   ├── ErrorBoundary/ # Error handling
│   ├── common/       # Models and the API's types
│   │   ├── models/   # Data models
│   │   └── api.ts    # API request and response types
│   ├── lib/          # Client utilities
│   └── App.tsx       # Root component
└── server/           # Backend in Rust (see "The server" below)
    ├── src/
    │   ├── http/     # HTTP server + API routes
    │   │   └── routes/ # API endpoints
    │   ├── imap/     # IMAP server implementation
    │   ├── smtp/     # SMTP server
    │   ├── mails/    # Mail processing utilities
    │   ├── mcp/      # The MCP server for AI agents at /mcp, and its OAuth sign-in
    │   ├── database/ # Database layer; schema.rs is the database schema
    │   ├── spam/     # Spam classification (rules + Naive Bayes)
    │   └── main.rs   # Server entry point
    └── tests/        # Integration tests and golden fixtures
scripts/              # The e2e runner, the coverage gate and the .env.example check
e2e/                  # Black-box suite, run against the server
```

## Services

Mail runs multiple services:

| Service | Default Port | Override Env | Description |
|---------|--------------|--------------|-------------|
| HTTP/API | 3000 | — | Web UI + REST API |
| IMAP | 143 | `IMAP_PORT` | IMAP server (STARTTLS) |
| IMAP/TLS | 993 | `IMAP_TLS_PORT` | IMAP server (Implicit TLS) |
| SMTP | 25 | `SMTP_PORT` | SMTP server (plain) |
| SMTP/TLS | 465 | `SMTPS_PORT` | SMTP server (Implicit TLS) |
| SMTP/STARTTLS | 587 | `SMTP_SUBMISSION_PORT` | SMTP server (STARTTLS) |

The IMAP/SMTP port env vars exist primarily to let non-root sandboxes bind high ports (143/25 require root). Production deployments typically leave them unset.

## Key Environment Variables

| Variable | Required | Description |
|----------|----------|-------------|
| `SECRET` | Yes | Signs session cookies. The server refuses to boot while it is unset or a value this repository publishes; generate one with `openssl rand -base64 32`. |
| `APP_HOSTNAME` | Recommended | The hostname mail clients use to connect to IMAP/SMTP. Must match the TLS certificate CN/SAN. Used in autoconfig XML and IMAP/SMTP TLS greetings. |
| `APP_URL` | Optional | The web app's public origin, which the MCP server's OAuth discovery names (`src/server/src/mcp/`). Defaults to `https://<APP_HOSTNAME>`. `MCP_REDIRECT_URIS`, when set, limits the callbacks an agent may register to those (plus loopback ones). See "Connect an AI agent" in `docs/how_to_setup.md`. |
| `EMAIL_DOMAIN` | Yes | The domain used for email addresses: `*@EMAIL_DOMAIN`, and each account's `*@<username>.EMAIL_DOMAIN`. Its MX record and a wildcard `*` MX record should point to this server (see "2. Setup DNS Records" in `docs/how_to_setup.md`). |
| `MAILGUN_KEY` | For sending | Mailgun API key. Required to send outgoing mail. |
| `MAILGUN_URL` | Optional | Root of Mailgun's HTTP API. Defaults to `https://api.mailgun.net`; set `https://api.eu.mailgun.net` for an EU-region domain. |
| `DISCORD_ALARM_WEBHOOK` | Optional | Discord webhook URL for server error alarms (unhandled exceptions, 5xx errors). With the two monitor settings below, the fallback. |
| `MONITOR_EVENTS_URL` | Optional | The monitor's event API, e.g. `https://monitor.example.com/events`. With `MONITOR_EVENTS_TOKEN` also set, every alarm is pushed there as an event, and the monitor keeps, counts and posts it to Discord; an alarm the monitor does not take (unreachable, timed out or answering 5xx even on one retry, where a 503 is the monitor over its rate or day cap, or any other answer but a 2xx) goes to `DISCORD_ALARM_WEBHOOK` as before. Every event is sent with `threshold` `">0"`, so the monitor alarms on each one, as the webhook did; a 429 drops only events with another threshold: none here. With either unset, alarms go to the webhook alone. Code in `src/server/src/alarm.rs`. |
| `MONITOR_EVENTS_TOKEN` | Optional | This server's token at the monitor, sent as a bearer token and never logged. It is minted on the monitor's side with `openssl rand -hex 32` and listed in the monitor's `EVENT_SOURCES` as `mail:<token>`; the same value goes in this server's environment, next to `DISCORD_ALARM_WEBHOOK`. |
| `AUTH_ISSUER` | Optional | Turns on single sign-on through an OpenID Connect provider, with the other `AUTH_*` settings. Code in `src/server/src/sso/`; see "Single sign-on (optional)" in `docs/how_to_setup.md`. |

### `APP_HOSTNAME` vs `EMAIL_DOMAIN`

These two env vars serve different purposes and are **not always the same**:

- `EMAIL_DOMAIN` — the domain portion of email addresses (`user@example.com`). MX records direct inbound mail here. Non-TLS delivery paths use this domain.
- `APP_HOSTNAME` — the actual server hostname that TLS-enabled clients connect to for IMAP/SMTP. This must match the server's TLS certificate. Thunderbird, iOS Mail, and autoconfig XML all use this name.

**Example:** If your cert is for `mail.example.com` but your email domain is `example.com`:
- Set `EMAIL_DOMAIN=example.com` (addresses are `user@example.com`)
- Set `APP_HOSTNAME=mail.example.com` (IMAP/SMTP clients connect to `mail.example.com`)

If `APP_HOSTNAME` is not set, it falls back to `EMAIL_DOMAIN`. This works when both names are the same, but IMAP/SMTP TLS handshakes will fail if the cert doesn't match the domain.

See PR #374 (autoconfig XML); the implementation is in `src/server/src/http/mod.rs`.

## API Patterns

### Route Definition

Each router under `src/server/src/http/routes/` lists its routes as `Route`
entries, each with an async handler:

```rust
Route::new("GET", "/domain", |req| Box::pin(get_domain(req))),

pub async fn get_domain(_req: &mut HttpRequest) -> anyhow::Result<Reply> {
    Ok(ApiResponse::success_with(domain()).into())
}
```

### Response Format

The shape the client reads (`src/client/common/api.ts`):

```typescript
interface ApiResponse<T> {
  status: "loading" | "streaming" | "success" | "failed" | "error";
  body?: T;
  message?: string;
}
```

### Client-Side API Calls

Use the `call` utility:

```typescript
import { call } from "client";

const { status, body, message } = await call.get<ResponseType>("/api/endpoint");
const { status, body } = await call.post<ResponseType, BodyType>("/api/endpoint", body);
```

## Testing

### Test Requirements (Mandatory)

**Always write unit tests for new code files.** This is a project rule.

- New files: Create a corresponding `*.test.ts` file
- New functions: Add test cases covering expected behavior and edge cases
- Bug fixes: Add regression tests that would have caught the bug
- Security-critical code: Must have tests (auth, parsers, validation)

Check coverage with `bun run test:coverage`. Coverage thresholds are enforced by `scripts/check-coverage.ts` against the aggregate over `src/` — CI fails if coverage drops below the configured minimum. (They are not in `bunfig.toml`: Bun 1.4.1+ applies `coverageThreshold` per file, which zero-function files such as icon components can never meet.) When adding significant new code, update the thresholds upward as coverage improves.

### Running Tests

```bash
bun run test               # Web client and script tests
bun test --watch           # Watch mode
bun test src/path/file.test.ts  # Single file
bun run test:coverage      # With coverage report
cd src/server && cargo test     # Server tests; TEST_DATABASE_URL adds the database-backed ones
```

### Black-box suite (`e2e/`)

`e2e/` drives a running server from outside — over HTTP, SMTP and IMAP — and
asserts on what it answers and what it leaves in the database.

```bash
bun run test:e2e        # builds the server, then tests it
bun scripts/e2e.ts --debug mails-   # debug build, files whose path contains "mails-"
```

It needs a hoie-database server it may create databases on, named by an
administrator's URL in `MAIL_E2E_DATABASE_URL` (default
`database://:admin@127.0.0.1:5454`), and `openssl` on the path;
everything else (Mailgun, the alarm webhook, the identity provider, push
services) is a fake that checks each request the server sends it as the real
service would, and fails the test when the real one would refuse it. The
harness checks every HTTP answer a test gets against the server's header
policy (`e2e/harness/header-policy.ts`): those through its client and
`rawHttp` by itself, and one a test reads with its own `fetch` or socket
through `checkResponse` or `checkRawAnswers`. See "How answers are checked" in
`e2e/README.md`. A behaviour that looks wrong is pinned as it is, with a
`// NOTE:` saying why, rather than skipped.

### Test Location

Tests are adjacent to source files:
- `src/client/lib/html.test.ts`
- `src/server/src/http/request.rs` (a `#[cfg(test)]` module), with integration tests in `src/server/tests/`

### IMAP Parser Tests

Security-critical parsers have dedicated test coverage:
- Auth parsers (LOGIN, AUTHENTICATE)
- APPEND parser (message upload)
- Mailbox parsers (SELECT, EXAMINE, STATUS, etc.)

### Bun `mock.module` — Global Scope Warning

**`mock.module()` replaces modules globally for the entire test run**, not just the current test file, and Bun has no way to undo it. Prefer `spyOn` on the object a module exports, restored in `afterAll`; when a module must be mocked, mock only what the module under test imports.

### React Component Cleanup

Always return cleanup functions from `useEffect` when adding event listeners:

```typescript
useEffect(() => {
  const handler = (e: Event) => { /* ... */ };
  window.addEventListener("focus", handler);
  return () => window.removeEventListener("focus", handler);
}, []);
```

## The server (`src/server`)

`src/server` is the whole backend — HTTP API, IMAP and SMTP — in Rust.
Deployments depend on its environment variables, ports, database schema,
session cookies, password digests and attachment directory.

- **Schema.** `src/server/src/database/schema.rs` declares every table,
  column and index, and every start brings the database up to it; see
  "Schema" in `src/server/README.md` for what a change may add.
- **Behaviour.** A change to what a route, IMAP command or SMTP reply does
  needs a test in `e2e/`. A new route's tests assert its whole answer; a new
  call to an outside service gets rules in that service's fake; a change to
  the headers the server sends changes `e2e/harness/header-policy.ts` in the
  same change.
- **Environment.** `.env.example` lists every variable the server and the web
  client read, and `scripts/env-example.test.ts` checks it both ways; see
  "Environment" in `src/server/README.md`.
- **Golden fixtures.** Several modules are checked against fixtures
  (`src/server/tests/golden/`). They are edited by hand: a deliberate change
  of behaviour changes the fixture with it.

`cargo test`, run in `src/server` (its `rust-toolchain.toml` pins the
compiler), runs the unit and integration tests; set `TEST_DATABASE_URL` to a
hoie-database server's administrator URL
(`database://:<password>@<host>:5454`) to include the database-backed ones,
which make a database of their own. Conventions for Rust code are in `src/server/README.md`.

`Dockerfile` builds the image production runs; its healthcheck is
`healthcheck.sh`. See "Docker" in `src/server/README.md`.

## Code Style

### TypeScript

- Avoid `any` - use proper types or `unknown`
- Use explicit return types for exports
- Prefer interfaces for object shapes

### Error Handling

A route answers a client mistake with a `failed` body (`ApiResponse::failed`);
an `Err` from its handler becomes the generic 500 (see "Errors" in
`src/server/README.md`).

### Async Error Propagation

**Don't swallow errors with `.catch(console.error)`.** This pattern silently hides failures:

```typescript
// ❌ Bad - Error is logged but not propagated
await doSomething().catch(console.error);
// Calling code thinks this succeeded

// ✅ Good - Log and re-throw
await doSomething().catch((error) => {
  console.error("Operation failed:", error);
  throw error;  // Propagate to caller
});

// ✅ Good - Let caller handle it
await doSomething();  // Throws naturally
```

This is especially important in background tasks where failures need to be tracked.

### IMAP Implementation Notes

- Sessions track state per connection
- IDLE manager handles long-lived connections with 29-minute refresh
- Parser functions return structured results or throw on invalid input

### Mailbox Hierarchy

After the accounts/ restructure (PR #317), the IMAP mailbox tree is:

```
INBOX                          ← unified inbox (all accounts aggregated)
INBOX/accounts/                ← non-selectable parent (\HasChildren \Noselect)
INBOX/accounts/{username}      ← per-account received mail (e.g. INBOX/accounts/alice)
Sent Messages                  ← unified sent (all accounts aggregated)
Sent Messages/accounts/        ← non-selectable parent (\HasChildren \Noselect)
Sent Messages/accounts/{name}  ← per-account sent mail
Drafts                         ← user-created mailbox (if present)
Trash                          ← user-created mailbox (if present)
```

**Unified INBOX** (`INBOX`) aggregates mail from all accounts belonging to the user. Selecting it returns messages regardless of which account received them.

**Per-account sub-folders** (`INBOX/accounts/{name}`) are generated dynamically from `account_to_box()` in `src/server/src/imap/util.rs`:

```rust
pub fn account_to_box(account_name: &str) -> String {
    format!("{ACCOUNTS_FOLDER}/{}", local_part(account_name))
}
```

Only accounts with existing mail appear in `LIST` output — `list_mailboxes()` in `store.rs` queries the account addresses (`build_account_addresses_query`: the addresses the account stats name, without their counts) and adds sub-folders only for addresses with data.

**NAMESPACE advertisement** — the server responds per RFC 2342 with a single personal namespace using `/` as delimiter and empty prefix:

```
* NAMESPACE (("" "/")) NIL NIL
```

This means mailbox paths use `/` as the hierarchy separator with no prefix, matching the tree above.

**Supported IMAP extensions** (as of PR #322):

| Extension | RFC | Behavior |
|-----------|-----|----------|
| `NAMESPACE` | RFC 2342 | Returns single personal namespace |
| `ENABLE` | RFC 5161 | Acknowledged but no extensions activated |
| `UNSELECT` | RFC 3691 | Deselects current mailbox without expunging |
| `GETQUOTAROOT` | RFC 2087 | Returns `NO Quota not supported` |

Base capabilities advertised: `IMAP4rev1 LITERAL+ SASL-IR LOGIN-REFERRALS ID ENABLE IDLE AUTH=PLAIN` (plus `STARTTLS` on port 143, and only when `SSL_CERTIFICATE` / `SSL_CERTIFICATE_KEY` point at files this process can read).

### Sent Mail Detection

Sent mail is detected by **address matching**, not a boolean `sent` flag:

- A mail appears in "Received" if any of `to_address`, `cc_address`, `bcc_address`, or `envelope_to` matches the account
- A mail appears in "Sent" if the sender's `from_address` matches the account
- Self-sent emails (same from and to) appear in **both** views correctly

This was changed in PR #199 from the previous `sent` column approach. The address-based method handles edge cases better:
- Self-email: one DB row, visible in both views
- Multi-recipient: each user's copy is scoped correctly (CC and BCC recipients land in the received view)
- Listserv / sub-addressed delivery: `envelope_to` (the SMTP-level RCPT TO) often differs from MIME `to_address` for GitHub notifications and mailing-list relays — including it ensures the actual delivery target surfaces (PRs #525, #526)
- No ambiguity about what "sent" means for forwarded or relayed mail

Key functions:
- `getMailHeaders()` — for received view, filters on `to_address`, `cc_address`, `bcc_address`, and `envelope_to`; for sent view, filters on `from_address`
- `getAccountStats()` — counts using the same address-column set (not `sent` flag)

**Self-email:** When a user sends mail to themselves, the sent-mail copy is saved with the sender's address as `from_address` and the recipient's address (same address) as `to_address`. It appears in the Sent view because `from_address` matches the user, and in the Received view because `to_address` matches the user — no special-casing required.

**Self-email over IMAP:** IMAP numbers each view by UIDs of its own, so the one row is also *filed* on the received side (`database/repositories/mails/inbox_filing.rs`):

- A mail is addressed to oneself when a `To`, `Cc` or `Bcc` address is on a domain the sender owns. The send reserves, from the received sequences, an INBOX UID (stored as `mails.uid_inbox`) and a UID in the account box of the first such address (a `mail_mailbox_uid` row), as a delivery to that address would. `uid_inbox` is `0` for every other row.
- The received side of the domain views (INBOX, Drafts, Junk) holds `sent = false OR uid_inbox > 0` and reads its UID as `CASE WHEN sent THEN uid_inbox ELSE uid_domain END`, through the indexes `mails_user_inbox_uid` and `mails_user_inbox_modseq`; the sent side is `sent = true`, under `uid_domain`, as before. The same rule picks the rows of the mapped boxes (`INBOX/accounts/…`, Starred, Trash) on either side.
- Flags, mod-sequence and expunge are the row's: a STORE through INBOX shows in Sent, and moving or expunging it from INBOX takes it out of Sent too.
- Only a send files a row. A delivery that merges into a sent row (the same Message-ID) never files it, since the delivery's sender chose that id.
- A mail to the bare served zone never leaves the server. One sent through Mailgun to another of the sender's domains comes back under Mailgun's id, which is the same Message-ID the sent copy stores; the two meet on `mails_user_message_unique` in either arrival order. When the sent copy lands first, the returning delivery merges into it without duplicating it in INBOX; when the returning delivery lands first, the sent write promotes that row to `sent = true` under its Sent UID while keeping the delivery's existing INBOX UID in `uid_inbox`. An incoming delivery naming an unfiled sent mail (one not addressed to its owner) merges into it without filing it into INBOX (`uid_inbox` stays `0`).
- Filing a row that already has `Starred` or `Trash` pivots gives them fresh UIDs: those boxes show the received side only, so the pivots were hidden, and their old UIDs may be below the UIDNEXT the box has reported.
- A login scoped to some domains (a viewer's, or one signed in as `<user>@<domain>`) sees a filed row on the received side only when both its sender and the address it was delivered to are on those domains, so it never reads a sent mail, Bcc list included, that it could not read in Sent.
- Mail sent to oneself before this change is not filed: it stays in Sent alone over IMAP until the one-off repair `src/server/examples/file_sent_to_self.rs` files it, run by hand once (`docs/how_to_setup.md`). The server never runs it.

### IMAP Mailbox Hierarchy

Mailboxes are organized under a flat namespace with `/` as delimiter:

```
INBOX                              ← Unified inbox (all accounts)
INBOX/accounts/user                ← Per-account received mail
Sent Messages                     ← Unified sent mail
Sent Messages/accounts/user       ← Per-account sent mail
```

Key implementation details (see `src/server/src/imap/util.rs`):
- `account_to_box()` / `box_to_account()` map between email addresses and IMAP mailbox names
- A per-account box is named by the address's local part, so an owner's addresses with one local part on different domains (`me@a.example`, `me@b.example`) share it. Its UIDs come from one counter, keyed by the local part (`account_counter_scope` in `database/repositories/mails/counters.rs`, kind `account_box` in `mail_uid_counters`), which starts above the per-address counters it replaced (kind `account`, keyed by the whole address, only read now), so no UID is handed out twice. A folder the owner made has a counter keyed by its own name, `@` and all.
- `is_sent_box()` detects sent-mail mailboxes at any level
- Mailboxes are filtered by user domain — only addresses belonging to the server's domain are exposed
- NAMESPACE response declares `("" "/")` as the personal namespace

### IMAP Parser Implementation Rules

**Always call `skip_whitespace(context)` before parsing an argument.** After parsing a keyword atom (e.g., `FROM`), the context cursor is positioned at the space separator. Argument parsers (`parse_atom`, `parse_date`, `parse_number`, etc.) do not skip leading whitespace themselves — calling them without first skipping the space causes them to return empty/fail immediately.

```rust
// ✅ Every text-valued SEARCH key goes through this: skip the separator first
let text = |context: &mut ParseContext, build: fn(String) -> C| {
    skip_whitespace(context); // cursor now at "user@example.com"
    match parse_string(context).into_result() {
        Ok(value) => KeyOutcome::Key(build(value)),
        Err(_) => KeyOutcome::Failed(format!("Expected text value after {name}")),
    }
};
```

This was the root cause of all SEARCH criteria with arguments silently failing (PR #416). Applies to every argument-taking case in `search_parsers.rs`, `fetch_parsers.rs`, and any future parser.

**Rule:** After parsing a keyword, always call `skip_whitespace(context)` before parsing its argument.


### IMAP Parser-to-Consumer Contract

**Parsers produce self-contained criterion objects.** Each parsed criterion has its value embedded as a property — never rely on adjacent array indices.

```typescript
// Parser output for "SEARCH FROM user@example.com UNSEEN":
[
  { type: "FROM", value: "user@example.com" },  // value is a property
  { type: "UNSEEN" }                              // no value needed
]

// ✅ Correct — read from the criterion object
for (const criterion of criteria) {
  switch (criterion.type) {
    case "FROM":
      filter.from = criterion.value;  // value is on the object
      break;
  }
}

// ❌ Wrong — don't index into the array for values
for (let i = 0; i < criteria.length; i++) {
  if (criteria[i].type === "FROM") {
    value = criteria[++i];  // BUG: next element is a separate criterion
  }
}
```

This pattern also applies to FETCH data items and STORE operations — each parsed item is self-contained.

### IMAP Client Compatibility

The IMAP server targets compatibility with standard mail clients (Apple Mail, iOS Mail, Thunderbird). Key patterns learned from client testing:

- **BODYSTRUCTURE must match BODY[] encoding**: If BODYSTRUCTURE declares `base64`, the corresponding `BODY[n]` fetch must return base64-encoded content (not raw UTF-8)
- **RFC822.SIZE must account for encoding**: Size should reflect the encoded (wire-format) message size
- **CAPABILITY response must match TLS mode and cert availability**: Implicit-TLS connections must NOT advertise STARTTLS; plain connections advertise it only when a certificate is actually readable, since a client that honours the advertisement would otherwise drive the upgrade into an ENOENT (RFC 2595 §3 — do not advertise what the server cannot honour). (`get_capabilities(is_tls, sso_enabled)` in `src/server/src/imap/capabilities.rs`, gated on `is_tls_available()` from `src/server/src/tls.rs`.)
- **AUTHENTICATE PLAIN**: Support both inline initial response and challenge-response flow (some clients omit the initial response)
- **Supported extensions**: NAMESPACE (RFC 2342), ENABLE (RFC 5161), UNSELECT (RFC 3691); GETQUOTAROOT returns NO (not supported)
- **Flags on sub-mailboxes**: Per-account mailboxes should NOT have `\Noselect` — clients need to be able to select them

Per-client known quirks:

- **iOS Mail**: Expects `BODY[1]` to return decoded content, uses `BODY.PEEK[HEADER.FIELDS (...)]`, requires accurate `RFC822.SIZE` for display
- **Thunderbird**: Uses `UID FETCH ... (FLAGS BODY.PEEK[HEADER.FIELDS (Date From Subject ...)])` in batches
- **Apple Mail (macOS)**: Similar to iOS but also uses `NAMESPACE` and `GETQUOTAROOT`

When fixing IMAP bugs, always test with the affected client and document which client triggered the issue in the PR description.

### Graceful Shutdown Order

Shutdown must follow this order to avoid connection errors:

1. Stop accepting new connections (HTTP, IMAP, SMTP servers)
2. Close idle IMAP connections via `idle_manager::shutdown()`
3. Wait for in-flight requests to complete
4. Close database pool

See `src/server/src/main.rs` for the order the server follows.

Closing DB before servers causes "connection terminated" errors on active requests.

## Database

### hoie-database Setup

The server stores everything in one database on a hoie-database server,
named by one environment variable:
- `DATABASE_URL` — `database://<database>:<password>@<host>:5454`, with
  optional settings after a `?` (`pool=10`, at least 2); `.env.example`
  lists them.

Make the database once, as the administrator (`database create
--if-not-exists mail` in the database image; `docs/how_to_setup.md` has the
details). The server creates its tables itself.

### Repository Pattern

Database operations are in `src/server/src/database/repositories/`; "Database" in `src/server/README.md`'s conventions describes the pool and how statements type their values.

Never fetch N rows to find 1: when a lookup would read every row and filter in code (e.g., every mailbox of a user to find one by name), write a targeted query or a specialized repository function instead.

### Migrations

Schema migrations run automatically on startup (`src/server/src/database/initialize.rs` and `migration.rs`), from `src/server/src/database/schema.rs`. They add what is missing and never drop or change anything.

### Data Integrity Constraints

**Add UNIQUE constraints for natural keys** to prevent duplicate data at the database level, not just the application level. Application-level dedup is insufficient — race conditions, retries, and concurrent connections can all create duplicates.

```rust
// src/server/src/database/schema.rs: a unique index on the table
.unique(INDEX_MAILS_USER_MESSAGE, ["user_id", "message_id"])
```

Before it builds a unique index on a table that has rows, the migration
refuses to start while any key is duplicated; remove the duplicates first.

When inserting data that may conflict, name the index the conflict is on:

```rust
// ✅ Good — upsert handles duplicates gracefully
Insert::into("spam_training")
    .columns(["user_id", "word", "spam_count", "ham_count"])
    .values([..])
    .on_conflict_update(INDEX_SPAM_TRAINING_USER_WORD)
    .update("spam_count", col("spam_count").add(excluded("spam_count")))
```

`migrations/` holds SQL scripts from when the server ran on PostgreSQL; `migrations/001_unique_user_message_id.sql` deduplicated existing data before adding the constraint. The database has no SQL, so they do not run on it as they are.

**Rule:** If a combination of columns should be unique (e.g., user + email message ID), enforce it at the database level, not just in code.

## Security Considerations

### Authentication

- Tokens use `crypto.randomBytes()` (cryptographically secure)
- Rate limiting on auth endpoints (15 min window, 10 attempts)

### Email Display Security

**Email HTML is untrusted content.** Always use iframe sandboxing:

```tsx
<iframe
  srcDoc={processHtmlForViewer(data.html)}
  sandbox="allow-same-origin"
/>
```

The `sandbox` attribute restricts:
- ❌ Script execution (no JS in emails)
- ❌ Form submissions
- ❌ Popups and new windows
- ❌ Top navigation hijacking
- ✅ `allow-same-origin` enables CSS styling

**Never add `allow-scripts` to email iframes** - this would enable XSS attacks via malicious emails.

When rendering search highlights (the database's headline of a match, `ts_headline` in PostgreSQL's day), **sanitize the output** before using `dangerouslySetInnerHTML`. A headline is cut from the stored text and can pass through crafted content:

```typescript
// ✅ Good — sanitize ts_headline output
const sanitize = (html: string) =>
  html.replace(/<(?!\/?b>)[^>]*>/gi, ""); // allow only <b> tags

<div dangerouslySetInnerHTML={{ __html: sanitize(highlight) }} />
```

See `src/client/Box/components/Mails/index.tsx` for the implementation (PR #174).

Additional defense layers:
- **HTML sanitization** — `sanitizeEmailHtml()` in `src/client/lib/html.ts` runs before email HTML reaches the iframe. It strips `<script>`/`<iframe>`/`<object>`/`<embed>`/`<applet>`/`<base>` elements, `on*` event-handler attributes, `javascript:`/`vbscript:` URIs in URL-bearing attributes (`href`, `src`, `action`, `xlink:href`, `formaction`), and `data:` URIs in the same set minus `src` (kept on `<img src>` since inline data images are harmless). It also adds `referrerpolicy="no-referrer"` and `loading="lazy"` to every `<img>` so external images load without leaking the app origin and only when scrolled into view.
- **CSP headers** — set in `src/server/src/http/mod.rs`. `img-src 'self' data: blob: https:` allows external email images while blocking plain `http:` to avoid mixed content. `script-src 'self'`, `object-src 'none'`, `base-uri 'self'`, and `frame-src 'self'` (combined with the email-iframe `sandbox`) keep emails from executing code or framing hostile content.

### Data Deletion Strategy

Prefer **soft-delete** over hard-delete for user-facing data:

- Mark records as deleted (e.g., `expunged` flag) rather than removing rows
- Soft-deleted records are excluded from normal queries but preserved for recovery
- Hard deletion is reserved for cleanup tasks or explicit user requests

This pattern is used in the IMAP EXPUNGE implementation where deleted messages retain their data until explicitly purged.

**Every mail query must include `AND expunged = FALSE`.** This has been a recurring bug source — when adding new queries or modifying existing ones, always filter out soft-deleted records:

```sql
-- ✅ Correct - always filter expunged
WHERE user_id = $1 AND expunged = FALSE
  AND search_vector @@ plainto_tsquery('english', $2)

-- ❌ Bug - expunged emails appear in results
WHERE user_id = $1
  AND search_vector @@ plainto_tsquery('english', $2)
```

Affected queries: header listings, IMAP search, UID range queries, unread counts, full-text search, account stats. See PRs #195, #198 for examples of this bug.

### Sent Mail Detection

Detect sent mail by matching `from_address` against the user's configured addresses, not by relying on IMAP `\Sent` flags or folder names:

```typescript
// ✅ Correct - reliable across all IMAP clients
const isSent = userAddresses.includes(mail.from_address);

// ❌ Unreliable - flag/folder naming varies by client
const isSent = mail.flags?.includes("\\Sent");
```

See PR #199 for the rationale — IMAP clients use different conventions for sent folders and flags.

### IMAP Security

- Password comparison uses constant-time comparison
- Session IDs are cryptographically random
- Per-user UIDVALIDITY tracking prevents cross-user data leaks

### Timer and Resource Cleanup

Server-side timers and resource references must be cleaned up when they expire or are replaced:

```typescript
// BAD: stale references accumulate
const timers: Record<string, Timeout> = {};
const startTimer = (id: string) => {
  timers[id] = setTimeout(() => { /* ... */ }, DURATION);
  // ← old timer for same id still fires, reference leaks
};

// GOOD: clear previous timer, clean up reference
const startTimer = (id: string) => {
  if (timers[id]) clearTimeout(timers[id]);
  timers[id] = setTimeout(() => {
    delete timers[id]; // clean up reference after firing
    // ...
  }, DURATION);
};
```

### Process Lifecycle Handlers

Process-level handlers (`SIGINT`, `SIGTERM`, the panic alarm) belong in the application entry point (`src/server/src/main.rs`), not in library modules. Shutdown should drain resources in order:

1. Stop accepting new connections (close HTTP/IMAP/SMTP servers)
2. Close database pool
3. Exit process

Library modules should not register global process handlers as side effects of import.

## Query Optimization

### Select Only Needed Columns

**Never `SELECT *` when you only need a subset of columns**, especially for tables with large text/blob columns. The mail table's `text` and `html` columns can be several MB per row.

```typescript
// ❌ Bad - loads full mail bodies into memory
const result = await pool.query("SELECT * FROM mails WHERE account_id = $1", [accountId]);

// ✅ Good - select only header columns
const result = await pool.query(
  "SELECT id, account_id, from_address, to_address, subject, date, read, saved, expunged FROM mails WHERE account_id = $1",
  [accountId]
);
```

This pattern was critical in PR #161 where `getMailHeaders` was selecting all columns including mail bodies, causing OOM crashes when accounts had thousands of emails.

**Rule:** Repository functions that return lists should explicitly select only the columns they need.

## Accessibility

### Interactive Elements

**Use semantic HTML for interactive elements.** Clickable `<div>` elements are not keyboard-accessible.

```tsx
// ❌ Bad - invisible to keyboard and screen readers
<div className="mail-card" onClick={onClickMail}>

// ✅ Good - focusable, keyboard-accessible, announced as interactive
<button className="mail-card" onClick={onClickMail}>

// ✅ Acceptable - when button styling is impractical
<div role="button" tabIndex={0} onClick={onClickMail}
  onKeyDown={(e) => { if (e.key === 'Enter' || e.key === ' ') onClickMail(); }}>
```

### Form Inputs

**Every `<input>` must have an associated label:**

```tsx
<label htmlFor="search">Search</label>
<input id="search" value={query} onChange={onChange} />
// or
<input aria-label="Search emails" value={query} onChange={onChange} />
```

### File I/O in Async Context

**Use async filesystem APIs, not sync wrappers in Promise constructors.**

```typescript
// ❌ Bad - sync I/O blocks the event loop despite Promise wrapper
return new Promise((resolve, reject) => {
  try {
    fs.writeFileSync(path, data);
    resolve(id);
  } catch (e) { reject(e); }
});

// ✅ Good - truly async
await fs.promises.writeFile(path, data);
return id;
```

**Directory creation:** Use `{ recursive: true }` instead of check-then-create:

```typescript
// ❌ TOCTOU race
if (!fs.existsSync(dir)) fs.mkdirSync(dir);

// ✅ Idempotent
await fs.promises.mkdir(dir, { recursive: true });
```

### IMAP/SMTP Authentication Rate Limiting

IMAP and SMTP auth attempts should be rate-limited per IP, similar to the HTTP login limiter. Unlike HTTP connections behind a reverse proxy, IMAP/SMTP connections are direct — an attacker can try unlimited passwords on a single persistent connection.

Rate limit counters should be shared across HTTP/IMAP/SMTP to prevent protocol-switching attacks.

## CI/CD

### Pull Request Checks

- ESLint linting
- Unit tests
- The image, `Dockerfile`, builds (nothing is pushed)

> **TypeScript type checking runs in the Dockerfile builder stage**, not in CI. This prevents accidentally bypassing type checks via a PR that skips the Docker build. Do **not** add a separate `typecheck` step to GitHub Actions workflows.

### Deployment

Merges to `main` trigger Docker image build and deployment. The image is `Dockerfile`; its Bun stage runs `bun run typecheck` and `bun test`, and builds the web client; the final image has the server binary and the built client, and no Bun. Before the image is built, CD's `rust-test` job runs the Rust unit and integration tests against a hoie-database service (`cargo test --locked` with `TEST_DATABASE_URL`, as `e2e.yml`'s `rust-unit` does) — the deployment fails if any of these fail. CD does not wait for a CI run; the black-box suite (`e2e/`) runs on pull requests only.

The image's Bun stage (`oven/bun:<version>`) and CI use one Bun release, 1.4.4, the minimum `package.json` names. Keep them pinned to one version.

## Common Tasks

### Adding a New API Route

1. Write the handler in `src/server/src/http/routes/<domain>.rs` (or its directory)
2. Add `Route::new(method, path, handler)` to that router's route list
3. Add the response type the client reads to `src/client/common/api.ts`

### Adding IMAP Commands

The IMAP session is split into focused modules. The correct module depends on the command type:

| Command type | Module |
|---|---|
| Mailbox ops (CREATE, DELETE, RENAME, SELECT, LIST, etc.) | `src/server/src/imap/mailbox_ops.rs` |
| Message ops (FETCH, SEARCH, STORE, COPY, APPEND, EXPUNGE) | `src/server/src/imap/message_ops.rs` |
| Auth / capability / state transitions | `src/server/src/imap/session.rs` |
| Shared utilities (e.g. `should_mark_as_read`) | `src/server/src/imap/session_format.rs` |
| Request dispatch | `src/server/src/imap/handler.rs` |

Steps to add a new IMAP command:

1. Add parser in `src/server/src/imap/parsers/`
2. Add handler in the appropriate module above
3. Wire dispatch in `src/server/src/imap/handler.rs`
4. Add tests for parser and handler
5. Update capabilities if needed

### Testing IMAP Locally

```bash
# Connect via telnet/netcat
nc localhost 143

# Or use openssl for TLS
openssl s_client -connect localhost:993

# Login
a001 LOGIN user@domain.com password
a002 SELECT INBOX
a003 FETCH 1:* FLAGS
```

## IMAP Implementation Patterns

### Mailbox Layout

The IMAP mailbox hierarchy is:

| Mailbox | Selectable | Description |
|---------|-----------|-------------|
| `INBOX` | ✅ | Unified inbox — all received mail across accounts |
| `Sent Messages` | ✅ | Unified sent box — all sent mail across accounts |
| `accounts/` | ❌ (parent) | Non-selectable container for per-account inboxes |
| `accounts/<name>` | ✅ | Per-account received mail |
| `Sent Messages/accounts/` | ❌ (parent) | Non-selectable container for per-account sent boxes |
| `Sent Messages/accounts/<name>` | ✅ | Per-account sent mail |

IMAP clients typically see `INBOX` as the primary mailbox. The `accounts/<name>` subfolders allow per-account filtering within clients that support subfolder navigation (e.g., iOS Mail sidebar).

### RFC Compliance

IMAP clients vary widely in which commands and responses they use. Always test changes with multiple clients:
- **iOS Mail** — strict about BODYSTRUCTURE encoding; body parts must match declared encoding
- **Thunderbird** — uses AUTHENTICATE PLAIN (sometimes without inline initial response)
- **Apple Mail (macOS)** — uses FETCH macros (ALL, FAST, FULL) and expects correct sequence numbers

Key RFC 3501 rules to remember:
- `* <n> EXISTS` must report **total** mailbox message count, not incremental
- Sequence numbers are contiguous 1..N; gaps are not allowed
- FETCH responses must include UID when `UID FETCH` is used
- BODYSTRUCTURE encoding declarations must match actual body part encoding

### FETCH Limit Tiers

To prevent denial-of-service from unbounded FETCH requests, limits are tiered by data weight:

| Request type | Limit | Rationale |
|-------------|-------|-----------|
| FLAGS/UID/RFC822.SIZE/INTERNALDATE only | Unlimited | Metadata only, lightweight |
| HEADER/HEADER.FIELDS | 500 | Text parsing but no body fetch |
| BODY/FULL | 50 | Full message reconstruction |

### Sequence Number ↔ UID Mapping

The session maintains bidirectional mappings (`seq_to_uid` and `uid_to_seq`) rebuilt on SELECT. All FETCH/SEARCH/STORE commands must translate between sequence numbers and UIDs:
- `FETCH` (non-UID): client sends sequence numbers → translate to UIDs for DB query → respond with sequence numbers
- `UID FETCH`: client sends UIDs → query directly → respond with UIDs
- `SEARCH`: returns sequence numbers; `UID SEARCH` returns UIDs

