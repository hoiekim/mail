/**
 * The account statements against a real Postgres, in tables created from the
 * server's `schema.json`.
 *
 * Opt-in like the pool probe: runs only when INBOX_TEST_PG_URL is set, in a
 * schema of its own that it drops afterwards. The pool's `query` is pointed
 * at that schema for the file.
 */
import { afterAll, describe, expect, it, spyOn } from "bun:test";
import schema from "../../src/server/schema.json";
import {
  assignDomain,
  backfillAccountDomains,
  deleteSessionsForUser,
  findDomain,
  findUserByUsername,
  insertUser,
  rotateUserPassword,
} from "./accounts";
import { pool } from "./client";
import { Pool } from "./pool";

const PG_URL = process.env.INBOX_TEST_PG_URL;
const SCHEMA = "accounts_probe";

if (PG_URL) describe("account statements against a real Postgres", () => {
  const url = new URL(PG_URL);
  const probe = new Pool({
    host: url.hostname,
    port: Number(url.port || 5432),
    user: decodeURIComponent(url.username),
    password: url.password ? decodeURIComponent(url.password) : undefined,
    database: url.pathname.slice(1),
    max: 2,
    idleTimeoutMillis: 30_000,
    connectionTimeoutMillis: 5_000,
    statementTimeoutMillis: 0,
    queryTimeoutMillis: 0,
  });

  const q = async (sql: string, params: unknown[] = []) => {
    const client = await probe.connect();
    try {
      await client.query(`SET search_path TO ${SCHEMA}`);
      return await client.query(sql, params as never);
    } finally {
      client.release();
    }
  };

  const querySpy = spyOn(pool, "query").mockImplementation(((sql: string, values?: unknown[]) =>
    q(sql, values)) as typeof pool.query);

  const setup = (async () => {
    await probe.query(`DROP SCHEMA IF EXISTS ${SCHEMA} CASCADE`);
    await probe.query(`CREATE SCHEMA ${SCHEMA}`);
    for (const table of schema.tables) await q(table.createSql);
  })();

  afterAll(async () => {
    querySpy.mockRestore();
    await probe.query(`DROP SCHEMA IF EXISTS ${SCHEMA} CASCADE`);
    await probe.end();
  });

  const fresh = async () => {
    await setup;
    await q("DELETE FROM users");
  };

  const addUser = async (username: string, columns: Record<string, unknown> = {}) => {
    const row = { username, password: "$2b$10$x", ...columns };
    const names = Object.keys(row);
    const result = await q(
      `INSERT INTO users (${names.join(", ")}) VALUES (${names.map((_, i) => `$${i + 1}`).join(", ")}) RETURNING user_id`,
      Object.values(row)
    );
    return result.rows[0].user_id as string;
  };

  const addDomain = async (name: string, userId: string) => {
    await q("INSERT INTO domains (name, user_id) VALUES ($1, $2)", [name, userId]);
  };

  it("creates an account with a hashed password, and finds it by name but not once deleted", async () => {
    await fresh();
    const id = await insertUser({ username: "alice", password: "long-enough", email: "alice@alice.example.com" });
    const row = (await q("SELECT username, password, email, password_version FROM users WHERE user_id = $1", [id])).rows[0];
    expect(row.username).toBe("alice");
    expect(row.email).toBe("alice@alice.example.com");
    expect(row.password_version).toBe(1);
    expect(await Bun.password.verify("long-enough", row.password)).toBe(true);

    expect(await findUserByUsername("alice")).toMatchObject({ user_id: id, username: "alice" });
    expect(await findUserByUsername("bob")).toBeNull();
    await q("UPDATE users SET is_deleted = TRUE WHERE user_id = $1", [id]);
    expect(await findUserByUsername("alice")).toBeNull();
  });

  it("rotates a password, moving the generation and clearing a pending token", async () => {
    await fresh();
    const id = await addUser("carol", { token: "t", expiry: new Date().toISOString(), password_version: null });
    expect(await rotateUserPassword(id, { passwordHash: "$2b$10$y", username: "carol", token: null, expiry: null })).toBe(2);
    expect(await rotateUserPassword(id, { passwordHash: "$2b$10$z", username: "carol", token: null, expiry: null })).toBe(3);
    const row = (await q("SELECT password, token, expiry FROM users WHERE user_id = $1", [id])).rows[0];
    expect(row).toEqual({ password: "$2b$10$z", token: null, expiry: null });
    expect(await rotateUserPassword(crypto.randomUUID(), { passwordHash: "$2b$10$y", username: "x", token: null, expiry: null })).toBeNull();
  });

  it("deletes only the account's own sessions, counting them", async () => {
    await fresh();
    const dave = await addUser("dave");
    const erin = await addUser("erin");
    for (const [sid, userId] of [["s1", dave], ["s2", dave], ["s3", erin]]) {
      await q(
        "INSERT INTO sessions (session_id, session_user_id, session_username, session_email) VALUES ($1, $2, 'u', 'u@example.com')",
        [sid, userId]
      );
    }
    expect(await deleteSessionsForUser(dave)).toBe(2);
    expect((await q("SELECT session_id FROM sessions")).rows).toEqual([{ session_id: "s3" }]);
  });

  it("assigns a free domain, keeps a taken one with its owner, and finds either by name", async () => {
    await fresh();
    const frank = await addUser("frank");
    const grace = await addUser("grace");
    expect(await assignDomain(frank, "Example.org")).toBe(true);
    expect(await assignDomain(frank, "example.org")).toBe(true);
    expect(await assignDomain(grace, "example.org")).toBe(false);
    expect(await findDomain("EXAMPLE.org")).toMatchObject({ name: "example.org", ownerId: frank, ownerDeleted: false });
    expect(await findDomain("example.net")).toBeNull();
  });

  it("backfills each account's own name once, skipping deleted and unroutable ones", async () => {
    await fresh();
    const bob = await addUser("bob");
    await addUser("carol", { password: null, auth_sub: "usr_carol" });
    // A sign-up still setting its password: its placeholder is no DNS label,
    // and a routable name gets its domain like any account.
    await addUser("user_1234abcd", { password: null });
    await addUser("frank", { password: null });
    await addUser("dave", { is_deleted: true });
    await addUser("Not_A_Label");
    // A name already taken stays with its owner.
    const eve = await addUser("eve");
    await addDomain("bob.example.com", eve);

    expect(await backfillAccountDomains("Example.com")).toBe(3);
    expect(await backfillAccountDomains("example.com")).toBe(0);

    const rows = (await q("SELECT name, user_id FROM domains ORDER BY name")).rows;
    expect(rows.map((row) => row.name)).toEqual(["bob.example.com", "carol.example.com", "eve.example.com", "frank.example.com"]);
    expect(rows.find((row) => row.name === "bob.example.com")!.user_id).toBe(eve);
    expect(rows.some((row) => row.user_id === bob)).toBe(false);
  });
});
