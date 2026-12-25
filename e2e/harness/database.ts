/**
 * One empty database per started server, made on the hoie-database server
 * the run points at (`MAIL_E2E_DATABASE_URL`, `harness/config.ts`) with a
 * password of its own, and dropped when the server stops. The server builds
 * the schema at its start. Tests read and seed the database directly, so
 * they can assert on what a request stored and set up rows no request
 * creates.
 *
 * The helpers take and give the values the suite was written against, the
 * ones Bun's SQL driver gave for Postgres:
 *
 * - **In**, a value is written as its column's declared type (`describe()`),
 *   as Postgres read a parameter: text into a uuid or timestamp column is
 *   parsed, a `Date` is a timestamp, a number or a boolean into a text
 *   column is its text, an object or array into a json column is that JSON
 *   and a string is JSON text. `null` is NULL; in a `where`, `null` is
 *   `IS NULL`. A write of `mails.subject` also writes `thread_subject_key`,
 *   as every writer of the server does (see {@link threadSubjectKey}), and
 *   so does an insert without a subject, with the key of the default, "":
 *   every mail has one.
 * - **Out**, every helper gives a uuid as its text, a timestamp as a `Date`
 *   (to the millisecond), json parsed, a boolean as a boolean, and an
 *   integer as a number, except in the columns that were `BIGINT` in
 *   Postgres, which Bun gave as text ({@link BIGINT_COLUMNS}).
 */
import crypto from "crypto";
import net from "net";
import {
  Client,
  Delete,
  Expr,
  IndexDef,
  Insert,
  Json,
  NULL,
  Order,
  Query,
  Timestamp,
  Type,
  Update,
  Uuid,
  col,
  configFromUrl,
  count,
  float,
  json,
  val,
  type ReadValue,
  type Value,
  type ast,
} from "@hoie/database-client";
import { DATABASE_URL } from "./config";

/** The client's builders tests use beside the helpers, for a read or a write they do not cover. */
export { Query, Timestamp, Type, call, coalesce, col, days, hours, minutes, now, seconds } from "@hoie/database-client";

export type Row = Record<string, any>;

/**
 * A condition on one column, for a `where` that equality cannot say:
 * `{ message_id: oneOf(ids), uid_domain: after(3) }`. The values it is given
 * are written as the column's type.
 */
export class Match {
  constructor(readonly build: (column: Expr, typed: (value: unknown) => Value) => Expr) {}
}

/** The column holds one of `values` (`= ANY($1)`, `IN (…)`). */
export const oneOf = (values: readonly unknown[]): Match => new Match((column, typed) => column.inList(values.map(typed)));
/** The column is not `value`, counting NULL as a value (`IS DISTINCT FROM`; `distinctFrom(null)` is `IS NOT NULL`). */
export const distinctFrom = (value: unknown): Match => new Match((column, typed) => column.isDistinctFrom(typed(value)));
/** The text column matches a `LIKE` pattern. */
export const like = (pattern: string): Match => new Match((column) => column.like(pattern));
/** The column sorts before / after `value`. */
export const before = (value: unknown): Match => new Match((column, typed) => column.lt(typed(value)));
export const after = (value: unknown): Match => new Match((column, typed) => column.gt(typed(value)));
/** The json column contains `value`, as Postgres' `@>` read it: `{ envelope_to: contains([{ address }]) }`. */
export const contains = (value: unknown): Match => new Match((column, typed) => column.jsonContains(typed(value)));

/**
 * Which rows: equality per column (`null` is `IS NULL`, `undefined` is
 * `= NULL`, which no row matches, as a missing parameter did), a `Match`
 * per column, or any condition written with the client's builders.
 */
export type Where = Row | Expr;

/** An order: `"updated DESC, session_id"` as SQL wrote it, or the client's `Order`s. */
export type OrderBy = string | Order | Expr | readonly (Order | Expr)[];

/**
 * The message the database fails a write with that `refuseWrites` refuses:
 * the error a broken write reports, as the server logs it.
 */
export const WRITE_REFUSED = '"mail e2e: refused" is not an integer';

/**
 * The columns that were `BIGINT` in Postgres. Bun's driver gave a `BIGINT`
 * as text and an `INTEGER` as a number, and the tests compare what it gave;
 * the database has one 64-bit integer type for both.
 */
export const BIGINT_COLUMNS: Record<string, readonly string[]> = {
  users: ["imap_uid_validity"],
  sessions: ["cookie_original_max_age", "cookie_max_age"],
  mails: ["modseq", "rfc822_size"],
  mail_uid_counters: ["last_uid"],
  mail_mailbox_uid: ["uid"],
};

const ADMIN = configFromUrl(DATABASE_URL);
if (ADMIN.database !== "") {
  throw new Error(
    `MAIL_E2E_DATABASE_URL must be an administrator's URL (database://:<password>@<host>:<port>), not one naming the database "${ADMIN.database}"`
  );
}

const admin = async <T>(work: (client: Client) => Promise<T>): Promise<T> => {
  const client = Client.lazy({ ...ADMIN, poolSize: 1 });
  try {
    return await work(client);
  } finally {
    client.close();
  }
};

/** The URL a server is given for `database`, with the database's own password. */
export const databaseUrl = (database: string, password: string): string =>
  `database://${encodeURIComponent(database)}:${encodeURIComponent(password)}@${ADMIN.host.includes(":") ? `[${ADMIN.host}]` : ADMIN.host}:${ADMIN.port}`;

/** The prefix of every database the suite makes; `dropLeftovers` drops what a killed run left. */
export const DATABASE_PREFIX = "mail_e2e_";

/** Drops every database a run left behind (one killed before its `afterAll`). Answers their names. */
export const dropLeftovers = (): Promise<string[]> =>
  admin(async (client) => {
    const names = (await client.admin.listDatabases()).filter((name) => name.startsWith(DATABASE_PREFIX));
    for (const name of names) await client.admin.dropDatabaseIfExists(name);
    return names;
  });

// ------------------------------------------------------- the derived column

const REPLY_MARKERS = /^\s*((re|fwd?|aw|wg|sv|vs|antw|tr|rv)\s*(\[\d+\])?\s*[:：]\s*)+/i;

/**
 * `mails.thread_subject_key` for a subject: the hex MD5 of the subject
 * without its reply and forward markers, its whitespace collapsed,
 * lower-cased. The server finds a header-less mail's thread by it
 * (`thread_subject_key` in `src/server/src/database/schema.rs`,
 * `normalize_subject` in `src/server/src/mails/threading.rs`), and every
 * writer of `subject` writes it; Postgres computed it in an index.
 */
export const threadSubjectKey = (subject: string): string => {
  const normalized = subject.replace(REPLY_MARKERS, "").split(/\s+/).filter(Boolean).join(" ").toLowerCase();
  return crypto.createHash("md5").update(normalized).digest("hex");
};

/**
 * `row` with the columns a write of it derives, as the server's writers do:
 * a mail's `thread_subject_key`, from the subject it writes, or on an insert
 * without one from the default subject, "".
 */
const withDerived = (table: string, row: Row, write: "insert" | "update"): Row => {
  if (table !== "mails" || "thread_subject_key" in row) return row;
  if (typeof row.subject === "string") return { ...row, thread_subject_key: threadSubjectKey(row.subject) };
  return write === "insert" ? { ...row, thread_subject_key: threadSubjectKey("") } : row;
};

// ------------------------------------------------------------------ values in

/**
 * Text Postgres read as a `timestamptz` (in the session's zone, UTC):
 * `2026-03-04`, `2026-03-04T10:00:00Z`, `2024-06-01 12:00:00.001+09`.
 * `undefined` for text it does not have the shape of; the database then
 * reads it, or refuses it.
 */
const parseTimestamp = (text: string): Timestamp | undefined => {
  const parts =
    /^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d+))?)?)?\s*(?:[Zz]|([+-])(\d{2})(?::?(\d{2}))?)?$/.exec(
      text.trim()
    );
  if (!parts) return undefined;
  const [, y, mo, d, h = "0", mi = "0", s = "0", fraction = "", sign, oh = "0", om = "0"] = parts;
  const millis = Date.UTC(Number(y), Number(mo) - 1, Number(d), Number(h), Number(mi), Number(s));
  if (Number.isNaN(millis)) return undefined;
  // Postgres keeps microseconds, rounding what is finer.
  const micros = BigInt(Math.round(Number(`${fraction}0000000`.slice(0, 7)) / 10));
  const offsetMinutes = (sign === "-" ? -1 : 1) * (Number(oh) * 60 + Number(om));
  return new Timestamp(BigInt(millis - offsetMinutes * 60_000) * 1000n + micros);
};

const describeType = (type: ast.Type): string =>
  type.kind === "decimal"
    ? type.precision === null
      ? "decimal"
      : `decimal(${type.precision},${type.scale})`
    : type.kind === "list"
      ? `list(${describeType(type.of)})`
      : type.kind;

/** `value` written as a column of `type`, as Postgres read a parameter. */
export const toValue = (type: ast.Type, value: unknown, where = "value"): Value => {
  if (value === null || value === undefined) return null;
  if (value instanceof Expr) throw new TypeError(`${where}: an expression where a value is expected`);
  const refuse = (): never => {
    throw new TypeError(`${where}: ${JSON.stringify(value) ?? String(value)} is not a ${describeType(type)}`);
  };
  switch (type.kind) {
    case "uuid":
      if (value instanceof Uuid) return value;
      if (typeof value !== "string") return refuse();
      try {
        return Uuid.parse(value.trim());
      } catch {
        return refuse();
      }
    case "text":
      if (typeof value === "string") return value;
      if (typeof value === "number" || typeof value === "bigint" || typeof value === "boolean") return String(value);
      if (value instanceof Date) return value.toISOString();
      return refuse();
    case "int":
      if (typeof value === "bigint") return value;
      if (typeof value === "number") return Number.isSafeInteger(value) ? value : BigInt(Math.round(value));
      if (typeof value === "string" && /^\s*[+-]?\d+\s*$/.test(value)) return BigInt(value.trim());
      return refuse();
    case "float":
      if (typeof value === "number") return float(value);
      if (typeof value === "string" && value.trim() !== "" && !Number.isNaN(Number(value))) return float(Number(value));
      return refuse();
    case "bool":
      if (typeof value === "boolean") return value;
      if (typeof value === "string") {
        const text = value.trim().toLowerCase();
        if (["t", "true", "y", "yes", "on", "1"].includes(text)) return true;
        if (["f", "false", "n", "no", "off", "0"].includes(text)) return false;
      }
      return refuse();
    case "timestamp":
      if (value instanceof Timestamp || value instanceof Date) return value;
      if (typeof value !== "string") return refuse();
      return parseTimestamp(value) ?? value;
    case "json":
      if (value instanceof Json) return value;
      // Text into a json column is read as JSON text.
      if (typeof value === "string") {
        try {
          return json(JSON.parse(value));
        } catch {
          return refuse();
        }
      }
      return json(value as never);
    case "list":
      if (!Array.isArray(value)) return refuse();
      return value.map((item, i) => toValue(type.of, item, `${where}[${i}]`));
    default:
      // The schema has no decimal, date or bytes column: hand the value over as it is.
      return value as Value;
  }
};

// ----------------------------------------------------------------- values out

/** A value as Bun's driver decoded the Postgres type the column had. */
const asDriverRead = (value: ReadValue, type?: ast.Type, bigint = false): unknown => {
  if (value === null) return null;
  if (value instanceof Uuid) return value.toString();
  if (value instanceof Timestamp) return value.toDate();
  if (typeof value === "bigint") return bigint ? value.toString() : Number(value);
  if (typeof value === "number" && bigint && type?.kind === "int") return String(value);
  if (Array.isArray(value) && type?.kind === "list") return value.map((item) => asDriverRead(item, type.of));
  return value;
};

// --------------------------------------------------------------------- orders

const parseOrderBy = (orderBy: OrderBy): (Order | Expr)[] => {
  if (typeof orderBy !== "string") return Array.isArray(orderBy) ? [...orderBy] : [orderBy as Order | Expr];
  return orderBy
    .split(",")
    .map((part) => part.trim())
    .filter(Boolean)
    .map((part) => {
      const words = part.split(/\s+/);
      const column = col(words[0]!);
      const rest = words.slice(1).join(" ").toUpperCase();
      let order = rest.startsWith("DESC") ? column.desc() : column.asc();
      if (rest.endsWith("NULLS FIRST")) order = order.nullsFirst();
      if (rest.endsWith("NULLS LAST")) order = order.nullsLast();
      return order;
    });
};

let breaks = 0;

/**
 * A TCP relay to the database server, on a loopback port of its own: the
 * way the server under test reaches its database, so that `offline` can cut
 * it off as an outage does (its connections closed, new ones refused) while
 * the suite's own client, which connects directly, is left alone.
 */
class Relay {
  private readonly sockets = new Set<net.Socket>();
  private refusing = false;
  private readonly listener: net.Server;

  private constructor(host: string, port: number) {
    this.listener = net.createServer((client) => {
      if (this.refusing) return void client.destroy();
      const upstream = net.connect(port, host);
      for (const socket of [client, upstream]) {
        socket.setNoDelay(true);
        socket.on("error", () => undefined);
        socket.on("close", () => this.sockets.delete(socket));
        this.sockets.add(socket);
      }
      client.on("close", () => upstream.destroy());
      upstream.on("close", () => client.destroy());
      client.pipe(upstream);
      upstream.pipe(client);
    });
  }

  static async start(host: string, port: number): Promise<Relay> {
    const relay = new Relay(host, port);
    await new Promise<void>((resolve, reject) => {
      relay.listener.once("error", reject);
      relay.listener.listen(0, "127.0.0.1", () => resolve());
    });
    return relay;
  }

  get port(): number {
    return (this.listener.address() as net.AddressInfo).port;
  }

  /** Closes every relayed connection, and refuses new ones until `resume`. */
  cut() {
    this.refusing = true;
    for (const socket of this.sockets) socket.destroy();
  }

  resume() {
    this.refusing = false;
  }

  close(): Promise<void> {
    this.cut();
    return new Promise((resolve) => this.listener.close(() => resolve()));
  }
}

/** A throwaway database, and the suite's own client on it for seeding and assertions. */
export class TestDatabase {
  private readonly tables = new Map<string, ast.TableSpec>();

  private constructor(
    readonly name: string,
    private readonly password: string,
    /** The suite's own client on the database, for what the helpers do not cover. */
    readonly client: Client,
    private readonly relay: Relay
  ) {}

  /** A new, empty database with a unique name and a password of its own. */
  static async create(): Promise<TestDatabase> {
    const name = `${DATABASE_PREFIX}${crypto.randomBytes(8).toString("hex")}`;
    const password = crypto.randomBytes(18).toString("hex");
    await admin((client) => client.admin.createDatabase(name, password));
    const relay = await Relay.start(ADMIN.host, ADMIN.port).catch(async (error) => {
      await admin((client) => client.admin.dropDatabaseIfExists(name));
      throw error;
    });
    return new TestDatabase(name, password, Client.lazy({ ...configFromUrl(databaseUrl(name, password)), poolSize: 4 }), relay);
  }

  /**
   * What the server under test is given as `DATABASE_URL`: the database and
   * its password, at the relay that `offline` cuts.
   */
  get url(): string {
    return `database://${encodeURIComponent(this.name)}:${encodeURIComponent(this.password)}@127.0.0.1:${this.relay.port}`;
  }

  /** A table as the database describes it. Throws for one it does not have. */
  async table(table: string): Promise<ast.TableSpec> {
    let spec = this.tables.get(table);
    if (!spec) {
      for (const described of await this.client.describe()) this.tables.set(described.name, described);
      spec = this.tables.get(table);
    }
    if (!spec) throw new Error(`the database has no table ${table}`);
    return spec;
  }

  /** Every table as the database describes it now, read afresh. */
  async describe(): Promise<ast.TableSpec[]> {
    const tables = await this.client.describe();
    this.tables.clear();
    for (const described of tables) this.tables.set(described.name, described);
    return tables;
  }

  private async columnType(table: string, column: string): Promise<ast.Type> {
    const found = (await this.table(table)).columns.find((c) => c.name === column);
    if (!found) throw new Error(`${table} has no column ${column}`);
    return found.type;
  }

  /** `value` as `table.column` holds it: what to compare the column with in a builder. */
  async value(table: string, column: string, value: unknown): Promise<Value> {
    return toValue(await this.columnType(table, column), value, `${table}.${column}`);
  }

  /** `where` as a condition on `table`'s rows; `null` for one that holds for every row. */
  async condition(table: string, where: Where = {}): Promise<Expr | null> {
    if (where instanceof Expr) return where;
    const parts: Expr[] = [];
    for (const [column, wanted] of Object.entries(where)) {
      const type = await this.columnType(table, column);
      const typed = (value: unknown) => toValue(type, value, `${table}.${column}`);
      if (wanted === null) parts.push(col(column).isNull());
      else if (wanted === undefined) parts.push(col(column).eq(NULL));
      else if (wanted instanceof Match) parts.push(wanted.build(col(column), typed));
      else parts.push(col(column).eq(typed(wanted)));
    }
    return parts.reduce<Expr | null>((all, part) => (all ? all.and(part) : part), null);
  }

  /**
   * A query of the rows of `table` that `where` matches, in `orderBy` order
   * (else the primary key's), to select expressions from and run with `query`.
   */
  async from(table: string, where: Where = {}, orderBy?: OrderBy): Promise<Query> {
    let query = Query.table(table).whole();
    const condition = await this.condition(table, where);
    if (condition) query = query.filter(condition);
    const orders = orderBy ? parseOrderBy(orderBy) : (await this.table(table)).primaryKey.map((column) => col(column).asc());
    for (const order of orders) query = query.orderBy(order);
    return query;
  }

  private async decode<T>(table: string, rows: Iterable<{ toObject(): Record<string, ReadValue> }>): Promise<T[]> {
    const { columns } = await this.table(table);
    const types = new Map(columns.map((c) => [c.name, c.type]));
    const bigints = new Set(BIGINT_COLUMNS[table] ?? []);
    return Array.from(
      rows,
      (row) =>
        Object.fromEntries(
          Object.entries(row.toObject()).map(([name, value]) => [name, asDriverRead(value, types.get(name), bigints.has(name))])
        ) as T
    );
  }

  private async assignments<B extends { set(column: string, value: Expr | Value): B }>(
    table: string,
    builder: B,
    row: Row,
    write: "insert" | "update"
  ): Promise<B> {
    for (const [column, value] of Object.entries(withDerived(table, row, write))) {
      if (value === undefined) continue;
      builder = builder.set(column, value instanceof Expr ? value : await this.value(table, column, value));
    }
    return builder;
  }

  /**
   * Inserts one row and returns it, every column. A key whose value is
   * `undefined` is left out, so the column takes its default. With
   * `onConflictDoNothing`, a row that breaks a unique key is skipped, and
   * the answer is `undefined`.
   */
  async insert<T extends Row = Row>(table: string, row: Row): Promise<T>;
  async insert<T extends Row = Row>(table: string, row: Row, options: { onConflictDoNothing: true }): Promise<T | undefined>;
  async insert<T extends Row = Row>(table: string, row: Row, options: { onConflictDoNothing?: boolean } = {}): Promise<T | undefined> {
    let insert = await this.assignments(table, Insert.into(table), row, "insert");
    if (options.onConflictDoNothing) insert = insert.onConflictDoNothing();
    const result = await this.client.insert(insert.returningAll());
    return (await this.decode<T>(table, result))[0];
  }

  /**
   * Inserts rows, `chunk` to a statement. Every row names the same columns.
   * Answers how many were inserted.
   */
  async insertMany(table: string, rows: Row[], chunk = 1000): Promise<number> {
    let inserted = 0;
    for (let at = 0; at < rows.length; at += chunk) {
      const slice = rows.slice(at, at + chunk).map((row) => withDerived(table, row, "insert"));
      const columns = Object.keys(slice[0]!);
      let insert = Insert.into(table).columns(columns);
      for (const row of slice) {
        if (Object.keys(row).length !== columns.length || !columns.every((column) => column in row)) {
          throw new Error(`insertMany(${table}): every row must name the columns ${columns.join(", ")}`);
        }
        const values: Value[] = [];
        for (const column of columns) values.push(await this.value(table, column, row[column]));
        insert = insert.values(values);
      }
      inserted += (await this.client.insert(insert)).affected;
    }
    return inserted;
  }

  /** The rows of `table` that `where` matches, in `orderBy` order (else the primary key's), every column. */
  async rows<T extends Row = Row>(table: string, where: Where = {}, orderBy?: OrderBy): Promise<T[]> {
    return this.decode<T>(table, await this.client.query(await this.from(table, where, orderBy)));
  }

  /** `rows`, each with only `columns`: what `SELECT <columns> FROM <table>` read. */
  async pick<T extends Row = Row>(table: string, columns: readonly string[], where: Where = {}, orderBy?: OrderBy): Promise<T[]> {
    for (const column of columns) await this.columnType(table, column);
    return (await this.rows(table, where, orderBy)).map((row) => Object.fromEntries(columns.map((column) => [column, row[column]])) as T);
  }

  /** The first of `rows`, or `undefined`. */
  async one<T extends Row = Row>(table: string, where: Where = {}, orderBy?: OrderBy): Promise<T | undefined> {
    return (await this.rows<T>(table, where, orderBy))[0];
  }

  /** How many rows of `table` `where` matches. */
  async count(table: string, where: Where = {}): Promise<number> {
    let query = Query.table(table).whole();
    const condition = await this.condition(table, where);
    if (condition) query = query.filter(condition);
    return (await this.client.queryOne(query.select("n", count()))).int("n");
  }

  /**
   * Sets columns of the rows `where` matches; answers how many it changed. A
   * value is written as its column's type, or an expression as it is
   * (`now().sub(hours(1))`).
   */
  async update(table: string, where: Where, set: Row): Promise<number> {
    const update = await this.assignments(table, Update.rows(await this.from(table, where)), set, "update");
    return (await this.client.update(update)).affected;
  }

  /** Deletes the rows `where` matches; answers how many. */
  async remove(table: string, where: Where = {}): Promise<number> {
    return (await this.client.delete(Delete.rows(await this.from(table, where)))).affected;
  }

  /**
   * Runs a query written with the client's builders, its rows as `rows`
   * gives them. A column of the query's own table is decoded by its type;
   * anything else by what it is (an int as a number).
   */
  async query<T extends Row = Row>(query: Query): Promise<T[]> {
    const result = await this.client.query(query);
    const { table, select } = query.spec;
    const own = table ? (await this.table(table)).columns : [];
    const bigints = new Set(BIGINT_COLUMNS[table] ?? []);
    const types = new Map<string, { type: ast.Type; bigint: boolean }>();
    if (select.length === 0) for (const c of own) types.set(c.name, { type: c.type, bigint: bigints.has(c.name) });
    for (const item of select) {
      if (item.expr.kind !== "column") continue;
      const { name } = item.expr;
      const found = own.find((c) => c.name === name);
      if (found) types.set(item.name, { type: found.type, bigint: bigints.has(name) });
    }
    return result.rows.map(
      (row) =>
        Object.fromEntries(
          Object.entries(row.toObject()).map(([name, value]) => {
            const column = types.get(name);
            return [name, asDriverRead(value, column?.type, column?.bigint)];
          })
        ) as T
    );
  }

  /**
   * While `run` runs, every write (insert or update) of a row of `table`
   * that `where` matches fails with `WRITE_REFUSED`: the database is unwell
   * for those rows. Rows already there are left alone until written.
   *
   * The database has no triggers. A write is refused by an index made for
   * the while, whose key cannot be computed (text read as an integer), over
   * only the rows that match `where` and were written since it was made
   * (`updated`, which every write of a mail stamps).
   */
  async refuseWrites<T>(table: string, where: Where, run: () => Promise<T>): Promise<T> {
    const spec = await this.table(table);
    if (!spec.columns.some((c) => c.name === "updated")) throw new Error(`refuseWrites: ${table} has no column updated`);
    const condition = await this.condition(table, where);
    const since = await this.client.now();
    const written = col("updated").gt(since);
    const index = `mail_e2e_refuse_${++breaks}`;
    await this.client.createIndex(
      table,
      new IndexDef(index).onExpr(val("mail e2e: refused").cast(Type.Int)).filter(condition ? written.and(condition) : written)
    );
    try {
      return await run();
    } finally {
      await this.client.dropIndex(table, index);
    }
  }

  /**
   * Runs `during` while the server under test cannot reach its database, as
   * in an outage: every connection it has is closed and every new one is
   * refused, then connections are let in again. The database and its rows
   * are untouched, and the suite's own client keeps working throughout.
   */
  async offline<T>(during: () => Promise<T>): Promise<T> {
    this.relay.cut();
    try {
      return await during();
    } finally {
      this.relay.resume();
    }
  }

  /** Closes the suite's connections and the relay, and drops the database. */
  async drop(): Promise<void> {
    this.client.close();
    await this.relay.close();
    await admin((client) => client.admin.dropDatabaseIfExists(this.name));
  }
}

/** Creates an empty database with a unique name. The server under test builds the schema. */
export const createTestDatabase = (): Promise<TestDatabase> => TestDatabase.create();
