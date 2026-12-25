# Contributing to Mail

## Development Setup

1. Clone the repository
2. Copy `.env.example` to `.env.local` (gitignored) and set `SECRET` in it (`openssl rand -base64 32`)
3. Run `bun install`
4. Run `bun --env-file=.env.local run dev`

## Testing

Run tests with:
```bash
bun test                       # the web client and the scripts
cd src/server && cargo test    # the server
```

The black-box suite in `e2e/` runs against the server (`src/server`); it
needs a local `hoie-database` (`TEST_DATABASE_URL`). Besides each test's assertions, it checks every
HTTP answer against the server's header policy and every request the server
makes to an outside service against that service's rules. See
`e2e/README.md`:
```bash
bun run test:e2e
```

### Security Guidelines for Tests

**All test code is public.** Apply the same security scrutiny as production code.

#### Never Commit Secrets

- ❌ No hardcoded API keys, tokens, or credentials
- ❌ No real VAPID keys, even "just for tests"
- ❌ No private keys or certificates
- ✅ Use obviously fake values: `TEST_KEY_DO_NOT_USE`, `fake-token-12345`
- ✅ Use environment variables loaded from `.env.local`

#### Make Dependencies Optional

If a module requires secrets at import time, refactor to lazy initialization:

```typescript
// ❌ Bad: Fails if PUSH_VAPID_PRIVATE_KEY is missing
const vapidKey = process.env.PUSH_VAPID_PRIVATE_KEY!;
export const push = webpush.setVapidDetails(...);

// ✅ Good: Only fails when actually used
export const getPushService = () => {
  const vapidKey = process.env.PUSH_VAPID_PRIVATE_KEY;
  if (!vapidKey) throw new Error("PUSH_VAPID_PRIVATE_KEY required for push notifications");
  return webpush.setVapidDetails(...);
};
```

#### Test Fixtures

When tests need credential-like values:

```typescript
// ✅ Obviously fake values
const mockApiKey = "test_key_not_real_do_not_use";
const mockToken = "fake-jwt-token-for-testing";

// ✅ Use test utilities
const mockEnv = { PUSH_VAPID_PRIVATE_KEY: "TEST_VAPID_KEY_PLACEHOLDER" };
```

### Pre-Commit Checklist

Before committing, verify:

- [ ] `git diff --cached` — scan ALL files for secrets
- [ ] No hardcoded keys, tokens, or credentials
- [ ] Test files use obviously fake values
- [ ] Modules with required secrets have optional/mock paths

## Code Style

- TypeScript for all new code
- Use existing patterns in the codebase
- Run `bun run typecheck` to verify no type errors

## Pull Requests

- Keep PRs focused and small
- Include test coverage for new functionality
- Document breaking changes
- Use "Contributes to #X" instead of "Closes #X" in PR descriptions

## Environment Variables

Required for full functionality:
- `DATABASE_URL` — the database, `database://mail:<password>@<host>:5454` (required; see `.env.example` for its settings)
- `SECRET` — Signs session cookies; the server refuses to boot without a private one
- `EMAIL_DOMAIN` — The served zone: each account receives mail at `*@<username>.<EMAIL_DOMAIN>`

Without single sign-on, accounts are created with `mail-server user create <username>` (in the Docker image: `docker-compose exec mail mail-server user create <username>`), or from source with `bun --env-file=.env.local run user create <username>`, which runs the same command through `cargo run`; nothing creates one at boot.

Optional:
- `APP_HOSTNAME` — Server hostname for IMAP/SMTP TLS (falls back to `EMAIL_DOMAIN`)
- `PUSH_VAPID_PUBLIC_KEY`, `PUSH_VAPID_PRIVATE_KEY` — For push notifications
- `MAILGUN_KEY` — For outbound email via Mailgun

See `.env.example` for the full list.
