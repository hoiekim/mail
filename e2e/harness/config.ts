import path from "path";

export const REPO_ROOT = path.resolve(import.meta.dir, "..", "..");

/** The server binary; `scripts/e2e.ts` builds it before a run. */
export const SERVER_BINARY =
  process.env.MAIL_E2E_SERVER_BIN ??
  path.join(REPO_ROOT, "src", "server", "target", "release", "mail-server");

/** The built web client the server serves. */
export const CLIENT_DIR = path.join(REPO_ROOT, "build", "client");

/** The Postgres server the suite creates its throwaway databases on. */
export const POSTGRES = {
  host: process.env.MAIL_E2E_POSTGRES_HOST ?? "127.0.0.1",
  port: Number(process.env.MAIL_E2E_POSTGRES_PORT ?? 5432),
  user: process.env.MAIL_E2E_POSTGRES_USER ?? "postgres",
  password: process.env.MAIL_E2E_POSTGRES_PASSWORD ?? "postgres",
};

/** Set `MAIL_E2E_LOGS=1` to stream each server's output while the tests run. */
export const STREAM_LOGS = process.env.MAIL_E2E_LOGS === "1";

/** The mail domain every test server serves unless a test overrides it. */
export const DOMAIN = "mail.test";
