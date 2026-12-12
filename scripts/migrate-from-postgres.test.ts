// The copy the cutover runs once (scripts/migrate-from-postgres.ts).
//
// The pure parts are tested here on their own, the index-key fit against
// vectors the server's own functions computed. The copy itself runs against
// a Postgres made from scripts/postgres-schema.sql (TEST_POSTGRES_URL, a URL
// whose user may create databases) and a hoie-database (TEST_DATABASE_URL,
// the administrator's URL), whose schema the server binary makes
// (`mail-server migrate`; MAIL_SERVER_BIN, default
// src/server/target/debug/mail-server). Without both URLs those tests are
// skipped.

import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import {
  Client,
  col,
  ColumnDef,
  Delete,
  Expr,
  IndexDef,
  Insert,
  KeyRange,
  Query,
  TableDef,
  Timestamp,
  Type,
  Update,
  Uuid,
  type ast,
  type Db,
  type Value,
  when,
} from "@hoie/database-client";
import { SQL } from "bun";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import {
  batches,
  BATCH_BYTES,
  bytesOf,
  Changes,
  copyOrder,
  DERIVED,
  Digest,
  exactNumber,
  fitAddress,
  fitMessageId,
  fitRow,
  type ForeignKey,
  JsonText,
  keyChecks,
  keyFilter,
  keyId,
  keyLiteral,
  keyValues,
  migrateFromPostgres,
  missingForeignKeys,
  normalizeSubject,
  parseArgs,
  parseState,
  postgresSource,
  READ_BYTES,
  readState,
  Refused,
  rowName,
  rowValues,
  runs,
  schemaFingerprint,
  selfReferences,
  sourceColumns,
  sourceExpression,
  sourceSize,
  syncFromPostgres,
  targetValue,
  threadSubjectKey,
  upsert,
  USAGE,
  type Output,
  type Source,
  type SourceRow,
  WRITE_BYTES,
  WRITERS,
  writers,
  writeState,
} from "./migrate-from-postgres";

const ROOT = path.resolve(import.meta.dir, "..");
const SCRIPT = path.join(ROOT, "scripts", "migrate-from-postgres.ts");

type Table = ast.TableSpec;
type Column = ast.ColumnSpec;

const column = (name: string, type: ast.Type, nullable = true): Column => ({ name, type, nullable, default: null, autoIncrement: false });

const quiet = (): Output & { lines: string[]; errors: string[] } => {
  const lines: string[] = [];
  const errors: string[] = [];
  return { lines, errors, out: (l) => lines.push(l), err: (l) => errors.push(l) };
};

// ---------------------------------------------------------------------------
// Tables shaped like mail's, small, with each kind of key the copy sizes.
// The server's own schema is tested against both databases, below.

const uuidColumn = (name: string) => new ColumnDef(name, Type.Uuid);
const textColumn = (name: string, nullable = false) => (nullable ? new ColumnDef(name, Type.Text).nullable() : new ColumnDef(name, Type.Text));
const jsonColumn = (name: string) => new ColumnDef(name, Type.Json).nullable();

const SMALL = {
  users: new TableDef("users")
    .column(uuidColumn("user_id"))
    .column(textColumn("username"))
    .column(textColumn("email", true))
    .column(new ColumnDef("updated", Type.Timestamp).nullable())
    .primaryKey(["user_id"])
    .unique("users_username_key", ["username"])
    .index(new IndexDef("users_email_lower").onExpr(col("email").lower()))
    .index(new IndexDef("users_updated").on(["updated"])).spec,
  mailboxes: new TableDef("mailboxes")
    .column(uuidColumn("mailbox_id"))
    .column(uuidColumn("user_id"))
    .column(new ColumnDef("parent_id", Type.Uuid).nullable())
    .primaryKey(["mailbox_id"])
    .foreignKey(["user_id"], "users", "cascade")
    .foreignKey(["parent_id"], "mailboxes", "cascade").spec,
  mails: new TableDef("mails")
    .column(uuidColumn("mail_id"))
    .column(uuidColumn("user_id"))
    .column(textColumn("message_id"))
    .column(textColumn("in_reply_to", true))
    .column(new ColumnDef("date", Type.Timestamp))
    .column(jsonColumn("from_address"))
    .column(jsonColumn("to_address"))
    .column(jsonColumn("cc_address"))
    .column(jsonColumn("reference_ids"))
    .column(textColumn("thread_subject_key"))
    .primaryKey(["mail_id"])
    .foreignKey(["user_id"], "users", "cascade")
    .unique("mails_user_message_unique", ["user_id", "message_id"])
    .index(new IndexDef("mails_user_in_reply_to").on(["user_id", "in_reply_to"]))
    .index(new IndexDef("mails_sender").on(["user_id"]).onEach(col("from_address").jsonPluck("address")).onDesc("date").onDesc("mail_id"))
    .index(new IndexDef("mails_recipient").on(["user_id"]).onEach(col("to_address").jsonPluck("address").listConcat(col("cc_address").jsonPluck("name"))).onDesc("date").onDesc("mail_id"))
    .index(new IndexDef("mails_reference").on(["user_id"]).onEach(col("reference_ids").jsonTexts()))
    .index(new IndexDef("mails_thread_subject").on(["user_id", "thread_subject_key"]).onDesc("date")).spec,
  mail_mailbox_uid: new TableDef("mail_mailbox_uid")
    .column(uuidColumn("user_id"))
    .column(textColumn("mailbox"))
    .column(uuidColumn("mail_id"))
    .column(new ColumnDef("uid", Type.Int))
    .primaryKey(["user_id", "mailbox", "mail_id"])
    .unique("mail_mailbox_uid_user_id_mailbox_uid_key", ["user_id", "mailbox", "uid"])
    .foreignKey(["mail_id"], "mails", "cascade").spec,
};

// ---------------------------------------------------------------------------
// The index-key fit, against what the server's functions give
// (src/server/src/postgres/repositories/mails/core.rs: fit_message_id,
// fit_address, fitted_to_index_keys), computed by a scratch crate that calls
// them. An input is its units repeated; the output is "=" when the server
// leaves it unchanged, else the sha256 of the server's output, with its
// length in bytes.

type Parts = [string, number][];
const expand = (parts: Parts | string): string => (typeof parts === "string" ? parts : parts.map(([unit, n]) => unit.repeat(n)).join(""));
const sha256 = (text: string) => createHash("sha256").update(text).digest("hex");

const FIT_MESSAGE_ID: [string, Parts | string, string, number][] = [
  ["bare ASCII at the limit", [["a",1798]], "=", 1798],
  ["bare ASCII one byte over", [["a",1799]], "5df396660cf2221b37ffe445e26d81b938afbfff00107f30cad92c4bff889805", 510],
  ["bracketed ASCII at the limit", [["<",1],["a",1798],[">",1]], "=", 1800],
  ["bracketed ASCII one byte over", [["<",1],["a",1799],[">",1]], "c8621ec711fed409a1ebfe411d371d30bf091d175308574b79de4630834cf53d", 512],
  ["an opening bracket only, over", [["<",1],["a",1799]], "90fd9ca3887d3835b7c475d0957e08739d7b87543d4fbb28077ab8dccab2d429", 511],
  ["a closing bracket only, over", [["b",1799],[">",1]], "f27a72c22126580032c714a31ab82eaf91b4b1a806d06ed332eb3b9212827fe9", 511],
  ["doubled brackets, over", [["<",2],["c",1799],[">",2]], "9c6224dc2a853ab89c4ebc835e3229817ce05b2f5cb3962b7cb1eb0042a7016b", 512],
  ["two-byte at the limit", [["é",899]], "=", 1798],
  ["two-byte one byte over", [["é",899],["x",1]], "3ee9ef6c00ae22c8b7e238a9c499461c2bd35d12cc26f060a535424d2f740ae7", 986],
  ["bracketed two-byte over", [["<",1],["é",900],[">",1]], "fee1d3d77013fd61366f69eb11398269f789ec97f4bc4e94a4d62bf189f2ed46", 989],
  ["four-byte at the limit", [["😀",449],["ab",1]], "=", 1798],
  ["four-byte one byte over", [["😀",449],["abc",1]], "86e58c698607a2866344feb346f8177450785979a721685d6ce11d7035d458e6", 1796],
  ["bracketed four-byte, its tail cut by bytes", [["<",1],["😀",500],[">",1]], "7d6b7d56a99e65da388c45ed49ea5961bb6f9ee0c71df7f0d6f898a0cb5cc6f5", 1799],
  ["mixed widths, a cut at a character's edge", [["a",1],["😀",300],["€",200],["é",100],["a😀",3]], "796585c33ec7ce207a35318218f51c4440d8d83993b080a1fc47947e6473cad1", 1532],
  ["a long Gmail-style id", [["<CA+",1],["x7Kq",500],["@mail.gmail.com>",1]], "d22edf933e404811743575ce135ba0ce7f34059116eb2faa18613d3c8afba17f", 512],
  ["empty", "", "=", 0],
  ["brackets only", "<>", "=", 2],
  ["a lone opening bracket", "<", "=", 1],
];

const FIT_ADDRESS: [string, Parts | string, string, number][] = [
  ["ASCII at the limit", [["a",1788],["@example.com",1]], "=", 1800],
  ["ASCII one byte over", [["a",1789],["@example.com",1]], "f5688088875ca343c7ee77363f079916cb9090baaadd8e18822f8f2d4d6636d9", 1800],
  ["two-byte at the limit", [["é",894],["@example.com",1]], "=", 1800],
  ["two-byte one byte over", [["é",894],["x@example.com",1]], "9f4684bfe63adfe8c2031a9ceb6b496e4fc3b4faef28dafee9f35a9d01d9d75e", 1800],
  ["three-byte over, its tail cut by bytes", [["€",700],["@exämple.de",1]], "5ccac7d8d8e3c806c1d3bd23b732ed024e3d5b679d771fdfb8acf52c6ee1f830", 1800],
  ["four-byte over", [["😀",450],["@example.com",1]], "ddb221efb26434cf9226dc242243fb08b4bc651550bd8acd9cf8f9a23e861eb1", 1797],
  ["a long local part, the domain kept", [["Ünïcode.",1],["z",2000],["@example.org",1]], "343b31e3257c96b9ce7e6f9195024c84618d0df706fe56f308102f0ba1861a0c", 1800],
];

// Rows through fitted_to_index_keys. In an input, {"$": parts} is a string
// of the parts; each output field is the sha256 of the server's value as
// JSON with its keys sorted.
const FIT_ROW: [string, Record<string, unknown>, Record<string, string>][] = [
  ["every fitted field, some over", {"message_id":{"$":[["<",1],["😀",450],["@x>",1]]},"in_reply_to":"<short@x>","reference_ids":["<a@x>",{"$":[["<",1],["r",2000],[">",1]]},"b@x",{"$":[["é",1000]]}],"from_address":[{"address":{"$":[["s",1900],["@x.org",1]]},"name":"S"}],"to_address":[{"address":"to@x.org","name":null},{"name":"no address"},["an","array"],{"address":5},{"address":{"$":[["t",1801]]},"name":"T","extra":{"n":[1,2]}},"a plain string"],"cc_address":{"address":{"$":[["c",2000]]}},"bcc_address":null,"reply_to_address":[{"address":{"$":[["r",2000]]}}],"envelope_to":[{"address":{"$":[["e",1801]]}},{"address":{"$":[["f",1800]]}}]}, {"message_id":"cc3c281c698abba9325e2d120eda2898752c1303d5a18f0f59da8479e53560fe","in_reply_to":"699865592f857829cf1fa3fb42625c90ea1889b8e9bf78fd471f9f2e2164ca21","reference_ids":"9d34e10ed2c17b5869bd0368b95ac2c83100a2e9280219f7deaea254f177f14b","from_address":"c603702992ffb615c8baec5eb6a4cbb3ea17f2d45dce02296a2dab28f973c4ed","to_address":"04d225886b9d7bac24c321155a061bbd31a7da25eee62476d1a9e0de173d3399","cc_address":"7e8a9e4f2a3c7d43d9b759c19858fb615340910aec28cea4c215b14815aca31d","bcc_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","reply_to_address":"8ce18a3d9080f29e89c6c29005d719edd3202f38cb6b44260da382e802dd427d","envelope_to":"4b48ab7a589e18e19e55df451a7f014171c11261e42e3263ace9522cbbdc0b5b"}],
  ["a message_id past 512 characters is left alone", {"message_id":{"$":[["é",900]]},"in_reply_to":{"$":[["<",1],["😀",460],[">",1]]},"reference_ids":null,"from_address":null,"to_address":[],"cc_address":null,"bcc_address":null,"reply_to_address":null,"envelope_to":null}, {"message_id":"9f058bdf151b4518defe0d178d6d0ad8713055df99dec5fb7775f6182519663c","in_reply_to":"ebfe5fc30a150e5c490eabd5fbcccac650eaa1e01299bbca1b0a8e7e539c1905","reference_ids":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","from_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","to_address":"4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945","cc_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","bcc_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","reply_to_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","envelope_to":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b"}],
  ["nothing to fit", {"message_id":"<m@x>","in_reply_to":null,"reference_ids":["<a@x>"],"from_address":[{"address":"a@x","name":"A"}],"to_address":[{"address":"b@x"}],"cc_address":null,"bcc_address":null,"reply_to_address":null,"envelope_to":["b@x"]}, {"message_id":"ef7262f12bf219b3040bb71105f3d6601f059a523324c5754aeb1585e1dad220","in_reply_to":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","reference_ids":"0ea6634ab68ca2f55d27e952f7d272fae9e8c65c370327234fd323ab615a0223","from_address":"3010a175583318f6a8c6c11b897c3a73362dfabd108beb622f1a052edf83f448","to_address":"da876f15e2da97b0b741bce570de32053770b59d6500f1aa278eada86b7a82e4","cc_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","bcc_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","reply_to_address":"74234e98afe7498fb5daf1f36ac2d78acc339464f950703b8c019892f982b90b","envelope_to":"efbdc1ad042a55f073e4e3a9fbe805408e63271a83603654a35d53a55c8ce61e"}],
];

// mails.thread_subject_key, against what the server gives
// (src/server/src/postgres/schema.rs: thread_subject_key, and
// normalize_subject in src/server/src/mails/threading.rs), computed by a
// scratch crate that calls them: the subject, as its units repeated when
// long; the key; and the normalized subject when it is short, else null. The
// same crate compared normalize_subject with the port over every code point,
// alone and among letters, markers and Greek sigmas.
const SUBJECT_KEY: [string, Parts | string, string, string | null][] = [
  ["re: lower", "re: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["re: upper", "RE: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["re: capitalized", "Re: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["re: no colon", "re Hello there", "a48dcc385ee01c2c3789fd2762ef8431", "re hello there"],
  ["re: full-width colon", "re：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["re: inside a word", "rex: Hello there", "e88d9d74f28d8cd200fa25ac35fc0556", "rex: hello there"],
  ["fwd: lower", "fwd: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fwd: upper", "FWD: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fwd: capitalized", "Fwd: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fwd: no colon", "fwd Hello there", "5574c8c2e206d41bc0020df4d7ed1fbc", "fwd hello there"],
  ["fwd: full-width colon", "fwd：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fwd: inside a word", "fwdx: Hello there", "ebcb2bd4f00341b6fa467d759c02e484", "fwdx: hello there"],
  ["fw: lower", "fw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fw: upper", "FW: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fw: capitalized", "Fw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fw: no colon", "fw Hello there", "9d7e84a903bb9d3bc721c1adfb28dfce", "fw hello there"],
  ["fw: full-width colon", "fw：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["fw: inside a word", "fwx: Hello there", "7bfe44567b9821301b8523fb6f040515", "fwx: hello there"],
  ["aw: lower", "aw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["aw: upper", "AW: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["aw: capitalized", "Aw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["aw: no colon", "aw Hello there", "c3c4af73592dfda93376dbdfd8c8ca0f", "aw hello there"],
  ["aw: full-width colon", "aw：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["aw: inside a word", "awx: Hello there", "cbf2d339a99cbf05cbbefef71cff89de", "awx: hello there"],
  ["wg: lower", "wg: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["wg: upper", "WG: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["wg: capitalized", "Wg: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["wg: no colon", "wg Hello there", "d853aa2e891c924e6083a681bae78e15", "wg hello there"],
  ["wg: full-width colon", "wg：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["wg: inside a word", "wgx: Hello there", "eab833f63989f1e67e14962bc570d718", "wgx: hello there"],
  ["sv: lower", "sv: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["sv: upper", "SV: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["sv: capitalized", "Sv: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["sv: no colon", "sv Hello there", "1eb871535b0dc455fa3d7758c9228fef", "sv hello there"],
  ["sv: full-width colon", "sv：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["sv: inside a word", "svx: Hello there", "60354c591a3f4372b66decd50d0ef47f", "svx: hello there"],
  ["vs: lower", "vs: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["vs: upper", "VS: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["vs: capitalized", "Vs: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["vs: no colon", "vs Hello there", "6ad3833eea359fd36880f2cf7ca3408b", "vs hello there"],
  ["vs: full-width colon", "vs：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["vs: inside a word", "vsx: Hello there", "6cd0456928601700a493f806fcfc13e7", "vsx: hello there"],
  ["antw: lower", "antw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["antw: upper", "ANTW: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["antw: capitalized", "Antw: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["antw: no colon", "antw Hello there", "60854e5c6fc2548f0561b3a0d70799cb", "antw hello there"],
  ["antw: full-width colon", "antw：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["antw: inside a word", "antwx: Hello there", "238e4ecea179d4bc3fbec0e39b216b29", "antwx: hello there"],
  ["tr: lower", "tr: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["tr: upper", "TR: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["tr: capitalized", "Tr: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["tr: no colon", "tr Hello there", "d51c3b3e0e98393f406f18d946e93625", "tr hello there"],
  ["tr: full-width colon", "tr：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["tr: inside a word", "trx: Hello there", "1f39c724041929992032d4ce1b3fb686", "trx: hello there"],
  ["rv: lower", "rv: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["rv: upper", "RV: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["rv: capitalized", "Rv: Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["rv: no colon", "rv Hello there", "283ebf1da119506def97d544f0d8bd42", "rv hello there"],
  ["rv: full-width colon", "rv：Hello there", "161bc25962da8fed6d2f59922fb642aa", "hello there"],
  ["rv: inside a word", "rvx: Hello there", "a846f6114ddaf8a9474166dbd46a29bf", "rvx: hello there"],
  ["count", "Re[2]: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["count, many digits", "RE[12]:Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["count, spaces around", "Re [3] : Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["count, spaces inside", "Re[ 3 ]: Hello", "9405fe53e19d0244a1c653f12d9eea8e", "re[ 3 ]: hello"],
  ["count, no digits", "Re[]: Hello", "6714fe6a41ef941240479e49b0454894", "re[]: hello"],
  ["count, not digits", "Re[x]: Hello", "6508c628d86902de80be9f8607586251", "re[x]: hello"],
  ["count, unclosed", "Re[2: Hello", "1241f83e063083130aa27e0d6c027a2e", "re[2: hello"],
  ["count, full-width digit", "Re[２]: Hello", "77fb48e621e40c95812fd0dcebe08e3c", "re[２]: hello"],
  ["count, then another marker", "Re[2]: Fwd[3]: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["count after fwd", "Fwd[2]: x", "9dd4e461268c8034f5c8564e155c67a6", "x"],
  ["count after fw", "Fw[2]: x", "9dd4e461268c8034f5c8564e155c67a6", "x"],
  ["count, two of them", "Re[2][3]: Hello", "2cb1b063822e7b29eb746837afb1091b", "re[2][3]: hello"],
  ["space before the colon", "RE : Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["no space after the colon", "Re:Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["two markers, no space", "Fwd:Fw: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["three markers, no space", "Fwd:Fw:Re:Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["full-width colon", "Re：Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["full-width colon, spaces", "RE ： Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["semicolon", "Re; Hello", "4645116989da02f155d42bbe939648ec", "re; hello"],
  ["two colons", "Re:: Hello", "b052d2f0562d81412441e7d52c4ac206", ": hello"],
  ["a marker alone", "Re", "12eccbdd9b32918131341f38907cbbb5", "re"],
  ["a marker and colon alone", "Re:", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["only markers", "Re: Re: Fwd: ", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["only markers, no spaces", "Re:Re:Re:", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["markers with spaces between", "Re:  Re :  Fwd :   Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["markers across tabs and lines", "  Re: \t Fwd:\nHello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["a marker later on", "Re: Hello Re: World", "155a7c953c629fca3d69d7c7f591365b", "hello re: world"],
  ["a marker word after markers", "Re: Re", "12eccbdd9b32918131341f38907cbbb5", "re"],
  ["fwd after a marker", "Re: Fwd", "3bedd8336ef442332128e13c1f28bfc4", "fwd"],
  ["every word in turn", "AW: WG: SV: VS: Antw: TR: RV: Fw: Fwd: Re: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["mixed case markers", "rE: fWd: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["Revenue", "Revenue: x", "66e36bb95b619b2234810b0cea945a71", "revenue: x"],
  ["Fwdx", "Fwdx: y", "10b94ae81fd0ffd2c60a35adca1f46bb", "fwdx: y"],
  ["Fwd x", "Fwd x: y", "c0632bdc0340d5fb10d4d4cbc52cd378", "fwd x: y"],
  ["Fw d", "Fw d: x", "00d85969b43ed478e79735e9ee33261e", "fw d: x"],
  ["Fwdd", "Fwdd: x", "1a5ad05e102d4185260bdffcb18b06d7", "fwdd: x"],
  ["Trade", "Trade: z", "6620177ef341db0b794533a13c85b34f", "trade: z"],
  ["Svensson", "Svensson: a", "70bf320771546839060e78e564e7a577", "svensson: a"],
  ["Antwerp", "Antwerp: b", "c18646738adf8fec1bd78a084b55ebfc", "antwerp: b"],
  ["Answer", "Answer: c", "6024b789982a5d9b828ae1d7fc14c8e5", "answer: c"],
  ["Awesome", "Awesome: d", "6c788531c18cfeabfa3a2b80bd2784ef", "awesome: d"],
  ["a word, then a marker", "Real: Re: e", "663927150dfec2a72be471e78a2ee036", "real: re: e"],
  ["Rev", "Rev: 2", "e9c323bc440ebb498bfde546a92719a1", "rev: 2"],
  ["an accented marker", "Ré: Hello", "5d3229af2d99a87d716608c3feb741ee", "ré: hello"],
  ["a dotless i", "Fıw: x", "f158cf47235aecfaa4ccb1462b1271d8", "fıw: x"],
  ["long s", "ſv: Hello", "461bbc537949c1329f12c0aacac8aae6", "ſv: hello"],
  ["Kelvin sign", "Kw: x", "a7a207507d58bf19a80fcf383b4b6dcf", "kw: x"],
  ["full-width letters", "Ｒｅ: Hello", "6fb7839cac53a81a7c9a38c035cc92c0", "ｒｅ: hello"],
  ["whitespace U+0009", "\tRe:\tHello\t\tWorld\t", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+000A", "\nRe:\nHello\n\nWorld\n", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+000B", "\u000bRe:\u000bHello\u000b\u000bWorld\u000b", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+000C", "\fRe:\fHello\f\fWorld\f", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+000D", "\rRe:\rHello\r\rWorld\r", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+0020", " Re: Hello  World ", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+00A0", "\u{a0}Re:\u{a0}Hello\u{a0}\u{a0}World\u{a0}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+1680", "\u{1680}Re:\u{1680}Hello\u{1680}\u{1680}World\u{1680}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2000", "\u{2000}Re:\u{2000}Hello\u{2000}\u{2000}World\u{2000}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2001", "\u{2001}Re:\u{2001}Hello\u{2001}\u{2001}World\u{2001}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2002", "\u{2002}Re:\u{2002}Hello\u{2002}\u{2002}World\u{2002}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2003", "\u{2003}Re:\u{2003}Hello\u{2003}\u{2003}World\u{2003}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2004", "\u{2004}Re:\u{2004}Hello\u{2004}\u{2004}World\u{2004}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2005", "\u{2005}Re:\u{2005}Hello\u{2005}\u{2005}World\u{2005}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2006", "\u{2006}Re:\u{2006}Hello\u{2006}\u{2006}World\u{2006}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2007", "\u{2007}Re:\u{2007}Hello\u{2007}\u{2007}World\u{2007}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2008", "\u{2008}Re:\u{2008}Hello\u{2008}\u{2008}World\u{2008}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2009", "\u{2009}Re:\u{2009}Hello\u{2009}\u{2009}World\u{2009}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+200A", "\u{200a}Re:\u{200a}Hello\u{200a}\u{200a}World\u{200a}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2028", "\u{2028}Re:\u{2028}Hello\u{2028}\u{2028}World\u{2028}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+2029", "\u{2029}Re:\u{2029}Hello\u{2029}\u{2029}World\u{2029}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+202F", "\u{202f}Re:\u{202f}Hello\u{202f}\u{202f}World\u{202f}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+205F", "\u{205f}Re:\u{205f}Hello\u{205f}\u{205f}World\u{205f}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+3000", "\u{3000}Re:\u{3000}Hello\u{3000}\u{3000}World\u{3000}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["whitespace U+FEFF", "\u{feff}Re:\u{feff}Hello\u{feff}\u{feff}World\u{feff}", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["not whitespace U+0085", "\u{85}Re:\u{85}Hello\u{85}World", "433af4f9b06b3fb020341a31e605c754", "\u{85}re:\u{85}hello\u{85}world"],
  ["not whitespace U+180E", "\u{180e}Re:\u{180e}Hello\u{180e}World", "69d5b56384391f64bc3c660501ea9eef", "\u{180e}re:\u{180e}hello\u{180e}world"],
  ["not whitespace U+200B", "\u{200b}Re:\u{200b}Hello\u{200b}World", "93991d0d2f3a70d7329743248a5ff49d", "\u{200b}re:\u{200b}hello\u{200b}world"],
  ["not whitespace U+200C", "\u{200c}Re:\u{200c}Hello\u{200c}World", "b05a26e541e320ce7f2d4f4535742513", "\u{200c}re:\u{200c}hello\u{200c}world"],
  ["not whitespace U+200D", "\u{200d}Re:\u{200d}Hello\u{200d}World", "d76b04fbaf9f0619accb59bf4f443f5f", "\u{200d}re:\u{200d}hello\u{200d}world"],
  ["not whitespace U+2060", "\u{2060}Re:\u{2060}Hello\u{2060}World", "01590cd793acfab1ad064d41b187a889", "\u{2060}re:\u{2060}hello\u{2060}world"],
  ["not whitespace U+001C", "\u001cRe:\u001cHello\u001cWorld", "ff6ab45157595aaccfd8a40d3ffa78dd", "\u001cre:\u001chello\u001cworld"],
  ["not whitespace U+001F", "\u001fRe:\u001fHello\u001fWorld", "6bdf9238921e3e6c326c3e1405ce8259", "\u001fre:\u001fhello\u001fworld"],
  ["a leading byte order mark", "\u{feff}Re: Hello", "5d41402abc4b2a76b9719d911017c592", "hello"],
  ["a byte order mark inside", "Re:\u{feff}Hello\u{feff}World", "5eb63bbbe01eeed093cb22bb8f5acdc3", "hello world"],
  ["Greek final sigma", "ΟΔΟΣ ΟΔΟΣ", "50a859c34ea1b581b16284347a1fbcf3", "οδος οδος"],
  ["sigma alone", "Σ", "3122c41ebe889f745cb9bbe1c92165c3", "σ"],
  ["sigma at both ends", "ΣΑΣ", "843352d1755382bcd98ead30fbf34aa1", "σας"],
  ["sigma before a full stop", "ΑΣ.", "7680b7d885b28fd94060f8914f455024", "ας."],
  ["sigma before an apostrophe and a letter", "ΑΣ'Α", "06724c80595f7b3e44a87d60a51b8bed", "ασ'α"],
  ["sigma before a combining accent", "ΑΣ\u{301}", "1d73baeab0ffc9c78cc568b8dbefb284", "ας\u{301}"],
  ["sigma in the middle", "ΑΣΑ", "d5ef6edbaa8d49164410e229c30962d3", "ασα"],
  ["sigma after a digit", "1Σ", "e35bdf907770958401fbba9c8a3d0768", "1σ"],
  ["sigma after markers", "Re: ΟΔΟΣ", "1eba365d4aae2732227333b18249e967", "οδος"],
  ["Greek with tonos", "ΆΈΉΊΌΎΏ ΐ ΰ", "2956df9f9a60a8591723b3c39dd19d9e", "άέήίόύώ ΐ ΰ"],
  ["dotted capital I", "İstanbul", "d7078dc8185192b9aa3d4dcf8b057a8e", "i\u{307}stanbul"],
  ["dotted capital I alone", "İ", "e3ead169b8b6bb24e727346853e1d649", "i\u{307}"],
  ["Turkish letters", "I ı İ i ÇĞİÖŞÜ", "6c2a6b262ba79a4652e7df2fd06bdabe", "i ı i\u{307} i çği\u{307}öşü"],
  ["German", "STRASSE Straße ẞ ÄÖÜ", "8fd355075bfe764623c449327e789d4b", "strasse straße ß äöü"],
  ["titlecase digraphs", "ǅ ǈ ǋ ǲ", "1bdb2f8060d04d734ce7538313bbbfcc", "ǆ ǉ ǌ ǳ"],
  ["Ohm, Angstrom and Kelvin signs", "Ω Å K", "31fc99f04308a516aaeddcc12d86f193", "ω å k"],
  ["a ligature", "ﬁ ﬀ", "23faa34d67ff39ca345e6a571fea3481", "ﬁ ﬀ"],
  ["Roman numerals", "Ⅻ ⅻ", "423cc3168d3ad1e237845e6965ffee79", "ⅻ ⅻ"],
  ["circled letters", "ⓐ Ⓐ", "5854511707331e0486bbbe05f1b2d92f", "ⓐ ⓐ"],
  ["Deseret, past the BMP", "𐐀𐐁 𐐨", "2cf6d9f297997da5c93e61c7f852fe10", "𐐨𐐩 𐐨"],
  ["Cherokee", "Ꭰ ꭰ", "5b4683252c6842028aa80a32e42cb152", "ꭰ ꭰ"],
  ["Georgian Mtavruli", "Ა Ბ", "6d88fd3c12300b2db5662b2e6636db84", "ა ბ"],
  ["Armenian", "ԱԲ ﬓ", "9c0e48d10590fde58297909ae1f5b41a", "աբ ﬓ"],
  ["emoji", "Re: 👋 Hello 👨\u{200d}👩\u{200d}👧", "0d7713bd5d8460482da9ce5f35ed2169", "👋 hello 👨\u{200d}👩\u{200d}👧"],
  ["Cyrillic", "ПРИВЕТ Ёлка", "b2fdc766b9a09f7870bf0c679388992c", "привет ёлка"],
  ["empty", "", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["only whitespace", "   ", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["only whitespace of every kind", "\t\n\u000b\f\r \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}", "d41d8cd98f00b204e9800998ecf8427e", ""],
  ["long", [["Re: ",1],["Quarterly report ",1000]], "debf84a8a9b3f974082776ffd16e538b", null],
  ["long, one word", [["x",10000]], "b567fcb68d8555227123ab87e255872e", null],
  ["long, multi-byte", [["Fwd: ",3],["Grüße — 你好 👋 ",800]], "04aabf8eb43b933b571717af9ef75e6c", null],
  ["many markers", [["Re: ",2000],["Hello",1]], "5d41402abc4b2a76b9719d911017c592", "hello"],
];

// ---------------------------------------------------------------------------
// The parts.

describe("copyOrder", () => {
  test("puts each table after the tables it points at, ties by name, a table's own pointer not counted", () => {
    const names = copyOrder([SMALL.mail_mailbox_uid, SMALL.mails, SMALL.mailboxes, SMALL.users]).map((t) => t.name);
    expect(names).toEqual(["users", "mailboxes", "mails", "mail_mailbox_uid"]);
    expect(selfReferences(SMALL.mailboxes)).toEqual(["parent_id"]);
    expect(selfReferences(SMALL.mails)).toEqual([]);
  });

  test("refuses tables whose keys form a cycle", () => {
    const pointing = (name: string, at: string) => new TableDef(name).column(new ColumnDef("id", Type.Uuid)).column(new ColumnDef(`${at}_id`, Type.Uuid)).primaryKey(["id"]).foreignKey([`${at}_id`], at, "cascade").spec;
    expect(() => copyOrder([pointing("a", "b"), pointing("b", "a")])).toThrow("the foreign keys of a, b form a cycle");
  });

  test("reads every column from Postgres but the target's own thread_subject_key and uid_inbox, which it writes itself", () => {
    expect(sourceColumns(SMALL.mails).map((c) => c.name)).toEqual(SMALL.mails.columns.map((c) => c.name).filter((c) => c !== "thread_subject_key" && c !== "uid_inbox"));
    expect(sourceColumns(SMALL.users)).toEqual(SMALL.users.columns);
    expect(Object.keys(DERIVED)).toEqual(["mails.thread_subject_key", "mails.uid_inbox"]);
    expect(DERIVED["mails.thread_subject_key"]!.from).toBe("subject");
    expect(DERIVED["mails.uid_inbox"]!.from).toBeUndefined();
    expect(DERIVED["mails.uid_inbox"]!.value("")).toBe(0n);
  });
});

describe("sourceExpression", () => {
  test("reads each type mail has in the form that keeps it", () => {
    const read = (type: ast.Type) => sourceExpression("t", column("c", type));
    expect(read({ kind: "int" })).toBe(`"c"::text AS "c"`);
    expect(read({ kind: "uuid" })).toBe(`"c"::text AS "c"`);
    expect(read({ kind: "json" })).toBe(`"c"::text AS "c"`);
    expect(read({ kind: "timestamp" })).toBe(`(extract(epoch FROM "c") * 1000000)::numeric(20, 0)::text AS "c"`);
    expect(read({ kind: "text" })).toBe(`"c"`);
    expect(read({ kind: "bool" })).toBe(`"c"`);
    expect(sourceExpression("t", column(`we"ird`, { kind: "int" }))).toBe(`"we""ird"::text AS "we""ird"`);
  });

  test("names a column of a type mail never had", () => {
    expect(() => sourceExpression("t", column("c", { kind: "decimal", precision: 15, scale: 2 }))).toThrow("t.c: no way to read a decimal from Postgres");
  });
});

describe("targetValue", () => {
  test("rebuilds each value exactly, and keeps Postgres's JSON text", () => {
    const value = (type: ast.Type, raw: unknown) => targetValue(column("c", type), raw);
    expect(value({ kind: "int" }, "9007199254740993")).toBe(9007199254740993n);
    expect(value({ kind: "int" }, "-2147483648")).toBe(-2147483648n);
    expect(String(value({ kind: "uuid" }, "6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f"))).toBe("6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f");
    expect((value({ kind: "timestamp" }, "1709251199123456") as Timestamp).micros).toBe(1709251199123456n);
    expect(value({ kind: "json" }, `{"b": 1, "a": [12345678901234567890, null]}`)).toEqual(new JsonText(`{"b": 1, "a": [12345678901234567890, null]}`));
    expect(value({ kind: "bool" }, false)).toBe(false);
    expect(value({ kind: "text" }, "Grüße 👋")).toBe("Grüße 👋");
    expect(value({ kind: "json" }, null)).toBeNull();
    expect(value({ kind: "text" }, null)).toBeNull();
  });
});

describe("Digest", () => {
  const digest = (rows: unknown[][]) => {
    const d = new Digest();
    for (const row of rows) d.add(row);
    return d;
  };

  test("doesn't depend on the rows' order", () => {
    const a = digest([[1n, "x"], [2n, "y"]]);
    const b = digest([[2n, "y"], [1n, "x"]]);
    expect(a.count).toBe(2);
    expect(a.value).toBe(b.value);
  });

  // A JSON document's digest, from its text.
  const json = (text: string) => digest([[new JsonText(text)]]).value;

  test("reads JSON whatever its key order, spacing and escapes, and an int whatever holds it", () => {
    // As Postgres gives it, and as the target writes it.
    const source = digest([[new JsonText(`{"b": 1, "a": [1.50, {"y": null, "x": "\\u00e9"}], "c": 100}`), 5n, new Timestamp(7n)]]);
    const target = digest([[new JsonText(`{"a": [1.5, {"x": "é", "y": null}], "b": 1, "c": 1E+2}`), 5, new Timestamp(7n)]]);
    expect(target.value).toBe(source.value);
  });

  test("a JSON number is its exact value, however it is written, every digit", () => {
    expect(["1", "1.0", "1.00", "1e0", "1E+0", "10e-1", "0.1e1"].map(exactNumber)).toEqual(Array(7).fill("1e0"));
    expect(["100", "100.0", "1e2", "0.001e5"].map(exactNumber)).toEqual(Array(4).fill("1e2"));
    expect(["0", "-0", "0.0", "-0.0", "0e5"].map(exactNumber)).toEqual(Array(5).fill("0"));
    expect(exactNumber("-1.50")).toBe("-15e-1");
    expect(exactNumber("0.0000001")).toBe("1e-7");
    expect(exactNumber("12345678901234567890")).toBe("1234567890123456789e1");
    expect(exactNumber("12345678901234567000")).toBe("12345678901234567e3");
    // What the target writes for a number it holds as a float.
    expect(exactNumber("1.2345678901234568e+29")).toBe("12345678901234568e13");

    for (const same of ["1.0", "1.00", "1e0", "10e-1"]) expect({ same, digest: json(same) }).toEqual({ same, digest: json("1") });
    expect(json("0.0000001")).toBe(json("1e-7"));
    expect(json("-0.0")).toBe(json("0"));
    // Past 2^53, where JavaScript's numbers are the same, the digests aren't.
    expect(JSON.parse("12345678901234567890")).toBe(JSON.parse("12345678901234567000"));
    expect(json(`{"n": 12345678901234567890}`)).not.toBe(json(`{"n": 12345678901234567000}`));
    expect(json(`[9007199254740993]`)).not.toBe(json(`[9007199254740992]`));
    expect(json("123456789012345678901234567890")).not.toBe(json("1.2345678901234568e+29"));
    expect(json("1.5")).not.toBe(json("1.05"));
    expect(json("-1")).not.toBe(json("1"));
    expect(json("1e2")).not.toBe(json("1e-2"));
  });

  test("tells different values apart, and kinds that print alike", () => {
    expect(digest([[1n]]).value).not.toBe(digest([[2n]]).value);
    expect(digest([["1"]]).value).not.toBe(digest([[1n]]).value);
    expect(digest([[true]]).value).not.toBe(digest([["true"]]).value);
    expect(digest([[new Timestamp(1n)]]).value).not.toBe(digest([[new Timestamp(2n)]]).value);
    expect(digest([[Uuid.parse("6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f")]]).value).not.toBe(digest([["6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f"]]).value);
    expect(digest([[null]]).value).not.toBe(digest([[""]]).value);
    expect(json(`{"a": 1}`)).not.toBe(json(`{"a": 2}`));
    // JSON null is a document, not NULL, nor the text "null".
    expect(json("null")).not.toBe(digest([[null]]).value);
    expect(json("null")).not.toBe(digest([["null"]]).value);
    // A document, and a value of another kind that prints as it.
    expect(json(`"x"`)).not.toBe(digest([["x"]]).value);
    expect(json("1")).not.toBe(digest([[1n]]).value);
    expect(json("true")).not.toBe(digest([[true]]).value);
    // Within JSON: a number and a string that reads like it, or like a tag.
    expect(json(`{"a": 1}`)).not.toBe(json(`{"a": "n1"}`));
    expect(json(`{"a": 1}`)).not.toBe(json(`{"a": "n1e0"}`));
    expect(json(`{"a": 1}`)).not.toBe(json(`{"a": "1"}`));
    expect(json(`[true, null]`)).not.toBe(json(`["true", "null"]`));
    expect(json(`[true, null]`)).not.toBe(json(`["t", "z"]`));
    // An array, and an object of its items.
    expect(json("[]")).not.toBe(json("{}"));
    expect(json("[1]")).not.toBe(json(`{"0": 1}`));
    expect(json(`[["x", 1]]`)).not.toBe(json(`{"sx": 1}`));
    expect(json(`["o", "a", 1]`)).not.toBe(json(`{"a": 1}`));
  });
});

describe("pages and batches", () => {
  test("a row's bytes are its texts' and JSON documents' UTF-8, and 16 for any other value", () => {
    expect(bytesOf(["abc", "é✓", new JsonText('["ü"]'), null, 5n, Uuid.parse("6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f")])).toBe(3 + 5 + 6 + 16 + 16 + 16);
  });

  test("runs are cut at a number of rows or of bytes, a larger row alone", () => {
    expect(runs(Array(2500).fill(100), READ_BYTES, 1000)).toEqual([1000, 1000, 500]);
    expect(runs([3 << 20, 1 << 20, 1, 3 << 20], 4 << 20, 1000)).toEqual([2, 2]);
    expect(runs([100, 25 << 20, 100, 100], 4 << 20, 1000)).toEqual([1, 1, 2]);
    expect(runs([25 << 20], 4 << 20, 1000)).toEqual([1]);
    expect(runs([], 1, 1)).toEqual([]);
  });

  test("a batch is at most 500 rows and 1 MiB, a larger row alone", () => {
    expect(BATCH_BYTES).toBe(1 << 20);
    const sizes = (rows: number[]) => batches(rows, (n) => n).map((b) => b.length);
    expect(sizes(Array(1200).fill(100))).toEqual([500, 500, 200]);
    expect(sizes(Array(8).fill(300 << 10))).toEqual([3, 3, 2]);
    expect(sizes([100, 25 << 20, 100, 100])).toEqual([1, 1, 2]);
    expect(batches(["a", "b", "c"], () => 1)).toEqual([["a", "b", "c"]]);
    expect(batches([], () => 1)).toEqual([]);
  });
});

describe("writers", () => {
  const later = () => {
    let open!: () => void;
    let shut!: (e: Error) => void;
    const promise = new Promise<void>((resolve, reject) => ((open = resolve), (shut = reject)));
    return { promise, open, shut };
  };

  test("runs writes while their bytes fit the budget, a larger one alone, and waits for the last", async () => {
    expect(WRITE_BYTES).toBe(4 * BATCH_BYTES);
    const w = writers(10);
    const gates = [later(), later(), later(), later()];
    const started: number[] = [];
    const done: number[] = [];
    let carried = 0;
    let most = 0;
    const work = (i: number, bytes: number) => async () => {
      started.push(i);
      most = Math.max(most, (carried += bytes));
      await gates[i]!.promise;
      carried -= bytes;
      done.push(i);
    };
    const tick = () => new Promise((resolve) => setTimeout(resolve, 10));
    // 4 and 6 bytes fit: both start, and the caller goes on.
    await w.write(4, work(0, 4));
    await w.write(6, work(1, 6));
    // 1 more doesn't: it waits until one ends.
    let returned = false;
    const third = w.write(1, work(2, 1)).then(() => (returned = true));
    await tick();
    expect({ returned, started }).toEqual({ returned: false, started: [0, 1] });
    gates[0]!.open();
    await third;
    expect(started).toEqual([0, 1, 2]);
    // One larger than the budget waits for every write, and runs alone.
    let alone = false;
    const large = w.write(25, work(3, 25)).then(() => (alone = true));
    gates[2]!.open();
    await tick();
    expect(alone).toBe(false);
    gates[1]!.open();
    await large;
    expect(started).toEqual([0, 1, 2, 3]);
    let after = false;
    const next = w.write(1, async () => void (after = true));
    await tick();
    expect(after).toBe(false);
    const all = w.done();
    gates[3]!.open();
    await next;
    await all;
    expect(done).toEqual([0, 2, 1, 3]);
    expect(after).toBe(true);
    expect(most).toBe(25);
  });

  test("runs no more than WRITERS writes at once, however small", async () => {
    expect(WRITERS).toBe(4);
    const w = writers(WRITE_BYTES);
    let running = 0;
    let most = 0;
    let done = 0;
    // Batches of 500 small rows: far within the bytes.
    for (let i = 0; i < 100; i++) {
      await w.write(500 * 100, async () => {
        most = Math.max(most, ++running);
        await new Promise((resolve) => setTimeout(resolve, 1));
        running--;
        done++;
      });
    }
    await w.done();
    expect({ most, done }).toEqual({ most: WRITERS, done: 100 });
  });

  test("the first failure is thrown, once the writes already running have ended", async () => {
    const w = writers(4);
    const slow = later();
    let slowEnded = false;
    await w.write(1, async () => {
      await slow.promise;
      slowEnded = true;
    });
    await w.write(1, async () => {
      throw new Refused("the first");
    });
    await w.write(1, async () => {
      throw new Error("the second");
    }).catch(() => {});
    await expect(w.write(1, async () => {})).rejects.toThrow("the first");
    const done = w.done();
    slow.open();
    await expect(done).rejects.toThrow("the first");
    expect(slowEnded).toBe(true);
  });
});

describe("keyChecks", () => {
  const sizes = (table: ast.TableSpec) => Object.fromEntries(keyChecks(table).map((c) => [c.name, [c.size, c.limit]]));
  const text = (c: string) => `CASE WHEN ${c} IS NULL THEN 1 ELSE octet_length(${c}) + 3 END`;
  const elements = (c: string) => `jsonb_array_elements(CASE jsonb_typeof("${c}"::jsonb) WHEN 'array' THEN "${c}"::jsonb END) AS e`;
  const most = (items: string) => `(SELECT max(size) + 3 FROM (${items}) AS items (size))`;

  test("sizes each key that a row's values lengthen, as the target writes it", () => {
    // A uuid key, and indexes of fixed size, need no check.
    expect(sizes(SMALL.users)).toEqual({
      users_username_key: [`${text(`"username"`)} + 17`, 1900],
      users_email_lower: [`${text(`lower("email")`)} + 17`, 1900],
    });
    // A text in the primary key is in every index entry too.
    expect(sizes(SMALL.mail_mailbox_uid)).toEqual({
      mail_mailbox_uid_pkey: [`17 + ${text(`"mailbox"`)} + 17`, 1900],
      mail_mailbox_uid_user_id_mailbox_uid_key: [`17 + ${text(`"mailbox"`)} + 9 + 17 + ${text(`"mailbox"`)} + 17`, 1900],
    });
  });

  test("counts a value the copy fits as at most the 1,800 bytes the fit leaves", () => {
    const mails = sizes(SMALL.mails);
    // mails_thread_subject's text is a hash the copy writes, 32 characters:
    // no row lengthens it.
    expect(Object.keys(mails)).toEqual(["mails_user_message_unique", "mails_user_in_reply_to", "mails_sender", "mails_recipient", "mails_reference"]);
    const id = (c: string) => `CASE WHEN "${c}" IS NULL THEN 1 WHEN char_length("${c}") <= 512 THEN least(octet_length("${c}"), 1800) + 3 ELSE octet_length("${c}") + 3 END`;
    expect(mails.mails_user_message_unique).toEqual([`17 + ${id("message_id")} + 17`, 1900]);
    expect(mails.mails_user_in_reply_to).toEqual([`17 + ${id("in_reply_to")} + 17`, 1900]);
    const address = (c: string) => `SELECT CASE WHEN jsonb_typeof(e -> 'address') = 'string' THEN least(octet_length((e ->> 'address')), 1800) ELSE octet_length((e ->> 'address')) END FROM ${elements(c)} WHERE jsonb_typeof(e) = 'object'`;
    expect(mails.mails_sender).toEqual([`17 + ${most(address("from_address"))} + 9 + 17 + 17`, 1900]);
    // A field other than the address isn't fitted.
    const name = `SELECT octet_length((e ->> 'name')) FROM ${elements("cc_address")} WHERE jsonb_typeof(e) = 'object'`;
    expect(mails.mails_recipient).toEqual([`17 + ${most(`(${address("to_address")}) UNION ALL (${name})`)} + 9 + 17 + 17`, 1900]);
    const reference = `SELECT CASE WHEN jsonb_typeof(e) = 'string' THEN least(octet_length((e #>> '{}')), 1800) ELSE octet_length((e #>> '{}')) END FROM ${elements("reference_ids")}`;
    expect(mails.mails_reference).toEqual([`17 + ${most(reference)} + 17`, 1900]);
  });

  test("needs no check for a CASE of fixed-size columns, as mails_user_inbox_uid keys", () => {
    const inbox = new TableDef("inbox")
      .column(new ColumnDef("id", Type.Uuid))
      .column(new ColumnDef("sent", Type.Bool))
      .column(new ColumnDef("a", Type.Int))
      .column(new ColumnDef("b", Type.Int))
      .primaryKey(["id"])
      .index(new IndexDef("inbox_uid").on(["id"]).onExpr(when(col("sent"), col("a"), col("b")))).spec;
    expect(sizes(inbox)).toEqual({});
    const mixed = new TableDef("mixed")
      .column(new ColumnDef("id", Type.Uuid))
      .column(new ColumnDef("sent", Type.Bool))
      .column(new ColumnDef("a", Type.Int))
      .column(new ColumnDef("t", Type.Text))
      .primaryKey(["id"])
      .index(new IndexDef("mixed_value").onExpr(when(col("sent"), col("a"), col("t")))).spec;
    expect(() => keyChecks(mixed)).toThrow("can't tell how long the keys of mixed's mixed_value are");
  });

  test("names a key it can't size", () => {
    const odd = new TableDef("odd").column(new ColumnDef("id", Type.Uuid)).column(new ColumnDef("n", Type.Int)).primaryKey(["id"]).index(new IndexDef("odd_sum").onExpr(col("n").add(1))).spec;
    expect(() => keyChecks(odd)).toThrow("can't tell how long the keys of odd's odd_sum are");
  });
});

test("rowName names a row by its primary key, a long value cut", () => {
  expect(rowName(SMALL.mails, ["8f0c1c9e-0000-4000-8000-000000000001"])).toBe(`mails mail_id="8f0c1c9e-0000-4000-8000-000000000001"`);
  expect(rowName(SMALL.mail_mailbox_uid, ["u", "é".repeat(100), "m"])).toBe(`mail_mailbox_uid user_id="u" mailbox="${"é".repeat(40)}"… (200 bytes) mail_id="m"`);
});

// ---------------------------------------------------------------------------
// The two phases' parts.

describe("keys", () => {
  const id = "6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f";

  test("a key is its values as the target stores them, the same text from either side, and back", () => {
    const values: Value[] = [Uuid.parse(id), "﻿é'\"\\ 👋", 9007199254740993n, true, new Timestamp(1709251199123456n), null];
    const key = keyId(values);
    expect(key).toBe(JSON.stringify([`u${id}`, "s﻿é'\"\\ 👋", "n9007199254740993", "btrue", "t1709251199123456", null]));
    expect(keyValues(key)).toEqual(values);
    expect(keyId(keyValues(key))).toBe(key);
    // The target reads a small integer as a number, Postgres's as a bigint.
    expect(keyId([5])).toBe(keyId([5n]));
    // Kinds that print alike are different keys.
    expect(keyId(["5"])).not.toBe(keyId([5n]));
    expect(keyId([id])).not.toBe(keyId([Uuid.parse(id)]));
    expect(keyId(["true"])).not.toBe(keyId([true]));
    expect(() => keyValues(JSON.stringify([["j", "z"]]))).toThrow("no key value for");
  });

  test("a key's literal is its text in E'…', a backslash and a quote doubled", () => {
    expect(keyLiteral("plain")).toBe("E'plain'");
    expect(keyLiteral("it's")).toBe("E'it''s'");
    expect(keyLiteral("a\\b")).toBe("E'a\\\\b'");
    expect(keyLiteral("\\'")).toBe("E'\\\\'''");
    expect(keyLiteral("''\\\\")).toBe("E'''''\\\\\\\\'");
    expect(keyLiteral("")).toBe("E''");
    expect(keyLiteral("Grüße 👋\n\t")).toBe("E'Grüße 👋\n\t'");
    expect(keyFilter(SMALL.mails, [["a"], ["b'"]])).toBe(`("mail_id") IN ((E'a'), (E'b'''))`);
    expect(keyFilter(SMALL.mail_mailbox_uid, [["u", "IN\\BOX", "m"]])).toBe(`("user_id", "mailbox", "mail_id") IN ((E'u', E'IN\\\\BOX', E'm'))`);
  });

  test("the diff: a key STATE lacks is new, one with another xmin changed, one Postgres lacks removed", () => {
    const key = (k: string) => ({ id: k, texts: [k] });
    const changes = new Changes(
      new Map([
        ["a", "1"],
        ["b", "2"],
        ["c", "3"],
        ["d", "4"],
      ]),
    );
    changes.see(key("a"), "1");
    changes.see(key("b"), "7");
    // An xmin another key had is nothing to a new key.
    changes.see(key("e"), "1");
    changes.see(key("d"), "4");
    changes.see(key("f"), "9");
    expect({ added: changes.added, changed: changes.changed, removed: changes.removed }).toEqual({ added: [key("e"), key("f")], changed: [key("b")], removed: ["c"] });
    const none = new Changes(new Map([["a", "1"]]));
    none.see(key("a"), "1");
    expect({ added: none.added, changed: none.changed, removed: none.removed }).toEqual({ added: [], changed: [], removed: [] });
  });

  test("a row is written over the target's by its primary key, every other column updated", () => {
    const names = SMALL.users.columns.map((c) => c.name);
    const spec = upsert(SMALL.users, names, [[Uuid.parse(id), "ann", null, null]]).spec;
    expect(spec.columns).toEqual(names);
    expect(spec.source).toMatchObject({ kind: "values", rows: [[{ kind: "value" }, { kind: "value" }, { kind: "value" }, { kind: "value" }]] });
    expect(spec.onConflict).toEqual({ kind: "do_update", target: "primary", set: ["username", "email", "updated"].map((c) => ({ column: c, value: { kind: "excluded", name: c } })), filter: null });
    // A table of key columns only has nothing to update.
    const pairs = new TableDef("pairs").column(uuidColumn("a")).column(uuidColumn("b")).primaryKey(["a", "b"]).spec;
    expect(upsert(pairs, ["a", "b"], [[Uuid.parse(id), Uuid.parse(id)]]).spec.onConflict).toEqual({ kind: "do_nothing", target: "primary" });
  });
});

describe("the target's schema and foreign keys", () => {
  const tables = copyOrder(Object.values(SMALL));

  test("the fingerprint follows the tables' columns, types, nullability and keys, not their order", () => {
    const print = schemaFingerprint(tables);
    expect(print).toMatch(/^[0-9a-f]{64}$/);
    expect(schemaFingerprint([...tables].reverse())).toBe(print);
    const changed = (t: Table) => schemaFingerprint(tables.map((x) => (x.name === t.name ? t : x)));
    const { users, mailboxes, mail_mailbox_uid } = SMALL;
    const email = (c: Partial<Column>) => ({ ...users, columns: users.columns.map((x) => (x.name === "email" ? { ...x, ...c } : x)) });
    expect(changed(email({ nullable: false }))).not.toBe(print);
    expect(changed(email({ type: { kind: "json" } }))).not.toBe(print);
    expect(changed(email({ name: "mail" }))).not.toBe(print);
    expect(changed({ ...users, columns: [...users.columns, column("nickname", { kind: "text" })] })).not.toBe(print);
    expect(changed({ ...mail_mailbox_uid, primaryKey: ["user_id", "mailbox", "uid"] })).not.toBe(print);
    expect(changed({ ...mailboxes, foreignKeys: mailboxes.foreignKeys.map((fk) => ({ ...fk, onDelete: "set_null" as const })) })).not.toBe(print);
    expect(changed({ ...mailboxes, foreignKeys: mailboxes.foreignKeys.slice(1) })).not.toBe(print);
    expect(schemaFingerprint(tables.filter((t) => t.name !== "mail_mailbox_uid"))).not.toBe(print);
  });

  test("each of the target's foreign keys must be one Postgres has, whatever it does on a delete", () => {
    const all: ForeignKey[] = [
      { table: "mailboxes", columns: ["user_id"], refTable: "users", refColumns: ["user_id"] },
      { table: "mailboxes", columns: ["parent_id"], refTable: "mailboxes", refColumns: ["mailbox_id"] },
      { table: "mails", columns: ["user_id"], refTable: "users", refColumns: ["user_id"] },
      { table: "mail_mailbox_uid", columns: ["mail_id"], refTable: "mails", refColumns: ["mail_id"] },
    ];
    expect(missingForeignKeys(tables, all)).toEqual([]);
    // Postgres may have more.
    expect(missingForeignKeys(tables, [...all, { table: "users", columns: ["email"], refTable: "users", refColumns: ["username"] }])).toEqual([]);
    expect(missingForeignKeys(tables, all.slice(1, 3))).toEqual([
      "mailboxes_user_id_fkey: mailboxes (user_id) to users (user_id), on delete cascade",
      "mail_mailbox_uid_mail_id_fkey: mail_mailbox_uid (mail_id) to mails (mail_id), on delete cascade",
    ]);
    // Another table, other columns or another order isn't the same key.
    const instead = (fk: Partial<ForeignKey>) => missingForeignKeys(tables, [{ ...all[2]!, ...fk }, ...all.filter((_, i) => i !== 2)]);
    const mails = ["mails_user_id_fkey: mails (user_id) to users (user_id), on delete cascade"];
    expect(instead({ refTable: "mailboxes" })).toEqual(mails);
    expect(instead({ refColumns: ["username"] })).toEqual(mails);
    expect(instead({ table: "mailboxes" })).toEqual(mails);
    expect(instead({ columns: ["mail_id"] })).toEqual(mails);
    const pairs = new TableDef("pairs").column(uuidColumn("a")).column(uuidColumn("b")).primaryKey(["a", "b"]).spec;
    const pointing = new TableDef("pointing").column(uuidColumn("id")).column(uuidColumn("a")).column(uuidColumn("b")).primaryKey(["id"]).foreignKey(["a", "b"], "pairs", "restrict").spec;
    const fk = { table: "pointing", columns: ["a", "b"], refTable: "pairs", refColumns: ["a", "b"] };
    expect(missingForeignKeys([pairs, pointing], [fk])).toEqual([]);
    expect(missingForeignKeys([pairs, pointing], [{ ...fk, refColumns: ["b", "a"] }])).toEqual(["pointing_a_b_fkey: pointing (a, b) to pairs (a, b), on delete restrict"]);
  });
});

describe("STATE", () => {
  let dir = "";
  beforeAll(() => {
    dir = mkdtempSync(path.join(tmpdir(), "mail-state-"));
  });
  afterAll(() => rmSync(dir, { recursive: true, force: true }));

  test("is written for its owner only, through a file it renames, and read back as it was", () => {
    const file = path.join(dir, "state");
    const tables = new Map([
      [
        "users",
        new Map([
          [keyId([Uuid.parse("6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f")]), "123"],
          [keyId(["﻿\"'\\ 👋", 5n, false]), "4294967295"],
        ]),
      ],
      ["empty", new Map<string, string>()],
    ]);
    writeState(file, { schema: "abc", tables });
    expect(statSync(file).mode & 0o777).toBe(0o600);
    expect(existsSync(`${file}.tmp`)).toBe(false);
    expect(readState(file)).toEqual({ schema: "abc", tables });
    expect(JSON.parse(readFileSync(file, "utf8"))).toEqual({
      version: 1,
      schema: "abc",
      tables: { users: [[["u6f1c8f5e-1c2b-4d3a-9e8f-0a1b2c3d4e5f"], "123"], [["s﻿\"'\\ 👋", "n5", "bfalse"], "4294967295"]], empty: [] },
    });
    // Over a STATE, and over what a run that stopped left.
    writeFileSync(`${file}.tmp`, "{", { mode: 0o644 });
    writeState(file, { schema: "def", tables: new Map() });
    expect(readState(file)).toEqual({ schema: "def", tables: new Map() });
    expect(statSync(file).mode & 0o777).toBe(0o600);
  });

  test("that isn't one this script wrote is refused", () => {
    expect(() => readState(path.join(dir, "none"))).toThrow(`can't read STATE: ENOENT`);
    expect(() => readState(dir)).toThrow(`can't read STATE: EISDIR`);
    expect(() => parseState(`{"version": 1, "schema": "x", "tables": {"users": [`)).toThrow("STATE isn't a state this script wrote: ");
    expect(() => parseState("[]")).toThrow("STATE isn't a state this script wrote: it isn't a JSON object");
    expect(() => parseState(`{"version": 2, "schema": "x", "tables": {}}`)).toThrow("STATE is of version 2, and this script reads version 1: run live again");
    expect(() => parseState(`{"schema": "x", "tables": {}}`)).toThrow("STATE is of version none, and this script reads version 1: run live again");
    expect(() => parseState(`{"version": "1", "schema": "x", "tables": {}}`)).toThrow(`STATE is of version "1"`);
    expect(() => parseState(`{"version": 1, "tables": {}}`)).toThrow("it has no schema or no tables");
    expect(() => parseState(`{"version": 1, "schema": "x", "tables": []}`)).toThrow("it has no schema or no tables");
    expect(() => parseState(`{"version": 1, "schema": "x", "tables": {"users": {}}}`)).toThrow("users isn't a list");
    for (const row of [`["u", "1"]`, `[["u"], 1]`, `[["u"]]`, `[["u"], "1", "2"]`, `[[1], "1"]`, `{}`]) {
      expect(() => parseState(`{"version": 1, "schema": "x", "tables": {"users": [${row}]}}`)).toThrow("a row of users isn't [key, xmin]");
    }
  });
});

test("arguments other than none, live STATE or sync STATE get the usage, and the run exits 2", async () => {
  expect(parseArgs([])).toEqual({ mode: "copy" });
  expect(parseArgs(["live", "s"])).toEqual({ mode: "live", state: "s" });
  expect(parseArgs(["sync", "s"])).toEqual({ mode: "sync", state: "s" });
  for (const args of [["copy"], ["live"], ["sync"], ["live", ""], ["sync", "a", "b"], ["--help"], ["Live", "s"]]) {
    expect({ args, parsed: parseArgs(args) }).toEqual({ args, parsed: null });
    // Before the settings: none are given.
    expect({ args, ...(await run([process.execPath, SCRIPT, ...args], {})) }).toEqual({ args, stdout: "", stderr: `${USAGE}\n`, code: 2 });
  }
});

describe("the thread subject key, as the server's", () => {
  test.each(SUBJECT_KEY)("%s", (_name, parts, key, normalized) => {
    const subject = expand(parts);
    if (normalized !== null) expect(normalizeSubject(subject)).toBe(normalized);
    expect(threadSubjectKey(subject)).toBe(key);
  });
});

describe("the index-key fit, as the server's", () => {
  test.each(FIT_MESSAGE_ID)("fitMessageId: %s", (_name, parts, want, bytes) => {
    const id = expand(parts);
    const fitted = fitMessageId(id);
    if (want === "=") expect(fitted).toBe(id);
    else {
      expect(sha256(fitted)).toBe(want);
      // Its MD5, `~` and a tail, within 1,800 bytes and 512 characters.
      const inner = id.replace(/^</, "").replace(/(?<=.)>$/, "");
      expect(fitted).toContain(`${createHash("md5").update(inner).digest("hex")}~`);
      expect(Array.from(fitted).length).toBeLessThanOrEqual(512);
    }
    expect(Buffer.byteLength(fitted)).toBe(bytes);
    expect(Buffer.byteLength(fitted)).toBeLessThanOrEqual(1800);
    // Twice is once.
    expect(fitMessageId(fitted)).toBe(fitted);
  });

  test.each(FIT_ADDRESS)("fitAddress: %s", (_name, parts, want, bytes) => {
    const address = expand(parts);
    const fitted = fitAddress(address);
    if (want === "=") expect(fitted).toBe(address);
    else {
      expect(sha256(fitted)).toBe(want);
      expect(fitted.startsWith(`${createHash("md5").update(address).digest("hex")}~`)).toBe(true);
      expect(address.endsWith(fitted.slice(33))).toBe(true);
    }
    expect(Buffer.byteLength(fitted)).toBe(bytes);
    expect(fitAddress(fitted)).toBe(fitted);
  });

  // A row as the copy reads it from Postgres: JSON as its text.
  const expandAll = (v: unknown): unknown => {
    if (Array.isArray(v)) return v.map(expandAll);
    if (v && typeof v === "object") {
      const o = v as Record<string, unknown>;
      if (Object.keys(o).length === 1 && "$" in o) return expand(o.$ as Parts);
      return Object.fromEntries(Object.entries(o).map(([k, x]) => [k, expandAll(x)]));
    }
    return v;
  };
  const sorted = (v: unknown): string =>
    JSON.stringify(v, (_k, x) => (x && typeof x === "object" && !Array.isArray(x) ? Object.fromEntries(Object.entries(x).sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))) : x));
  const TEXT = new Set(["message_id", "in_reply_to"]);

  test.each(FIT_ROW)("fitRow: %s", (_name, input, want) => {
    const names = Object.keys(want);
    const before = names.map((n) => expandAll(input[n] ?? null));
    const values = before.map((v, i) => (v === null ? null : TEXT.has(names[i]!) ? (v as string) : new JsonText(JSON.stringify(v))));
    const changed = fitRow("mails", names, values);
    const after = values.map((v) => (v instanceof JsonText ? JSON.parse(v.text) : v));
    expect(Object.fromEntries(names.map((n, i) => [n, sha256(sorted(after[i]))]))).toEqual(want);
    expect(changed.sort()).toEqual(names.filter((_, i) => sorted(after[i]) !== sorted(before[i])).sort());
  });

  test("fitRow keeps a fitted document's numbers digit for digit, and leaves what the server doesn't fit", () => {
    const long = `${"x".repeat(1801)}@example.com`;
    const names = ["to_address", "reference_ids", "reply_to_address", "subject"];
    const values: (Value | JsonText)[] = [
      new JsonText(`[{"address": "${long}", "n": 12345678901234567890, "f": 1.50}]`),
      // Not a string: the server writes only strings here, and fits only them.
      new JsonText(`[{"id": "<${"r".repeat(2000)}>"}, 7]`),
      new JsonText(`[{"address": "${long}"}]`),
      long,
    ];
    expect(fitRow("mails", names, values)).toEqual(["to_address"]);
    expect((values[0] as JsonText).text).toBe(`[{"address":"${fitAddress(long)}","n":12345678901234567890,"f":1.50}]`);
    expect(values.slice(1)).toEqual([new JsonText(`[{"id": "<${"r".repeat(2000)}>"}, 7]`), new JsonText(`[{"address": "${long}"}]`), long]);
    // Only mails has values the server fits.
    expect(fitRow("users", ["message_id"], [long])).toEqual([]);
  });
});

// ---------------------------------------------------------------------------
// Against both databases.

const POSTGRES_URL = process.env.TEST_POSTGRES_URL;
const DATABASE_URL = process.env.TEST_DATABASE_URL;
// The server's tables, in the order the copy takes them.
const ORDER = [
  "mail_uid_counters",
  "mailgun_events",
  "sessions",
  "users",
  "domain_claims",
  "domains",
  "former_domains",
  "mailboxes",
  "mails",
  "push_subscriptions",
  "spam_allowlist",
  "spam_training",
  "domain_roles",
  "mail_mailbox_uid",
];
const SERVER = process.env.MAIL_SERVER_BIN ? path.resolve(process.env.MAIL_SERVER_BIN) : path.join(ROOT, "src", "server", "target", "debug", "mail-server");

const suffix = `${Date.now().toString(36)}${Math.floor(Math.random() * 1e6).toString(36)}`;
const NAME = `mail_copy_${suffix}`;

const urlFor = (admin: string, database: string, password?: string): string => {
  const url = new URL(admin);
  if (url.protocol === "postgres:" || url.protocol === "postgresql:") {
    url.pathname = `/${database}`;
    return url.toString();
  }
  // database://<database>:<password>@host:port
  return `database://${database}:${password}@${url.host}`;
};

const run = async (cmd: string[], env: Record<string, string>) => {
  const child = Bun.spawn({ cmd, cwd: ROOT, env: { PATH: process.env.PATH ?? "", HOME: process.env.HOME ?? "", ...env }, stdout: "pipe", stderr: "pipe" });
  const [stdout, stderr, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
  return { stdout, stderr, code };
};

// Neither URL is connected to: the settings are refused first.
test("missing settings are refused, and the run exits 2", async () => {
  const refused = { stderr: "SOURCE_POSTGRES_URL and TARGET_DATABASE_URL must both be set\n", code: 2 };
  const settings: Record<string, string>[] = [{}, { SOURCE_POSTGRES_URL: "postgres://127.0.0.1:1/mail" }, { TARGET_DATABASE_URL: "database://127.0.0.1:1" }, { SOURCE_POSTGRES_URL: "", TARGET_DATABASE_URL: "database://127.0.0.1:1" }];
  for (const env of settings) {
    const { stdout, stderr, code } = await run([process.execPath, SCRIPT], env);
    expect({ env, stdout, stderr, code }).toEqual({ env, stdout: "", ...refused });
  }
});

test("a malformed URL is reported in a line, and the run exits 2", async () => {
  const settings: [Record<string, string>, string][] = [
    [{ SOURCE_POSTGRES_URL: "postgres://127.0.0.1:1/mail", TARGET_DATABASE_URL: "postgres://127.0.0.1:1/mail" }, "invalid database URL: it must start with database://\n"],
    [{ SOURCE_POSTGRES_URL: "postgres://[bad", TARGET_DATABASE_URL: "database://127.0.0.1:1" }, "Invalid URL\n"],
  ];
  for (const [env, stderr] of settings) expect({ env, ...(await run([process.execPath, SCRIPT], env)) }).toEqual({ env, stdout: "", stderr, code: 2 });
});

// The target's schema, as the server makes it.
const migrate = async (url: string) => {
  const { stdout, stderr, code } = await run([SERVER, "migrate"], { DATABASE_URL: url });
  if (code !== 0 || !stdout.includes("the schema is up to date")) throw new Error(`mail-server migrate exited ${code}: ${stderr}`);
};

const copy = (source: string, target: string) => run([process.execPath, SCRIPT], { SOURCE_POSTGRES_URL: source, TARGET_DATABASE_URL: target });

// A Postgres database made from postgres-schema.sql, and a target made by
// the server, both dropped by `drop`.
async function databases(name: string, pgAdmin: SQL, admin: Client) {
  const password = crypto.randomUUID();
  await pgAdmin.unsafe(`CREATE DATABASE "${name}"`);
  const sourceUrl = urlFor(POSTGRES_URL!, name);
  // The schema on a connection of its own: it would leave its session settings behind.
  const loader = new SQL(sourceUrl, { max: 1 });
  try {
    await loader.unsafe(readFileSync(path.join(ROOT, "scripts", "postgres-schema.sql"), "utf8"));
  } finally {
    await loader.close();
  }
  await admin.admin.createDatabase(name, password);
  const targetUrl = urlFor(DATABASE_URL!, name, password);
  await migrate(targetUrl);
  return {
    sourceUrl,
    targetUrl,
    drop: async () => {
      await admin.admin.dropDatabaseIfExists(name).catch(() => {});
      await pgAdmin.unsafe(`DROP DATABASE IF EXISTS "${name}" WITH (FORCE)`).catch(() => {});
    },
  };
}

// Runs `work` on a Source over its own connection, as the script reads one.
async function withSource<T>(url: string, work: (source: Source) => Promise<T>): Promise<T> {
  const pg = new SQL(url, { max: 1 });
  try {
    await pg.unsafe("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
    return await work(postgresSource(pg));
  } finally {
    await pg.close();
  }
}

// A cursor whose read fails: the transaction is aborted, and CLOSE would fail
// too, with an error of its own.
test.skipIf(!POSTGRES_URL)("a page read that fails reports its own error", async () => {
  const pages: SourceRow[][] = [];
  const read = withSource(POSTGRES_URL!, async (source) => {
    for await (const page of source.pages("SELECT 1 / (3 - n) AS x FROM generate_series(1, 5) AS n", () => 1)) pages.push(page);
  });
  await expect(read).rejects.toThrow("division by zero");
  expect(pages).toEqual([[{ x: 0 }], [{ x: 1 }]]);
});

// Rows as Postgres is given them and as hoie-database should hold them.
interface Seeded {
  sql: string; // how Postgres is given it, `$` for the parameter
  // A jsonb parameter takes the value itself: Bun sends its JSON.
  param: unknown;
  value: unknown; // what hoie-database should hold
}

// Text of exactly `bytes` bytes in UTF-8, of `unit` and then ASCII.
const fill = (bytes: number, unit = "é"): string => {
  const n = Math.floor((bytes - 3) / Buffer.byteLength(unit));
  const head = unit.repeat(Math.max(n, 0));
  return head + "x".repeat(bytes - Buffer.byteLength(head));
};

const TIMESTAMP_SQL = "'epoch'::timestamptz + $::bigint * interval '1 microsecond'";

// Inserts one row into Postgres.
async function insertRow(pg: SQL, table: string, row: Record<string, Seeded>): Promise<void> {
  let n = 0;
  const params: unknown[] = [];
  const names = Object.keys(row);
  const exprs = names.map((c) =>
    row[c]!.sql.replace(/\$/g, () => {
      params.push(row[c]!.param);
      return `$${++n}`;
    }),
  );
  await pg.unsafe(`INSERT INTO "${table}" (${names.map((c) => `"${c}"`).join(", ")}) VALUES (${exprs.join(", ")})`, params);
}

const uuid = (): Seeded => {
  const id = crypto.randomUUID();
  return { sql: "$::uuid", param: id, value: Uuid.parse(id) };
};
const text = (s: string | null): Seeded => ({ sql: "$::text", param: s, value: s });
const int = (n: bigint, type = "bigint"): Seeded => ({ sql: `$::${type}`, param: String(n), value: n });
const bool = (b: boolean): Seeded => ({ sql: "$::boolean", param: String(b), value: b });
const time = (micros: bigint): Seeded => ({ sql: TIMESTAMP_SQL, param: String(micros), value: new Timestamp(micros) });
const jsonb = (doc: unknown): Seeded => ({ sql: "$::jsonb", param: doc, value: new JsonText(JSON.stringify(doc)) });
// JSON as written, which JavaScript's values can't say: `1.50`, `-0.0`, a
// number past 2^53, a JSON null.
const jsonText = (text: string): Seeded => ({ sql: "$::text::jsonb", param: text, value: new JsonText(text) });

// Two rows of a table: the first with every column set, the second with every
// nullable column NULL. Each value is one that is easy to lose: an integer at
// its column's limits, a timestamp's microseconds, text with quotes and
// non-ASCII, nested JSON.
function seed(table: Table, c: Column, row: number, pgType: string, maxLength: number | null): Seeded {
  if (row === 1 && c.nullable) return { sql: seed(table, c, 0, pgType, maxLength).sql, param: null, value: null };
  switch (c.type.kind) {
    case "uuid":
      return uuid();
    case "text":
      if (table.name === "domain_roles" && c.name === "role") return text("viewer");
      return text(Array.from(`${row}é'",✓ ${table.name}.${c.name} 👋`).slice(0, maxLength ?? undefined).join(""));
    case "int":
      if (pgType === "integer") return int(row === 0 ? 2147483647n : -2147483648n, "integer");
      return int(row === 0 ? 9007199254740993n : -9007199254740993n);
    case "bool":
      return bool(row === 0);
    case "timestamp":
      return time(row === 0 ? 1709251199123456n : 946684799999999n);
    case "json":
      return jsonb(row === 0 ? { b: 1, a: [1.5, "x", null, true], nested: { "é": "✓", deeper: { list: [{ k: [false, -0.25] }] } } } : { k: "v" });
    default:
      throw new Error(`no seed for ${table.name}.${c.name}`);
  }
}

// A row as the copy writes it, in the order of the target's columns, from
// its values in Postgres: the derived ones computed by the port the vectors
// above prove.
const asCopied = (t: Table, values: Record<string, unknown>): unknown[] =>
  t.columns.map((c) => {
    const derived = DERIVED[`${t.name}.${c.name}`];
    return derived ? derived.value(derived.from === undefined ? "" : String(values[derived.from])) : values[c.name];
  });

// Two rows in each table (see `seed`), parents first, so each foreign key
// can name a row already in; each table's rows as the copy writes them.
async function seedEveryTable(pg: SQL, tables: Table[]): Promise<Map<string, unknown[][]>> {
  const seeded = new Map<string, unknown[][]>();
  const pgColumns = new Map<string, { type: string; max: number | null }>();
  for (const r of await pg.unsafe("SELECT table_name, column_name, data_type, character_maximum_length FROM information_schema.columns WHERE table_schema = current_schema()")) {
    pgColumns.set(`${r.table_name}.${r.column_name}`, { type: r.data_type, max: r.character_maximum_length ?? null });
  }
  for (const t of tables) {
    seeded.set(t.name, []);
    for (let row = 0; row < 2; row++) {
      const columns = sourceColumns(t);
      const values = Object.fromEntries(columns.map((c) => [c.name, seed(t, c, row, pgColumns.get(`${t.name}.${c.name}`)!.type, pgColumns.get(`${t.name}.${c.name}`)!.max)]));
      for (const fk of t.foreignKeys) {
        // A tree's pointer is NULL here: the tests seed trees of their own.
        if (fk.refTable === t.name) {
          for (const name of fk.columns) values[name] = { ...values[name]!, param: null, value: null };
          continue;
        }
        const parent = tables.find((p) => p.name === fk.refTable)!;
        fk.columns.forEach((name, k) => {
          if (values[name]!.param === null) return;
          const refColumn = fk.refColumns[k] ?? parent.primaryKey[k]!;
          // Each row points at the parent's row of its own number, so rows
          // that are unique per parent stay unique.
          const v = seeded.get(fk.refTable)![row]![parent.columns.findIndex((c) => c.name === refColumn)];
          values[name] = { ...values[name]!, param: String(v), value: v };
        });
      }
      await insertRow(pg, t.name, values);
      seeded.get(t.name)!.push(asCopied(t, Object.fromEntries(columns.map((c) => [c.name, values[c.name]!.value]))));
    }
  }
  return seeded;
}

// A table's rows as the target holds them, text read as its bytes so that
// a leading BOM is kept, and JSON as its text, every digit kept.
const keepBom = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true });
const holds = async (db: Db, t: Table): Promise<Digest> => {
  const d = new Digest();
  const kinds = t.columns.map((c) => c.type.kind);
  const query = t.columns.reduce((q, c, i) => q.select(c.name, kinds[i] === "text" ? col(c.name).cast(Type.Bytes) : kinds[i] === "json" ? col(c.name).cast(Type.Text) : col(c.name)), Query.table(t.name));
  for (const row of await db.query(query)) d.add(row.values.map((v, i) => (v instanceof Uint8Array ? keepBom.decode(v) : kinds[i] === "json" && typeof v === "string" ? new JsonText(v) : v)));
  return d;
};

describe.skipIf(!POSTGRES_URL || !DATABASE_URL)("a copy from Postgres", () => {
  let pgAdmin: SQL;
  let pg: SQL;
  let admin: Client;
  let target: Client;
  let main: Awaited<ReturnType<typeof databases>>;
  let tables: Table[] = [];
  // What each table should hold, as values in the order of its copied columns.
  const expected = new Map<string, unknown[][]>();
  const rowsOf = (table: string) => expected.get(table)!;
  // The mails seeded beside the generic rows, by what they show.
  const mail: Record<string, string> = {};
  const tree: Record<string, string> = {};

  // Inserts a row into Postgres and expects it in the target; the columns
  // not given take their defaults on both sides, read back from Postgres.
  async function add(table: string, row: Record<string, Seeded>): Promise<void> {
    await insertRow(pg, table, row);
    const t = tables.find((x) => x.name === table)!;
    const key = t.primaryKey.map((k) => row[k]!);
    const where = t.primaryKey.map((k, i) => `"${k}" = ${key[i]!.sql.replace(/\$/g, `$${i + 1}`)}`).join(" AND ");
    const [stored] = await pg.unsafe(`SELECT ${sourceColumns(t).map((c) => sourceExpression(t.name, c)).join(", ")} FROM "${table}" WHERE ${where}`, key.map((k) => k.param));
    rowsOf(table).push(asCopied(t, Object.fromEntries(sourceColumns(t).map((c) => [c.name, c.name in row ? row[c.name]!.value : targetValue(c, stored[c.name])]))));
  }

  beforeAll(async () => {
    pgAdmin = new SQL(POSTGRES_URL!, { max: 1 });
    admin = Client.lazy(DATABASE_URL!);
    main = await databases(NAME, pgAdmin, admin);
    pg = new SQL(main.sourceUrl, { max: 1 });
    target = Client.lazy(main.targetUrl);
    tables = copyOrder(await target.describe());
    for (const [name, rows] of await seedEveryTable(pg, tables)) expected.set(name, rows);

    const user = String(rowsOf("users")[0]![0]);
    const userId: Seeded = { sql: "$::uuid", param: user, value: Uuid.parse(user) };

    // A tree of mailboxes whose children sort before their parents.
    const box = (id: string, name: string, parent: string | null) => {
      tree[name] = id;
      return add("mailboxes", { mailbox_id: { sql: "$::uuid", param: id, value: Uuid.parse(id) }, user_id: userId, name: text(name), parent_id: { sql: "$::uuid", param: parent, value: parent && Uuid.parse(parent) } });
    };
    await box("f0000000-0000-4000-8000-000000000001", "Archive", null);
    await box("a0000000-0000-4000-8000-000000000002", "Archive/2024", "f0000000-0000-4000-8000-000000000001");
    await box("10000000-0000-4000-8000-000000000003", "Archive/2024/Q1 — Grüße", "a0000000-0000-4000-8000-000000000002");
    await box("b0000000-0000-4000-8000-000000000004", "Archive/2025", "f0000000-0000-4000-8000-000000000001");

    // A mail with nested JSON, non-ASCII and a timestamp's microseconds.
    const mailRow = (name: string, fields: Record<string, Seeded>, id = uuid()) => {
      mail[name] = id.param as string;
      return add("mails", { mail_id: id, user_id: userId, ...fields });
    };
    await mailRow("rich", {
      message_id: text("<grüße-👋@example.com>"),
      subject: text("RE: Fwd[2]： Grüße  —  你好 👋 \"quoted\" 'single'"),
      date: time(1709251199123457n),
      html: text("<p>Ünïcødé ✓ 你好 👋</p>"),
      text: text("Ünïcødé ✓ 你好 👋\n\ttabs and\r\nnewlines"),
      from_address: jsonb([{ address: "ann@example.com", name: "Ann Ünïcode" }]),
      to_address: jsonb([{ address: "bob@example.com", name: null }, { address: "carol@example.com", name: "Carol, \"C\"" }]),
      cc_address: jsonb([]),
      attachments: jsonb([{ filename: "résumé.pdf", size: 12345, contentType: "application/pdf", meta: { pages: [1, 2, { note: "✓" }] } }]),
      insight: jsonb({ summary: "Ünïcødé", tags: ["a", { deep: [1, 2.5, null, true, { deeper: { deepest: [] } }] }], score: 0.1 }),
      reference_ids: jsonb(["<a@example.com>", "<b@example.com>"]),
      // Numbers the target writes otherwise than they were written (1.50 as
      // 1.5, 0.0000001 as 1e-7), one past 2^53, and a JSON null.
      spam_reasons: jsonText(`[{"rule": "BAYES", "score": 1.50, "e": 1E+2, "z": -0.0, "tiny": 0.0000001, "n": 12345678901234567890, "none": null, "tag": "n1"}]`),
      envelope_from: jsonText("null"),
      in_reply_to: text("<b@example.com>"),
      uid_domain: int(2147483647n, "integer"),
      modseq: int(9007199254740993n),
      rfc822_size: int(9007199254740993n),
    });
    // Text that starts with a byte order mark, which the client's reads drop
    // (its decoder doesn't set ignoreBOM) and its writes keep. The first mail
    // by key, so the resume below has it in the target before the run stops.
    const bom = "\uFEFF";
    await mailRow(
      "bom",
      {
        message_id: text("<bom@example.com>"),
        subject: text(`${bom}Subject after a BOM`),
        html: text(`${bom}<p>${bom}a body after a BOM</p>`),
        text: text(bom),
        from_text: text(`${bom}${bom}Ann <ann@example.com>`),
      },
      { sql: "$::uuid", param: "00000000-0000-4000-8000-0000000000fe", value: Uuid.parse("00000000-0000-4000-8000-0000000000fe") },
    );
    // Mails of several megabytes, and small ones around them.
    const body = (bytes: number, seedText: string) => fill(bytes, `${seedText} ünïcødé ✓ 你好 👋 lorem ipsum dolor sit amet. `);
    for (const [n, mb] of [3, 5, 8].entries()) {
      await mailRow(`big ${mb} MB`, {
        message_id: text(`<big-${mb}@example.com>`),
        html: text(`<html>${body(mb << 20, `html ${mb}`)}</html>`),
        text: text(body((mb << 20) / 4, `text ${mb}`)),
        attachments: jsonb(Array.from({ length: 200 }, (_, i) => ({ filename: `file ${i} ✓.bin`, size: i * 1024, parts: [i, { n }] }))),
        date: time(1709251199000001n + BigInt(n)),
      });
      for (let i = 0; i < 10; i++) await mailRow(`small ${n}.${i}`, { message_id: text(`<small-${n}-${i}@example.com>`), subject: text(`small ${i}`) });
    }

    // Each mail in a mailbox, by UID.
    let uid = 0n;
    for (const id of Object.values(mail)) {
      await add("mail_mailbox_uid", { user_id: userId, mailbox: text("INBOX"), mail_id: { sql: "$::uuid", param: id, value: Uuid.parse(id) }, uid: int(++uid) });
    }

    // What is left behind: the old server's markers, and the search vector
    // its trigger wrote.
    await pg.unsafe(`INSERT INTO schema_meta (key, value) VALUES ('schema_hash', '933087e50e7b0f84'), ('maintenance_hash', '5c0e3e8b8a322c67')`);
  }, 120_000);

  afterAll(async () => {
    target?.close();
    await pg?.close();
    await main?.drop();
    admin?.close();
    await pgAdmin?.close();
  });

  const jsonOf = async (db: Db, id: string, column: string): Promise<string | null> =>
    (await db.queryOne(Query.table("mails").key([Uuid.parse(id)]).select(column, col(column).cast(Type.Text)))).get(column) as string | null;
  const hexOf = async (db: Db, id: string, column: string): Promise<string> => {
    const row = await db.queryOne(Query.table("mails").key([Uuid.parse(id)]).select(column, col(column).cast(Type.Bytes)));
    return Buffer.from(row.get(column) as Uint8Array).toString("hex");
  };

  test("the schema has every table the server makes, each seeded, beside what is left behind", async () => {
    expect(tables.map((t) => t.name)).toEqual(ORDER);
    for (const t of tables) expect(rowsOf(t.name).length).toBeGreaterThanOrEqual(2);
    expect((await pg.unsafe("SELECT count(*)::int AS n FROM schema_meta"))[0].n).toBe(2);
    expect((await pg.unsafe("SELECT count(*)::int AS n FROM mails WHERE search_vector IS NOT NULL"))[0].n).toBe(rowsOf("mails").length);
  });

  test("the server's schema: the order, the columns copied, the keys the pre-check sizes", () => {
    const table = (name: string) => tables.find((t) => t.name === name)!;
    expect(tables.map((t) => [t.name, selfReferences(t)]).filter(([, s]) => s.length)).toEqual([["mailboxes", ["parent_id"]]]);
    const mails = sourceColumns(table("mails")).map((c) => c.name);
    expect(mails).toHaveLength(39);
    expect(mails).not.toContain("thread_subject_key");
    // Every row has one: the copy writes it.
    expect(table("mails").columns.find((c) => c.name === "thread_subject_key")).toMatchObject({ type: { kind: "text" }, nullable: false, default: null });
    // Postgres filed no sent mail into INBOX: the copy writes 0.
    expect(mails).not.toContain("uid_inbox");
    expect(table("mails").columns.find((c) => c.name === "uid_inbox")).toMatchObject({ type: { kind: "int" } });
    for (const t of tables.filter((x) => x.name !== "mails")) expect(sourceColumns(t)).toEqual(t.columns);
    expect(keyChecks(table("mails")).map((c) => c.name)).toEqual(["mails_user_message_unique", "mails_user_in_reply_to", "mails_recipient", "mails_sender", "mails_reference"]);
    expect(keyChecks(table("users")).map((c) => c.name)).toEqual(["users_username_key", "users_auth_sub_key", "users_email_lower"]);
    expect(keyChecks(table("mail_mailbox_uid")).map((c) => c.name)).toEqual(["mail_mailbox_uid_pkey", "mail_mailbox_uid_user_id_mailbox_uid_key", "mail_mailbox_uid_mail"]);
  });

  test("copies every table, value for value, and says so", async () => {
    const { stdout, stderr, code } = await copy(main.sourceUrl, main.targetUrl);
    expect(stderr).toBe("");
    expect(code).toBe(0);
    const lines = stdout.trim().split("\n");
    for (const t of tables) {
      const n = rowsOf(t.name).length;
      expect(lines).toContain(`copied ${t.name}: ${n} rows read, ${n} written`);
      expect(lines).toContain(`check ${t.name}: ${n} rows in Postgres, ${n} in hoie-database, the same`);
    }
    expect(stdout).not.toContain("schema_meta");
    const total = tables.reduce((n, t) => n + rowsOf(t.name).length, 0);
    expect(lines[lines.length - 1]).toBe(`every table copied and the same: ${tables.length} tables, ${total} rows`);
    // Against the values seeded, not only against Postgres read back.
    for (const t of tables) {
      const want = new Digest();
      for (const row of rowsOf(t.name)) want.add(row);
      expect({ table: t.name, digest: (await holds(target, t)).value }).toEqual({ table: t.name, digest: want.value });
    }
  }, 120_000);

  test("each side sizes a row as the copy counts it, and no page holds more than READ_BYTES but a larger row alone", async () => {
    // Postgres reckons each row's size, to plan its pages, as the bytes the
    // copy then has of it.
    for (const t of tables) {
      const raw: SourceRow[] = await pg.unsafe(`SELECT ${sourceColumns(t).map((c) => sourceExpression(t.name, c)).join(", ")}, ${sourceSize(t)} AS row_bytes FROM "${t.name}"`);
      expect({ table: t.name, sizes: raw.map((r) => Number(r.row_bytes)) }).toEqual({ table: t.name, sizes: raw.map((r) => bytesOf(rowValues(t, r))) });
    }
    const name = `${NAME}_paged`;
    const password = crypto.randomUUID();
    await admin.admin.createDatabase(name, password);
    const url = urlFor(DATABASE_URL!, name, password);
    const into = Client.lazy(url);
    // The bytes of each row of each page read, from Postgres and from the target.
    const pages: { side: "postgres" | "target"; bytes: number[] }[] = [];
    const recorded = (source: Source): Source => ({
      query: source.query,
      async *pages(sql, size) {
        const t = tables.find((x) => sql.includes(`FROM "${x.name}"`))!;
        for await (const page of source.pages(sql, size)) {
          if (!sql.includes(" AS row_bytes ")) pages.push({ side: "postgres", bytes: page.map((r) => bytesOf(rowValues(t, r))) });
          yield page;
        }
      },
    });
    // A value read from the target as the copy counts it (bytesOf): text,
    // read as its bytes, by them; JSON by its text, however it was read.
    const sizeOf = (kind: string, v: unknown) =>
      v instanceof Uint8Array ? v.length : kind === "json" && v !== null ? bytesOf([new JsonText(typeof v === "string" ? v : JSON.stringify(v))]) : bytesOf([v]);
    const reads = new Proxy(into, {
      get(db, key) {
        if (key === "query")
          return async (q: Query) => {
            const rows = await db.query(q);
            // Pages of rows only, not the sizes read to plan them.
            const t = tables.find((x) => x.columns.map((c) => c.name).join() === rows.columns.join());
            if (t) pages.push({ side: "target", bytes: [...rows].map((row) => row.values.reduce((n: number, v, i) => n + sizeOf(t.columns[i]!.type.kind, v), 0)) });
            return rows;
          };
        const v = Reflect.get(db, key, db);
        return typeof v === "function" ? v.bind(db) : v;
      },
    });
    try {
      await migrate(url);
      expect(await withSource(main.sourceUrl, (s) => migrateFromPostgres(recorded(s), reads, quiet()))).toMatchObject({ ok: true });
      for (const side of ["postgres", "target"]) {
        const read = pages.filter((p) => p.side === side);
        const over = read.filter((p) => p.bytes.length > 1 && p.bytes.reduce((a, b) => a + b, 0) > READ_BYTES);
        expect({ side, over }).toEqual({ side, over: [] });
        // The 5 and 8 MiB mails alone; pages of many rows otherwise.
        expect({ side, alone: read.filter((p) => p.bytes.length === 1 && p.bytes[0]! > READ_BYTES).length }).toEqual({ side, alone: 2 });
        expect(Math.max(...read.map((p) => p.bytes.length))).toBeGreaterThan(30);
      }
    } finally {
      into.close();
      await admin.admin.dropDatabaseIfExists(name);
    }
  }, 120_000);

  test("values keep what they held: JSON, non-ASCII, microseconds, a tree, big bodies", async () => {
    const one = async (id: string) => (await target.queryOne(Query.table("mails").key([Uuid.parse(id)]))).toObject();
    const rich = await one(mail.rich!);
    expect(rich.subject).toBe("RE: Fwd[2]： Grüße  —  你好 👋 \"quoted\" 'single'");
    expect(rich.text).toBe("Ünïcødé ✓ 你好 👋\n\ttabs and\r\nnewlines");
    expect(rich.date).toEqual(new Timestamp(1709251199123457n));
    expect(rich.to_address).toEqual([{ address: "bob@example.com", name: null }, { address: "carol@example.com", name: "Carol, \"C\"" }]);
    expect(rich.cc_address).toEqual([]);
    expect(rich.bcc_address).toBeNull();
    expect(rich.insight).toEqual({ summary: "Ünïcødé", tags: ["a", { deep: [1, 2.5, null, true, { deeper: { deepest: [] } }] }], score: 0.1 });
    expect(rich.uid_domain).toBe(2147483647);
    expect(rich.modseq).toBe(9007199254740993n);
    // Keyed as the server keys a subject: without its markers, its spaces
    // collapsed, lower-cased.
    const md5 = (text: string) => createHash("md5").update(text).digest("hex");
    expect(rich.thread_subject_key).toBe(md5(`grüße — 你好 👋 "quoted" 'single'`));

    // The indexes the server reads by hold the copied rows.
    const user = rich.user_id as Uuid;
    const by = async (index: string, value: string) => (await target.query(Query.table("mails").index(index, KeyRange.eq([user, value])).columns(["mail_id"]))).column().map(String);
    expect(await by("mails_recipient", "carol@example.com")).toEqual([mail.rich!]);
    expect(await by("mails_sender", "ann@example.com")).toEqual([mail.rich!]);
    expect(await by("mails_reference", "<a@example.com>")).toEqual([mail.rich!]);
    // A mail without threading headers, found by its subject's key, its
    // leading BOM whitespace to the key as to the server.
    expect(await by("mails_thread_subject", md5("subject after a bom"))).toEqual([mail.bom!]);

    for (const mb of [3, 5, 8]) {
      const [source] = await pg.unsafe(`SELECT html, text, md5(html) AS h FROM mails WHERE mail_id = $1`, [mail[`big ${mb} MB`]!]);
      const copied = await one(mail[`big ${mb} MB`]!);
      expect(Buffer.byteLength(copied.html as string)).toBe((mb << 20) + "<html></html>".length);
      expect(copied.html === source.html && copied.text === source.text).toBe(true);
    }

    const boxes = await target.query(Query.table("mailboxes").columns(["mailbox_id", "parent_id"]));
    const parentOf = new Map(boxes.rows.map((r) => [String(r.get("mailbox_id")), r.get("parent_id") === null ? null : String(r.get("parent_id"))]));
    expect(parentOf.get(tree.Archive!)).toBeNull();
    expect(parentOf.get(tree["Archive/2024"]!)).toBe(tree.Archive!);
    expect(parentOf.get(tree["Archive/2024/Q1 — Grüße"]!)).toBe(tree["Archive/2024"]!);
    expect(parentOf.get(tree["Archive/2025"]!)).toBe(tree.Archive!);
  });

  test("text that starts with a BOM is copied with it, and the check sees it", async () => {
    const id = mail.bom!;
    const [source] = await pg.unsafe(
      `SELECT encode(convert_to(subject, 'UTF8'), 'hex') AS subject, encode(convert_to(html, 'UTF8'), 'hex') AS html, encode(convert_to(text, 'UTF8'), 'hex') AS text, encode(convert_to(from_text, 'UTF8'), 'hex') AS from_text FROM mails WHERE mail_id = $1`,
      [id],
    );
    expect(source.subject.startsWith("efbbbf")).toBe(true);
    expect(source.text).toBe("efbbbf");
    for (const column of ["subject", "html", "text", "from_text"]) expect({ column, hex: await hexOf(target, id, column) }).toEqual({ column, hex: source[column] });
    // What the client's own read gives, and why the check doesn't use it.
    const read = (await target.queryOne(Query.table("mails").key([Uuid.parse(id)]).columns(["subject", "text"]))).toObject();
    expect(read).toEqual({ subject: "Subject after a BOM", text: "" });

    // The same mail without its BOMs: the check finds it.
    const t = tables.find((x) => x.name === "mails")!;
    await target.update(Update.table("mails").key([Uuid.parse(id)]).set("subject", "Subject after a BOM"));
    try {
      const { stderr, code } = await copy(main.sourceUrl, main.targetUrl);
      expect(code).toBe(1);
      expect(stderr).toContain(`check mails: ${rowsOf(t.name).length} rows in Postgres, ${rowsOf(t.name).length} in hoie-database, DIFFERENT`);
    } finally {
      await target.update(Update.table("mails").key([Uuid.parse(id)]).set("subject", "\uFEFFSubject after a BOM"));
    }
    expect(await hexOf(target, id, "subject")).toBe(source.subject);
  }, 120_000);

  test("a second run writes nothing and still finds every table the same", async () => {
    const { stdout, code } = await copy(main.sourceUrl, main.targetUrl);
    expect(code).toBe(0);
    for (const t of tables) expect(stdout).toContain(`copied ${t.name}: ${rowsOf(t.name).length} rows read, 0 written`);
  }, 120_000);

  test("the server finds nothing to change in the copy", async () => {
    const { stdout, stderr, code } = await run([SERVER, "migrate"], { DATABASE_URL: main.targetUrl });
    expect({ stdout, stderr, code }).toEqual({ stdout: "the schema is up to date\n", stderr: "", code: 0 });
  });

  test("a row that differs is reported, and the run exits 1", async () => {
    const t = tables.find((x) => x.name === "spam_allowlist")!;
    const row = rowsOf(t.name)[0]!;
    const key = [row[0] as Value];
    await target.update(Update.table(t.name).key(key).set("pattern", "changed"));
    try {
      const { stderr, code } = await copy(main.sourceUrl, main.targetUrl);
      expect(code).toBe(1);
      expect(stderr).toContain(`check spam_allowlist: 2 rows in Postgres, 2 in hoie-database, DIFFERENT`);
      expect(stderr.trim().split("\n").pop()).toBe(`1 of ${tables.length} tables differ`);
    } finally {
      await target.update(Update.table(t.name).key(key).set("pattern", row[t.columns.findIndex((c) => c.name === "pattern")] as Value));
    }
  }, 120_000);

  test("JSON that differs only past 2^53, or a JSON null that became NULL, is found", async () => {
    const key = [Uuid.parse(mail.rich!)];
    const json = (text: string) => new Expr({ kind: "value", value: { kind: "json", text } });
    const reasons = (await jsonOf(target, mail.rich!, "spam_reasons"))!;
    // The target writes JSON its own way, and keeps every digit.
    expect(reasons).toBe(`[{"e": 100, "n": 12345678901234567890, "z": 0.0, "tag": "n1", "none": null, "rule": "BAYES", "tiny": 1e-7, "score": 1.5}]`);
    expect(await jsonOf(target, mail.rich!, "envelope_from")).toBe("null");
    const n = rowsOf("mails").length;
    const changes: [string, Expr | null, Expr][] = [
      ["spam_reasons", json(reasons.replace("12345678901234567890", "12345678901234567000")), json(reasons)],
      ["envelope_from", null, json("null")],
    ];
    for (const [column, changed, held] of changes) {
      await target.update(Update.table("mails").key(key).set(column, changed));
      try {
        const { stderr, code } = await copy(main.sourceUrl, main.targetUrl);
        expect({ column, code }).toEqual({ column, code: 1 });
        expect(stderr).toContain(`check mails: ${n} rows in Postgres, ${n} in hoie-database, DIFFERENT`);
      } finally {
        await target.update(Update.table("mails").key(key).set(column, held));
      }
    }
    expect(await jsonOf(target, mail.rich!, "spam_reasons")).toBe(reasons);
  }, 120_000);

  test("a run stopped part way is run again, and finishes the copy", async () => {
    const name = `${NAME}_resume`;
    const password = crypto.randomUUID();
    await admin.admin.createDatabase(name, password);
    const url = urlFor(DATABASE_URL!, name, password);
    const into = Client.lazy(url);
    // Stops after `pages` pages of `table`, read two rows at a time.
    const stopping = (source: Source, table: string, pages: number): Source => ({
      query: source.query,
      async *pages(sql, size) {
        if (!sql.includes(`FROM "${table}"`)) return yield* source.pages(sql, size);
        let n = 0;
        for await (const page of source.pages(sql, () => 2)) {
          if (n++ === pages) throw new Error("the connection was lost");
          yield page;
        }
      },
    });
    try {
      await migrate(url);
      const n = (table: string) => rowsOf(table).length;
      const count = async (table: string) => (await into.query(Query.table(table).columns([tables.find((t) => t.name === table)!.columns[0]!.name]))).length;
      // The first run stops among the mailboxes, before any parent is set.
      await expect(withSource(main.sourceUrl, (s) => migrateFromPostgres(stopping(s, "mailboxes", 1), into, quiet()))).rejects.toThrow("the connection was lost");
      const boxes = await into.query(Query.table("mailboxes").columns(["parent_id"]));
      expect(boxes.column()).toEqual([null, null]);
      // The second writes the other mailboxes and every parent, and stops
      // among the mails.
      const second = quiet();
      await expect(withSource(main.sourceUrl, (s) => migrateFromPostgres(stopping(s, "mails", 3), into, second))).rejects.toThrow("the connection was lost");
      expect(second.lines).toContain(`copied mailboxes: ${n("mailboxes")} rows read, ${n("mailboxes") - 2} written`);
      expect(await count("mails")).toBe(6);
      expect(await hexOf(into, mail.bom!, "subject")).toBe(await hexOf(target, mail.bom!, "subject"));
      expect(await count("mail_mailbox_uid")).toBe(0);

      const { stdout, stderr, code } = await copy(main.sourceUrl, url);
      expect({ stderr, code }).toEqual({ stderr: "", code: 0 });
      const lines = stdout.trim().split("\n");
      expect(lines).toContain(`copied users: 2 rows read, 0 written`);
      expect(lines).toContain(`copied mailboxes: ${n("mailboxes")} rows read, 0 written`);
      expect(lines).toContain(`copied mails: ${n("mails")} rows read, ${n("mails") - 6} written`);
      expect(lines).toContain(`copied mail_mailbox_uid: ${n("mail_mailbox_uid")} rows read, ${n("mail_mailbox_uid")} written`);
      for (const t of tables) {
        expect(lines).toContain(`check ${t.name}: ${n(t.name)} rows in Postgres, ${n(t.name)} in hoie-database, the same`);
        const want = new Digest();
        for (const row of rowsOf(t.name)) want.add(row);
        expect({ table: t.name, digest: (await holds(into, t)).value }).toEqual({ table: t.name, digest: want.value });
      }
    } finally {
      into.close();
      await admin.admin.dropDatabaseIfExists(name);
    }
  }, 120_000);

  test("a target without the schema is refused, and the run exits 2", async () => {
    const empty = `${NAME}_empty`;
    const emptyPassword = crypto.randomUUID();
    await admin.admin.createDatabase(empty, emptyPassword);
    try {
      const { stderr, code } = await copy(main.sourceUrl, urlFor(DATABASE_URL!, empty, emptyPassword));
      expect({ stderr, code }).toEqual({ stderr: "the target has no tables: run `mail-server migrate` on it first\n", code: 2 });
    } finally {
      await admin.admin.dropDatabaseIfExists(empty);
    }
  });

  test("a column the target doesn't have is refused before anything is copied, and the run exits 2", async () => {
    await pg.unsafe("ALTER TABLE users ADD COLUMN nickname text");
    try {
      const { stdout, stderr, code } = await copy(main.sourceUrl, main.targetUrl);
      expect({ stdout, stderr, code }).toEqual({
        stdout: "",
        stderr: "the schemas differ, so nothing was copied:\n  - the source has a column users.nickname the target doesn't\n",
        code: 2,
      });
    } finally {
      await pg.unsafe("ALTER TABLE users DROP COLUMN nickname");
    }
  });

  test("schemas that differ otherwise stop it too; what is left behind doesn't", async () => {
    const columns: SourceRow[] = await pg.unsafe(
      "SELECT c.table_name, c.column_name, c.data_type FROM information_schema.columns c JOIN information_schema.tables t USING (table_schema, table_name) WHERE c.table_schema = current_schema() AND t.table_type = 'BASE TABLE'",
    );
    // Left behind, and not the target's own column, as Postgres has them.
    expect(columns).toContainEqual({ table_name: "schema_meta", column_name: "key", data_type: "text" });
    expect(columns).toContainEqual({ table_name: "mails", column_name: "search_vector", data_type: "tsvector" });
    expect(columns.some((r) => r.column_name === "thread_subject_key")).toBe(false);
    const source = (rows: SourceRow[]): Source => ({
      query: async (sql) => (sql.includes("information_schema") ? rows : []),
      async *pages() {
        throw new Error("past the schema check");
      },
    });
    const io = quiet();
    await expect(migrateFromPostgres(source(columns), target, io)).rejects.toThrow("past the schema check");
    const extra = [...columns, { table_name: "old_table", column_name: "id", data_type: "uuid" }];
    await expect(migrateFromPostgres(source(extra), target, io)).rejects.toThrow("the schemas differ, so nothing was copied:\n  - the source has a table old_table the target doesn't");
    const missing = columns.filter((r) => !(r.table_name === "users" && r.column_name === "username"));
    await expect(migrateFromPostgres(source(missing), target, io)).rejects.toThrow("the source has no column users.username");
    const retyped = columns.map((r) => (r.table_name === "mails" && r.column_name === "uid_domain" ? { ...r, data_type: "real" } : r));
    await expect(migrateFromPostgres(source(retyped), target, io)).rejects.toThrow("the source's mails.uid_domain is real and the target's int, which the copy doesn't convert");
    expect(io.lines).toEqual([]);
  });
});

describe.skipIf(!POSTGRES_URL || !DATABASE_URL)("values too long for the target's index keys", () => {
  let pgAdmin: SQL;
  let pg: SQL;
  let admin: Client;
  let target: Client;
  let keys: Awaited<ReturnType<typeof databases>>;
  let tables: Table[] = [];
  const user = crypto.randomUUID();
  const mailId = crypto.randomUUID();
  const id = () => crypto.randomUUID();
  const name = (table: string, key: string[]) => rowName(tables.find((t) => t.name === table)!, key);

  // Mails each with one value the server fits, `bytes` long: a Message-ID's
  // text inside its brackets (at most 1,798 bytes as it is), an address (at
  // most 1,800). A Message-ID in message_id or in_reply_to is at most 512
  // characters, so four bytes a character.
  const fits: { columns: string[]; insert: (bytes: number) => Promise<string> }[] = [
    {
      columns: ["message_id"],
      insert: async (bytes) => {
        const m = id();
        await pg`INSERT INTO mails (mail_id, user_id, message_id) VALUES (${m}, ${user}, ${fill(bytes, "😀")})`;
        return m;
      },
    },
    {
      columns: ["in_reply_to"],
      insert: async (bytes) => {
        const m = id();
        await pg`INSERT INTO mails (mail_id, user_id, message_id, in_reply_to) VALUES (${m}, ${user}, ${`<i${bytes}@x>`}, ${`<${fill(bytes, "😀")}>`})`;
        return m;
      },
    },
    {
      columns: ["reference_ids"],
      insert: async (bytes) => {
        const m = id();
        await pg`INSERT INTO mails (mail_id, user_id, message_id, reference_ids) VALUES (${m}, ${user}, ${`<f${bytes}@x>`}, ${["<short@x>", `<${fill(bytes, "ü")}>`, 7]}::jsonb)`;
        return m;
      },
    },
    {
      columns: ["from_address"],
      insert: async (bytes) => {
        const m = id();
        // Beside it, a number past 2^53, which the fitted document keeps.
        const doc = `[{"name": "x"}, {"address": "${fill(bytes, "✓")}", "name": "y", "n": 12345678901234567890}]`;
        await pg`INSERT INTO mails (mail_id, user_id, message_id, from_address) VALUES (${m}, ${user}, ${`<s${bytes}@x>`}, ${doc}::text::jsonb)`;
        return m;
      },
    },
    {
      // Four lists in one mail.
      columns: ["to_address", "cc_address", "bcc_address", "envelope_to"],
      insert: async (bytes) => {
        const m = id();
        const list = (unit: string) => [{ address: "short@x", name: null }, { address: fill(bytes, unit) }];
        await pg`INSERT INTO mails (mail_id, user_id, message_id, to_address, cc_address, bcc_address, envelope_to) VALUES (${m}, ${user}, ${`<r${bytes}@x>`}, ${list("a")}::jsonb, ${list("é")}::jsonb, ${list("€")}::jsonb, ${list("😀")}::jsonb)`;
        return m;
      },
    },
  ];

  // Rows of each table whose key in the named indexes a value lengthens, the
  // key `bytes` long: values the copy doesn't fit. The key's other parts, as
  // the target writes them, are taken off. Each returns the row's primary key.
  const probes: { table: string; indexes: string[]; insert: (bytes: number) => Promise<string[]> }[] = [
    {
      table: "mails",
      indexes: ["mails_reference"],
      // Not a string, so not fitted: its JSON text, `{"id": "…"}`, is keyed.
      // user_id 17, the text and 3, mail_id 17.
      insert: async (bytes) => {
        const m = id();
        await pg`INSERT INTO mails (mail_id, user_id, message_id, reference_ids) VALUES (${m}, ${user}, ${`<o${bytes}@x>`}, ${[{ id: fill(bytes - 37 - 10) }]}::jsonb)`;
        return [m];
      },
    },
    {
      table: "mail_mailbox_uid",
      indexes: ["mail_mailbox_uid_user_id_mailbox_uid_key"],
      // user_id, mailbox, uid, then the primary key: user_id, mailbox, mail_id.
      insert: async (bytes) => {
        const mailbox = fill((bytes - 66) / 2, "é");
        await pg`INSERT INTO mail_mailbox_uid (user_id, mailbox, mail_id, uid) VALUES (${user}, ${mailbox}, ${mailId}, ${bytes})`;
        return [user, mailbox, mailId];
      },
    },
    {
      table: "spam_allowlist",
      indexes: ["spam_allowlist_user_id_pattern_key", "spam_allowlist_user_lower"],
      insert: async (bytes) => {
        const a = id();
        await pg`INSERT INTO spam_allowlist (allowlist_id, user_id, pattern) VALUES (${a}, ${user}, ${fill(bytes - 37, "a")})`;
        return [a];
      },
    },
    {
      table: "sessions",
      indexes: ["sessions_auth_sid"],
      // auth_sid and 3, then session_id and 3.
      insert: async (bytes) => {
        const s = `s${bytes}`;
        await pg`INSERT INTO sessions (session_id, session_user_id, session_username, session_email, auth_sid) VALUES (${s}, ${user}, 'u', 'e', ${fill(bytes - 6 - s.length)})`;
        return [s];
      },
    },
    {
      table: "mailgun_events",
      indexes: ["mailgun_events_pkey"],
      insert: async (bytes) => {
        const e = fill(bytes - 3);
        await pg`INSERT INTO mailgun_events (event_id, event, occurred_at, raw) VALUES (${e}, 'delivered', now(), '{}')`;
        return [e];
      },
    },
    {
      table: "users",
      indexes: ["users_auth_sub_key"],
      insert: async (bytes) => {
        const u = id();
        await pg`INSERT INTO users (user_id, username, auth_sub) VALUES (${u}, ${`u${bytes}`}, ${fill(bytes - 20)})`;
        return [u];
      },
    },
    {
      table: "mail_uid_counters",
      indexes: ["mail_uid_counters_pkey"],
      // user_id 17, uid_kind and 3, uid_scope and 3, sent 2.
      insert: async (bytes) => {
        const scope = fill(bytes - 25 - "domain".length);
        await pg`INSERT INTO mail_uid_counters (user_id, uid_kind, uid_scope, sent, last_uid) VALUES (${user}, 'domain', ${scope}, ${bytes % 2 === 0}, 1)`;
        return [user, "domain", scope, String(bytes % 2 === 0)];
      },
    },
  ];
  const fitted: { mail: string; columns: string[] }[] = [];
  const over: { table: string; indexes: string[]; key: string[]; bytes: number }[] = [];

  beforeAll(async () => {
    pgAdmin = new SQL(POSTGRES_URL!, { max: 1 });
    admin = Client.lazy(DATABASE_URL!);
    keys = await databases(`${NAME}_keys`, pgAdmin, admin);
    pg = new SQL(keys.sourceUrl, { max: 1 });
    target = Client.lazy(keys.targetUrl);
    tables = await target.describe();
    await pg`INSERT INTO users (user_id, username) VALUES (${user}, 'keys')`;
    await pg`INSERT INTO mails (mail_id, user_id, message_id) VALUES (${mailId}, ${user}, '<keys@x>')`;
  }, 120_000);

  afterAll(async () => {
    target?.close();
    await pg?.close();
    await keys?.drop();
    admin?.close();
    await pgAdmin?.close();
  });

  // A mail's fitted columns as text, as Postgres has them and as the target
  // does: JSON as its text, every digit kept.
  const both = async (mail: string, columns: string[]) => {
    const [source] = await pg.unsafe(`SELECT ${columns.map((c) => `"${c}"::text AS "${c}"`).join(", ")} FROM mails WHERE mail_id = $1`, [mail]);
    const copied = await target.queryOne(columns.reduce((q, c) => q.select(c, col(c).cast(Type.Text)), Query.table("mails").key([Uuid.parse(mail)])));
    return columns.map((c) => ({ column: c, source: source[c] as string, target: copied.get(c) as string }));
  };
  // A JSON list fitted, its numbers kept digit for digit, and written as
  // Postgres writes jsonb, which the target writes alike.
  const rawJson = (JSON as unknown as { rawJSON(text: string): unknown }).rawJSON;
  const fitJson = async (text: string, fit: (entry: unknown) => unknown) => {
    const doc = JSON.parse(text, (_key, v, context?: { source?: string }) => (typeof v === "number" ? rawJson(context!.source!) : v)) as unknown[];
    const [row] = await pg.unsafe("SELECT $1::text::jsonb::text AS t", [JSON.stringify(doc.map(fit))]);
    return row.t as string;
  };
  const fitEntry = (entry: unknown) => (entry && typeof entry === "object" && typeof (entry as { address?: unknown }).address === "string" ? { ...entry, address: fitAddress((entry as { address: string }).address) } : entry);

  test("values at the fit's limits, and keys of exactly 1,900 bytes, are copied as they are", async () => {
    const at = await Promise.all(fits.map(async (f) => ({ mail: await f.insert(f.columns[0] === "from_address" || f.columns[0] === "to_address" ? 1800 : 1798), columns: f.columns })));
    for (const p of probes) await p.insert(1900);
    const { stdout, stderr, code } = await copy(keys.sourceUrl, keys.targetUrl);
    expect({ stderr, code }).toEqual({ stderr: "", code: 0 });
    expect(stdout).not.toContain("fitted");
    expect(stdout).toContain(`check mails: ${2 + fits.length} rows in Postgres, ${2 + fits.length} in hoie-database, the same`);
    // Text for text, a number past 2^53 among them.
    for (const { mail, columns } of at) {
      for (const { column, source, target: copied } of await both(mail, columns)) expect({ column, copied }).toEqual({ column, copied: source });
    }
  }, 60_000);

  test("a value past them is fitted as the server fits it, the row listed, and the copy still checks", async () => {
    for (const f of fits) {
      const bytes = f.columns[0] === "from_address" || f.columns[0] === "to_address" ? 1801 : 1799;
      fitted.push({ mail: await f.insert(bytes), columns: f.columns });
    }
    const { stdout, stderr, code } = await copy(keys.sourceUrl, keys.targetUrl);
    expect({ stderr, code }).toEqual({ stderr: "", code: 0 });
    const lines = stdout.trim().split("\n");
    const listed = fitted.map((f) => `  - ${name("mails", [f.mail])}: ${f.columns.join(", ")}`).sort();
    expect(lines.slice(0, 1 + fitted.length)).toEqual([`${fitted.length} rows are fitted to hoie-database's index keys, as the server fits them:`, ...listed]);
    const mails = 2 + 2 * fits.length;
    expect(lines).toContain(`copied mails: ${mails} rows read, ${fits.length} written, ${fits.length} fitted`);
    expect(lines).toContain(`check mails: ${mails} rows in Postgres, ${mails} in hoie-database, the same`);
    expect(lines[lines.length - 1]).toStartWith("every table copied and the same");
    // The target holds what the server would have written.
    for (const { mail, columns } of fitted) {
      for (const { column, source, target: copied } of await both(mail, columns)) {
        const want =
          column === "message_id" || column === "in_reply_to"
            ? fitMessageId(source)
            : column === "reference_ids"
              ? await fitJson(source, (e) => (typeof e === "string" ? fitMessageId(e) : e))
              : await fitJson(source, fitEntry);
        expect({ column, copied }).toEqual({ column, copied: want });
        expect(copied).not.toBe(source);
      }
    }
    // The number past 2^53 beside the fitted address, kept.
    expect((await both(fitted.find((f) => f.columns[0] === "from_address")!.mail, ["from_address"]))[0]!.target).toContain(`"n": 12345678901234567890`);
    // Run again: nothing to write, the rows still listed and the same.
    const again = await copy(keys.sourceUrl, keys.targetUrl);
    expect(again.code).toBe(0);
    expect(again.stdout).toContain(`copied mails: ${mails} rows read, 0 written, ${fits.length} fitted`);
    expect(again.stdout).toContain(`check mails: ${mails} rows in Postgres, ${mails} in hoie-database, the same`);
  }, 60_000);

  test("keys the fit leaves too long are listed before anything is copied, and the run exits 1", async () => {
    // A mailbox is twice in its key: one byte more takes two.
    for (const p of probes) {
      const bytes = p.table === "mail_mailbox_uid" ? 1902 : 1901;
      over.push({ table: p.table, indexes: p.indexes, key: await p.insert(bytes), bytes });
    }
    const { stdout, stderr, code } = await copy(keys.sourceUrl, keys.targetUrl);
    expect(code).toBe(1);
    expect(stdout).toBe("");
    const lines = stderr.trim().split("\n");
    const want = over.flatMap((o) => o.indexes.map((index) => `  - ${name(o.table, o.key)}: a key of ${o.bytes} bytes in ${index}, which takes 1900`)).sort();
    expect(lines[0]).toBe(`${want.length} keys are longer than hoie-database takes, so nothing was copied:`);
    expect(lines.slice(1).sort()).toEqual(want);
  }, 60_000);

  test("each row the check lists is one the target refuses, and the refusal names it", async () => {
    // Without the check, the copy stops at each in turn.
    const unchecked = (source: Source): Source => ({ query: (sql) => (sql.includes("AS sized") ? Promise.resolve([]) : source.query(sql)), pages: source.pages });
    const refused: string[] = [];
    for (let i = 0; i <= over.length; i++) {
      const outcome = await withSource(keys.sourceUrl, (s) => migrateFromPostgres(unchecked(s), target, quiet())).catch((e: unknown) => e);
      if (!(outcome instanceof Refused)) {
        expect(outcome).toMatchObject({ ok: true });
        break;
      }
      const row = over.find((o) => outcome.message.startsWith(`the target refused ${name(o.table, o.key)}: KeyTooLong: `));
      expect({ message: outcome.message, found: row !== undefined }).toMatchObject({ found: true });
      refused.push(name(row!.table, row!.key));
      const t = tables.find((x) => x.name === row!.table)!;
      await pg.unsafe(`DELETE FROM "${t.name}" WHERE ${t.primaryKey.map((k, n) => `"${k}"::text = $${n + 1}`).join(" AND ")}`, row!.key);
    }
    expect(refused.sort()).toEqual(over.map((o) => name(o.table, o.key)).sort());
  }, 120_000);

  test("a row the target refuses for another reason stops the copy, named, and the run exits 1", async () => {
    let deep: unknown = 1;
    for (let i = 0; i < 101; i++) deep = [deep];
    const m = crypto.randomUUID();
    await pg`INSERT INTO mails (mail_id, user_id, message_id, insight) VALUES (${m}, ${user}, '<deep@x>', ${deep}::jsonb)`;
    try {
      const { stderr, code } = await copy(keys.sourceUrl, keys.targetUrl);
      expect(code).toBe(1);
      expect(stderr).toBe(`the target refused mails mail_id="${m}": OutOfRange: JSON nested more than 100 levels deep\n`);
    } finally {
      await pg`DELETE FROM mails WHERE mail_id = ${m}`;
      await target.delete(Delete.from("mails").key([Uuid.parse(m)])).catch(() => {});
    }
  }, 60_000);
});

// Postgres reads each literal back as the text it was made of.
test.skipIf(!POSTGRES_URL)("a key's literal is read by Postgres as its text", async () => {
  const texts = ["plain", "it's", "a\\b", "\\'", "'\\", "\\\\''", "\\n is not a newline", "\\x41", "E'x'", "Grüße 👋\n\ttab", "﻿bom", ""];
  const [row] = await withSource(POSTGRES_URL!, (s) => s.query(`SELECT ${texts.map((t, i) => `${keyLiteral(t)}::text AS "t${i}"`).join(", ")}`));
  expect(texts.map((_, i) => row![`t${i}`])).toEqual(texts);
});

describe.skipIf(!POSTGRES_URL || !DATABASE_URL)("two phases: live, then sync", () => {
  let pgAdmin: SQL;
  let pg: SQL;
  let admin: Client;
  let db: Awaited<ReturnType<typeof databases>>;
  let tables: Table[] = [];
  let dir = "";
  const made: string[] = [];
  // Rows the changes below act on.
  const id = () => crypto.randomUUID();
  const [ann, bob, dave, erin, swapA, swapB] = [id(), id(), id(), id(), id(), id()];
  const [inbox, archive, archive2024, archive2025] = [id(), id(), id(), id()];
  const annMails = Array.from({ length: 12 }, id);
  const [bigMail, erinKept, erinLost] = [id(), id(), id()];

  const env = (target: string) => ({ SOURCE_POSTGRES_URL: db.sourceUrl, TARGET_DATABASE_URL: target });
  const live = (target: string, state: string) => run([process.execPath, SCRIPT, "live", state], env(target));
  const sync = (target: string, state: string) => run([process.execPath, SCRIPT, "sync", state], env(target));
  const count = async (table: string): Promise<number> => (await pg.unsafe(`SELECT count(*)::int AS n FROM "${table}"`))[0].n;

  // A new target, its schema made by the server.
  async function newTarget(label: string): Promise<string> {
    const name = `${NAME}_${label}`;
    const password = crypto.randomUUID();
    await admin.admin.createDatabase(name, password);
    made.push(name);
    const url = urlFor(DATABASE_URL!, name, password);
    await migrate(url);
    return url;
  }

  // The tables whose rows the target doesn't hold as Postgres does: every
  // row of each, digested on both sides, Postgres's as the copy writes it.
  async function differences(url: string): Promise<{ table: string; postgres: number; target: number }[]> {
    const into = Client.lazy(url);
    try {
      const found = [];
      for (const t of tables) {
        const want = new Digest();
        const names = t.columns.map((c) => c.name);
        for (const raw of await pg.unsafe(`SELECT ${sourceColumns(t).map((c) => sourceExpression(t.name, c)).join(", ")} FROM "${t.name}"`)) {
          const values = rowValues(t, raw);
          fitRow(t.name, names, values);
          want.add(values);
        }
        const got = await holds(into, t);
        if (got.count !== want.count || got.value !== want.value) found.push({ table: t.name, postgres: want.count, target: got.count });
      }
      return found;
    } finally {
      into.close();
    }
  }

  const mailRow = (mail: string, user: string, messageId: string, subject = "", html = "") =>
    pg`INSERT INTO mails (mail_id, user_id, message_id, subject, html) VALUES (${mail}, ${user}, ${messageId}, ${subject}, ${html})`;
  const inBox = (user: string, mail: string, uid: number) => pg`INSERT INTO mail_mailbox_uid (user_id, mailbox, mail_id, uid) VALUES (${user}, 'INBOX', ${mail}, ${uid})`;
  const box = (mailbox: string, user: string, name: string, parent: string | null) =>
    pg`INSERT INTO mailboxes (mailbox_id, user_id, name, parent_id) VALUES (${mailbox}, ${user}, ${name}, ${parent})`;

  beforeAll(async () => {
    pgAdmin = new SQL(POSTGRES_URL!, { max: 1 });
    admin = Client.lazy(DATABASE_URL!);
    db = await databases(`${NAME}_phases`, pgAdmin, admin);
    pg = new SQL(db.sourceUrl, { max: 1 });
    const described = Client.lazy(db.targetUrl);
    try {
      tables = copyOrder(await described.describe());
    } finally {
      described.close();
    }
    dir = mkdtempSync(path.join(tmpdir(), "mail-phases-"));
    await seedEveryTable(pg, tables);
    for (const [user, name] of [[ann, "ann"], [bob, "bob"], [dave, "dave"], [erin, "erin"], [swapA, "swap-a"], [swapB, "swap-b"]] as const) {
      await pg`INSERT INTO users (user_id, username) VALUES (${user}, ${name})`;
    }
    await box(inbox, ann, "INBOX", null);
    await box(archive, ann, "Archive", null);
    await box(archive2024, ann, "Archive/2024", archive);
    await box(archive2025, ann, "Archive/2025", archive);
    for (const [i, mail] of annMails.entries()) {
      await mailRow(mail, ann, `<ann-${i}@x>`, `mail ${i}`);
      await inBox(ann, mail, i + 1);
    }
    // A mail of a few megabytes, so that live takes a while.
    await mailRow(bigMail, ann, "<big@x>", "big", `<p>${"Grüße 👋 ".repeat(400_000)}</p>`);
    await inBox(ann, bigMail, 100);
    await mailRow(erinKept, erin, "<erin-kept@x>");
    await mailRow(erinLost, erin, "<erin-lost@x>");
    await inBox(erin, erinKept, 1);
    await inBox(erin, erinLost, 2);
  }, 120_000);

  afterAll(async () => {
    for (const name of made) await admin?.admin.dropDatabaseIfExists(name).catch(() => {});
    await pg?.close();
    await db?.drop();
    admin?.close();
    await pgAdmin?.close();
    if (dir) rmSync(dir, { recursive: true, force: true });
  });

  test("live, then sync with nothing changed: nothing to apply, and every table the same", async () => {
    // Ids are written as Postgres gave them: no table numbers its rows.
    expect(tables.flatMap((t) => t.columns.filter((c) => c.autoIncrement).map((c) => `${t.name}.${c.name}`))).toEqual([]);
    const target = await newTarget("quiet");
    const state = path.join(dir, "quiet");
    const first = await live(target, state);
    expect({ stderr: first.stderr, code: first.code }).toEqual({ stderr: "", code: 0 });
    const rows = await Promise.all(tables.map((t) => count(t.name)));
    expect(first.stdout.trim().split("\n").slice(-2)).toEqual([
      `every table copied and the same: ${tables.length} tables, ${rows.reduce((a, b) => a + b, 0)} rows`,
      `wrote ${state}: once the server is stopped, run sync ${state}`,
    ]);
    // Only its owner reads it; it has each row's key and xmin.
    expect(statSync(state).mode & 0o777).toBe(0o600);
    expect(existsSync(`${state}.tmp`)).toBe(false);
    const doc = JSON.parse(readFileSync(state, "utf8"));
    const into = Client.lazy(target);
    try {
      expect({ version: doc.version, schema: doc.schema, tables: Object.keys(doc.tables) }).toEqual({ version: 1, schema: schemaFingerprint(await into.describe()), tables: ORDER });
    } finally {
      into.close();
    }
    tables.forEach((t, i) => expect({ table: t.name, rows: doc.tables[t.name].length }).toEqual({ table: t.name, rows: rows[i] }));
    const [user] = await pg`SELECT xmin::text AS xmin FROM users WHERE user_id = ${ann}`;
    expect(doc.tables.users).toContainEqual([[`u${ann}`], user.xmin]);
    const [uid] = await pg`SELECT xmin::text AS xmin FROM mail_mailbox_uid WHERE mail_id = ${bigMail}`;
    expect(doc.tables.mail_mailbox_uid).toContainEqual([[`u${ann}`, "sINBOX", `u${bigMail}`], uid.xmin]);

    const second = await sync(target, state);
    expect(second).toEqual({
      stdout: [
        ...tables.map((t) => `sync ${t.name}: 0 new, 0 changed, 0 removed`),
        ...tables.map((t, i) => `check ${t.name}: ${rows[i]} rows in Postgres, ${rows[i]} in hoie-database, the same`),
        `every change copied and the same: ${tables.length} tables, 0 new, 0 changed, 0 removed`,
        "",
      ].join("\n"),
      stderr: "",
      code: 0,
    });
    expect(await differences(target)).toEqual([]);
  }, 120_000);

  test("live, then Postgres changes, then sync: the target holds what Postgres does", async () => {
    const target = await newTarget("changes");
    const state = path.join(dir, "changes");
    expect((await live(target, state)).code).toBe(0);
    const [carol, dave2, frank, old, carolBox, carolMail, annAgain, fitted, domain] = [id(), id(), id(), id(), id(), id(), id(), id(), id()];
    // The generic rows' second user, which every generic child of a user
    // points at, and the generic session and counter of the first.
    const [genericUser] = (await pg`SELECT user_id::text AS v FROM users WHERE username LIKE '1%'`).map((r: SourceRow) => String(r.v));
    const [session] = (await pg`SELECT session_id AS v FROM sessions WHERE session_id LIKE '0%'`).map((r: SourceRow) => String(r.v));

    // New rows, a new parent with new children among them, and a mail with
    // an address the copy fits.
    await pg`INSERT INTO users (user_id, username) VALUES (${carol}, 'carol')`;
    await box(carolBox, carol, "INBOX", null);
    await mailRow(carolMail, carol, "<carol@x>", "hello");
    await inBox(carol, carolMail, 1);
    await pg`INSERT INTO spam_allowlist (allowlist_id, user_id, pattern) VALUES (${id()}, ${carol}, '*@friend.example')`;
    await pg`INSERT INTO domains (domain_id, name, user_id) VALUES (${domain}, 'ann.example', ${ann})`;
    await pg`INSERT INTO domain_roles (domain_id, user_id, role) VALUES (${domain}, ${carol}, 'viewer')`;
    const long = `${"x".repeat(1850)}@example.com`;
    await pg`INSERT INTO mails (mail_id, user_id, message_id, from_address) VALUES (${fitted}, ${ann}, '<fitted@x>', ${[{ address: long, name: "Long" }]}::jsonb)`;
    // Keys with a quote, a backslash and a BOM, read back by them.
    await pg`INSERT INTO sessions (session_id, session_user_id, session_username, session_email) VALUES (${"﻿it's a \\ session"}, ${ann}, 'ann', 'ann@x')`;
    await pg`INSERT INTO mailgun_events (event_id, event, occurred_at, raw) VALUES (${"ev'\\1"}, 'delivered', now(), '{"n": 12345678901234567890}')`;

    // Changed rows: a reference to its own table set to a new row, a
    // subject (and so its key), a big body, keys with quotes.
    await box(old, ann, "Old", null);
    await pg`UPDATE mailboxes SET parent_id = ${old} WHERE mailbox_id = ${archive2025}`;
    await pg`UPDATE mails SET read = true, subject = 'Re: changed' WHERE mail_id = ${annMails[1]!}`;
    await pg`UPDATE mails SET html = html || 'more' WHERE mail_id = ${bigMail}`;
    await pg`UPDATE users SET email = 'bob@x' WHERE user_id = ${bob}`;
    await pg`UPDATE sessions SET session_email = 'changed' WHERE session_id = ${session!}`;
    await pg`UPDATE mail_uid_counters SET last_uid = last_uid + 1 WHERE uid_scope LIKE '0%'`;

    // Removed rows: a parent whose children Postgres removed with it (a
    // mailbox and its child; a user and a row of each table under it).
    await pg`DELETE FROM mailboxes WHERE mailbox_id = ${archive}`;
    await pg`DELETE FROM users WHERE user_id = ${genericUser!}`;

    // A removed row's unique value taken by a new one: a username, and a
    // Message-ID received again.
    await pg`DELETE FROM users WHERE user_id = ${dave}`;
    await pg`INSERT INTO users (user_id, username) VALUES (${dave2}, 'dave')`;
    await pg`DELETE FROM mails WHERE mail_id = ${annMails[2]!}`;
    await mailRow(annAgain, ann, "<ann-2@x>", "again");
    await inBox(ann, annAgain, 1000);

    // A child moved to a new parent, then its old parent removed.
    await pg`INSERT INTO users (user_id, username) VALUES (${frank}, 'frank')`;
    await pg`UPDATE mails SET user_id = ${frank} WHERE mail_id = ${erinKept}`;
    await pg`UPDATE mail_mailbox_uid SET user_id = ${frank} WHERE mail_id = ${erinKept}`;
    await pg`DELETE FROM users WHERE user_id = ${erin}`;

    const { stdout, stderr, code } = await sync(target, state);
    expect({ stderr, code }).toEqual({ stderr: "", code: 0 });
    const lines = stdout.trim().split("\n");
    // [new, changed, removed]
    const want: Record<string, [number, number, number]> = {
      mail_uid_counters: [0, 1, 0],
      mailgun_events: [1, 0, 0],
      sessions: [1, 1, 0],
      // carol, dave again, frank; bob; the generic user, dave, erin
      users: [3, 1, 3],
      domain_claims: [0, 0, 1],
      domains: [1, 0, 1],
      former_domains: [0, 0, 1],
      // carol's INBOX, Old; Archive/2025; Archive, Archive/2024, the generic one
      mailboxes: [2, 1, 3],
      // carol's, the fitted one, ann-2 again; a subject, a body, erin's kept; ann-2, the generic one, erin's lost
      mails: [3, 3, 3],
      push_subscriptions: [0, 0, 1],
      spam_allowlist: [1, 0, 1],
      spam_training: [0, 0, 1],
      domain_roles: [1, 0, 1],
      // carol's, ann-2 again's, erin's kept under frank; ann-2's, the generic one, erin's lost, erin's kept under erin
      mail_mailbox_uid: [3, 0, 4],
    };
    expect(lines.slice(0, tables.length)).toEqual(tables.map((t) => `sync ${t.name}: ${want[t.name]![0]} new, ${want[t.name]![1]} changed, ${want[t.name]![2]} removed`));
    expect(lines.slice(tables.length, tables.length + 2)).toEqual([`1 rows are fitted to hoie-database's index keys, as the server fits them:`, `  - mails mail_id="${fitted}": from_address`]);
    const rows = await Promise.all(tables.map((t) => count(t.name)));
    expect(lines.slice(tables.length + 2)).toEqual([
      ...tables.map((t, i) => `check ${t.name}: ${rows[i]} rows in Postgres, ${rows[i]} in hoie-database, the same`),
      `every change copied and the same: ${tables.length} tables, 16 new, 7 changed, 20 removed`,
    ]);
    expect(await differences(target)).toEqual([]);
    // The tree as Postgres has it, its pointer set last.
    const into = Client.lazy(target);
    try {
      expect(String((await into.queryOne(Query.table("mailboxes").key([Uuid.parse(archive2025)]))).get("parent_id"))).toBe(old);
    } finally {
      into.close();
    }
  }, 120_000);

  test("rows Postgres writes while live reads it are copied by the sync, and the target holds what Postgres does", async () => {
    const target = await newTarget("busy");
    const state = path.join(dir, "busy");
    const writer = new SQL(db.sourceUrl, { max: 1 });
    let stop = false;
    const written: number[] = [];
    const busy = (async () => {
      const mine: string[] = [];
      for (let i = 0; !stop; i++) {
        mine.push(id());
        await writer`INSERT INTO mails (mail_id, user_id, message_id, subject) VALUES (${mine[i]!}, ${ann}, ${`<busy-${i}@x>`}, ${`busy ${i}`})`;
        await writer`INSERT INTO mail_mailbox_uid (user_id, mailbox, mail_id, uid) VALUES (${ann}, 'INBOX', ${mine[i]!}, ${10_000 + i})`;
        // Each mail changed once, five writes on, so that a version read
        // apart from its row is never made right by a later change; and
        // every third removed five writes later still.
        if (i >= 5) await writer`UPDATE mails SET read = true, subject = ${`busy ${i - 5}, changed`} WHERE mail_id = ${mine[i - 5]!}`;
        if (i >= 10 && i % 3 === 0) await writer`DELETE FROM mails WHERE mail_id = ${mine[i - 10]!}`;
        await writer`UPDATE mailboxes SET uid_next = uid_next + 1 WHERE mailbox_id = ${inbox}`;
        if (i % 5 === 4) await writer`INSERT INTO mailboxes (mailbox_id, user_id, name, parent_id) VALUES (${id()}, ${ann}, ${`busy ${i}`}, ${inbox})`;
        written.push(performance.now());
      }
    })();
    let during = 0;
    try {
      // Rows made before live's snapshot, changed while it reads.
      await Bun.sleep(100);
      const started = performance.now();
      const first = await live(target, state);
      during = written.filter((t) => t > started && t < performance.now()).length;
      expect({ stderr: first.stderr, code: first.code }).toEqual({ stderr: "", code: 0 });
    } finally {
      stop = true;
      await busy;
      await writer.close();
    }
    expect(during).toBeGreaterThan(20);
    const { stdout, stderr, code } = await sync(target, state);
    expect({ stderr, code }).toEqual({ stderr: "", code: 0 });
    expect(stdout).toMatch(/^sync mails: [1-9]\d* new, [1-9]\d* changed, \d+ removed$/m);
    expect(stdout).toMatch(/^sync mailboxes: \d+ new, 1 changed, 0 removed$/m);
    expect(await differences(target)).toEqual([]);
  }, 120_000);

  test("two rows that swap a unique value can't be written: the sync exits 1 and names both", async () => {
    const target = await newTarget("swap");
    const state = path.join(dir, "swap");
    expect((await live(target, state)).code).toBe(0);
    await pg.unsafe(
      `BEGIN; UPDATE users SET username = 'swap-tmp' WHERE user_id = '${swapA}'; UPDATE users SET username = 'swap-a' WHERE user_id = '${swapB}'; UPDATE users SET username = 'swap-b' WHERE user_id = '${swapA}'; COMMIT`,
    );
    const { stdout, stderr, code } = await sync(target, state);
    expect(code).toBe(1);
    expect(stdout.trim().split("\n")).toEqual(tables.map((t) => `sync ${t.name}: 0 new, ${t.name === "users" ? 2 : 0} changed, 0 removed`));
    const lines = stderr.trim().split("\n");
    expect(lines[0]).toBe("2 changes couldn't be applied, so the sync is incomplete:");
    expect(lines.slice(1).sort()).toEqual(
      [swapA, swapB].map((user) => `  - write users user_id="${user}": UniqueViolation on users_username_key: a row of "users" with this key already exists`).sort(),
    );
  }, 120_000);

  test("the sync's check finds a row the target lost, and a row written otherwise than Postgres has it", async () => {
    const target = await newTarget("checked");
    const state = path.join(dir, "checked");
    expect((await live(target, state)).code).toBe(0);
    await pg`UPDATE mails SET subject = 'checked' WHERE mail_id = ${annMails[5]!}`;
    const [lost] = await pg`SELECT allowlist_id::text AS id FROM spam_allowlist LIMIT 1`;
    const into = Client.lazy(target);
    // A target that loses a row unchanged since live, and leaves a changed
    // mail's subject as it was.
    const broken = new Proxy(into, {
      get(db, key) {
        if (key === "insert")
          return (insert: Insert) => {
            const c = insert.spec.onConflict;
            return db.insert(c.kind === "do_update" ? new Insert({ ...insert.spec, onConflict: { ...c, set: c.set.filter((s) => s.column !== "subject") } }) : insert);
          };
        const v = Reflect.get(db, key, db);
        return typeof v === "function" ? v.bind(db) : v;
      },
    });
    try {
      await into.delete(Delete.from("spam_allowlist").key([Uuid.parse(lost.id)]));
      const io = quiet();
      const synced = await withSource(db.sourceUrl, (s) => syncFromPostgres(s, broken, readState(state), io));
      const n = async (table: string) => count(table);
      expect({ ok: synced.ok, added: synced.added, changed: synced.changed, removed: synced.removed }).toEqual({ ok: false, added: 0, changed: 1, removed: 0 });
      expect(io.errors).toEqual([
        `check mails: ${await n("mails")} rows in Postgres, ${await n("mails")} in hoie-database, DIFFERENT`,
        `check spam_allowlist: ${await n("spam_allowlist")} rows in Postgres, ${(await n("spam_allowlist")) - 1} in hoie-database, DIFFERENT`,
      ]);
    } finally {
      into.close();
    }
  }, 120_000);

  test("a new row's key too long for the target stops the sync before anything is applied, and the run exits 1", async () => {
    const target = await newTarget("long");
    const state = path.join(dir, "long");
    expect((await live(target, state)).code).toBe(0);
    const [user, mailbox] = [id(), "x".repeat(1000)];
    await pg`INSERT INTO users (user_id, username) VALUES (${user}, 'long')`;
    await pg`INSERT INTO mail_mailbox_uid (user_id, mailbox, mail_id, uid) VALUES (${ann}, ${mailbox}, ${annMails[6]!}, 1)`;
    const into = Client.lazy(target);
    try {
      const { stdout, stderr, code } = await sync(target, state);
      const uid = tables.find((t) => t.name === "mail_mailbox_uid")!;
      expect({ stderr, code }).toEqual({
        // The mailbox is twice in the key: 17 + 1,003 + 9 + 17 + 1,003 + 17.
        stderr: `1 keys are longer than hoie-database takes, so nothing was copied:\n  - ${rowName(uid, [ann, mailbox, annMails[6]!])}: a key of 2066 bytes in mail_mailbox_uid_user_id_mailbox_uid_key, which takes 1900\n`,
        code: 1,
      });
      expect(stdout).toContain("sync users: 1 new, 0 changed, 0 removed\n");
      expect(stdout).not.toContain("check ");
      expect(await into.get("users", [Uuid.parse(user)])).toBeNull();
    } finally {
      into.close();
      await pg`DELETE FROM mail_mailbox_uid WHERE mailbox = ${mailbox}`;
    }
  }, 120_000);

  test("a changed row the target refuses for another reason stops the sync where it is, named, and the run exits 1", async () => {
    const target = await newTarget("deep");
    const state = path.join(dir, "deep");
    const removed = id();
    await pg`INSERT INTO spam_allowlist (allowlist_id, user_id, pattern) VALUES (${removed}, ${ann}, '*@removed.example')`;
    expect((await live(target, state)).code).toBe(0);
    let deep: unknown = 1;
    for (let i = 0; i < 101; i++) deep = [deep];
    const mail = annMails[7]!;
    await pg`UPDATE mails SET insight = ${deep}::jsonb WHERE mail_id = ${mail}`;
    await pg`DELETE FROM spam_allowlist WHERE allowlist_id = ${removed}`;
    const into = Client.lazy(target);
    try {
      const { stderr, code } = await sync(target, state);
      expect({ stderr, code }).toEqual({ stderr: `the target refused mails mail_id="${mail}": OutOfRange: JSON nested more than 100 levels deep\n`, code: 1 });
      // It stopped there: the removals, which come after the writes, weren't applied.
      expect(await into.get("spam_allowlist", [Uuid.parse(removed)])).not.toBeNull();
    } finally {
      into.close();
      await pg`UPDATE mails SET insight = NULL WHERE mail_id = ${mail}`;
    }
  }, 120_000);

  test("live writes STATE only when every table matched", async () => {
    const target = await newTarget("again");
    expect((await live(target, path.join(dir, "again"))).code).toBe(0);
    const into = Client.lazy(target);
    try {
      await into.update(Update.table("users").key([Uuid.parse(bob)]).set("email", "not bob's"));
    } finally {
      into.close();
    }
    const state = path.join(dir, "again, differing");
    const { stderr, code } = await live(target, state);
    expect(code).toBe(1);
    expect(stderr).toContain("check users: ");
    expect(existsSync(state)).toBe(false);
    expect(existsSync(`${state}.tmp`)).toBe(false);
  }, 120_000);

  test("a STATE missing, unreadable, of another version or from another schema is refused, and the run exits 2", async () => {
    const target = await newTarget("states");
    const state = path.join(dir, "states");
    expect((await live(target, state)).code).toBe(0);
    const good = readFileSync(state, "utf8");
    const refused = async (file: string, stderr: string, url = target) => expect({ file, ...(await sync(url, file)) }).toEqual({ file, stdout: "", stderr, code: 2 });
    const missing = path.join(dir, "missing");
    await refused(missing, `can't read STATE: ENOENT: no such file or directory, open '${missing}'\n`);
    const folder = path.join(dir, "a folder");
    mkdirSync(folder);
    await refused(folder, `can't read STATE: EISDIR: illegal operation on a directory, read\n`);
    const cut = path.join(dir, "cut");
    writeFileSync(cut, good.slice(0, good.length / 2));
    const cutRun = await sync(target, cut);
    expect({ stdout: cutRun.stdout, code: cutRun.code }).toEqual({ stdout: "", code: 2 });
    expect(cutRun.stderr).toStartWith("STATE isn't a state this script wrote: ");
    const versioned = path.join(dir, "versioned");
    writeFileSync(versioned, good.replace(`{"version": 1,`, `{"version": 2,`));
    await refused(versioned, "STATE is of version 2, and this script reads version 1: run live again\n");
    // A target whose schema isn't the one live copied into.
    const other = await newTarget("other");
    const into = Client.lazy(other);
    try {
      await into.addColumn("users", new ColumnDef("nickname", Type.Text).nullable());
    } finally {
      into.close();
    }
    await refused(state, "STATE is from another schema: run live again\n", other);
    // The STATE itself is good.
    expect((await sync(target, state)).code).toBe(0);
  }, 120_000);

  test("a Postgres without one of the target's foreign keys is refused before anything is copied or synced, and the run exits 2", async () => {
    const synced = await newTarget("keys");
    const state = path.join(dir, "keys");
    expect((await live(synced, state)).code).toBe(0);
    const before = await Promise.all(tables.map((t) => count(t.name)));
    const target = await newTarget("keys_again");
    const again = path.join(dir, "keys, again");
    // A change for the sync to leave.
    await pg`INSERT INTO users (user_id, username) VALUES (${id()}, 'keys')`;
    await pg.unsafe("ALTER TABLE domain_roles DROP CONSTRAINT domain_roles_domain_id_fkey");
    try {
      const refused = {
        stdout: "",
        stderr:
          "Postgres lacks foreign keys that hoie-database has, which the sync relies on, so nothing was copied:\n  - domain_roles_domain_id_fkey: domain_roles (domain_id) to domains (domain_id), on delete cascade\n",
        code: 2,
      };
      expect(await live(target, again)).toEqual(refused);
      expect(existsSync(again)).toBe(false);
      expect(await sync(synced, state)).toEqual(refused);
      // Nothing copied into the new target, nothing synced into the other.
      for (const [url, rows] of [[target, tables.map(() => 0)], [synced, before]] as const) {
        const into = Client.lazy(url);
        try {
          const held = [];
          for (const t of tables) held.push((await holds(into, t)).count);
          expect(held).toEqual([...rows]);
        } finally {
          into.close();
        }
      }
    } finally {
      await pg.unsafe("ALTER TABLE domain_roles ADD CONSTRAINT domain_roles_domain_id_fkey FOREIGN KEY (domain_id) REFERENCES domains (domain_id) ON DELETE CASCADE");
    }
  }, 120_000);
});
