import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import {
  ADMIN_PASSWORD,
  adminUser,
  createUser,
  rawHttp,
  waitFor,
  type ApiClient,
  type HeaderPolicyExemption,
  type TestServer,
  type TestUser,
} from "../harness";
import { startServer } from "./core-helpers";
import {
  ANONYMOUS_LOGIN_TEXT,
  INTERNAL_ERROR,
  NOT_LOGGED_IN,
  SESSION_ID,
  expectSessionCookie,
  isAbout,
  isAboutSevenDaysAhead,
  onlySetCookie,
  parseSetCookie,
  rawRequest,
  sessionCookie,
  sessionCount,
  sessionIdOf,
  sessionIdOfValue,
  sessionRow,
  sessionSecret,
  signSessionId,
} from "./core-helpers";

const HOUR = 3_600_000;

let server: TestServer;
/** Another server, with a secret of its own. */
let other: TestServer;
let alice: TestUser;

beforeAll(async () => {
  server = await startServer();
  other = await startServer();
  alice = await createUser(server, "alice");
  await createUser(other, "alice");
}, 120_000);

afterAll(async () => {
  await server?.stop();
  await other?.stop();
});

const signedIn = async (target: TestServer = server, username = "alice"): Promise<{ client: ApiClient; id: string }> => {
  const client = target.client();
  await client.login(username, username === "admin" ? ADMIN_PASSWORD : `password-of-${username}`);
  return { client, id: sessionIdOf(client) };
};

const whoAmI = async (client: ApiClient, cookie?: string, exempt?: HeaderPolicyExemption[]) => {
  const result = await client.get(
    "/api/users/login",
    cookie === undefined ? { exempt } : { headers: { Cookie: cookie }, sendCookies: false, exempt }
  );
  return { result, user: result.body?.body?.user as Record<string, unknown> | undefined };
};

/** Puts a session an hour from expiry, so its next request is due to renew it. */
const makeDue = (server: TestServer, id: string) =>
  server.db.query("UPDATE sessions SET cookie_expires = NOW() + INTERVAL '1 hour' WHERE session_id = $1", [id]);

describe("a live session slides its expiry at most once an hour", () => {
  test("the cookie comes back with a new expiry and the row moves with it", async () => {
    const { client, id } = await signedIn();
    const sent = client.cookies.get("connect.sid");
    // An hour of life left, last touched a day ago.
    await server.db.query(
      "UPDATE sessions SET cookie_expires = NOW() + INTERVAL '1 hour', cookie_max_age = 1, updated = NOW() - INTERVAL '1 day' WHERE session_id = $1",
      [id]
    );

    const { result, user } = await whoAmI(client);
    expect(user?.username).toBe("alice");
    const cookie = onlySetCookie(result);
    expectSessionCookie(cookie);
    // The same id and the same signature: only the expiry changes.
    expect(cookie.value).toBe(sent!);

    const row = (await sessionRow(server, id))!;
    expect(isAboutSevenDaysAhead(row.cookie_expires!)).toBe(true);
    expect(Math.floor(row.cookie_expires!.getTime() / 1000)).toBe(Date.parse(cookie.attributes.expires!) / 1000);
    expect(Math.abs(row.updated.getTime() - Date.now())).toBeLessThan(15_000);
    // Only the expiry is written: everything else about the row stays.
    expect(row).toMatchObject({
      cookie_max_age: "1",
      session_user_id: alice.id,
      session_username: "alice",
      session_email: alice.email,
      session_password_version: 1,
      cookie_original_max_age: "604800000",
      cookie_http_only: true,
      cookie_path: "/",
      cookie_secure: "true",
      cookie_same_site: '"strict"',
    });
  });

  test("an /api request renews a due session whatever it answers: a route, a 404, a failed POST, a 304", async () => {
    const { client, id } = await signedIn();
    const etag = (await client.get("/api/users/login")).headers.get("etag")!;
    const requests: [string, string, { headers?: Record<string, string>; json?: unknown }?][] = [
      ["GET", "/api/users/login"],
      ["HEAD", "/api/users/login"],
      ["GET", "/api/health"],
      ["GET", "/api/nothing-here"],
      ["POST", "/api/users/login", { json: { username: 5, password: 5 } }],
      ["POST", "/api/users/login", { headers: { "Content-Type": "application/json" } }],
      ["GET", "/api/users/login", { headers: { "If-None-Match": etag } }],
    ];
    for (const [method, path, options] of requests) {
      await makeDue(server, id);
      const result = await client.request(method, path, options);
      const label = `${method} ${path} → ${result.status}`;
      expect({ label, cookies: result.setCookies.length }).toEqual({ label, cookies: 1 });
      expect(sessionIdOfValue(parseSetCookie(result.setCookies[0]!).value)).toBe(id);
      expect(isAboutSevenDaysAhead((await sessionRow(server, id))!.cookie_expires!)).toBe(true);
    }
  });

  test("the ping and every request outside /api never read the session", async () => {
    const { client, id } = await signedIn();
    await makeDue(server, id);
    await server.db.query("UPDATE sessions SET updated = NOW() - INTERVAL '1 day' WHERE session_id = $1", [id]);
    const etag = (await client.get("/api/ping")).headers.get("etag")!;
    const requests: [string, string, { headers?: Record<string, string> }?][] = [
      ["GET", "/api/ping"],
      ["HEAD", "/api/ping"],
      ["GET", "/api/ping", { headers: { "If-None-Match": etag } }],
      ["GET", "/"],
      ["GET", "/manifest.json"],
      ["GET", "/some/client/route"],
      ["GET", "/.well-known/autoconfig/mail/config-v1.1.xml"],
      ["POST", "/not-an-api-path"],
    ];
    for (const [method, path, options] of requests) {
      const result = await client.request(method, path, options);
      const label = `${method} ${path} → ${result.status}`;
      expect({ label, cookies: result.setCookies.length }).toEqual({ label, cookies: 0 });
    }
    const row = (await sessionRow(server, id))!;
    expect(Date.now() - row.updated.getTime()).toBeGreaterThan(23 * HOUR);
    expect(isAbout(row.cookie_expires!, HOUR)).toBe(true);
  });

  test("a session renewed within the hour writes nothing and gets no cookie back", async () => {
    const { client, id } = await signedIn();
    await server.db.query(
      "UPDATE sessions SET cookie_expires = NOW() + INTERVAL '7 days' - INTERVAL '50 minutes', updated = NOW() - INTERVAL '1 day' WHERE session_id = $1",
      [id]
    );
    for (let i = 0; i < 3; i++) {
      const { result, user } = await whoAmI(client);
      expect(user?.username).toBe("alice");
      expect(result.setCookies).toEqual([]);
    }
    expect(Date.now() - (await sessionRow(server, id))!.updated.getTime()).toBeGreaterThan(23 * HOUR);

    await server.db.query(
      "UPDATE sessions SET cookie_expires = NOW() + INTERVAL '7 days' - INTERVAL '70 minutes' WHERE session_id = $1",
      [id]
    );
    expect(onlySetCookie((await whoAmI(client)).result).value).toBe(client.cookies.get("connect.sid")!);
    expect(isAboutSevenDaysAhead((await sessionRow(server, id))!.cookie_expires!)).toBe(true);
    expect((await whoAmI(client)).result.setCookies).toEqual([]);
  });

  test("a body the server refuses to parse answers before any session is read", async () => {
    const { client, id } = await signedIn();
    await server.db.query("UPDATE sessions SET updated = NOW() - INTERVAL '1 day' WHERE session_id = $1", [id]);
    const result = await client.request("POST", "/api/users/login", {
      body: "{not json",
      headers: { "Content-Type": "application/json" },
    });
    expect(result.status).toBe(400);
    expect(result.setCookies).toEqual([]);
    const row = (await sessionRow(server, id))!;
    expect(Date.now() - row.updated.getTime()).toBeGreaterThan(23 * HOUR);
  });

  test("the row's own maximum age decides how far the expiry moves", async () => {
    const { client, id } = await signedIn();
    // An hour-long window lagging by forty minutes: past half of it, so due.
    await server.db.query(
      "UPDATE sessions SET cookie_original_max_age = $2, cookie_expires = NOW() + INTERVAL '20 minutes' WHERE session_id = $1",
      [id, HOUR]
    );
    const { result } = await whoAmI(client, undefined, ["stored-cookie-attributes"]);
    const cookie = onlySetCookie(result);
    expect(isAbout(cookie.attributes.expires!, HOUR)).toBe(true);
    const row = (await sessionRow(server, id))!;
    expect(isAbout(row.cookie_expires!, HOUR)).toBe(true);
    expect(row.cookie_original_max_age).toBe(String(HOUR));
  });

  test("a row without a maximum age, or with zero, is renewed for seven days", async () => {
    for (const [value, stored] of [
      [null, null],
      [0, "0"],
    ] as const) {
      const { client, id } = await signedIn();
      await server.db.query(
        "UPDATE sessions SET cookie_original_max_age = $2, cookie_expires = NOW() + INTERVAL '1 hour' WHERE session_id = $1",
        [id, value]
      );
      const { result, user } = await whoAmI(client);
      expect(user?.username).toBe("alice");
      expect(isAboutSevenDaysAhead(onlySetCookie(result).attributes.expires!)).toBe(true);
      const row = (await sessionRow(server, id))!;
      expect(isAboutSevenDaysAhead(row.cookie_expires!)).toBe(true);
      // A renewal writes only the expiry: the column keeps what it held.
      expect(row.cookie_original_max_age).toBe(stored);
    }
  });

  test("the identity comes from the session row, not from the users table", async () => {
    const { client, id } = await signedIn();
    await server.db.query(
      "UPDATE sessions SET session_username = 'renamed', session_email = 'renamed@elsewhere.example' WHERE session_id = $1",
      [id]
    );
    const { user } = await whoAmI(client);
    expect(user).toEqual({ id: alice.id, email: "renamed@elsewhere.example", username: "renamed", passwordVersion: 1 });
    await server.db.query("UPDATE users SET email = 'moved@elsewhere.example' WHERE user_id = $1", [alice.id]);
    try {
      expect((await whoAmI(client)).user?.email).toBe("renamed@elsewhere.example");
    } finally {
      await server.db.query("UPDATE users SET email = $2 WHERE user_id = $1", [alice.id, alice.email]);
    }
  });

  test("a row a previous version marked read-only is refused and deleted; a renewal writes neither column", async () => {
    // Without the flag the attribution is not read at all, and the renewal
    // leaves both columns as they were.
    const plain = await signedIn();
    await server.db.query(
      "UPDATE sessions SET session_is_read_only = FALSE, session_authenticated_as = 'someone', cookie_expires = NOW() + INTERVAL '1 hour' WHERE session_id = $1",
      [plain.id]
    );
    const renewed = await whoAmI(plain.client);
    expect(renewed.user).toEqual({ id: alice.id, email: alice.email, username: "alice", passwordVersion: 1 });
    expect(renewed.result.setCookies).toHaveLength(1);
    const row = (await sessionRow(server, plain.id))!;
    expect(row.session_is_read_only).toBe(false);
    expect(row.session_authenticated_as).toBe("someone");

    // A read-only row was a view onto admin that this version no longer
    // grants: it ends at its next request.
    const { client, id } = await signedIn();
    await server.db.query(
      "UPDATE sessions SET session_is_read_only = TRUE, session_authenticated_as = 'someone' WHERE session_id = $1",
      [id]
    );
    expect((await whoAmI(client)).user).toBeUndefined();
    expect(await sessionRow(server, id)).toBeUndefined();
  });
});

describe("the cookie's attributes are the ones stored with the session", () => {
  const renewedWith = async (column: string, value: unknown) => {
    const { client, id } = await signedIn();
    await server.db.query(
      `UPDATE sessions SET ${column} = $2, cookie_expires = NOW() + INTERVAL '1 hour' WHERE session_id = $1`,
      [id, value]
    );
    // These renewals are the cookies the header policy sets aside: attributes read back from an edited row.
    const { result, user } = await whoAmI(client, undefined, ["stored-cookie-attributes"]);
    return { result, user, id, client };
  };

  test.each([
    ['"strict"', "SameSite=Strict"],
    ['"lax"', "SameSite=Lax"],
    ['"none"', "SameSite=None"],
    ["true", "SameSite=Strict"],
  ])("cookie_same_site %s → %s", async (stored, attribute) => {
    const { result, user, id } = await renewedWith("cookie_same_site", stored);
    expect(user?.username).toBe("alice");
    expect(result.setCookies[0]!.endsWith(`; HttpOnly; Secure; ${attribute}`)).toBe(true);
    expect((await sessionRow(server, id))!.cookie_same_site).toBe(stored);
  });

  test.each([["false"], [null], ['"other"']])("cookie_same_site %p → no SameSite attribute", async (stored) => {
    const { result, user } = await renewedWith("cookie_same_site", stored);
    expect(user?.username).toBe("alice");
    expect(onlySetCookie(result).attributeNames).toEqual(["path", "expires", "httponly", "secure"]);
  });

  test("cookie_http_only false or NULL → no HttpOnly attribute", async () => {
    for (const stored of [false, null]) {
      const { result, user } = await renewedWith("cookie_http_only", stored);
      expect(user?.username).toBe("alice");
      expect(onlySetCookie(result).attributeNames).toEqual(["path", "expires", "secure", "samesite"]);
    }
  });

  test("cookie_path is sent as stored, and left out when empty or NULL", async () => {
    const custom = await renewedWith("cookie_path", "/api");
    expect(onlySetCookie(custom.result).attributes.path).toBe("/api");
    for (const stored of ["", null]) {
      const { result } = await renewedWith("cookie_path", stored);
      expect(onlySetCookie(result).attributeNames).toEqual(["expires", "httponly", "secure", "samesite"]);
    }
  });

  test("cookie_domain is kept in the row but never sent", async () => {
    const { result, id } = await renewedWith("cookie_domain", "mail.test");
    expect(onlySetCookie(result).attributeNames).toEqual(["path", "expires", "httponly", "secure", "samesite"]);
    expect((await sessionRow(server, id))!.cookie_domain).toBe("mail.test");
  });

  test("cookie_signed is kept as stored", async () => {
    const { id } = await renewedWith("cookie_signed", true);
    expect((await sessionRow(server, id))!.cookie_signed).toBe(true);
  });

  test("cookie_secure false, as a server in the former development mode stored it → no Secure attribute", async () => {
    const { result, user, id } = await renewedWith("cookie_secure", "false");
    expect(user?.username).toBe("alice");
    expect(onlySetCookie(result).attributeNames).toEqual(["path", "expires", "httponly", "samesite"]);
    expect((await sessionRow(server, id))!.cookie_secure).toBe("false");
  });

  test("cookie_secure NULL reads as not secure and is left NULL", async () => {
    const { result, id } = await renewedWith("cookie_secure", null);
    expect(onlySetCookie(result).attributeNames).toEqual(["path", "expires", "httponly", "samesite"]);
    expect((await sessionRow(server, id))!.cookie_secure).toBeNull();
  });

  // NOTE: the two columns hold JSON text, and the store parses them with
  // JSON.parse without guarding it. A value that is not JSON makes every
  // request carrying that cookie a 500, until the row expires.
  test.each([["cookie_secure"], ["cookie_same_site"]])(
    "%s that is not JSON makes requests with that cookie fail with 500",
    async (column) => {
      const { client, id } = await signedIn();
      await server.db.query(`UPDATE sessions SET ${column} = 'nonsense' WHERE session_id = $1`, [id]);
      const api = await client.get("/api/users/login");
      expect(api.status).toBe(500);
      expect(api.body).toEqual(INTERNAL_ERROR);
      expect(api.setCookies).toEqual([]);
      // A page outside /api never reads the session, so it is served.
      expect((await client.get("/")).status).toBe(200);
      // The row is neither renewed nor removed.
      expect(await sessionRow(server, id)).toBeDefined();
      await server.db.query("DELETE FROM sessions WHERE session_id = $1", [id]);
    }
  );
});

describe("a cookie that names no session reads as anonymous", () => {
  const expectAnonymous = async (server: TestServer, cookie: string) => {
    const before = await sessionCount(server);
    const { result } = await whoAmI(server.client(), cookie);
    expect({ cookie, status: result.status, text: result.text, setCookies: result.setCookies }).toEqual({
      cookie,
      status: 200,
      text: ANONYMOUS_LOGIN_TEXT,
      setCookies: [],
    });
    expect(await sessionCount(server)).toBe(before);
  };

  test("a tampered signature", async () => {
    const { client, id } = await signedIn();
    const value = decodeURIComponent(client.cookies.get("connect.sid")!);
    const last = value.slice(-1);
    const flipped = value.slice(0, -1) + (last === "A" ? "B" : "A");
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(flipped)}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`${value}A`)}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(value.slice(0, -1))}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`${value}=`)}`);
    // The session itself is untouched.
    expect((await whoAmI(client)).user?.username).toBe("alice");
    expect(await sessionRow(server, id)).toBeDefined();
  });

  test("a tampered id under a real signature", async () => {
    const { client } = await signedIn();
    const value = decodeURIComponent(client.cookies.get("connect.sid")!);
    const signature = value.slice(value.lastIndexOf("."));
    const other = await signedIn();
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`s:${other.id}${signature}`)}`);
  });

  test("a signature made with another key", async () => {
    const { id } = await signedIn();
    await expectAnonymous(server, sessionCookie(id, "not-the-secret"));
    await expectAnonymous(server, sessionCookie(id, "Secret"));
    await expectAnonymous(server, sessionCookie(id, ""));
  });

  test("an unsigned value", async () => {
    const { id } = await signedIn();
    const signed = signSessionId(id, sessionSecret(server));
    await expectAnonymous(server, `connect.sid=${id}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`s:${id}`)}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`s:${id}.`)}`);
    // Signed, but without the "s:" prefix that marks it as signed.
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(signed.slice(2))}`);
    await expectAnonymous(server, `connect.sid=${encodeURIComponent(`S:${signed.slice(2)}`)}`);
  });

  test("a validly signed id that has no row", async () => {
    await expectAnonymous(server, sessionCookie("no-such-session-0123456789abcdef", sessionSecret(server)));
    await expectAnonymous(server, sessionCookie("", sessionSecret(server)));
    await expectAnonymous(server, sessionCookie("x", sessionSecret(server)));
    await expectAnonymous(server, sessionCookie("id with spaces; and = signs", sessionSecret(server)));
    await expectAnonymous(server, sessionCookie("ünïcödé-🔑", sessionSecret(server)));
    await expectAnonymous(server, sessionCookie("a".repeat(3000), sessionSecret(server)));
  });

  test("garbage", async () => {
    for (const cookie of [
      "connect.sid=",
      "connect.sid",
      "connect.sid=%",
      "connect.sid=%E0%A4%A",
      "connect.sid=s%3A",
      "connect.sid=s%3A.",
      "connect.sid=s:",
      "connect.sid=.",
      'connect.sid=""',
      'connect.sid="',
      "connect.sid=;;;",
      "=",
      ";",
      "connect.sid==s%3Aa.b",
      `connect.sid=${"z".repeat(4000)}`,
      "connect.sid=s%3A%00.%00",
      "connect.sid=null",
      "connect.sid=undefined",
    ]) {
      await expectAnonymous(server, cookie);
    }
  });

  test("the cookie of another server, signed with another secret", async () => {
    const { client } = await signedIn(other);
    await expectAnonymous(server, `connect.sid=${client.cookies.get("connect.sid")}`);
  });

  test("a cookie under another name", async () => {
    const { client } = await signedIn();
    const value = client.cookies.get("connect.sid")!;
    for (const name of ["Connect.sid", "CONNECT.SID", "connect_sid", "xconnect.sid", "connect.sidx", "sid"]) {
      await expectAnonymous(server, `${name}=${value}`);
    }
  });
});

describe("how the Cookie header is read", () => {
  let value: string;
  let id: string;
  beforeAll(async () => {
    const session = await signedIn();
    value = session.client.cookies.get("connect.sid")!;
    id = session.id;
  });

  const user = async (cookie: string) => (await whoAmI(server.client(), cookie)).user?.username;

  test("among other cookies, wherever it stands", async () => {
    expect(await user(`theme=dark; connect.sid=${value}; lang=en`)).toBe("alice");
    expect(await user(`connect.sid=${value}; theme=dark`)).toBe("alice");
    expect(await user(`a=1;connect.sid=${value};b=2`)).toBe("alice");
    expect(await user(`a; b; =c; connect.sid=${value}`)).toBe("alice");
  });

  test("with spaces around the name and the value", async () => {
    expect(await user(`theme=dark;   connect.sid = ${value}  ; lang=en`)).toBe("alice");
  });

  test("in double quotes", async () => {
    expect(await user(`connect.sid="${value}"`)).toBe("alice");
  });

  test("not percent-encoded at all", async () => {
    const decoded = decodeURIComponent(value);
    expect(decoded).toBe(signSessionId(id, sessionSecret(server)));
    expect(await user(`connect.sid=${decoded}`)).toBe("alice");
  });

  test("percent-encoded more than it needs to be", async () => {
    const everyByte = [...new TextEncoder().encode(decodeURIComponent(value))]
      .map((byte) => `%${byte.toString(16).padStart(2, "0").toUpperCase()}`)
      .join("");
    expect(await user(`connect.sid=${everyByte}`)).toBe("alice");
    expect(await user(`connect.sid=${everyByte.toLowerCase()}`)).toBe("alice");
  });

  test("encoded twice it is not a signed value any more", async () => {
    expect(await user(`connect.sid=${encodeURIComponent(value)}`)).toBeUndefined();
  });

  test("when it is repeated, the first one counts", async () => {
    expect(await user(`connect.sid=${value}; connect.sid=garbage`)).toBe("alice");
    expect(await user(`connect.sid=garbage; connect.sid=${value}`)).toBeUndefined();
    expect(await user(`connect.sid=; connect.sid=${value}`)).toBeUndefined();
  });

  test("when the header itself is repeated", async () => {
    const ask = async (cookieLines: string[]) => {
      const head =
        "GET /api/users/login HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n" +
        cookieLines.map((line) => `Cookie: ${line}\r\n`).join("") +
        "\r\n";
      const response = await rawHttp(server.ports.http, head);
      expect(response.status).toBe(200);
      return JSON.parse(response.body).body.user?.username as string | undefined;
    };
    expect(await ask([`connect.sid=${value}`])).toBe("alice");
    const firstLine = await ask([`connect.sid=${value}`, "theme=dark"]);
    const secondLine = await ask(["theme=dark", `connect.sid=${value}`]);
    expect({ firstLine, secondLine }).toEqual({ firstLine: "alice", secondLine: "alice" });
  });
});

describe("a session row that no longer counts", () => {
  test("an expired row reads as anonymous and is deleted", async () => {
    const { client, id } = await signedIn();
    await server.db.query("UPDATE sessions SET cookie_expires = NOW() - INTERVAL '1 second' WHERE session_id = $1", [id]);
    const { result } = await whoAmI(client);
    expect(result.text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(result.setCookies).toEqual([]);
    await waitFor(async () => !(await sessionRow(server, id)), { what: "the expired row to be deleted" });
    // Nothing takes its place.
    expect(await sessionRow(server, id)).toBeUndefined();
  });

  test("a row without an expiry counts as expired", async () => {
    const { client, id } = await signedIn();
    await server.db.query("UPDATE sessions SET cookie_expires = NULL WHERE session_id = $1", [id]);
    expect((await whoAmI(client)).result.text).toBe(ANONYMOUS_LOGIN_TEXT);
    await waitFor(async () => !(await sessionRow(server, id)), { what: "the row to be deleted" });
  });

  test("a row about to expire still counts", async () => {
    const { client, id } = await signedIn();
    await server.db.query("UPDATE sessions SET cookie_expires = NOW() + INTERVAL '30 seconds' WHERE session_id = $1", [id]);
    expect((await whoAmI(client)).user?.username).toBe("alice");
    expect(isAboutSevenDaysAhead((await sessionRow(server, id))!.cookie_expires!)).toBe(true);
  });

  test("a row stamped with an older credential generation is rejected and deleted", async () => {
    const bob = await createUser(server, "bob");
    const { client, id } = await signedIn(server, "bob");
    await server.db.query("UPDATE users SET password_version = 2 WHERE user_id = $1", [bob.id]);
    const { result } = await whoAmI(client);
    expect(result.text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(result.setCookies).toEqual([]);
    // Deleted before the response, not behind it.
    expect(await sessionRow(server, id)).toBeUndefined();

    // A session issued now carries the new generation and is accepted.
    const fresh = await signedIn(server, "bob");
    expect((await sessionRow(server, fresh.id))!.session_password_version).toBe(2);
    expect((await whoAmI(fresh.client)).user?.passwordVersion).toBe(2);
  });

  test("an unstamped row is generation 1, and so is an unstamped user", async () => {
    const carol = await createUser(server, "carol");
    const one = await signedIn(server, "carol");
    await server.db.query("UPDATE sessions SET session_password_version = NULL WHERE session_id = $1", [one.id]);
    expect((await whoAmI(one.client)).user).toEqual({
      id: carol.id,
      email: carol.email,
      username: "carol",
      passwordVersion: 1,
    });
    // Reading the row writes nothing back: it stays unstamped.
    expect((await sessionRow(server, one.id))!.session_password_version).toBeNull();

    await server.db.query("UPDATE users SET password_version = NULL WHERE user_id = $1", [carol.id]);
    expect((await whoAmI(one.client)).user?.username).toBe("carol");

    await server.db.query("UPDATE sessions SET session_password_version = NULL WHERE session_id = $1", [one.id]);
    await server.db.query("UPDATE users SET password_version = 2 WHERE user_id = $1", [carol.id]);
    expect((await whoAmI(one.client)).user).toBeUndefined();
    expect(await sessionRow(server, one.id)).toBeUndefined();
  });

  test("a row stamped ahead of the user's generation is accepted", async () => {
    await createUser(server, "dave");
    const { client, id } = await signedIn(server, "dave");
    await server.db.query("UPDATE sessions SET session_password_version = 9 WHERE session_id = $1", [id]);
    expect((await whoAmI(client)).user?.passwordVersion).toBe(9);
  });

  test("a session whose user row is deleted is rejected and deleted", async () => {
    const erin = await createUser(server, "erin");
    const { client, id } = await signedIn(server, "erin");
    const other = await signedIn(server, "alice");
    await server.db.query("DELETE FROM users WHERE user_id = $1", [erin.id]);

    const { result } = await whoAmI(client);
    expect(result.text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(result.setCookies).toEqual([]);
    // Deleted before the response, not behind it.
    expect(await sessionRow(server, id)).toBeUndefined();
    // Signed out everywhere, not only on this route.
    const gated = await client.get("/api/mails/accounts");
    expect({ status: gated.status, body: gated.body }).toEqual({ status: 401, body: NOT_LOGGED_IN });
    // Another user's session is left alone.
    expect((await whoAmI(other.client)).user?.username).toBe("alice");
  });

  test("a session whose user is soft-deleted is rejected and deleted, and does not come back with the user", async () => {
    const frank = await createUser(server, "frank");
    const { client, id } = await signedIn(server, "frank");
    await server.db.query("UPDATE users SET is_deleted = TRUE WHERE user_id = $1", [frank.id]);

    const { result } = await whoAmI(client);
    expect(result.text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(result.setCookies).toEqual([]);
    expect(await sessionRow(server, id)).toBeUndefined();

    // Restoring the account restores no session: signing in again does.
    await server.db.query("UPDATE users SET is_deleted = FALSE WHERE user_id = $1", [frank.id]);
    expect((await whoAmI(client)).user).toBeUndefined();
    const again = await signedIn(server, "frank");
    expect((await whoAmI(again.client)).user?.username).toBe("frank");
  });
});

describe("a request without a session", () => {
  test("gets no cookie and writes no row, whatever it asks for", async () => {
    const before = await sessionCount(server);
    const client = server.client();
    const requests: [string, string, unknown?][] = [
      ["GET", "/api/users/login"],
      ["GET", "/api/ping"],
      ["GET", "/api/health"],
      ["GET", "/api/push/public-key"],
      ["GET", "/api/nothing-here"],
      ["GET", "/"],
      ["GET", "/manifest.json"],
      ["DELETE", "/api/users/login"],
      ["POST", "/api/users/login", { username: 1, password: 2 }],
      ["POST", "/api/push/subscribe", {}],
      ["POST", "/nowhere"],
    ];
    for (const [method, path, json] of requests) {
      const result = await client.request(method, path, json === undefined ? {} : { json });
      expect({ path, setCookies: result.setCookies }).toEqual({ path, setCookies: [] });
    }
    expect(client.cookies.size).toBe(0);
    expect(await sessionCount(server)).toBe(before);
  });
});

describe("the Secure cookie", () => {
  const login = (client: ApiClient, headers: Record<string, string> = {}) =>
    client.request("POST", "/api/users/login", {
      json: { username: "alice", password: "password-of-alice" },
      headers,
    });

  test("is set when a trusted proxy says the request arrived over HTTPS", async () => {
    const result = await login(server.client());
    expect(result.body.status).toBe("success");
    expectSessionCookie(onlySetCookie(result));
  });

  test("is withheld from a request that arrived over plain HTTP, though the session exists", async () => {
    const before = await sessionCount(server);
    const result = await login(server.client({ forwarded: false }));
    expect(result.status).toBe(200);
    expect(result.body.status).toBe("success");
    expect(result.setCookies).toEqual([]);
    expect(await sessionCount(server)).toBe(before + 1);
    const [row] = await server.db.query("SELECT * FROM sessions ORDER BY updated DESC LIMIT 1");
    expect(row).toMatchObject({ session_username: "alice", cookie_secure: "true", cookie_same_site: '"strict"' });
    expect(row!.session_id).toMatch(SESSION_ID);
  });

  test("is withheld when the forwarded protocol is anything but https first", async () => {
    for (const proto of ["http", "http, https", "HTTPS", "https2", "wss", "on"]) {
      const result = await login(server.client(), { "X-Forwarded-Proto": proto });
      expect({ proto, status: result.body.status, cookies: result.setCookies.length }).toEqual({
        proto,
        status: "success",
        cookies: 0,
      });
    }
  });

  test("is set when https is the first of several forwarded protocols", async () => {
    for (const proto of ["https, http", "https,http", "https ,http"]) {
      const result = await login(server.client(), { "X-Forwarded-Proto": proto });
      expect({ proto, cookies: result.setCookies.length }).toEqual({ proto, cookies: 1 });
    }
  });

  test("a live session keeps working over plain HTTP, renewed but with no cookie sent back", async () => {
    const { client, id } = await signedIn(server);
    await server.db.query("UPDATE sessions SET cookie_expires = NOW() + INTERVAL '1 hour' WHERE session_id = $1", [id]);
    const plain = server.client({ forwarded: false });
    const result = await plain.get("/api/users/login", {
      headers: { Cookie: `connect.sid=${client.cookies.get("connect.sid")}` },
    });
    expect(result.body.body.user.username).toBe("alice");
    expect(result.setCookies).toEqual([]);
    expect(isAboutSevenDaysAhead((await sessionRow(server, id))!.cookie_expires!)).toBe(true);
  });

});

describe("the signing secret", () => {
  test("is SECRET as given, surrounding whitespace included", async () => {
    const secret = "  a secret with spaces around it 0123456789  ";
    const spaced = await startServer({ env: { SECRET: secret } });
    try {
      const client = spaced.client();
      await client.login("admin", ADMIN_PASSWORD);
      const id = sessionIdOf(client);
      expect(decodeURIComponent(client.cookies.get("connect.sid")!)).toBe(signSessionId(id, secret));

      const who = async (cookie: string) =>
        (await spaced.client().get("/api/users/login", { headers: { Cookie: cookie } })).body.body.user?.username;
      expect(await who(sessionCookie(id, secret))).toBe("admin");
      expect(await who(sessionCookie(id, secret.trim()))).toBeUndefined();
      expect(await who(sessionCookie(id, "secret"))).toBeUndefined();
    } finally {
      await spaced.stop();
    }
  }, 90_000);

  test("sessions survive a restart with the same secret and not one with another", async () => {
    const restarted = await startServer({ env: { SECRET: "the-first-secret-0123456789abcdefgh" } });
    try {
      const admin = await adminUser(restarted);
      const client = restarted.client();
      await client.login("admin", ADMIN_PASSWORD);
      const id = sessionIdOf(client);

      await restarted.restart();
      expect((await client.get("/api/users/login")).body.body.user.id).toBe(admin.id);

      await restarted.restart({ SECRET: "the-second-secret-0123456789abcdefg" });
      const after = await client.get("/api/users/login");
      expect(after.text).toBe(ANONYMOUS_LOGIN_TEXT);
      // The row is still there; only the signature stopped verifying.
      expect(await sessionRow(restarted, id)).toBeDefined();
      const resigned = await restarted.client().get("/api/users/login", {
        headers: { Cookie: sessionCookie(id, "the-second-secret-0123456789abcdefg") },
      });
      expect(resigned.body.body.user.id).toBe(admin.id);
    } finally {
      await restarted.stop();
    }
  }, 120_000);
});

describe("raw requests", () => {
  test("a session cookie works over a bare connection", async () => {
    const { client, id } = await signedIn();
    await makeDue(server, id);
    const response = await rawHttp(
      server.ports.http,
      rawRequest("GET", "/api/users/login", {
        Cookie: `connect.sid=${client.cookies.get("connect.sid")}`,
        "X-Forwarded-Proto": "https",
      })
    );
    expect(response.status).toBe(200);
    expect(JSON.parse(response.body).body.user.username).toBe("alice");
    expect(sessionIdOfValue(parseSetCookie(response.headers["set-cookie"]!).value)).toBe(id);
  });
});
