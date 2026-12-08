import path from "path";

export const REPO_ROOT = path.resolve(import.meta.dir, "..", "..");

/** The server binary; `scripts/e2e.ts` builds it before a run. */
export const SERVER_BINARY =
  process.env.MAIL_E2E_SERVER_BIN ??
  path.join(REPO_ROOT, "src", "server", "target", "release", "mail-server");

/** The built web client the server serves. */
export const CLIENT_DIR = path.join(REPO_ROOT, "build", "client");

/**
 * The hoie-database server the suite makes a database on for each server it
 * starts: an administrator's URL, which names no database
 * (`database://:<admin password>@<host>:<port>`).
 */
export const DATABASE_URL = process.env.MAIL_E2E_DATABASE_URL || "database://:admin@127.0.0.1:5454";

/** Set `MAIL_E2E_LOGS=1` to stream each server's output while the tests run. */
export const STREAM_LOGS = process.env.MAIL_E2E_LOGS === "1";

/** The mail domain every test server serves unless a test overrides it. */
export const DOMAIN = "mail.test";
