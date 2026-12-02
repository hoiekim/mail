/**
 * Tests for the hash-based fast path in `checkSchemaAtTarget` /
 * `writeSchemaMarker`, which decides whether `initializePostgres` skips the
 * schema DDL or applies it.
 *
 * The pool's `query` and `connect` are spied on for the whole file and given
 * each test's answers, so nothing reaches a database.
 */
import { afterAll, describe, expect, it, mock, spyOn } from "bun:test";
import schema from "../../src/server/schema.json";
import { pool } from "./client";
import { checkSchemaAtTarget, writeSchemaMarker } from "./migration";
import { initializePostgres } from "./initialize";

const mockQuery = mock(
  async (_sql: string, _values?: unknown[]) =>
    ({ rows: [] as unknown[], rowCount: 0 as number | null })
);

const querySpy = spyOn(pool, "query").mockImplementation(mockQuery as unknown as typeof pool.query);
const connectSpy = spyOn(pool, "connect").mockImplementation(async () => ({
  query: mockQuery as unknown as typeof pool.query,
  release: () => {},
}));

afterAll(() => {
  querySpy.mockRestore();
  connectSpy.mockRestore();
});

describe("checkSchemaAtTarget — hash-based fast-path", () => {
  it("returns true when schema_meta.schema_hash matches expected", async () => {
    mockQuery.mockImplementation(async () => ({
      rows: [{ value: "abc123def4567890" }],
      rowCount: 1,
    }));
    expect(await checkSchemaAtTarget("abc123def4567890")).toBe(true);
  });

  it("returns false when the marker value differs (schema drifted)", async () => {
    mockQuery.mockImplementation(async () => ({
      rows: [{ value: "OLDHASH" }],
      rowCount: 1,
    }));
    expect(await checkSchemaAtTarget("NEWHASH")).toBe(false);
  });

  it("returns false when the marker row doesn't exist (first-ever boot)", async () => {
    mockQuery.mockImplementation(async () => ({ rows: [], rowCount: 0 }));
    expect(await checkSchemaAtTarget("any")).toBe(false);
  });

  it("returns false when schema_meta table doesn't exist yet", async () => {
    mockQuery.mockImplementation(async () => {
      throw new Error('relation "schema_meta" does not exist');
    });
    expect(await checkSchemaAtTarget("any")).toBe(false);
  });

  it("returns false on any query error — falls back to slow path", async () => {
    mockQuery.mockImplementation(async () => {
      throw new Error("connection timeout");
    });
    expect(await checkSchemaAtTarget("any")).toBe(false);
  });

  it("reads the schema_hash row, in exactly ONE round-trip", async () => {
    const calls: Array<[string, unknown[] | undefined]> = [];
    mockQuery.mockImplementation(async (sql: string, values?: unknown[]) => {
      calls.push([sql, values]);
      return { rows: [{ value: "MATCH" }], rowCount: 1 };
    });
    await checkSchemaAtTarget("MATCH");
    expect(calls.map(([, values]) => values)).toEqual([["schema_hash"]]);
  });
});

describe("writeSchemaMarker", () => {
  it("creates schema_meta if missing then upserts the hash", async () => {
    const calls: Array<[string, unknown[] | undefined]> = [];
    mockQuery.mockImplementation(async (sql: string, values?: unknown[]) => {
      calls.push([sql, values]);
      return { rows: [], rowCount: 0 };
    });
    await writeSchemaMarker("MYHASH");
    expect(calls.length).toBe(2);
    expect(calls[0][0]).toContain("CREATE TABLE IF NOT EXISTS schema_meta");
    expect(calls[1][0]).toContain("INSERT INTO schema_meta");
    expect(calls[1][0]).toContain("ON CONFLICT (key) DO UPDATE");
    expect(calls[1][1]).toEqual(["schema_hash", "MYHASH"]);
  });
});

describe("initializePostgres", () => {
  it("issues ZERO CREATE TABLE / ALTER TABLE / CREATE TRIGGER when the marker matches", async () => {
    const seenSql: string[] = [];
    mockQuery.mockImplementation(async (sql: string) => {
      seenSql.push(sql);
      // Every SELECT that looks like the marker read returns a matching
      // row. Anything else returns empty, so any DDL that DOES reach the
      // mock silently succeeds — the assertion is that no DDL should
      // reach it at all.
      if (sql.includes("schema_meta") && /SELECT\s+value/i.test(sql)) {
        return { rows: [{ value: schema.schemaHash }], rowCount: 1 };
      }
      return { rows: [], rowCount: 0 };
    });

    await initializePostgres();

    const ddlPattern = /CREATE\s+TABLE(?!\s+IF\s+NOT\s+EXISTS\s+schema_meta)|ALTER\s+TABLE|CREATE\s+INDEX|CREATE\s+TRIGGER|CREATE\s+OR\s+REPLACE\s+FUNCTION|DROP\s+TRIGGER|advisory_lock/i;
    expect(seenSql.filter((sql) => ddlPattern.test(sql))).toEqual([]);
  });

  it("applies the server's schema and then writes its hash, building no index", async () => {
    const seenCalls: Array<{ sql: string; values: unknown[] | undefined }> = [];
    mockQuery.mockImplementation(async (sql: string, values?: unknown[]) => {
      seenCalls.push({ sql, values });
      return { rows: [], rowCount: 0 };
    });

    await initializePostgres();

    const sqls = seenCalls.map(({ sql }) => sql);
    const markerWrite = sqls.findIndex((sql) => sql.includes("INSERT INTO schema_meta"));
    expect(seenCalls[markerWrite].values).toEqual(["schema_hash", schema.schemaHash]);
    for (const statement of [...schema.tables.map((table) => table.createSql), ...schema.searchVectorDdl]) {
      const at = sqls.indexOf(statement);
      expect({ statement, issuedBeforeMarker: at !== -1 && at < markerWrite }).toEqual({
        statement,
        issuedBeforeMarker: true,
      });
    }
    // Index builds are the server's boot maintenance.
    expect(sqls.filter((sql) => /CREATE\s+INDEX/i.test(sql))).toEqual([]);
  });
});
