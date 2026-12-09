// Copies mail's data from Postgres (SOURCE_POSTGRES_URL) into hoie-database
// (TARGET_DATABASE_URL), once, at the cutover.
//
//   SOURCE_POSTGRES_URL=postgres://…@127.0.0.1:5432/mail \
//   TARGET_DATABASE_URL=database://mail:…@127.0.0.1:5454 \
//   bun scripts/migrate-from-postgres.ts
//
// The target's schema must be in place and its tables empty: run
// `mail-server migrate` on TARGET_DATABASE_URL first, and not the server,
// which would take mail and write rows of its own. Stop every copy of the
// server before: the source must not change while it is read.
//
// What it copies is read from the target's schema (src/server/src/postgres/
// schema.rs), so it follows the schema without a list of its own: every
// table, every column, parents before the tables whose foreign keys point at
// them. A column that points at its own table (mailboxes.parent_id) is
// written in a second pass. Each value is read from Postgres in a form that
// keeps it exactly: integers as their digits, timestamps to the microsecond,
// uuids as text, jsonb as its JSON text, which goes to the target as it is
// (parsed and written again by JavaScript, an integer past 2^53 would lose
// digits). Postgres is read through a cursor, in one transaction, so a large
// table is neither held in memory nor read again page after page. A mail holds
// its whole body, and hoie-database shares its memory with the other
// applications on its host, so every page read and every batch written is
// bounded by its bytes as well as its rows (a page planned from its rows'
// sizes, read first), and only a few megabytes are written at once
// (READ_BYTES below). Rows already in
// the target are left as they are, so a run that stopped part way can be run
// again.
//
// Left behind on purpose: the table schema_meta (the old server's schema
// markers) and the column mails.search_vector (the target's full-text index
// replaces it). mails.thread_subject_key is the target's alone, and every
// row must have one: the copy writes it as the server's writer does, the hex
// MD5 of the subject without its reply markers, its whitespace collapsed,
// lower-cased (thread_subject_key in src/server/src/postgres/schema.rs), and
// checks it like any other column.
//
// A Message-ID, reference or address longer than an index key may hold
// (about 1,800 bytes of the target's 1,900; Postgres took about 2.7 KB) is
// fitted as the server's writer fits it (fitted_to_index_keys in
// src/server/src/postgres/repositories/mails/core.rs): its MD5, `~` and its
// tail. Before anything is copied, a pass over the indexed columns lists the
// rows it fits, and the rows whose keys would still be too long; if there are
// any of those, it lists them and copies nothing. A row the target refuses
// anyway stops the copy, naming the table, the row's primary key and the
// error.
//
// Then it checks every table: the same number of rows on both sides, and the
// same rows, by a digest of their values that doesn't depend on their order,
// the fitted values as written. It reads the target's text as bytes, so that
// a leading U+FEFF, which the client drops from the text it reads, is
// compared too, and its JSON as text, so that a number past 2^53 keeps its
// digits: JSON is compared by value, each number exactly.
// It exits 0 when every table matches, 1 when one doesn't or has a row that
// can't be copied, 2 when it can't start, and changes nothing in Postgres.

import { Bound, Client, coalesce, col, DbError, type Db, ErrorCode, Expr, Insert, KeyRange, Query, Timestamp, Type, Update, Uuid, val, type Value } from "@hoie/database-client";
import type { ast } from "@hoie/database-client";
import { SQL } from "bun";
import { createHash } from "node:crypto";

// Tables and columns Postgres had that hoie-database doesn't, on purpose.
export const LEFT_BEHIND = ["schema_meta", "mails.search_vector"];

// What is read or written at a time, in bytes (`bytesOf`: a text's or a
// JSON document's UTF-8, 16 for any other value) and in rows. hoie-database
// holds a statement whole while it handles it, and a result whole until it
// has sent it, at two to four times its bytes once decoded and indexed; and
// it shares its memory with every other application on its host (192M in
// production, where it peaks at about 90 MB on its own). So the copy keeps
// a few megabytes there at once:
// - READ_BYTES: a page read, from Postgres or from the target. Each page is
//   planned from its rows' sizes, read first (SIZES at a time), so even the
//   first holds no more;
// - BATCH_BYTES: a batch written;
// - WRITE_BYTES: the batches being written at once. The target writes one
//   at a time, but decoding the next ones, and reading Postgres, overlap it.
//   And at most WRITERS of them: batches of small rows are far below
//   BATCH_BYTES, and more of them would wait on the client's 8 connections
//   and the target's one writer until their lock wait timed out.
// A row larger than a page or a batch is read or written alone, and nothing
// else is written while it is.
export const READ_BYTES = 4 << 20;
export const BATCH_BYTES = 1 << 20;
export const WRITE_BYTES = 4 << 20;
export const WRITERS = 4;
const PAGE = 1000;
const BATCH = 500;
const SIZES = 10_000;

// The longest key the target stores (an index entry: its values, then the
// row's primary key), and the longest leading keys of a full-text index.
export const MAX_KEY = 1900;
const MAX_LEAD = 1024;

export type SourceRow = Record<string, unknown>;

export interface Source {
  // Runs a statement on Postgres; its rows as objects.
  query(sql: string): Promise<SourceRow[]>;
  // The rows of a statement, `size()` at a time, asked before each page.
  pages(sql: string, size: () => number | Promise<number>): AsyncIterable<SourceRow[]>;
}

export interface Output {
  out(line: string): void;
  err(line: string): void;
}

// Rows the target refuses, or would: the copy stops, and the run exits 1.
export class Refused extends Error {}

type Table = ast.TableSpec;
type Column = ast.ColumnSpec;
type Type = ast.Type;

const ident = (name: string) => `"${name.replace(/"/g, '""')}"`;
const literal = (text: string) => `'${text.replace(/'/g, "''")}'`;

// The tables in an order that puts each after the tables its foreign keys
// point at; ties by name, so the order is the same every run.
export function copyOrder(tables: Table[]): Table[] {
  const out: Table[] = [];
  const placed = new Set<string>();
  let left = [...tables].sort((a, b) => (a.name < b.name ? -1 : 1));
  while (left.length) {
    const ready = left.filter((t) => t.foreignKeys.every((fk) => fk.refTable === t.name || placed.has(fk.refTable)));
    if (!ready.length) throw new Error(`the foreign keys of ${left.map((t) => t.name).join(", ")} form a cycle`);
    for (const t of ready) {
      out.push(t);
      placed.add(t.name);
    }
    left = left.filter((t) => !placed.has(t.name));
  }
  return out;
}

// The columns of `table` that point at the table itself: written after
// every row is in.
export function selfReferences(table: Table): string[] {
  return table.foreignKeys.filter((fk) => fk.refTable === table.name).flatMap((fk) => fk.columns);
}

// How a column is read from Postgres: as text where the driver would lose
// something (a bigint's digits, a timestamp's microseconds), so that
// `targetValue` below rebuilds it exactly. Mail has no decimal, float, date,
// bytea or array column; the schema check refuses one before this is asked.
export function sourceExpression(table: string, column: Column): string {
  const c = ident(column.name);
  switch (column.type.kind) {
    case "int":
    case "uuid":
    case "json":
      return `${c}::text AS ${c}`;
    case "timestamp":
      return `(extract(epoch FROM ${c}) * 1000000)::numeric(20, 0)::text AS ${c}`;
    case "text":
    case "bool":
      return c;
    default:
      throw new Error(`${table}.${column.name}: no way to read a ${column.type.kind} from Postgres`);
  }
}

// A JSON value as Postgres wrote it: sent to the target as this text.
export class JsonText {
  constructor(readonly text: string) {}
}

// A value as Postgres gave it (see sourceExpression), as the target stores it.
export function targetValue(column: Column, raw: unknown): Value | JsonText {
  if (raw === null || raw === undefined) return null;
  switch (column.type.kind) {
    case "int":
      return BigInt(raw as string);
    case "uuid":
      return Uuid.parse(raw as string);
    case "timestamp":
      return new Timestamp(BigInt(raw as string));
    case "json":
      return new JsonText(raw as string);
    case "bool":
      return Boolean(raw);
    default:
      return String(raw);
  }
}

// A JSON number's exact value, one text however it is written: its digits
// without leading or trailing zeros and the power of ten they are
// multiplied by. `1`, `1.0`, `1.00` and `1e0` are `1e0`, `-0` is `0`; every
// digit counts, past 2^53 too. (Postgres keeps `1.50` as written; the target
// writes it `1.5`, and `1e2` as `100.0`.)
export function exactNumber(text: string): string {
  const [, sign, whole, fraction = "", exponent = "0"] = /^(-?)(\d+)(?:\.(\d+))?(?:[eE]([+-]?\d+))?$/.exec(text)!;
  const digits = `${whole}${fraction}`.replace(/^0+/, "");
  const significant = digits.replace(/0+$/, "");
  if (!significant) return "0";
  return `${sign}${significant}e${Number(exponent) - fraction.length + digits.length - significant.length}`;
}

// A JSON document in one form whatever its key order, spacing and escapes,
// each value tagged with its kind: an object as "o" and its members by key,
// an array as "a" and its items, a string as "s" and its text, a number as
// "n" and its exact value (from its text: Bun's JSON.parse gives it).
function canonicalJson(text: string): unknown {
  return JSON.parse(text, (_key, value: unknown, context?: { source?: string }) => {
    if (value === null) return "z";
    switch (typeof value) {
      case "string":
        return `s${value}`;
      case "boolean":
        return value ? "t" : "f";
      case "number":
        if (context?.source === undefined) throw new Error("this JSON.parse doesn't give a number's text: run the copy with Bun");
        return `n${exactNumber(context.source)}`;
    }
    if (Array.isArray(value)) return ["a", ...value];
    const object = value as Record<string, unknown>;
    return ["o", ...Object.keys(object).sort().flatMap((k) => [k, object[k]])];
  });
}

// A value in one form whichever side it came from, for the digest, tagged
// with its kind so that no two kinds digest alike: SQL NULL as null, a JSON
// document (JSON null too) as "j" and its canonical form.
function canonical(value: unknown): unknown {
  if (value === null || value === undefined) return null;
  if (typeof value === "string") return `s${value}`;
  if (typeof value === "bigint" || typeof value === "number") return `n${value}`;
  if (typeof value === "boolean") return `b${value}`;
  if (value instanceof Timestamp) return `t${value.micros}`;
  if (value instanceof Uuid) return `u${value.toString()}`;
  if (value instanceof JsonText) return ["j", canonicalJson(value.text)];
  throw new Error(`no digest for ${Object.prototype.toString.call(value)}`);
}

// A digest of a table's rows that doesn't depend on their order.
export class Digest {
  #rows: string[] = [];

  add(values: readonly unknown[]): void {
    this.#rows.push(createHash("sha256").update(JSON.stringify(values.map(canonical))).digest("hex"));
  }

  get count(): number {
    return this.#rows.length;
  }

  get value(): string {
    return createHash("sha256").update(this.#rows.sort().join("\n")).digest("hex");
  }
}

// The bytes a row's values take: what bounds a page and a batch.
export function bytesOf(values: Iterable<unknown>): number {
  let n = 0;
  for (const v of values) n += typeof v === "string" ? Buffer.byteLength(v) : v instanceof JsonText ? Buffer.byteLength(v.text) : 16;
  return n;
}

// Rows of these sizes, in order, cut into runs of at most `rows` rows and
// `bytes` bytes, a larger row alone: how many rows each run has.
export function runs(sizes: readonly number[], bytes: number, rows: number): number[] {
  const out: number[] = [];
  let n = 0;
  let size = 0;
  for (const s of sizes) {
    if (n && (n === rows || size + s > bytes)) {
      out.push(n);
      n = 0;
      size = 0;
    }
    n++;
    size += s;
  }
  if (n) out.push(n);
  return out;
}

// Rows in the batches they are written in: at most BATCH rows and
// BATCH_BYTES each, a row larger than that alone.
export function batches<T>(rows: T[], bytes: (row: T) => number): T[][] {
  const out: T[][] = [];
  let at = 0;
  for (const n of runs(rows.map(bytes), BATCH_BYTES, BATCH)) out.push(rows.slice(at, (at += n)));
  return out;
}

// A row's size as `bytesOf` counts its values, reckoned by each side without
// reading them: Postgres's octet_length reads a large text's header, and
// hoie-database's its reference. A JSON document is turned into text to be
// measured, as the copy sends it; a derived value is an MD5's hex.
export function sourceSize(table: Table): string {
  return table.columns
    .map((c) => {
      if (derivedOf(table.name, c.name)) return "32";
      if (c.type.kind === "text") return `coalesce(octet_length(${ident(c.name)})::bigint, 16)`;
      if (c.type.kind === "json") return `coalesce(octet_length(${ident(c.name)}::text)::bigint, 16)`;
      return "16";
    })
    .join(" + ");
}

// The same, as hoie-database reckons it.
function targetSize(table: Table): Expr {
  const sizes = table.columns.map((c) => {
    if (c.type.kind === "text") return coalesce([col(c.name).octetLength(), 16n]);
    if (c.type.kind === "json") return coalesce([col(c.name).cast(Type.Text).octetLength(), 16n]);
    return val(16n);
  });
  return sizes.reduce((sum, size) => sum.add(size));
}

// What a value of each type Postgres has may become in the target.
const SOURCE_TYPES: Record<string, Type["kind"][]> = {
  uuid: ["uuid"],
  text: ["text"],
  "character varying": ["text"],
  smallint: ["int"],
  integer: ["int"],
  bigint: ["int"],
  boolean: ["bool"],
  "timestamp with time zone": ["timestamp"],
  json: ["json"],
  jsonb: ["json"],
};

// What the source has that the target's schema doesn't, or lacks, or holds as
// another type: any of it would leave data behind or fail the copy, so
// nothing is copied.
async function compareSchemas(source: Source, tables: Table[]): Promise<string[]> {
  const rows = await source.query(
    "SELECT c.table_name, c.column_name, c.data_type FROM information_schema.columns c JOIN information_schema.tables t USING (table_schema, table_name) WHERE c.table_schema = current_schema() AND t.table_type = 'BASE TABLE'",
  );
  const inSource = new Map<string, Map<string, string>>();
  for (const r of rows) {
    const table = String(r.table_name);
    if (!inSource.has(table)) inSource.set(table, new Map());
    inSource.get(table)!.set(String(r.column_name), String(r.data_type));
  }
  const problems: string[] = [];
  for (const name of [...inSource.keys()].sort()) {
    if (!tables.some((t) => t.name === name) && !LEFT_BEHIND.includes(name)) problems.push(`the source has a table ${name} the target doesn't`);
  }
  for (const table of tables) {
    const have = inSource.get(table.name);
    if (!have) {
      problems.push(`the source has no table ${table.name}`);
      continue;
    }
    const want = new Map(sourceColumns(table).map((c) => [c.name, c.type] as const));
    for (const c of [...have.keys()].sort()) {
      if (!want.has(c) && !LEFT_BEHIND.includes(`${table.name}.${c}`)) {
        problems.push(`the source has a column ${table.name}.${c} the target doesn't`);
      }
    }
    for (const [c, type] of [...want].sort(([a], [b]) => (a < b ? -1 : 1))) {
      const from = have.get(c);
      if (from === undefined) problems.push(`the source has no column ${table.name}.${c}`);
      else if (!SOURCE_TYPES[from]?.includes(type.kind)) problems.push(`the source's ${table.name}.${c} is ${from} and the target's ${type.kind}, which the copy doesn't convert`);
    }
  }
  return problems;
}

// ---------------------------------------------------------------------------
// mails.thread_subject_key, as the server's writer writes it: the hex MD5 of
// the subject normalized (thread_subject_key in
// src/server/src/postgres/schema.rs; normalize_subject and
// reply_prefix_length in src/server/src/mails/threading.rs), step for step.
// Not a regular expression: the server matches the first marker word in
// REPLY_WORDS' order and doesn't try another when it isn't followed by a
// colon. Whitespace is JavaScript's `\s` (jsstr::is_space), every one of it
// in the BMP; letters are lower-cased by String.prototype.toLowerCase, which
// is Rust's str::to_lowercase, final sigma included (the test compares the
// two over every code point).

const REPLY_WORDS = ["re", "fwd", "fw", "aw", "wg", "sv", "vs", "antw", "tr", "rv"];

// A UTF-16 unit that is a character `\s` matches.
function isSpace(unit: number): boolean {
  return (
    (unit >= 0x09 && unit <= 0x0d) ||
    unit === 0x20 ||
    unit === 0xa0 ||
    unit === 0x1680 ||
    (unit >= 0x2000 && unit <= 0x200a) ||
    unit === 0x2028 ||
    unit === 0x2029 ||
    unit === 0x202f ||
    unit === 0x205f ||
    unit === 0x3000 ||
    unit === 0xfeff
  );
}

// Whether `text` has `word` (lower-case ASCII) at `at`, ASCII letters in
// either case: `eq_ignore_ascii_case` on its bytes.
function wordAt(text: string, at: number, word: string): boolean {
  for (let i = 0; i < word.length; i++) {
    let unit = text.charCodeAt(at + i);
    if (unit >= 0x41 && unit <= 0x5a) unit += 0x20;
    if (unit !== word.charCodeAt(i)) return false;
  }
  return true;
}

// Where the subject is past the reply and forward markers that open it and
// the whitespace around them, or null when none does:
// /^\s*((re|fwd?|aw|wg|sv|vs|antw|tr|rv)\s*(\[\d+\])?\s*[:：]\s*)+/i.
function replyPrefixLength(subject: string): number | null {
  const skipSpace = (at: number) => {
    while (at < subject.length && isSpace(subject.charCodeAt(at))) at++;
    return at;
  };
  const isDigit = (unit: number) => unit >= 0x30 && unit <= 0x39;
  let at = skipSpace(0);
  let matched: number | null = null;
  for (;;) {
    const word = REPLY_WORDS.find((w) => wordAt(subject, at, w));
    if (word === undefined) return matched;
    let next = skipSpace(at + word.length);
    // A count, as in "Re[2]:".
    if (subject.charCodeAt(next) === 0x5b) {
      let digits = 0;
      while (isDigit(subject.charCodeAt(next + 1 + digits))) digits++;
      if (digits > 0 && subject.charCodeAt(next + 1 + digits) === 0x5d) next = skipSpace(next + digits + 2);
    }
    const colon = subject.charCodeAt(next);
    if (colon !== 0x3a && colon !== 0xff1a) return matched;
    at = skipSpace(next + 1);
    matched = at;
  }
}

// The subject without its leading reply and forward markers, its words
// joined by one space, lower-cased.
export function normalizeSubject(subject: string): string {
  const rest = subject.slice(replyPrefixLength(subject) ?? 0);
  const words: string[] = [];
  let start = 0;
  for (let i = 0; i <= rest.length; i++) {
    if (i < rest.length && !isSpace(rest.charCodeAt(i))) continue;
    if (i > start) words.push(rest.slice(start, i));
    start = i + 1;
  }
  return words.join(" ").toLowerCase();
}

export function threadSubjectKey(subject: string): string {
  return createHash("md5").update(normalizeSubject(subject), "utf8").digest("hex");
}

// Columns the target has and Postgres didn't, which the copy writes as the
// server's writer would: computed from another column of the row.
export const DERIVED: Record<string, { from: string; value: (from: string) => string }> = {
  "mails.thread_subject_key": { from: "subject", value: threadSubjectKey },
};
const derivedOf = (table: string, column: string) => DERIVED[`${table}.${column}`];

// The columns of `table` read from Postgres: all the target has but the
// derived ones.
export function sourceColumns(table: Table): Column[] {
  return table.columns.filter((c) => !derivedOf(table.name, c.name));
}

// A row of `table` as the copy writes it, in the order of its columns, from
// the row Postgres gave.
export function rowValues(table: Table, raw: SourceRow): (Value | JsonText)[] {
  return table.columns.map((c) => {
    const derived = derivedOf(table.name, c.name);
    return derived ? derived.value(String(raw[derived.from] ?? "")) : targetValue(c, raw[c.name]);
  });
}

// ---------------------------------------------------------------------------
// Values fitted to the target's index keys, as the server fits them.
//
// The server's writer shortens a Message-ID or an address too long for an
// index key (src/server/src/postgres/repositories/mails/core.rs:
// fitted_to_index_keys, fit_message_id, fit_address), so the copy writes
// each mail as the server would have. A value that fits is unchanged; one
// that doesn't becomes the hex MD5 of its text, `~` and as much of its end as
// fits. Only the exact text of a value over about 1.8 KB is lost: the server
// fits its lookups the same way.

// The most bytes of text a Message-ID or an address may put in a key.
const INDEX_KEY_TEXT_BYTES = 1800;
// The characters message_id and in_reply_to hold (VARCHAR(512)).
const MESSAGE_ID_CHARS = 512;

// What each fitted column holds: a Message-ID, a JSON list of them, or a
// JSON list of addresses ({ address, name }).
export const FITTED: Record<string, Record<string, "id" | "ids" | "addresses">> = {
  mails: {
    message_id: "id",
    in_reply_to: "id",
    reference_ids: "ids",
    from_address: "addresses",
    to_address: "addresses",
    cc_address: "addresses",
    bcc_address: "addresses",
    envelope_to: "addresses",
  },
};

// The hex MD5 of `text`, `~`, and as much of its end, in whole characters,
// as fits beside them in `maxBytes` and `maxChars`.
function digestAndTail(text: string, maxBytes: number, maxChars: number): string {
  const digest = createHash("md5").update(text, "utf8").digest("hex");
  const roomBytes = maxBytes - digest.length - 1;
  const roomChars = maxChars - digest.length - 1;
  const chars = Array.from(text);
  let start = chars.length;
  let bytes = 0;
  while (start > 0 && chars.length - start < roomChars) {
    const size = Buffer.byteLength(chars[start - 1]!);
    if (bytes + size > roomBytes) break;
    bytes += size;
    start--;
  }
  return `${digest}~${chars.slice(start).join("")}`;
}

// A Message-ID as the server stores it: unchanged when the text inside its
// angle brackets is at most 1,798 bytes, else that text fitted (at most
// 1,798 bytes and 510 characters), the brackets kept.
export function fitMessageId(id: string): string {
  const open = id.startsWith("<") ? "<" : "";
  const rest = id.slice(open.length);
  const close = rest.endsWith(">") ? ">" : "";
  const inner = rest.slice(0, rest.length - close.length);
  if (Buffer.byteLength(inner) <= INDEX_KEY_TEXT_BYTES - 2) return id;
  return `${open}${digestAndTail(inner, INDEX_KEY_TEXT_BYTES - 2, MESSAGE_ID_CHARS - 2)}${close}`;
}

// An address as the server stores it: unchanged when it is at most 1,800
// bytes, else fitted to them. The tail keeps the domain.
export function fitAddress(address: string): string {
  if (Buffer.byteLength(address) <= INDEX_KEY_TEXT_BYTES) return address;
  return digestAndTail(address, INDEX_KEY_TEXT_BYTES, Infinity);
}

// A string of more than `bytes` bytes has more than a third as many UTF-16
// units, and its JSON text at least as many: a cheap test before a closer one.
const mayExceed = (text: string, bytes: number) => text.length * 3 > bytes;

// JSON parsed with each number kept as its text, so that a document written
// again keeps its digits (JSON.rawJSON, ES2025).
const rawJson = (JSON as unknown as { rawJSON(text: string): unknown }).rawJSON;
const parseKeepingNumbers = (text: string): unknown =>
  JSON.parse(text, (_key, value, context?: { source?: string }) => (typeof value === "number" && context?.source !== undefined ? rawJson(context.source) : value));

// A JSON list with `fit` applied to some of its entries, as JSON text, or
// null when nothing changed (and when the document isn't a list).
function fitList(json: JsonText, fit: (entry: unknown) => unknown): JsonText | null {
  if (!mayExceed(json.text, INDEX_KEY_TEXT_BYTES - 2)) return null;
  const doc = parseKeepingNumbers(json.text);
  if (!Array.isArray(doc)) return null;
  let changed = false;
  const fitted = doc.map((entry) => {
    const after = fit(entry);
    changed ||= after !== entry;
    return after;
  });
  return changed ? new JsonText(JSON.stringify(fitted)) : null;
}

const isObject = (v: unknown): v is Record<string, unknown> => typeof v === "object" && v !== null && !Array.isArray(v);

// Fits a row of `table`, given as values in the order of `names`, in place;
// the columns that changed.
export function fitRow(table: string, names: string[], values: (Value | JsonText)[]): string[] {
  const columns = FITTED[table];
  if (!columns) return [];
  const changed: string[] = [];
  names.forEach((name, i) => {
    const kind = columns[name];
    const value = values[i];
    if (!kind || value === null || value === undefined) return;
    let after: Value | JsonText | null = null;
    if (kind === "id" && typeof value === "string") {
      // As the server: past 512 characters it is left for the target to refuse.
      if (mayExceed(value, INDEX_KEY_TEXT_BYTES - 2) && Array.from(value).length <= MESSAGE_ID_CHARS) {
        const fitted = fitMessageId(value);
        if (fitted !== value) after = fitted;
      }
    } else if (kind === "ids" && value instanceof JsonText) {
      after = fitList(value, (entry) => (typeof entry === "string" ? fitMessageId(entry) : entry));
    } else if (kind === "addresses" && value instanceof JsonText) {
      after = fitList(value, (entry) => {
        if (!isObject(entry) || typeof entry.address !== "string") return entry;
        const address = fitAddress(entry.address);
        return address === entry.address ? entry : { ...entry, address };
      });
    }
    if (after !== null) {
      values[i] = after;
      changed.push(name);
    }
  });
  return changed;
}

// The SQL that says whether the server fits a value of a column: the text
// inside a Message-ID's brackets over 1,798 bytes, an address over 1,800.
function idOver(sql: string): string {
  const open = `(CASE WHEN left(${sql}, 1) = '<' THEN 1 ELSE 0 END)`;
  const close = `(CASE WHEN char_length(${sql}) > ${open} AND right(${sql}, 1) = '>' THEN 1 ELSE 0 END)`;
  return `octet_length(${sql}) - ${open} - ${close} > ${INDEX_KEY_TEXT_BYTES - 2}`;
}
function fitSql(column: string, kind: "id" | "ids" | "addresses"): string {
  const c = ident(column);
  const elements = `jsonb_array_elements(CASE jsonb_typeof(${c}::jsonb) WHEN 'array' THEN ${c}::jsonb END) AS e`;
  switch (kind) {
    case "id":
      return `(${c} IS NOT NULL AND char_length(${c}) <= ${MESSAGE_ID_CHARS} AND ${idOver(c)})`;
    case "ids":
      return `EXISTS (SELECT 1 FROM ${elements} WHERE jsonb_typeof(e) = 'string' AND ${idOver(`(e #>> '{}')`)})`;
    case "addresses":
      return `EXISTS (SELECT 1 FROM ${elements} WHERE jsonb_typeof(e -> 'address') = 'string' AND octet_length(e ->> 'address') > ${INDEX_KEY_TEXT_BYTES})`;
  }
}

export interface FittedRow {
  table: string;
  key: string[];
  columns: string[];
}

// The rows the copy fits, and which of their columns: one statement per
// table that has fitted columns, reading those columns and the key.
export async function fittedRows(source: Source, tables: Table[]): Promise<FittedRow[]> {
  const found: FittedRow[] = [];
  for (const table of tables) {
    const columns = Object.entries(FITTED[table.name] ?? {}).filter(([c]) => table.columns.some((t) => t.name === c));
    if (!columns.length) continue;
    const key = table.primaryKey.map((k, i) => `${ident(k)}::text AS "key ${i}"`);
    const tests = columns.map(([c, kind], i) => `${fitSql(c, kind)} AS "fit ${i}"`);
    const rows = await source.query(
      `SELECT * FROM (SELECT ${[...key, ...tests].join(", ")} FROM ${ident(table.name)}) AS fitted WHERE ${columns.map((_, i) => `"fit ${i}"`).join(" OR ")} ORDER BY ${key.map((_, i) => `"key ${i}"`).join(", ")}`,
    );
    for (const row of rows) {
      found.push({ table: table.name, key: table.primaryKey.map((_, k) => String(row[`key ${k}`])), columns: columns.filter((_, i) => row[`fit ${i}`] === true).map(([c]) => c) });
    }
  }
  return found;
}

// ---------------------------------------------------------------------------
// Index keys too long for the target.
//
// A key is its values one after another, each a tag byte and the value: a
// uuid 17 bytes, an int or a timestamp 9, a bool 2, NULL 1, a text its UTF-8
// bytes and 3 (a zero byte in it, which Postgres text can't hold, would take
// 2). An index entry is followed by the row's primary key; an `each` index has
// an entry per item of its list. (database/engine/src/keys.rs and write.rs.)

const FIXED: Partial<Record<Type["kind"], number>> = { bool: 2, int: 9, float: 9, uuid: 17, timestamp: 9, date: 5 };

// The SQL that sizes one part of a key, for a row of `table` in Postgres as
// the copy writes it, and the most it can be when no value lengthens it. A
// fitted value counts as at most the 1,800 bytes the fit leaves: past them
// it is shorter, but never past the limit.
function partSize(table: Table, key: ast.IndexKeySpec): { sql: string; most?: number } {
  const textSize = (sql: string) => ({ sql: `CASE WHEN ${sql} IS NULL THEN 1 ELSE octet_length(${sql}) + 3 END` });
  const { expr } = key;
  if (key.each) return { sql: `(SELECT max(size) + 3 FROM (${itemSizes(table, expr)}) AS items (size))` };
  if (expr.kind === "column") {
    const column = table.columns.find((c) => c.name === expr.name);
    if (!column) throw new Error(`no column ${expr.name}`);
    // A derived column holds a hex MD5, 32 characters.
    if (derivedOf(table.name, column.name)) return { sql: "35", most: 35 };
    const fixed = FIXED[column.type.kind];
    if (fixed !== undefined) return { sql: column.nullable ? `CASE WHEN ${ident(column.name)} IS NULL THEN 1 ELSE ${fixed} END` : String(fixed), most: fixed };
    if (column.type.kind === "text") {
      const c = ident(column.name);
      if (FITTED[table.name]?.[column.name] === "id") {
        return { sql: `CASE WHEN ${c} IS NULL THEN 1 WHEN char_length(${c}) <= ${MESSAGE_ID_CHARS} THEN least(octet_length(${c}), ${INDEX_KEY_TEXT_BYTES}) + 3 ELSE octet_length(${c}) + 3 END` };
      }
      return textSize(c);
    }
  }
  // An expression's value is keyed as what it gives: lower(name) a text.
  if (expr.kind === "call" && (expr.func === "lower" || expr.func === "upper") && expr.args[0]?.kind === "column") {
    return textSize(`${expr.func}(${ident(expr.args[0].name)})`);
  }
  throw new Error(`no size for the key ${JSON.stringify(expr)}`);
}

// The SQL that lists the sizes in bytes of the items of an `each` key's list,
// as the copy writes them.
function itemSizes(table: Table, expr: ast.ExprNode): string {
  const elements = (c: ast.ExprNode) => {
    if (c.kind !== "column") throw new Error(`no items for ${JSON.stringify(c)}`);
    const j = `${ident(c.name)}::jsonb`;
    return `jsonb_array_elements(CASE jsonb_typeof(${j}) WHEN 'array' THEN ${j} END) AS e`;
  };
  const fitted = (c: ast.ExprNode | undefined) => (c?.kind === "column" ? FITTED[table.name]?.[c.name] : undefined);
  // A string the fit shortens counts as at most what it leaves.
  const size = (text: string, isString: string, fits: boolean) =>
    fits ? `CASE WHEN ${isString} THEN least(octet_length(${text}), ${INDEX_KEY_TEXT_BYTES}) ELSE octet_length(${text}) END` : `octet_length(${text})`;
  if (expr.kind === "call" && expr.func === "list_concat") return expr.args.map((a) => `(${itemSizes(table, a)})`).join(" UNION ALL ");
  // json_pluck: the field of each object that has it and isn't null.
  if (expr.kind === "call" && expr.func === "json_pluck" && expr.args[1]?.kind === "value" && expr.args[1].value.kind === "text") {
    const field = expr.args[1].value.value;
    const fits = fitted(expr.args[0]) === "addresses" && field === "address";
    return `SELECT ${size(`(e ->> ${literal(field)})`, `jsonb_typeof(e -> ${literal(field)}) = 'string'`, fits)} FROM ${elements(expr.args[0]!)} WHERE jsonb_typeof(e) = 'object'`;
  }
  // json_texts: each item, a string as its text.
  if (expr.kind === "call" && expr.func === "json_texts") {
    return `SELECT ${size(`(e #>> '{}')`, `jsonb_typeof(e) = 'string'`, fitted(expr.args[0]) === "ids")} FROM ${elements(expr.args[0]!)}`;
  }
  throw new Error(`no items for ${JSON.stringify(expr)}`);
}

export interface KeyCheck {
  // The index, or the table's own name for its primary key.
  name: string;
  // SQL giving the size of a row's longest key in it, NULL when it has none.
  size: string;
  limit: number;
}

// The keys of `table` whose size depends on the row, each as SQL that sizes it.
export function keyChecks(table: Table): KeyCheck[] {
  const pk = table.primaryKey.map((name) => ({ expr: { kind: "column", table: null, name } as ast.ExprNode, desc: false, each: false }));
  const checks: KeyCheck[] = [];
  const add = (name: string, keys: ast.IndexKeySpec[], limit: number) => {
    try {
      const parts = keys.map((k) => partSize(table, k));
      // A key of fixed-size values only fits, or the target wouldn't have made it.
      if (parts.every((p) => p.most !== undefined)) return;
      checks.push({ name, size: parts.map((p) => p.sql).join(" + "), limit });
    } catch (e) {
      throw new Error(`can't tell how long the keys of ${table.name}'s ${name} are: ${e instanceof Error ? e.message : String(e)}`);
    }
  };
  add(`${table.name}_pkey`, pk, MAX_KEY);
  for (const index of table.indexes) {
    if (index.index.kind === "ordered") add(index.name, [...index.keys, ...pk], MAX_KEY);
    else {
      add(index.name, index.keys, MAX_LEAD);
      add(index.name, pk, MAX_KEY - 2);
    }
  }
  return checks;
}

export interface LongKey {
  table: string;
  // The row's primary key, each value as text.
  key: string[];
  index: string;
  bytes: number;
  limit: number;
}

// The rows of every table with a key longer than the target allows: one
// statement per table, reading the indexed columns and nothing else.
export async function longKeys(source: Source, tables: Table[]): Promise<LongKey[]> {
  const found: LongKey[] = [];
  for (const table of tables) {
    const checks = keyChecks(table);
    if (!checks.length) continue;
    const key = table.primaryKey.map((k, i) => `${ident(k)}::text AS "key ${i}"`);
    const sizes = checks.map((c, i) => `${c.size} AS "size ${i}"`);
    const rows = await source.query(
      `SELECT * FROM (SELECT ${[...key, ...sizes].join(", ")} FROM ${ident(table.name)}) AS sized WHERE ${checks.map((c, i) => `"size ${i}" > ${c.limit}`).join(" OR ")} ORDER BY ${key.map((_, i) => `"key ${i}"`).join(", ")}`,
    );
    for (const row of rows) {
      checks.forEach((c, i) => {
        const bytes = Number(row[`size ${i}`]);
        if (bytes > c.limit) found.push({ table: table.name, key: table.primaryKey.map((_, k) => String(row[`key ${k}`])), index: c.name, bytes, limit: c.limit });
      });
    }
  }
  return found;
}

// A row by its primary key, for a message: `mails mail_id=…`.
export function rowName(table: Table, key: unknown[]): string {
  const show = (v: unknown) => {
    const text = String(v);
    return text.length > 80 ? `${JSON.stringify(text.slice(0, 40))}… (${Buffer.byteLength(text)} bytes)` : JSON.stringify(text);
  };
  return `${table.name} ${table.primaryKey.map((k, i) => `${k}=${show(key[i])}`).join(" ")}`;
}

// ---------------------------------------------------------------------------
// The copy.

type Row = (Value | JsonText)[];

// A value as a statement carries it: JSON as the text Postgres gave.
const toArg = (v: Value | JsonText) => (v instanceof JsonText ? new Expr({ kind: "value", value: { kind: "json", text: v.text } }) : v);

// Errors that are about the rows sent, not the connection or the server:
// each row is then sent alone, to find the one.
const REFUSALS = new Set<number>([
  ErrorCode.UniqueViolation,
  ErrorCode.ForeignKeyViolation,
  ErrorCode.NotNullViolation,
  ErrorCode.CheckViolation,
  ErrorCode.TypeMismatch,
  ErrorCode.InvalidRequest,
  ErrorCode.KeyTooLong,
  ErrorCode.Timeout,
  ErrorCode.Arithmetic,
  ErrorCode.OutOfRange,
]);
const refusal = (e: unknown): e is DbError => e instanceof DbError && REFUSALS.has(e.code);

// Writes rows the target doesn't have yet; the number it wrote.
async function insertRows(target: Db, table: Table, names: string[], rows: Row[]): Promise<number> {
  const insert = (batch: Row[]) => {
    let statement = Insert.into(table.name).columns(names);
    for (const row of batch) statement = statement.values(row.map(toArg));
    return statement.onConflictDoNothing();
  };
  try {
    return (await target.insert(insert(rows))).affected;
  } catch (e) {
    if (!refusal(e)) throw e;
  }
  // One of the rows, or the batch as a whole: each alone says which.
  let inserted = 0;
  for (const row of rows) {
    try {
      inserted += (await target.insert(insert([row]))).affected;
    } catch (e) {
      if (!refusal(e)) throw e;
      const key = table.primaryKey.map((k) => row[names.indexOf(k)]);
      throw new Refused(`the target refused ${rowName(table, key)}: ${e.codeName}: ${e.message}`);
    }
  }
  return inserted;
}

// Runs writes as long as the bytes they carry together stay within
// `budget`, and no more than `most` at once; one larger than the budget runs
// alone. `write` starts one once there is room for it. The first to fail
// stops the copy: `write` and `done` throw its error, once `settled` has let
// the others finish.
export function writers(budget: number, most = WRITERS) {
  const running = new Set<Promise<void>>();
  let carried = 0;
  let failed: { error: unknown } | undefined;
  const settled = () => Promise.all(running).then(() => {});
  const check = () => {
    if (failed) throw failed.error;
  };
  return {
    async write(bytes: number, work: () => Promise<void>): Promise<void> {
      check();
      while (running.size && (running.size >= most || carried + bytes > budget)) await Promise.race(running);
      check();
      carried += bytes;
      const p: Promise<void> = work().then(
        () => {
          running.delete(p);
          carried -= bytes;
        },
        (error: unknown) => {
          running.delete(p);
          carried -= bytes;
          failed ??= { error };
        },
      );
      running.add(p);
    },
    async done(): Promise<void> {
      await settled();
      check();
    },
    settled,
  };
}

async function copyTable(source: Source, target: Db, table: Table, io: Output): Promise<{ read: number; inserted: number; fitted: number; digest: Digest }> {
  const names = table.columns.map((c) => c.name);
  const deferred = selfReferences(table);
  const later: { key: Value[]; values: Value[] }[] = [];
  const digest = new Digest();
  const order = `FROM ${ident(table.name)} ORDER BY ${table.primaryKey.map(ident).join(", ")}`;
  const select = `SELECT ${sourceColumns(table).map((c) => sourceExpression(table.name, c)).join(", ")} ${order}`;
  // The rows' sizes, read ahead in the same order: each page holds as many
  // rows as READ_BYTES does.
  const sizes = source.pages(`SELECT ${sourceSize(table)} AS row_bytes ${order}`, () => SIZES)[Symbol.asyncIterator]();
  let planned: number[] = [];
  let next = 0;
  const size = async () => {
    if (next === planned.length) {
      const known = await sizes.next();
      planned = known.done ? [] : runs(known.value.map((r) => Number(r.row_bytes)), READ_BYTES, PAGE);
      next = 0;
    }
    // Past the last row: one more, which isn't there.
    return planned[next++] ?? 1;
  };
  let read = 0;
  let inserted = 0;
  let fitted = 0;
  const writes = writers(WRITE_BYTES);
  try {
    for await (const page of source.pages(select, size)) {
      const rows = page.map((raw) => {
        const values = rowValues(table, raw);
        // Digested as written, so a fitted row still checks.
        if (fitRow(table.name, names, values).length) fitted++;
        digest.add(values);
        if (deferred.some((c) => values[names.indexOf(c)] !== null)) {
          later.push({ key: table.primaryKey.map((k) => values[names.indexOf(k)] as Value), values: deferred.map((c) => values[names.indexOf(c)] as Value) });
          for (const c of deferred) values[names.indexOf(c)] = null;
        }
        return { values, bytes: bytesOf(values) };
      });
      for (const batch of batches(rows, (r) => r.bytes)) {
        await writes.write(batch.reduce((n, r) => n + r.bytes, 0), async () => {
          // Counted once written: `inserted += await …` would add to the
          // count as it was before the other writes.
          const n = await insertRows(target, table, names, batch.map((r) => r.values));
          inserted += n;
        });
      }
      if (Math.floor((read + page.length) / PAGE) > Math.floor(read / PAGE)) io.out(`  ${table.name}: ${read + page.length} rows read`);
      read += page.length;
    }
    await writes.done();
  } finally {
    await writes.settled();
    // Its cursor closed; after a failure, that failure is what is reported.
    await sizes.return?.().catch(() => {});
  }
  for (const { key, values } of later) {
    let update = Update.table(table.name).key(key);
    deferred.forEach((c, i) => (update = update.set(c, values[i]!)));
    await target.update(update);
  }
  return { read, inserted, fitted, digest };
}

// Text as the target holds it. The client drops a leading U+FEFF from the
// text it reads (its decoder doesn't set ignoreBOM), and a mail's body or
// subject may start with one, which the copy writes; so the check reads text
// columns as their bytes and decodes them here, keeping it.
const utf8 = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });

// The target's rows of `table`, digested as copyTable digests the source's,
// read a page at a time in key order: the rows' sizes first, SIZES at a
// time, then the pages they make. JSON is read as its text, as Postgres's
// is: the client would parse it into JavaScript's numbers, and lose digits
// past 2^53. (JSON's text never starts with a U+FEFF: a string's is inside
// its quotes.)
async function targetDigest(target: Db, table: Table): Promise<Digest> {
  const digest = new Digest();
  const columns = table.columns;
  const names = columns.map((c) => c.name);
  const kinds = columns.map((c) => c.type.kind);
  const read = (c: Column, i: number) => (kinds[i] === "text" ? col(c.name).cast(Type.Bytes) : kinds[i] === "json" ? col(c.name).cast(Type.Text) : col(c.name));
  const all = columns.reduce((q, c, i) => q.select(c.name, read(c, i)), Query.table(table.name));
  const sized = Query.table(table.name).select("row_bytes", targetSize(table));
  let after: Value[] | null = null;
  const past = (query: Query) => (after ? query.range(KeyRange.of(Bound.excluded(after), Bound.Unbounded)) : query);
  for (;;) {
    const sizes = (await target.query(past(sized.limit(SIZES)))).column().map(Number);
    for (const n of runs(sizes, READ_BYTES, PAGE)) {
      const rows = await target.query(past(all.limit(n)));
      let values: (Value | JsonText)[] = [];
      for (const row of rows) {
        values = row.values.map((v, i) => (kinds[i] === "text" && v instanceof Uint8Array ? utf8.decode(v) : kinds[i] === "json" && typeof v === "string" ? new JsonText(v) : v)) as (Value | JsonText)[];
        digest.add(values);
      }
      if (rows.length < n) return digest;
      after = table.primaryKey.map((k) => values[names.indexOf(k)] as Value);
    }
    if (sizes.length < SIZES) return digest;
  }
}

export interface Check {
  table: string;
  source: number;
  target: number;
  same: boolean;
}

// Copies every table, then checks each. True when every table matches.
export async function migrateFromPostgres(source: Source, target: Db, io: Output): Promise<{ ok: boolean; checks: Check[] }> {
  const described = await target.describe();
  if (!described.length) throw new Error("the target has no tables: run `mail-server migrate` on it first");
  const tables = copyOrder(described);
  const problems = await compareSchemas(source, tables);
  if (problems.length) throw new Error(`the schemas differ, so nothing was copied:\n  - ${problems.join("\n  - ")}`);
  const named = (name: string, key: string[]) => rowName(tables.find((t) => t.name === name)!, key);
  const long = await longKeys(source, tables);
  if (long.length) {
    const lines = long.map((k) => `${named(k.table, k.key)}: a key of ${k.bytes} bytes in ${k.index}, which takes ${k.limit}`);
    throw new Refused(`${lines.length} keys are longer than hoie-database takes, so nothing was copied:\n  - ${lines.join("\n  - ")}`);
  }
  const fitted = await fittedRows(source, tables);
  if (fitted.length) {
    io.out(`${fitted.length} rows are fitted to hoie-database's index keys, as the server fits them:`);
    for (const row of fitted) io.out(`  - ${named(row.table, row.key)}: ${row.columns.join(", ")}`);
  }

  const digests = new Map<string, Digest>();
  for (const table of tables) {
    const copied = await copyTable(source, target, table, io);
    digests.set(table.name, copied.digest);
    io.out(`copied ${table.name}: ${copied.read} rows read, ${copied.inserted} written${copied.fitted ? `, ${copied.fitted} fitted` : ""}`);
  }

  const checks: Check[] = [];
  for (const table of tables) {
    const from = digests.get(table.name)!;
    const to = await targetDigest(target, table);
    const check = { table: table.name, source: from.count, target: to.count, same: from.count === to.count && from.value === to.value };
    checks.push(check);
    const line = `check ${table.name}: ${check.source} rows in Postgres, ${check.target} in hoie-database, ${check.same ? "the same" : "DIFFERENT"}`;
    if (check.same) io.out(line);
    else io.err(line);
  }
  return { ok: checks.every((c) => c.same), checks };
}

// A Source over one Postgres connection, inside a transaction the caller
// has begun: each statement's rows come through a cursor of their own.
export function postgresSource(pg: SQL): Source {
  let cursors = 0;
  return {
    query: async (sql) => (await pg.unsafe(sql)) as SourceRow[],
    async *pages(sql, size) {
      const name = `copy_${++cursors}`;
      await pg.unsafe(`DECLARE ${name} NO SCROLL CURSOR FOR ${sql}`);
      try {
        for (;;) {
          const n = await size();
          const rows = (await pg.unsafe(`FETCH FORWARD ${n} FROM ${name}`)) as SourceRow[];
          if (rows.length) yield [...rows];
          if (rows.length < n) return;
        }
      } finally {
        // After a failure, that failure is what is reported, not CLOSE's in
        // the transaction it aborted or on the connection it lost; a cursor
        // left open closes with the transaction.
        await pg.unsafe(`CLOSE ${name}`).catch(() => {});
      }
    },
  };
}

async function main(): Promise<number> {
  const sourceUrl = process.env.SOURCE_POSTGRES_URL;
  const targetUrl = process.env.TARGET_DATABASE_URL;
  if (!sourceUrl || !targetUrl) {
    console.error("SOURCE_POSTGRES_URL and TARGET_DATABASE_URL must both be set");
    return 2;
  }
  const io: Output = { out: (l) => console.log(l), err: (l) => console.error(l) };
  let pg: SQL | undefined;
  let target: Client | undefined;
  try {
    // A malformed URL throws here, and is reported like any other failure.
    pg = new SQL(sourceUrl, { max: 1 });
    target = Client.lazy(targetUrl);
    // One transaction, so every table is read as of the same moment, and
    // the cursors live in it.
    await pg.unsafe("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
    const { ok, checks } = await migrateFromPostgres(postgresSource(pg), target, io);
    if (!ok) {
      console.error(`${checks.filter((c) => !c.same).length} of ${checks.length} tables differ`);
      return 1;
    }
    console.log(`every table copied and the same: ${checks.length} tables, ${checks.reduce((n, c) => n + c.target, 0)} rows`);
    return 0;
  } catch (e) {
    console.error(e instanceof Error ? e.message : String(e));
    return e instanceof Refused ? 1 : 2;
  } finally {
    // Both closed, and what happened is what is reported: a failure to close
    // changes neither.
    try {
      target?.close();
    } catch {}
    await pg?.close().catch(() => {});
  }
}

if (import.meta.main) process.exit(await main());
