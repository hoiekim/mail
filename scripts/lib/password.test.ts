import { describe, expect, it } from "bun:test";
import { hashPassword } from "./password";

/** A complete bcrypt digest — 22 salt chars plus 31 of hash, base64-ish alphabet. */
const BCRYPT_DIGEST = /^\$2[aby]\$\d{2}\$[./A-Za-z0-9]{53}$/;

/** A 91-byte password: bcrypt reads only its first 72 bytes. */
const OVER_72_BYTES = "pässwörd-longer-than-seventy-two-bytes-" + "x".repeat(50);

describe("hashPassword", () => {
  it("writes a $2b$ bcrypt digest at cost 10, the digest the server verifies", async () => {
    const digest = await hashPassword("correct-horse");
    expect(digest).toMatch(BCRYPT_DIGEST);
    expect(digest.slice(0, 7)).toBe("$2b$10$");
    expect(await Bun.password.verify("correct-horse", digest)).toBe(true);
  });

  it("hashes only the first 72 bytes of a long password", async () => {
    const digest = await hashPassword(OVER_72_BYTES);
    const prefix = new TextEncoder().encode(OVER_72_BYTES).slice(0, 72);
    expect(await Bun.password.verify(prefix, digest)).toBe(true);
  });
});
