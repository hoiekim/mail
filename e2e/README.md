# Black-box suite

Tests that drive a running Mail server (`src/server`) from outside — over
HTTP, SMTP and IMAP — and assert on what it answers and what it leaves in the
database.

```bash
bun run test:e2e                     # builds and tests the server
bun scripts/e2e.ts --debug users     # debug build, files matching "users"
```

These files end in `.e2e.ts` so the unit-test run (`bun run test`) never
picks them up.

## What it needs

- **A hoie-database server** it may create and drop databases on, named by
  an administrator's URL in `MAIL_E2E_DATABASE_URL` (default
  `database://:admin@127.0.0.1:5454`: no database name, the administrator's
  password). Each server the suite starts gets a database of its own
  (`mail_e2e_…`), made with a password of its own and dropped when the server
  stops; the server is given it as
  `DATABASE_URL=database://<name>:<password>@127.0.0.1:<port>`, the port of a
  relay to the database server that `server.db.offline` can cut. A run that was
  killed leaves its databases behind: `dropLeftovers()` in
  `harness/database.ts` drops every `mail_e2e_` database.
- **`openssl`** on the path, for the TLS tests' throwaway certificate.
- **A Rust toolchain** to build the server.

Nothing else: Mailgun, the Discord alarm webhook, the single sign-on
provider and browsers' push services are fakes the harness starts, and every
server gets its own empty database, free ports and working directory.

## Writing a test

```ts
import { afterAll, beforeAll, expect, test } from "bun:test";
import { ADMIN_PASSWORD, adminUser, addr, insertMail, startServer, type TestServer } from "../harness";

let server: TestServer;
beforeAll(async () => { server = await startServer(); }, 90_000);
afterAll(() => server?.stop());

test("an unread mail is counted", async () => {
  const admin = await adminUser(server);
  await insertMail(server, admin.id, { to: [addr("hello@mail.test")] });

  const client = server.client();
  await client.login("admin", ADMIN_PASSWORD);
  const { body } = await client.get("/api/mails/accounts");
  expect(body.body.received[0].unread_doc_count).toBe(1);
});
```

- `startServer(options)` boots the server under test, then seeds `admin`
  (password `ADMIN_PASSWORD`) owning the served zone, as an operator does
  after installing; `seedAdmin: false` leaves the database empty.
  `createUser` inserts an account with its own `<username>.mail.test`, and
  `giveDomains` makes an account the owner of more. Every server gets a
  private `SECRET`. Each `server.client()` names its own address with
  `X-Forwarded-For` and says `X-Forwarded-Proto: https`, as a reverse proxy
  would, so it has its own rate-limit buckets and gets the `Secure` session
  cookie; `client({ forwarded: false })` is a plain-HTTP request from
  127.0.0.1 instead. `tls: true` opens the TLS listeners. `env` sets anything
  else; `undefined` removes a default.
- `server.db` reads and seeds the server's database directly:
  `insert(table, row)` (answers the row), `insertMany`,
  `rows(table, where, orderBy)`, `one`, `pick(table, columns, where, orderBy)`,
  `count`, `update(table, where, set)` and `remove(table, where)`. A `where`
  is `{ column: value }`, with `null` for IS NULL and `oneOf`, `distinctFrom`,
  `like`, `before`, `after` and `contains` (a json column holds the value)
  for the rest; rows come in primary-key order unless `orderBy` (`"updated
  DESC, mail_id"`) says otherwise. Values are written as their column's type
  (text into a uuid, timestamp or json column is parsed; a `Date` is a
  timestamp), and a write of `mails.subject` also writes `thread_subject_key`,
  as the server's own writes do (an inserted mail without a subject gets the
  key of the default subject, "": every mail has one). They are read back as Bun's driver read
  Postgres's: a uuid as text, a timestamp as a `Date`, json parsed, and an
  integer as a number, except in the columns that were `BIGINT` (`modseq`,
  `uid`, `last_uid`…), which come as text. Anything else is written with the
  client's builders (`Query`, `col`, `coalesce`, `now().sub(hours(1))`)
  through `server.db.from(table, where)` and `server.db.query(query)`, or on
  `server.db.client`. The database has no triggers:
  `refuseWrites(table, where, run)` makes every write of the matching rows
  fail while `run` runs (the error `WRITE_REFUSED`), and `offline(run)` cuts
  the server off its database while `run` runs, as an outage would.
- `server.mailgun.requests` and `server.alarms.alarms` are what the server
  sent out.
- `deliverMail` / `rfc822` (in `harness/deliver.ts`) put mail into a mailbox
  the way a relay would. Scripted protocol clients live in `harness/smtp.ts`
  and `harness/imap.ts`, and a fake OpenID Connect provider in
  `harness/issuer.ts`; import them by path. `startPushService` (in
  `harness/push-service.ts`) is a push service to subscribe at, and
  `decryptPush` reads a push the way the browser would.

## How answers are checked

Three checks, and each fails the test that made the request:

1. **Assertions.** A test asserts what it is about. For a route's answer,
   assert the whole body (`toEqual` on `body`), not picked fields, so a field
   the server stops sending fails the test.
2. **The header guard.** `harness/header-policy.ts` is the server's header
   policy, written down from the server code: the security headers every
   answer carries, and for each kind of answer (JSON, text, the autoconfig
   XML, a static file, an attachment, a sign-in redirect) its `Content-Type`,
   `ETag` (a body's must hash the body), caching, range and
   `Content-Disposition` headers, and the session and login cookies'
   attributes. Any other header on an answer must be one the HTTP stack
   writes on its own (`date`, `content-length`, `transfer-encoding`,
   `connection`, each with the values it writes); every other header, such
   as an `Access-Control-Allow-Origin`, `Vary` or `Server` the server starts
   sending, fails. `server.client()`, `rawHttp` (every answer on the
   connection, pipelined ones too) and the harness's own health poll while a
   server starts check every answer against it and throw a
   `HeaderPolicyError` on any departure. A test that reads an answer another
   way checks it itself: `checkResponse(request, response)` for its own
   `fetch`, `checkRawAnswers(written, received)` for its own socket (as the
   chunked and streamed upload limits in `pipeline.e2e.ts` and
   `mails-send-attachments.e2e.ts` do).
   Documented exceptions live in the policy, each pointing at the server
   code: the two refusals `serve()` makes before routing, and error answers
   for `/API` in another letter case. A test that checks an exception only it
   can reach names it on the request, as the session tests that edit a
   session row do: `client.get(path, { exempt: ["stored-cookie-attributes"] })`.
   Keep those rare.

   Answers no check sees, on purpose:
   - an answer to a raw request the harness cannot read back the way the
     server does, and to every request after it on the connection: a
     malformed request line or header, or a body whose end it cannot tell
     (both `Content-Length` and `Transfer-Encoding`, a length that is not a
     number). The suite sends none that gets an answer today;
   - an answer cut short: the connection closed, or the test stopped
     reading, before its end;
   - an interim `100 Continue` (only a request with `Expect: 100-continue`
     gets one, and the suite sends none);
   - and no answer at all, which is nothing to check: a method the server
     does not know gets its connection closed (`pipeline.e2e.ts`), and a
     stopped server refuses the connection (`boot.e2e.ts`).

   `HEAD` answers are checked like any other.

3. **Strict fakes.** Each fake of an outside service checks every request the
   way the real service does: Mailgun and the Discord alarm webhook
   (`harness/stubs.ts`), the OpenID provider (`oidcRefusal` in
   `harness/issuer.ts`, which `smtp/sso.e2e.ts`'s provider uses too) and push
   services (`harness/push-service.ts`). A request the real service would
   refuse gets that service's error and is a contract violation
   (`harness/contract.ts`); `harness/preload.ts` fails the test it happened
   in, even when the server copes with the error. A test that makes the
   server send such a request on purpose says so first, and fails if none
   comes:

   ```ts
   expectViolation("Mailgun", /'to' parameter is missing/);
   ```

   A known departure of the server that a fake lets through is commented
   where it is let through (the Mailgun stub takes a message with no body).

A fake checks only what its real service enforces. What the service does not
enforce but the server promises, such as an `Accept` header or a push's
`Urgency`, a test asserts on the requests the fake recorded
(`server.mailgun.requests`, `issuer.calls`, a push service's `requests`).

### Adding a header rule

- Find where the server sets the header (`src/server/src/http`), add the
  rule to `SECURITY_HEADERS` or to the rows of `ANSWER_RULES` and the checks
  in `departures`, with a comment naming that function, and add its name to
  `POLICY_HEADERS`. A new kind of answer gets a row and a branch in
  `answerKinds`. `TRANSPORT_HEADERS` is only for what the HTTP stack writes
  by itself; a header the server's code sets always gets a rule.
- An exception the server makes on purpose is a branch in `answerKinds` or
  `refusedBeforeRouting` with a comment pointing at the server code; one only
  a test that edits stored state can reach is a new `HeaderPolicyExemption`.
- The policy is what the server promises every client: change it in the same
  change as the server, and say why.

### Adding a fake rule

- A new outbound call gets a fake, or a path in an existing one, with a
  refusal function: what the real service checks (method, credentials,
  content type, required fields) and the error it answers, reported with
  `reportViolation`. Base each rule on the service's documentation and on
  what the server code sends; do not add a rule the real service would not
  enforce.
- Check before any reply a test scripted, so a scripted answer never hides a
  bad request.
- Record each request so tests can assert the rest of it.

## Logs

Set `MAIL_E2E_LOGS=1` to stream the server's output while a test runs, or
print `server.logs()`. The server logs JSON lines; `server.logEntries()`
parses them, so a test matches on an entry's `message` and `context`. `bun run typecheck:e2e` type-checks the suite.
