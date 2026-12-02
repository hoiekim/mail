/** bcrypt cost for every stored digest, the cost the server hashes at. */
const BCRYPT_COST = 10;

/**
 * bcrypt reads at most 72 bytes of key. `Bun.password` pre-hashes a longer
 * string with SHA-512 instead of truncating it, so a long password hashed by a
 * truncating bcrypt (bcryptjs, OpenBSD bcrypt) only verifies if the input is cut here.
 */
const BCRYPT_MAX_KEY_BYTES = 72;

const bcryptKey = (password: string): Uint8Array =>
  new TextEncoder().encode(password).subarray(0, BCRYPT_MAX_KEY_BYTES);

/** Hashes a password for storage as a `$2b$` bcrypt digest. */
export const hashPassword = (password: string): Promise<string> =>
  Bun.password.hash(bcryptKey(password), { algorithm: "bcrypt", cost: BCRYPT_COST });
