import schema from "../../src/server/schema.json";
import { pool } from "./client";
import { backfillAccountDomains, findDomain } from "./accounts";
import { checkSchemaAtTarget, runMigrations, writeSchemaMarker } from "./migration";
import { logger } from "./logger";
import { getDomain } from "./names";

export const postgresIsAvailable = async (): Promise<void> => {
  const maxRetries = 30;
  let retries = 0;

  while (retries < maxRetries) {
    try {
      const client = await pool.connect();
      client.release();
      logger.info("PostgreSQL connection established.");
      return;
    } catch (error: unknown) {
      retries++;
      const message = error instanceof Error ? error.message : String(error);
      logger.info(`PostgreSQL connection attempt ${retries}/${maxRetries} failed: ${message}`);

      if (retries >= maxRetries) {
        throw new Error("Failed to connect to PostgreSQL after maximum retries");
      }

      await new Promise((resolve) => setTimeout(resolve, 2000));
    }
  }
};

/**
 * Brings the schema to the server's `schema.json`, as the server's own boot
 * does: creates the tables, adds missing columns, installs the search trigger
 * and records the schema hash. Indexes and the search-vector reindex are left
 * to the server's boot maintenance.
 */
export const initializePostgres = async (): Promise<void> => {
  logger.info("PostgreSQL initialization started.");

  await postgresIsAvailable();

  if (await checkSchemaAtTarget(schema.schemaHash)) {
    logger.info("[Fast-path] Schema already at target — skipping DDL.");
    logger.info("Database tables created/verified successfully.");
    return;
  }

  try {
    for (const table of schema.tables) await pool.query(table.createSql);

    // New columns must exist before anything names them.
    await runMigrations(
      schema.tables.map((table) => ({
        name: table.name,
        schema: Object.fromEntries(table.columns),
      }))
    );

    for (const sql of schema.searchVectorDdl) await pool.query(sql);

    await writeSchemaMarker(schema.schemaHash);
  } catch (error: unknown) {
    logger.error("Failed to create tables", {}, error);
    throw new Error("Failed to setup PostgreSQL tables.");
  }

  logger.info("Database tables created/verified successfully.");
};

/**
 * Checks the domain rows against the accounts, as the server does at every
 * boot.
 *
 * Every account that can sign in owns its own name under the served zone.
 * New accounts get that row where they are created (sign-up, single sign-on,
 * this script), and delivery creates a missing one on first mail. This
 * covers the accounts neither reaches before they need it: an account made by
 * a previous version, or a row restored or imported straight into `users`.
 * The statement is idempotent: a name already taken stays with its owner.
 *
 * It also warns when no account owns the served zone itself, since mail to
 * `*@<EMAIL_DOMAIN>` is then refused.
 */
export const initializeDomains = async (): Promise<void> => {
  const zone = getDomain().toLowerCase();

  if (!process.env.EMAIL_DOMAIN) {
    logger.warn(
      "[CONFIG WARNING] EMAIL_DOMAIN is not set. Defaulting to 'mydomain'.\n" +
        "  Accounts receive mail at <username>.<EMAIL_DOMAIN>, so set EMAIL_DOMAIN=yourdomain.com\n" +
        "  in your .env file to receive mail."
    );
  }

  const backfilled = await backfillAccountDomains(zone);
  if (backfilled > 0) {
    logger.info("Gave accounts their own domain under the served zone.", { backfilled });
  }

  if (!(await findDomain(zone))) {
    logger.warn(
      `[CONFIG WARNING] No account owns ${zone}, so mail to *@${zone} is refused.\n` +
        `  Give it to an account with: bun run user add-domain <username> ${zone}\n` +
        `  (from the built files, as in the Docker image: bun ./build/cli/user.js add-domain <username> ${zone})`
    );
  }
};
