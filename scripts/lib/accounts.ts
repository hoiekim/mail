/** The account, session and domain rows the account script reads and writes. */
import { pool } from "./client";
import { hashPassword } from "./password";

/** The account with this username, an unfinished sign-up included. */
export const findUserByUsername = async (
  username: string
): Promise<{ user_id: string; username: string } | null> => {
  const result = await pool.query<{ user_id: string; username: string }>(
    "SELECT * FROM users WHERE username = $1 AND (is_deleted IS NULL OR is_deleted = FALSE) LIMIT $2",
    [username, 1]
  );
  return result.rows[0] ?? null;
};

/** Creates an account; `password` is the plain text to hash. */
export const insertUser = async (user: {
  username: string;
  password: string;
  email: string;
}): Promise<string | undefined> => {
  const result = await pool.query<{ user_id: string }>(
    "INSERT INTO users (updated, username, password, email) VALUES (CURRENT_TIMESTAMP, $1, $2, $3) RETURNING user_id",
    [user.username, await hashPassword(user.password), user.email]
  );
  return result.rows[0]?.user_id;
};

/**
 * Rotate a user's credential and bump its generation atomically.
 *
 * The bump, the new hash, and the token/expiry clearing are one UPDATE, so
 * two concurrent rotations cannot both read generation N and both write N+1
 * with different hashes. Returns the generation the row now carries, or null
 * when the row does not exist. Rows that predate the fence read back null,
 * and COALESCE treats those as generation 1, so their first bumped generation
 * is 2.
 */
export const rotateUserPassword = async (
  user_id: string,
  updates: {
    passwordHash: string;
    username: string;
    token: string | null;
    expiry: string | null;
  }
): Promise<number | null> => {
  const result = await pool.query(
    "UPDATE users SET password = $2, password_version = COALESCE(password_version, 1) + 1, username = $3, token = $4, expiry = $5, updated = CURRENT_TIMESTAMP WHERE user_id = $1 RETURNING password_version",
    [
      user_id,
      updates.passwordHash,
      updates.username,
      updates.token,
      updates.expiry,
    ]
  );
  const version = result.rows[0]?.password_version;
  return typeof version === "number" ? version : null;
};

/** Deletes every web session of the account; returns how many there were. */
export const deleteSessionsForUser = async (userId: string): Promise<number> => {
  const result = await pool.query(
    "DELETE FROM sessions WHERE session_user_id = $1 RETURNING session_id",
    [userId]
  );
  return result.rowCount ?? 0;
};

/** The domain row for `name`, whoever owns it. */
export const findDomain = async (
  name: string
): Promise<{ domainId: string; name: string; ownerId: string; ownerDeleted: boolean } | null> => {
  const result = await pool.query<{ domain_id: string; name: string; user_id: string; owner_deleted: boolean }>(
    `SELECT d.domain_id, d.name, d.user_id, (u.is_deleted IS TRUE) AS owner_deleted
     FROM domains d JOIN users u ON u.user_id = d.user_id
     WHERE d.name = $1`,
    [name.toLowerCase()]
  );
  const row = result.rows[0];
  return row
    ? { domainId: row.domain_id, name: row.name, ownerId: row.user_id, ownerDeleted: row.owner_deleted }
    : null;
};

/**
 * Assigns `name` to `userId` without a DNS check, unless the name is taken:
 * the operator vouches for it.
 *
 * @returns true when the name now belongs to `userId`.
 */
export const assignDomain = async (userId: string, name: string): Promise<boolean> => {
  const result = await pool.query<{ user_id: string }>(
    `WITH inserted AS (
       INSERT INTO domains (name, user_id) VALUES ($1, $2)
       ON CONFLICT (name) DO NOTHING
       RETURNING user_id
     )
     SELECT user_id FROM inserted
     UNION ALL
     SELECT user_id FROM domains WHERE name = $1`,
    [name.toLowerCase(), userId]
  );
  return result.rows.some((row) => row.user_id === userId);
};

/**
 * Gives every account that has none its own name under `zone`: every account
 * that is not deleted and whose username is a DNS label. A sign-up still
 * setting its password counts: it completes on the same row, so mail
 * delivered to it meanwhile is kept for it. (Its placeholder name is no DNS
 * label.) Idempotent, and a name already taken stays with its owner.
 */
export const backfillAccountDomains = async (zone: string): Promise<number> => {
  const result = await pool.query(
    `
    INSERT INTO domains (name, user_id)
    SELECT username || '.' || $1, user_id FROM users
    WHERE is_deleted IS NOT TRUE
      AND username ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
    ON CONFLICT (name) DO NOTHING`,
    [zone.toLowerCase()]
  );
  return result.rowCount ?? 0;
};
