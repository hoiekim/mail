import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { accountDomain, getDomain, isRoutableUsername, isValidEmail, normalizeDomainName } from "./names";

const originalDomain = process.env.EMAIL_DOMAIN;
afterEach(() => {
  if (originalDomain === undefined) delete process.env.EMAIL_DOMAIN;
  else process.env.EMAIL_DOMAIN = originalDomain;
});

describe("getDomain", () => {
  it("returns EMAIL_DOMAIN env var when set", () => {
    process.env.EMAIL_DOMAIN = "example.com";
    expect(getDomain()).toBe("example.com");
  });

  it("returns 'mydomain' as default when EMAIL_DOMAIN is unset", () => {
    delete process.env.EMAIL_DOMAIN;
    expect(getDomain()).toBe("mydomain");
  });
});

describe("isRoutableUsername", () => {
  it("accepts a lower-case DNS label", () => {
    for (const username of ["alice", "a1", "bob-smith", "x", "a".repeat(63)]) {
      expect(isRoutableUsername(username)).toBe(true);
    }
  });

  it("refuses anything mail to <username>.<domain> could not reach", () => {
    for (const username of ["", "Alice", "al_ice", "-bob", "bob-", "a.b", "a b", "a".repeat(64)]) {
      expect(isRoutableUsername(username)).toBe(false);
    }
  });
});

describe("normalizeDomainName", () => {
  it("lower-cases and trims a name, dropping a trailing dot", () => {
    expect(normalizeDomainName("  Example.ORG. ")).toBe("example.org");
    expect(normalizeDomainName("xn--bcher-kva.example")).toBe("xn--bcher-kva.example");
  });

  it("refuses what is not a domain name", () => {
    for (const input of [
      undefined,
      42,
      "",
      "localhost",
      "-bad.example",
      "bad-.example",
      "under_score.example",
      "a..example",
      "192.168.0.1",
      "white space.example",
      "quote'.example",
      `${"a".repeat(64)}.example`,
      `${"a.".repeat(127)}example`,
    ]) {
      expect(normalizeDomainName(input)).toBeNull();
    }
  });
});

describe("the served zone", () => {
  beforeEach(() => {
    process.env.EMAIL_DOMAIN = "Example.com";
  });

  it("gives an account its own name under the zone", () => {
    expect(accountDomain("Bob")).toBe("bob.example.com");
  });
});

describe("isValidEmail", () => {
  it("accepts a simple address", () => {
    expect(isValidEmail("user@example.com")).toBe(true);
  });

  it("accepts plus addressing", () => {
    expect(isValidEmail("user+tag@example.com")).toBe(true);
  });

  it("accepts dots, underscores, hyphens, and percent in local part", () => {
    expect(isValidEmail("a.b_c-d%e@example.com")).toBe(true);
  });

  it("accepts subdomain in domain part", () => {
    expect(isValidEmail("user@mail.example.co.uk")).toBe(true);
  });

  it("accepts hyphenated domain labels", () => {
    expect(isValidEmail("user@my-host.example.com")).toBe(true);
  });

  it("is case insensitive", () => {
    expect(isValidEmail("USER@EXAMPLE.COM")).toBe(true);
  });

  it("rejects empty string", () => {
    expect(isValidEmail("")).toBe(false);
  });

  it("rejects address without @", () => {
    expect(isValidEmail("userexample.com")).toBe(false);
  });

  it("rejects address with multiple @", () => {
    expect(isValidEmail("user@@example.com")).toBe(false);
    expect(isValidEmail("a@b@example.com")).toBe(false);
  });

  it("rejects domain without a dot", () => {
    expect(isValidEmail("user@localhost")).toBe(false);
  });

  it("rejects empty local part", () => {
    expect(isValidEmail("@example.com")).toBe(false);
  });

  it("rejects empty domain part", () => {
    expect(isValidEmail("user@")).toBe(false);
  });

  it("rejects local part with disallowed characters", () => {
    expect(isValidEmail("user name@example.com")).toBe(false);
    expect(isValidEmail("user!@example.com")).toBe(false);
  });

  it("rejects domain with disallowed characters", () => {
    expect(isValidEmail("user@exa_mple.com")).toBe(false);
    expect(isValidEmail("user@exa mple.com")).toBe(false);
  });
});
