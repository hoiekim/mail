import { describe, expect, test } from "bun:test";
import net from "net";
import {
  ADMIN_PASSWORD,
  bootExpectingExit,
  createUser,
  isPortClash,
  oneOf,
  seedAdmin,
  type ApiClient,
  type ServerOptions,
  type TestServer,
} from "../harness";
import { startServer } from "./core-helpers";
import {
  ANONYMOUS_LOGIN_TEXT,
  INVALID_CREDENTIALS,
  UUID,
  sessionCount,
  sessionIdOf,
  sessionRow,
  signSessionId,
  userRow,
} from "./core-helpers";

/**
 * The schema the server creates, as the database describes it: each table
 * in the order the server declares them, with its columns ("name type", in
 * order), its primary key and the names of its other indexes, sorted.
 * Written out from `src/server/src/postgres/schema.rs`.
 */
const SCHEMA: Record<string, { columns: string[]; primaryKey: string[]; indexes: string[] }> = {
  users: {
    columns: [
      "user_id uuid", "username text", "password text", "password_version int", "email text", "expiry timestamp",
      "token text", "updated timestamp", "is_deleted bool", "imap_uid_validity int", "auth_sub text",
    ],
    primaryKey: ["user_id"],
    indexes: ["users_auth_sub_key", "users_email_lower", "users_username_key"],
  },
  sessions: {
    columns: [
      "session_id text", "session_user_id uuid", "session_username text", "session_email text",
      "session_is_read_only bool", "session_authenticated_as text", "session_password_version int", "auth_sid text",
      "auth_refresh_token text", "auth_recheck_at timestamp", "cookie_original_max_age int", "cookie_max_age int",
      "cookie_signed bool", "cookie_expires timestamp", "cookie_http_only bool", "cookie_path text",
      "cookie_domain text", "cookie_secure text", "cookie_same_site text", "updated timestamp",
    ],
    primaryKey: ["session_id"],
    indexes: ["sessions_auth_sid", "sessions_cookie_expires", "sessions_user"],
  },
  mailboxes: {
    columns: [
      "mailbox_id uuid", "user_id uuid", "name text", "address text", "parent_id uuid", "uid_validity int",
      "uid_next int", "subscribed bool", "special_use text", "created timestamp",
    ],
    primaryKey: ["mailbox_id"],
    indexes: ["mailboxes_parent", "mailboxes_user_name"],
  },
  mails: {
    columns: [
      "mail_id uuid", "user_id uuid", "message_id text", "subject text", "date timestamp", "html text", "text text",
      "from_address json", "from_text text", "to_address json", "to_text text", "cc_address json", "cc_text text",
      "bcc_address json", "bcc_text text", "reply_to_address json", "reply_to_text text", "envelope_from json",
      "envelope_to json", "attachments json", "read bool", "saved bool", "sent bool", "deleted bool", "draft bool",
      "answered bool", "expunged bool", "insight json", "uid_domain int", "modseq int", "spam_score int",
      "spam_reasons json", "is_spam bool", "rfc822_size int", "text_line_count int", "html_line_count int",
      "in_reply_to text", "reference_ids json", "ingested timestamp", "updated timestamp", "thread_subject_key text",
      "uid_inbox int",
    ],
    primaryKey: ["mail_id"],
    indexes: [
      "mails_inbox_summary", "mails_received_accounts", "mails_recipient", "mails_reference", "mails_search",
      "mails_sender", "mails_sent_accounts", "mails_sent_summary", "mails_spam_accounts", "mails_thread_subject",
      "mails_user_date", "mails_user_in_reply_to", "mails_user_inbox_modseq", "mails_user_inbox_uid",
      "mails_user_message_unique", "mails_user_sent_modseq", "mails_user_sent_uid", "mails_user_updated",
    ],
  },
  push_subscriptions: {
    columns: [
      "push_subscription_id uuid", "user_id uuid", "endpoint text", "keys_p256dh text", "keys_auth text",
      "last_notified timestamp", "updated timestamp",
    ],
    primaryKey: ["push_subscription_id"],
    indexes: ["push_subscriptions_user"],
  },
  spam_allowlist: {
    columns: ["allowlist_id uuid", "user_id uuid", "pattern text", "created_at timestamp"],
    primaryKey: ["allowlist_id"],
    indexes: ["spam_allowlist_user_id_pattern_key", "spam_allowlist_user_lower"],
  },
  spam_training: {
    columns: ["training_id uuid", "user_id uuid", "word text", "spam_count int", "ham_count int"],
    primaryKey: ["training_id"],
    indexes: ["spam_training_user_id_word_key"],
  },
  mail_uid_counters: {
    columns: ["user_id uuid", "uid_kind text", "uid_scope text", "sent bool", "last_uid int"],
    primaryKey: ["user_id", "uid_kind", "uid_scope", "sent"],
    indexes: [],
  },
  mail_mailbox_uid: {
    columns: ["user_id uuid", "mailbox text", "mail_id uuid", "uid int"],
    primaryKey: ["user_id", "mailbox", "mail_id"],
    indexes: ["mail_mailbox_uid_mail", "mail_mailbox_uid_user_id_mailbox_uid_key"],
  },
  mailgun_events: {
    columns: [
      "event_id text", "event text", "message_id text", "recipient text", "severity text", "reason text",
      "occurred_at timestamp", "received_at timestamp", "raw json", "updated timestamp",
    ],
    primaryKey: ["event_id"],
    indexes: [],
  },
  domains: {
    columns: [
      "domain_id uuid", "name text", "user_id uuid", "verified_at timestamp", "created_at timestamp",
      "sends_via text", "token text", "record_checked_at timestamp", "record_missing_since timestamp",
    ],
    primaryKey: ["domain_id"],
    indexes: ["domains_name_key", "domains_user"],
  },
  domain_claims: {
    columns: ["claim_id uuid", "name text", "user_id uuid", "token text", "created_at timestamp"],
    primaryKey: ["claim_id"],
    indexes: ["domain_claims_name_user_id_key", "domain_claims_user"],
  },
  domain_roles: {
    columns: ["domain_id uuid", "user_id uuid", "role text", "created_at timestamp"],
    primaryKey: ["domain_id", "user_id"],
    indexes: ["domain_roles_user"],
  },
  former_domains: {
    columns: ["user_id uuid", "name text", "created_at timestamp"],
    primaryKey: ["user_id", "name"],
    indexes: [],
  },
};

const BOOT_TIMEOUT = 120_000;

/** Boots a server for one test and stops it whatever happens. */
const withServer = async (options: ServerOptions, run: (server: TestServer) => Promise<void>) => {
  const server = await startServer(options);
  try {
    await run(server);
  } finally {
    await server.stop();
  }
};

const canLogin = async (server: TestServer, username: string, password: string) => {
  const { body } = await server.client().post("/api/users/login", { username, password });
  if (body.status !== "success") expect(body).toEqual(INVALID_CREDENTIALS);
  return body.status === "success";
};

const whoIs = async (client: ApiClient) => (await client.get("/api/users/login")).body.body.user?.username as string | undefined;

/** The schema as the database describes it, in the shape of {@link SCHEMA}. */
const describedSchema = async (server: TestServer) =>
  Object.fromEntries(
    (await server.db.describe()).map((table) => [
      table.name,
      {
        columns: table.columns.map((column) => `${column.name} ${column.type.kind}`),
        primaryKey: table.primaryKey,
        indexes: table.indexes.map((index) => index.name).sort(),
      },
    ])
  );

/** What the boots of `server` so far logged of bringing the schema up to date, in order. */
const migrationLines = (server: TestServer) =>
  server
    .logEntries()
    .map((entry) => entry.message)
    .filter((message) => message.startsWith("[Migration]"));

describe("SECRET", () => {
  test.each([
    ["unset", undefined],
    ["empty", ""],
    ["only whitespace", "   "],
    ["the former development fallback", "secret"],
    ["the value in .env.example's history", "inbox"],
    ["a published value with spaces around it", "  secret "],
    ["a published value with a line break after it", "inbox\n"],
  ])("the server refuses to boot when it is %s", async (_label, SECRET) => {
    const { exitCode } = await bootExpectingExit({ env: { SECRET } });
    expect(exitCode).toBe(1);
  }, BOOT_TIMEOUT);

  test.each([
    ["short", "x"],
    ["a published value in another letter case", "Secret"],
    ["a published value with something added", "secret1"],
    ["long", "a-private-value-of-a-good-length-0123456789"],
  ])("the server boots, and signs with it, when it is %s", async (_label, SECRET) => {
    await withServer({ env: { SECRET } }, async (server) => {
      const client = server.client();
      await client.login("admin", ADMIN_PASSWORD);
      expect(decodeURIComponent(client.cookies.get("connect.sid")!)).toBe(signSessionId(sessionIdOf(client), SECRET));
    });
  }, BOOT_TIMEOUT);
});

describe("accounts at boot", () => {
  // An operator creates accounts with `mail-server user` (or single sign-on does);
  // the server itself seeds none, and ADMIN_PASSWORD, ADMIN_PASSWORD_RESET and
  // ADMIN_RO_PASSWORD are not read.
  test("a first boot creates no account, whatever ADMIN_* say", async () => {
    await withServer(
      { seedAdmin: false, env: { ADMIN_PASSWORD: "boot-admin", ADMIN_PASSWORD_RESET: "1", ADMIN_RO_PASSWORD: "boot-ro" } },
      async (server) => {
        expect(await server.db.pick("users", ["username"])).toEqual([]);
        expect(await server.db.pick("domains", ["name"])).toEqual([]);
        expect(await canLogin(server, "admin", "boot-admin")).toBe(false);
        expect(await canLogin(server, "admin-ro", "boot-ro")).toBe(false);
      }
    );
  }, BOOT_TIMEOUT);

  test("warns at each boot while no account owns EMAIL_DOMAIN, and stops once one does", async () => {
    const WARNING = "No account owns mail.test, so mail to *@mail.test is refused.";
    await withServer({ seedAdmin: false }, async (server) => {
      const count = () =>
        server.logEntries().filter((entry) => entry.level === "warn" && entry.message.includes(WARNING)).length;
      expect(count()).toBe(1);
      await server.restart();
      expect(count()).toBe(2);
      await seedAdmin(server, ADMIN_PASSWORD);
      await server.restart();
      expect(count()).toBe(2);
    });
  }, BOOT_TIMEOUT);

  test("gives an account with no domain its own name under EMAIL_DOMAIN, and leaves a taken name alone", async () => {
    await withServer({}, async (server) => {
      const bare = async (username: string) =>
        (await server.db.insert<{ user_id: string }>("users", { username, password: "x", email: `${username}@elsewhere.example` }))
          .user_id;
      const bob = await bare("bob");
      const carol = await bare("carol");
      // Someone else holds carol's name already.
      await server.db.insert("domains", { name: "carol.mail.test", user_id: bob });
      // A sign-up that never set a password gets nothing.
      await server.db.insert("users", { username: "user_pending1", email: "p@elsewhere.example", token: "t" });
      await server.restart();
      const owners = await server.db.pick<{ name: string; user_id: string }>(
        "domains",
        ["name", "user_id"],
        { name: oneOf(["bob.mail.test", "carol.mail.test", "user_pending1.mail.test"]) },
        "name"
      );
      expect(owners).toEqual([
        { name: "bob.mail.test", user_id: bob },
        { name: "carol.mail.test", user_id: bob },
      ]);
      expect(carol).not.toBe(bob);
      // Idempotent: another boot changes nothing.
      await server.restart();
      expect(await server.db.pick("domains", ["name"], { name: oneOf(["bob.mail.test", "carol.mail.test"]) })).toHaveLength(2);
    });
  }, BOOT_TIMEOUT);

  test("an account keeps its password and sessions across restarts with any ADMIN_*", async () => {
    await withServer({}, async (server) => {
      const client = server.client();
      await client.login("admin", ADMIN_PASSWORD);
      await server.restart({ ADMIN_PASSWORD: "rotated", ADMIN_PASSWORD_RESET: "1" });
      expect(await whoIs(client)).toBe("admin");
      expect(await canLogin(server, "admin", ADMIN_PASSWORD)).toBe(true);
      expect(await canLogin(server, "admin", "rotated")).toBe(false);
      expect((await userRow(server, "admin"))!.password_version).toBe(1);
    });
  }, BOOT_TIMEOUT);

  test("a password changed through the reset flow survives a restart", async () => {
    await withServer({}, async (server) => {
      const alice = await createUser(server, "alice");
      await server.db.update("users", { user_id: alice.id }, { token: "boot-reset-token" });
      const result = await server.client().post("/api/users/set-info", {
        email: alice.email,
        username: "alice",
        password: "set-by-the-user",
        token: "boot-reset-token",
      });
      expect(result.body.status).toBe("success");
      await server.restart();
      expect(await canLogin(server, "alice", "set-by-the-user")).toBe(true);
      expect((await userRow(server, "alice"))!.password_version).toBe(2);
    });
  }, BOOT_TIMEOUT);
});

describe("the schema", () => {
  test("a first boot creates every table, with its columns and indexes, and says so", async () => {
    await withServer({}, async (server) => {
      expect(await describedSchema(server)).toEqual(SCHEMA);
      // The search runs on a full-text index of the database (it replaced search_vector and its triggers).
      const mails = (await server.db.describe()).find((table) => table.name === "mails")!;
      expect(mails.indexes.find((index) => index.name === "mails_search")!.index.kind).toBe("full_text");
      expect(migrationLines(server)).toEqual(Object.keys(SCHEMA).map((table) => `[Migration] table ${table} created`));
      expect(server.logEntries().filter((entry) => entry.level === "warn" && entry.message.startsWith("[Migration]"))).toEqual([]);
    });
  }, BOOT_TIMEOUT);

  test("a second boot on the same database changes neither the schema nor the data", async () => {
    await withServer({}, async (server) => {
      const before = await describedSchema(server);
      const added = migrationLines(server).length;
      const alice = await createUser(server, "alice");
      const client = server.client();
      await client.login(alice.username, alice.password);
      const admin = (await userRow(server, "admin"))!;
      const sessions = await sessionCount(server);

      await server.restart();
      expect(migrationLines(server)).toHaveLength(added);
      expect(await describedSchema(server)).toEqual(before);
      expect((await userRow(server, "admin"))!).toMatchObject({ user_id: admin.user_id, password: admin.password });
      expect((await userRow(server, "alice"))!.user_id).toBe(alice.id);
      expect(await sessionCount(server)).toBe(sessions);
      expect(await whoIs(client)).toBe("alice");

      await server.restart();
      expect(migrationLines(server)).toHaveLength(added);
      expect(await describedSchema(server)).toEqual(before);
    });
  }, BOOT_TIMEOUT);

  test("a boot brings an older database up to date and keeps its rows", async () => {
    await withServer({}, async (server) => {
      const alice = await createUser(server, "alice");
      await server.kill();
      // An older deployment: a column, an index and a table this code expects are not there.
      await server.db.client.dropColumn("users", "imap_uid_validity");
      await server.db.client.dropIndex("users", "users_email_lower");
      await server.db.client.dropTable("former_domains");
      const added = migrationLines(server).length;

      await server.restart();
      expect(migrationLines(server).slice(added)).toEqual([
        "[Migration] column users.imap_uid_validity added",
        "[Migration] index users_email_lower created on users",
        "[Migration] table former_domains created",
      ]);
      // A column added to a table that exists comes after its other columns.
      const users = SCHEMA.users!;
      const moved = "imap_uid_validity int";
      expect(await describedSchema(server)).toEqual({
        ...SCHEMA,
        users: { ...users, columns: [...users.columns.filter((column) => column !== moved), moved] },
      });
      expect((await userRow(server, "alice"))!.user_id).toBe(alice.id);
      expect(await canLogin(server, "alice", alice.password)).toBe(true);
      expect(await canLogin(server, "admin", ADMIN_PASSWORD)).toBe(true);
    });
  }, BOOT_TIMEOUT);
});

describe("stopping and starting", () => {
  test.each(["SIGTERM", "SIGINT"] as const)("%s stops the server gracefully: exit code 0", async (signal) => {
    await withServer({}, async (server) => {
      const client = server.client();
      await client.login("admin", ADMIN_PASSWORD);
      expect(await server.kill(signal)).toBe(0);
      // Nothing listens any more.
      await expect(fetch(`${server.url}/api/ping`)).rejects.toThrow();
      // And everything is where it was when the server comes back.
      await server.restart();
      expect(await whoIs(client)).toBe("admin");
    });
  }, BOOT_TIMEOUT);

  test("a graceful stop lets a request that is being answered finish", async () => {
    await withServer({}, async (server) => {
      // Health probes every mail port, which takes long enough to overlap the signal.
      const pending = Array.from({ length: 5 }, () => server.client().get("/api/health").then((response) => response.status));
      const exited = server.kill("SIGTERM");
      const statuses = await Promise.allSettled(pending);
      expect(await exited).toBe(0);
      for (const outcome of statuses) {
        if (outcome.status === "fulfilled") expect([200, 503]).toContain(outcome.value);
      }
    });
  }, BOOT_TIMEOUT);

  test("the server exits with 1 when its HTTP port is taken", async () => {
    const blocker = net.createServer();
    const port = await new Promise<number>((resolve) => {
      blocker.listen(0, "0.0.0.0", () => resolve((blocker.address() as net.AddressInfo).port));
    });
    try {
      const { exitCode } = await bootExpectingExit({ env: { PORT: String(port) } });
      expect(exitCode).toBe(1);
    } finally {
      await new Promise((resolve) => blocker.close(resolve));
    }
  }, BOOT_TIMEOUT);

  for (const variable of ["SMTP_PORT", "IMAP_PORT"]) {
    test(`a taken ${variable} stops the start with a line naming why, which the harness retries on`, async () => {
      const blocker = net.createServer();
      const port = await new Promise<number>((resolve) => {
        blocker.listen(0, "0.0.0.0", () => resolve((blocker.address() as net.AddressInfo).port));
      });
      try {
        const { exitCode, logs } = await bootExpectingExit({ env: { [variable]: String(port) } });
        const fatal = logs.split("\n").find((line) => line.startsWith("Fatal error during startup:")) ?? "";
        expect({ exitCode, fatal }).toEqual({
          exitCode: 1,
          fatal: expect.stringContaining(`could not listen on port ${port}: Address already in use`),
        });
        expect(isPortClash(fatal)).toBe(true);
      } finally {
        await new Promise((resolve) => blocker.close(resolve));
      }
    }, BOOT_TIMEOUT);
  }

  test("the rate limits do not survive a restart", async () => {
    await withServer({}, async (server) => {
      // One client, so one address and one count.
      const client = server.client();
      const login = (password: string) => client.post("/api/users/login", { username: "admin", password });
      for (let i = 0; i < 5; i++) await login("wrong");
      expect((await login(ADMIN_PASSWORD)).status).toBe(429);
      await server.restart();
      expect((await login(ADMIN_PASSWORD)).body.status).toBe("success");
    });
  }, BOOT_TIMEOUT);
});
