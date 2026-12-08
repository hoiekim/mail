import crypto from "crypto";
import { SERVER_BINARY } from "./config";
import type { TestServer } from "./server";

/** A bcrypt digest the server verifies; cost 4 keeps a test run fast. */
export const hashPassword = (password: string): Promise<string> =>
  Bun.password.hash(new TextEncoder().encode(password).subarray(0, 72), {
    algorithm: "bcrypt",
    cost: 4,
  });

export interface TestUser {
  id: string;
  username: string;
  email: string;
  password: string;
}

/**
 * Inserts a registered account directly, the way a completed sign-up leaves
 * one. `username` must be a lower-case DNS label for its mail to route.
 *
 * ```ts
 * const alice = await createUser(server, "alice");
 * await client.login(alice.username, alice.password);
 * ```
 */
export const createUser = async (
  server: TestServer,
  username: string,
  overrides: { password?: string; email?: string } = {}
): Promise<TestUser> => {
  const password = overrides.password ?? `password-of-${username}`;
  const email = overrides.email ?? `${username}@elsewhere.example`;
  const row = await server.db.insert<{ user_id: string }>("users", {
    username,
    password: await hashPassword(password),
    email,
  });
  // A finished sign-up owns its own name under the served zone.
  await giveDomains(server, row.user_id, [`${username}.${server.domain}`]);
  return { id: row.user_id, username, email, password };
};

/**
 * Makes `userId` the owner of each of `domains`, as `mail-server user add-domain`
 * does. A name someone already owns stays theirs.
 */
export const giveDomains = async (server: TestServer, userId: string, domains: string[]) => {
  for (const domain of domains) {
    await server.db.insert("domains", { name: domain.toLowerCase(), user_id: userId }, { onConflictDoNothing: true });
  }
};

/**
 * Lets `userId` read the mail of `domain` as a viewer (`domain_roles`), as
 * its owner's sharing does. A name nobody owns gives nothing, and a role the
 * account has already stays.
 */
export const giveViewerRole = async (server: TestServer, userId: string, domain: string = server.domain) => {
  const owned = await server.db.one("domains", { name: domain.toLowerCase() });
  if (!owned) return;
  await server.db.insert(
    "domain_roles",
    { domain_id: owned.domain_id, user_id: userId, role: "viewer" },
    { onConflictDoNothing: true }
  );
};

/** What one run of `mail-server user …` answered. */
export interface UserCommandResult {
  exitCode: number;
  stdout: string;
  stderr: string;
}

/**
 * Runs `mail-server user <args>` as an operator does next to a running server:
 * the same binary, settings and database, and `input` piped to it. Only
 * errors are logged, so standard output carries the command's answer alone.
 */
export const runUserCommand = async (server: TestServer, args: string[], input = ""): Promise<UserCommandResult> => {
  const child = Bun.spawn([SERVER_BINARY, "user", ...args], {
    env: { ...server.env, LOG_LEVEL: "error" },
    stdin: new TextEncoder().encode(input),
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ]);
  return { exitCode, stdout, stderr };
};

/**
 * The account an operator sets up after installing: `admin`, owning the bare
 * served zone and its own `admin.<zone>`, as the upgrade steps leave it.
 * Idempotent, and a server that seeds `admin` itself keeps its row.
 */
export const seedAdmin = async (server: TestServer, password: string) => {
  await server.db.insert(
    "users",
    { username: "admin", password: await hashPassword(password), email: `admin@${server.domain}` },
    { onConflictDoNothing: true }
  );
  const admin = await adminUser(server);
  await giveDomains(server, admin.id, [server.domain, `admin.${server.domain}`]);
};

/** The `admin` account the harness seeds (see {@link seedAdmin}). */
export const adminUser = async (server: TestServer): Promise<{ id: string; email: string }> => {
  const row = await server.db.one<{ user_id: string; email: string }>("users", { username: "admin" });
  return { id: row!.user_id, email: row!.email };
};

export interface AddressValue {
  address?: string;
  name?: string;
}

/** `{ address, name }`, the element of every stored address list. */
export const addr = (address: string, name?: string): AddressValue =>
  name === undefined ? { address } : { address, name };

const addressText = (list: AddressValue[]) =>
  list.map(({ address, name }) => (name ? `${name} <${address}>` : `${address}`)).join(", ");

/**
 * A row of the `mails` table. Every field is optional; `insertMail` fills the
 * ones a real delivery always sets. JSON columns take plain values, and
 * `null` stores NULL. `thread_subject_key` follows `subject` unless it is
 * given (`threadSubjectKey`); every row has one, so it is never `null`.
 */
export interface MailRow {
  mail_id?: string;
  message_id?: string;
  subject?: string;
  date?: string | Date;
  html?: string;
  text?: string;
  from_address?: unknown;
  from_text?: string | null;
  to_address?: unknown;
  to_text?: string | null;
  cc_address?: unknown;
  cc_text?: string | null;
  bcc_address?: unknown;
  bcc_text?: string | null;
  reply_to_address?: unknown;
  reply_to_text?: string | null;
  envelope_from?: unknown;
  envelope_to?: unknown;
  attachments?: unknown;
  read?: boolean;
  saved?: boolean;
  sent?: boolean;
  deleted?: boolean;
  draft?: boolean;
  answered?: boolean;
  expunged?: boolean;
  insight?: unknown;
  uid_domain?: number;
  modseq?: number;
  spam_score?: number;
  spam_reasons?: unknown;
  is_spam?: boolean;
  rfc822_size?: number | null;
  in_reply_to?: string | null;
  reference_ids?: unknown;
  updated?: string | Date;
  thread_subject_key?: string;
}

export interface InsertedMail extends MailRow {
  mail_id: string;
  message_id: string;
  user_id: string;
}

let sequence = 0;

/**
 * Inserts one mail for `userId` straight into the table, so a test controls
 * every column, including shapes no delivery produces today but stored rows
 * carry. Addresses default to one sender outside the domain and the given
 * recipient; pass `from` / `to` lists for the usual cases.
 *
 * ```ts
 * const mail = await insertMail(server, admin.id, {
 *   to: [addr("hello@mail.test")], subject: "Hi", read: false,
 * });
 * ```
 */
export const insertMail = async (
  server: TestServer,
  userId: string,
  mail: MailRow & { from?: AddressValue[]; to?: AddressValue[]; cc?: AddressValue[]; bcc?: AddressValue[] } = {}
): Promise<InsertedMail> => {
  const { from, to, cc, bcc, ...columns } = mail;
  const n = ++sequence;
  const row: Record<string, unknown> = {
    user_id: userId,
    message_id: `<e2e-${n}-${crypto.randomBytes(6).toString("hex")}@fixtures.example>`,
    subject: `Fixture mail ${n}`,
    html: `<p>Fixture body ${n}</p>`,
    text: `Fixture body ${n}`,
    date: new Date(Date.UTC(2026, 0, 1, 0, 0, n)).toISOString(),
  };
  const lists: [string, AddressValue[] | undefined][] = [
    ["from", from ?? [addr("sender@remote.example", "Remote Sender")]],
    ["to", to],
    ["cc", cc],
    ["bcc", bcc],
  ];
  for (const [field, list] of lists) {
    if (!list) continue;
    row[`${field}_address`] = list;
    row[`${field}_text`] = addressText(list);
  }
  if (to && columns.envelope_to === undefined) row.envelope_to = to.map(({ address }) => ({ address }));
  Object.assign(row, columns);

  return server.db.insert<InsertedMail>("mails", row);
};

/** The current row for a mail, or undefined once it is gone. */
export const readMail = async (server: TestServer, mailId: string) => {
  return server.db.one("mails", { mail_id: mailId });
};

/** A UUID no row has. */
export const missingId = () => crypto.randomUUID();
