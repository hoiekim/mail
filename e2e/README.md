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

- **PostgreSQL** it may create and drop databases on. Defaults to
  `postgres:postgres@127.0.0.1:5432`; override with
  `MAIL_E2E_POSTGRES_HOST`, `_PORT`, `_USER`, `_PASSWORD`.
- **`openssl`** on the path, for the TLS tests' throwaway certificate.
- **A Rust toolchain** to build the server.

Nothing else: Mailgun, the Discord alarm webhook and the single sign-on
provider are stubs the harness starts, and every server gets its own empty
database, free ports and working directory.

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
- `server.db.query(sql, values)` reads and seeds the database directly.
- `server.mailgun.requests` and `server.alarms.alarms` are what the server
  sent out.
- `deliverMail` / `rfc822` (in `harness/deliver.ts`) put mail into a mailbox
  the way a relay would. Scripted protocol clients live in `harness/smtp.ts`
  and `harness/imap.ts`, and a fake OpenID Connect provider in
  `harness/issuer.ts`; import them by path.

Set `MAIL_E2E_LOGS=1` to stream the server's output while a test runs, or
print `server.logs()`. The server logs JSON lines; `server.logEntries()`
parses them, so a test matches on an entry's `message` and `context`. `bun run typecheck:e2e` type-checks the suite.
