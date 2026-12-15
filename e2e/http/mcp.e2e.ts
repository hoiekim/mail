import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import crypto from "crypto";
import { addr, startServer, type TestServer } from "../harness";
import { type ApiClient } from "../harness/client";
import { createUser, giveDomains } from "../harness/fixtures";
import { minutes, now } from "../harness/database";
import {
  LOGIN_COOKIE,
  decodeLoginCookie,
  person,
  signIn,
  startIssuer,
  type FakeIssuer,
  type Identity,
} from "../harness/issuer";
import { sessionCookie, sessionSecret } from "./core-helpers";
import { newMailbox, type Mailbox } from "./mails-helpers";

/**
 * The MCP server for AI agents (src/server/src/mcp): discovery, client registration,
 * the consent page, the token endpoint, and the MCP tools (reading, and
 * sending when the user allows it), driven
 * the way an agent such as Claude drives them.
 */

let server: TestServer;

beforeAll(async () => {
  server = await startServer();
}, 90_000);

afterAll(async () => {
  await server?.stop();
});

/** `https://<APP_HOSTNAME>`, as the harness sets it. */
const BASE = "https://app.mail.test";
const CALLBACK = "https://claude.ai/api/mcp/auth_callback";

const base64url = (bytes: Buffer) => bytes.toString("base64url");
const pkce = () => {
  const verifier = base64url(crypto.randomBytes(32));
  return { verifier, challenge: base64url(crypto.createHash("sha256").update(verifier).digest()) };
};

const form = (fields: Record<string, string>) => new URLSearchParams(fields).toString();
const FORM = { "Content-Type": "application/x-www-form-urlencoded" };

const register = async (client: ApiClient, metadata: Record<string, unknown> = {}) => {
  const { status, body } = await client.post("/oauth/register", {
    client_name: "Claude",
    redirect_uris: [CALLBACK],
    token_endpoint_auth_method: "none",
    ...metadata,
  });
  expect(status).toBe(201);
  return body as Record<string, any>;
};

const authorizeParams = (clientId: string, challenge: string, state = "state-1", scope = "mail.read") => ({
  response_type: "code",
  client_id: clientId,
  redirect_uri: CALLBACK,
  state,
  code_challenge: challenge,
  code_challenge_method: "S256",
  scope,
  resource: `${BASE}/mcp`,
});

/** Answers the consent page from `client`'s browser: same-origin, as the page's own form posts. */
const decide = (client: ApiClient, params: Record<string, string>, extra: Record<string, string> = {}) =>
  client.request("POST", "/oauth/authorize", {
    body: form({ ...params, decision: "allow", ...extra }),
    headers: { ...FORM, "Sec-Fetch-Site": "same-origin" },
  });

const codeOf = (location: string) => new URL(location).searchParams.get("code")!;

const redeem = (client: ApiClient, fields: Record<string, string>) =>
  client.request("POST", "/oauth/token", { body: form(fields), headers: FORM });

/**
 * Registers, consents as `box`'s signed-in user and redeems the code: the
 * tokens. `scope` is what the client asks for, and `extra` what the consent
 * form posts besides (`access`, the access picked).
 */
const connect = async (box: Mailbox, scope = "mail.read", extra: Record<string, string> = {}) => {
  const registration = await register(box.client);
  const { verifier, challenge } = pkce();
  const params = authorizeParams(registration.client_id, challenge, "state-1", scope);
  const consent = await decide(box.client, params, extra);
  expect(consent.status).toBe(302);
  const { status, body } = await redeem(box.client, {
    grant_type: "authorization_code",
    code: codeOf(consent.headers.get("location")!),
    redirect_uri: CALLBACK,
    client_id: registration.client_id,
    code_verifier: verifier,
  });
  expect(status).toBe(200);
  const tokens = body as { access_token: string; refresh_token: string; scope: string };
  return {
    clientId: registration.client_id as string,
    access_token: tokens.access_token,
    refresh_token: tokens.refresh_token,
    scope: tokens.scope,
  };
};

let rpcId = 0;
const rpc = (client: ApiClient, token: string | null, method: string, params?: unknown) =>
  client.request("POST", "/mcp", {
    json: { jsonrpc: "2.0", id: ++rpcId, method, ...(params === undefined ? {} : { params }) },
    headers: token ? { Authorization: `Bearer ${token}` } : {},
    sendCookies: false,
  });

const callTool = async (client: ApiClient, token: string, name: string, args: Record<string, unknown> = {}) => {
  const { status, body } = await rpc(client, token, "tools/call", { name, arguments: args });
  expect(status).toBe(200);
  return body.result as { isError: boolean; structuredContent?: any; content: { type: string; text: string }[] };
};

describe("discovery", () => {
  test("the protected resource names this server as its authorization server", async () => {
    const { status, body } = await server.client().get("/.well-known/oauth-protected-resource");
    expect(status).toBe(200);
    expect(body).toEqual({
      resource: `${BASE}/mcp`,
      authorization_servers: [BASE],
      scopes_supported: ["mail.read", "mail.send"],
      bearer_methods_supported: ["header"],
      resource_name: "Mail",
    });
    const forMcp = await server.client().get("/.well-known/oauth-protected-resource/mcp");
    expect(forMcp.body).toEqual(body);
  });

  test("the authorization server's metadata", async () => {
    const { status, body } = await server.client().get("/.well-known/oauth-authorization-server");
    expect(status).toBe(200);
    expect(body).toEqual({
      issuer: BASE,
      authorization_endpoint: `${BASE}/oauth/authorize`,
      token_endpoint: `${BASE}/oauth/token`,
      registration_endpoint: `${BASE}/oauth/register`,
      scopes_supported: ["mail.read", "mail.send"],
      response_types_supported: ["code"],
      response_modes_supported: ["query"],
      grant_types_supported: ["authorization_code", "refresh_token"],
      token_endpoint_auth_methods_supported: ["none", "client_secret_post", "client_secret_basic"],
      code_challenge_methods_supported: ["S256"],
      authorization_response_iss_parameter_supported: true,
    });
  });

  test("an MCP request without a token is challenged toward discovery", async () => {
    const { status, headers, body } = await rpc(server.client(), null, "initialize", { protocolVersion: "2025-06-18" });
    expect(status).toBe(401);
    expect(headers.get("www-authenticate")).toBe(
      `Bearer resource_metadata="${BASE}/.well-known/oauth-protected-resource", scope="mail.read mail.send"`
    );
    expect(body).toEqual({ jsonrpc: "2.0", id: null, error: { code: -32600, message: "Authorization required." } });
  });

  test("a token that is not one of ours is refused as invalid", async () => {
    const { status, headers } = await rpc(server.client(), "mcp1.forged.token", "ping");
    expect(status).toBe(401);
    expect(headers.get("www-authenticate")).toEndWith(', error="invalid_token"');
  });

  test("the endpoint takes POST only", async () => {
    const { status, headers } = await server.client().get("/mcp");
    expect(status).toBe(405);
    expect(headers.get("allow")).toBe("POST");
  });
});

describe("registration", () => {
  test("a public client gets a signed client id and no secret", async () => {
    const body = await register(server.client());
    expect(body).toEqual({
      client_id: expect.stringMatching(/^mcp1\./),
      client_id_issued_at: expect.any(Number),
      client_name: "Claude",
      redirect_uris: [CALLBACK],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
      scope: "mail.read mail.send",
    });
  });

  test("a confidential client gets a secret", async () => {
    const body = await register(server.client(), { token_endpoint_auth_method: "client_secret_post" });
    expect(body).toEqual({
      client_id: expect.stringMatching(/^mcp1\./),
      client_id_issued_at: expect.any(Number),
      client_name: "Claude",
      redirect_uris: [CALLBACK],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "client_secret_post",
      scope: "mail.read mail.send",
      client_secret: expect.stringMatching(/^[A-Za-z0-9_-]{43}$/),
      client_secret_expires_at: 0,
    });
  });

  test("a registration too large to sign into a client id is refused", async () => {
    const long = (port: number) => `http://localhost:${port}/${"a".repeat(1900)}`;
    const { status, body } = await server.client().post("/oauth/register", {
      client_name: "Claude",
      redirect_uris: [long(1), long(2), long(3), long(4)],
    });
    expect(status).toBe(400);
    expect(body).toEqual({
      error: "invalid_client_metadata",
      error_description: "The registration is too large: register fewer or shorter redirect URIs.",
    });
  });

  test("any agent's web, loopback or app callback registers", async () => {
    for (const uri of [
      "https://chatgpt.com/connector_platform_oauth_redirect",
      "https://agent.example/oauth/callback",
      "http://127.0.0.1:33418/callback",
      "cursor://anysphere.cursor-retrieval/oauth/user-mail/callback",
    ]) {
      const { status } = await server.client().post("/oauth/register", {
        client_name: "Agent",
        redirect_uris: [uri],
        token_endpoint_auth_method: "none",
      });
      expect({ uri, status }).toEqual({ uri, status: 201 });
    }
  });

  test("a callback that runs script, reads files or leaves the machine over http is refused", async () => {
    for (const uri of ["http://agent.example/callback", "javascript:alert(1)", "file:///etc/passwd", "https://agent.example/cb#x"]) {
      const { status, body } = await server.client().post("/oauth/register", {
        client_name: "Phish",
        redirect_uris: [uri],
      });
      expect({ uri, status, body }).toEqual({
        uri,
        status: 400,
        body: {
          error: "invalid_redirect_uri",
          error_description: "This server does not send authorization codes to that redirect URI.",
        },
      });
    }
  });
});

describe("the consent page", () => {
  test("shows the client and lets its form send the browser back to the client's origin", async () => {
    const client = server.client();
    const registration = await register(client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    const { status, text, headers } = await client.get(`/oauth/authorize?${form(params)}`);
    expect(status).toBe(200);
    expect(headers.get("content-type")).toBe("text/html; charset=utf-8");
    expect(headers.get("content-security-policy")).toEndWith("form-action 'self' https://claude.ai");
    expect(text).toContain("Allow Claude to read your mail?");
    expect(text).toContain("Access goes to <strong>claude.ai</strong>. Allow only if you started connecting from there");
    expect(text).toContain('type="password"');
  });

  test("an app callback is named by its scheme, and the form may lead there", async () => {
    const client = server.client();
    const callback = "cursor://anysphere.cursor-retrieval/oauth/user-mail/callback";
    const registration = await register(client, { client_name: "Cursor", redirect_uris: [callback] });
    const params = { ...authorizeParams(registration.client_id, pkce().challenge), redirect_uri: callback };
    const { status, text, headers } = await client.get(`/oauth/authorize?${form(params)}`);
    expect(status).toBe(200);
    expect(headers.get("content-security-policy")).toEndWith("form-action 'self' cursor:");
    expect(text).toContain("Access goes to <strong>the app that opens cursor:// links (cursor://anysphere.cursor-retrieval)</strong>.");
  });

  test("an unregistered client is shown an error, not redirected", async () => {
    const params = authorizeParams("mcp1.not.registered", pkce().challenge);
    const { status, text } = await server.client().get(`/oauth/authorize?${form(params)}`);
    expect(status).toBe(400);
    expect(text).toContain("This client is not registered here.");
  });

  test("a request without PKCE is sent back with an error", async () => {
    const client = server.client();
    const registration = await register(client);
    const { code_challenge_method: _, ...params } = authorizeParams(registration.client_id, pkce().challenge);
    const { status, headers } = await client.get(`/oauth/authorize?${form(params)}`);
    expect(status).toBe(302);
    const location = new URL(headers.get("location")!);
    expect(location.origin + location.pathname).toBe(CALLBACK);
    expect(Object.fromEntries(location.searchParams)).toEqual({
      error: "invalid_request",
      error_description: "PKCE with the S256 method is required.",
      state: "state-1",
      iss: BASE,
    });
  });

  test("allowing as the signed-in user sends a code back with the state", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const params = authorizeParams(registration.client_id, pkce().challenge, "abc");
    const { status, headers } = await decide(box.client, params);
    expect(status).toBe(302);
    const location = new URL(headers.get("location")!);
    expect(location.origin + location.pathname).toBe(CALLBACK);
    expect(location.searchParams.get("code")).toStartWith("mcp1.");
    expect(location.searchParams.get("state")).toBe("abc");
    expect(location.searchParams.get("iss")).toBe(BASE);
  });

  test("cancelling sends access_denied back", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    const { status, headers } = await decide(box.client, params, { decision: "deny" });
    expect(status).toBe(302);
    expect(new URL(headers.get("location")!).searchParams.get("error")).toBe("access_denied");
  });

  test("without a session the page asks for a password, and takes the right one", async () => {
    const user = await createUser(server, "consentpw");
    const client = server.client();
    const registration = await register(client);
    const params = authorizeParams(registration.client_id, pkce().challenge);

    const missing = await decide(client, params);
    expect(missing.status).toBe(401);
    expect(missing.text).toContain("Sign in to continue");

    const wrong = await decide(client, params, { username: user.username, password: "not-the-password" });
    expect(wrong.status).toBe(401);
    expect(wrong.text).toContain("Invalid credentials.");

    const halves: Record<string, string>[] = [{ username: user.username }, { password: user.password }];
    for (const half of halves) {
      const partial = await decide(client, params, half);
      expect({ half, status: partial.status }).toEqual({ half, status: 401 });
      expect(partial.text).toContain("Enter both your username and password.");
    }

    const right = await decide(client, params, { username: user.username, password: user.password });
    expect(right.status).toBe(302);
    expect(codeOf(right.headers.get("location")!)).toStartWith("mcp1.");
  });

  test("filled-in fields never fall back to the browser's session", async () => {
    const box = await newMailbox(server);
    const other = await createUser(server, "consentother");
    const registration = await register(box.client);
    const params = authorizeParams(registration.client_id, pkce().challenge);

    // Half-filled: refused, not taken as the session's account.
    const partial = await decide(box.client, params, { username: other.username });
    expect(partial.status).toBe(401);
    expect(partial.text).toContain("Enter both your username and password.");

    // A wrong password keeps the fields, so it can be tried again.
    const wrong = await decide(box.client, params, { username: other.username, password: "not-the-password" });
    expect(wrong.status).toBe(401);
    expect(wrong.text).toContain('type="password"');
    expect(wrong.text).not.toContain("Signed in as");
  });

  test("a repeated parameter is refused", async () => {
    const client = server.client();
    const registration = await register(client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    for (const extra of ["scope=mail.send", `resource=${encodeURIComponent("https://other.example/mcp")}`, `redirect_uri=${encodeURIComponent(CALLBACK)}`]) {
      const page = await client.get(`/oauth/authorize?${form(params)}&${extra}`);
      expect({ extra, status: page.status, location: page.headers.get("location") }).toEqual({ extra, status: 400, location: null });
      expect(page.text).toContain("The request repeats");
    }
  });

  test("a post from another site is refused", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    const { status } = await box.client.request("POST", "/oauth/authorize", {
      body: form({ ...params, decision: "allow" }),
      headers: { ...FORM, "Sec-Fetch-Site": "cross-site" },
    });
    expect(status).toBe(403);
  });
});

describe("the token endpoint", () => {
  test("a code is redeemed once, with its verifier, for a bearer token", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const { verifier, challenge } = pkce();
    const consent = await decide(box.client, authorizeParams(registration.client_id, challenge));
    const code = codeOf(consent.headers.get("location")!);
    const fields = {
      grant_type: "authorization_code",
      code,
      redirect_uri: CALLBACK,
      client_id: registration.client_id,
    };

    const wrongVerifier = await redeem(box.client, { ...fields, code_verifier: pkce().verifier });
    expect(wrongVerifier.status).toBe(400);
    expect(wrongVerifier.body.error).toBe("invalid_grant");

    const { status, headers, body } = await redeem(box.client, { ...fields, code_verifier: verifier });
    expect(status).toBe(200);
    expect(headers.get("cache-control")).toBe("no-store");
    expect(body).toEqual({
      access_token: expect.stringMatching(/^mcp1\./),
      token_type: "Bearer",
      expires_in: 3600,
      refresh_token: expect.stringMatching(/^mcp1\./),
      scope: "mail.read",
    });

    const again = await redeem(box.client, { ...fields, code_verifier: verifier });
    expect(again.status).toBe(400);
    expect(again.body).toEqual({ error: "invalid_grant", error_description: "The code has already been used." });
  });

  test("a code issued to one client is refused to another", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const other = await register(box.client);
    const { verifier, challenge } = pkce();
    const consent = await decide(box.client, authorizeParams(registration.client_id, challenge));
    const { status, body } = await redeem(box.client, {
      grant_type: "authorization_code",
      code: codeOf(consent.headers.get("location")!),
      client_id: other.client_id,
      code_verifier: verifier,
    });
    expect(status).toBe(400);
    expect(body.error).toBe("invalid_grant");
  });

  test("a code must name the redirect URI its request named, once", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const { verifier, challenge } = pkce();
    const consent = await decide(box.client, authorizeParams(registration.client_id, challenge));
    const code = codeOf(consent.headers.get("location")!);
    const fields = { grant_type: "authorization_code", code, client_id: registration.client_id, code_verifier: verifier };

    const twice = await box.client.request("POST", "/oauth/token", {
      body: `${form({ ...fields, redirect_uri: CALLBACK })}&redirect_uri=${encodeURIComponent("https://claude.com/api/mcp/auth_callback")}`,
      headers: FORM,
    });
    expect({ status: twice.status, body: twice.body }).toEqual({
      status: 400,
      body: { error: "invalid_request", error_description: "redirect_uri must not be repeated." },
    });

    const without = await redeem(box.client, fields);
    expect({ status: without.status, body: without.body }).toEqual({
      status: 400,
      body: { error: "invalid_grant", error_description: "redirect_uri is required: the authorization request named one." },
    });
  });

  test("a refresh token gets a new access token", async () => {
    const box = await newMailbox(server);
    const tokens = await connect(box);
    const { status, body } = await redeem(box.client, {
      grant_type: "refresh_token",
      refresh_token: tokens.refresh_token,
      client_id: tokens.clientId,
    });
    expect(status).toBe(200);
    expect(body).toEqual({
      access_token: expect.stringMatching(/^mcp1\./),
      token_type: "Bearer",
      expires_in: 3600,
      refresh_token: expect.stringMatching(/^mcp1\./),
      scope: "mail.read",
    });
    // The grant ends a fixed time after consent: a refresh does not push that end out.
    expect(body.refresh_token).toBe(tokens.refresh_token);
    const { status: pinged } = await rpc(server.client(), body.access_token, "ping");
    expect(pinged).toBe(200);
  });

  test("a password change revokes every token", async () => {
    const box = await newMailbox(server);
    const tokens = await connect(box);
    expect((await rpc(server.client(), tokens.access_token, "ping")).status).toBe(200);

    await server.db.update("users", { user_id: box.id }, { password_version: 2 });

    const { status, headers } = await rpc(server.client(), tokens.access_token, "ping");
    expect(status).toBe(401);
    expect(headers.get("www-authenticate")).toEndWith(', error="invalid_token"');
    const refresh = await redeem(box.client, {
      grant_type: "refresh_token",
      refresh_token: tokens.refresh_token,
      client_id: tokens.clientId,
    });
    expect(refresh.status).toBe(400);
    expect(refresh.body.error).toBe("invalid_grant");
  });
});

describe("the MCP endpoint", () => {
  test("initialize, the initialized notification, and the tools", async () => {
    const box = await newMailbox(server);
    const { access_token: token } = await connect(box);

    const init = await rpc(server.client(), token, "initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "test", version: "1" },
    });
    expect(init.status).toBe(200);
    expect(init.body.result).toEqual({
      protocolVersion: "2025-06-18",
      capabilities: { tools: { listChanged: false } },
      serverInfo: { name: "mail", title: "Mail", version: "1.0.0" },
      instructions: expect.any(String),
    });

    const notified = await server.client().request("POST", "/mcp", {
      json: { jsonrpc: "2.0", method: "notifications/initialized" },
      headers: { Authorization: `Bearer ${token}` },
    });
    expect(notified.status).toBe(202);
    expect(notified.text).toBe("");

    const listed = await rpc(server.client(), token, "tools/list");
    const readOnly = { readOnlyHint: true, destructiveHint: false, idempotentHint: true, openWorldHint: false };
    const limit = { type: "integer", minimum: 1, maximum: 50, description: "At most this many messages (default 20)." };
    const id = { type: "string", description: "The mail's id, from search_mail, list_mail or get_thread." };
    const tool = (name: string, title: string, inputSchema: unknown) => ({
      name,
      title,
      description: expect.any(String),
      inputSchema,
      annotations: readOnly,
    });
    expect(listed.body).toEqual({
      jsonrpc: "2.0",
      id: expect.any(Number),
      result: {
        tools: [
          tool("search_mail", "Search mail", {
            type: "object",
            properties: { query: { type: "string", description: "Words to search for." }, limit },
            required: ["query"],
          }),
          tool("list_mail", "List mail", {
            type: "object",
            properties: {
              folder: {
                type: "string",
                enum: ["inbox", "sent", "saved", "spam"],
                description: "Which folder (default inbox).",
              },
              account: {
                type: "string",
                description: "One account address, as list_accounts lists them. Omit for all accounts.",
              },
              limit,
              cursor: { type: "string", description: "next_cursor of the previous page." },
            },
          }),
          tool("read_mail", "Read a mail", {
            type: "object",
            properties: {
              id,
              max_length: {
                type: "integer",
                minimum: 1,
                maximum: 100000,
                description: "Cut the text after this many characters (default 20000).",
              },
            },
            required: ["id"],
          }),
          tool("get_thread", "Get a conversation", { type: "object", properties: { id }, required: ["id"] }),
          tool("list_accounts", "List accounts", { type: "object", properties: {} }),
        ],
      },
    });
  });

  test("search, list, read and thread see the user's mail, and reading leaves it unread", async () => {
    const box = await newMailbox(server);
    const mail = await box.mail({
      subject: "Quarterly invoice",
      text: "Please find the invoice attached.",
      date: "2026-01-02T03:04:05.678Z",
    });
    const { access_token: token } = await connect(box);
    const client = server.client();

    const found = await callTool(client, token, "search_mail", { query: "invoice" });
    expect(found.isError).toBe(false);
    expect(found.structuredContent).toEqual({
      total: 1,
      messages: [
        {
          id: mail.mail_id,
          subject: "Quarterly invoice",
          date: "2026-01-02T03:04:05.678Z",
          from: "Remote Sender <sender@remote.example>",
          to: box.address(),
          snippet: "Please find the invoice attached.",
        },
      ],
    });
    expect(JSON.parse(found.content[0]!.text)).toEqual(found.structuredContent);

    const row = {
      id: mail.mail_id,
      subject: "Quarterly invoice",
      date: "2026-01-02T03:04:05.678Z",
      from: "Remote Sender <sender@remote.example>",
      to: box.address(),
      snippet: "Please find the invoice attached.",
    };
    const listed = await callTool(client, token, "list_mail", { limit: 10 });
    expect(listed.structuredContent).toEqual({ messages: [row], next_cursor: null });

    const forAccount = await callTool(client, token, "list_mail", { account: box.address() });
    expect(forAccount.structuredContent).toEqual({ messages: [row], next_cursor: null });

    const sent = await callTool(client, token, "list_mail", { folder: "sent" });
    expect(sent.structuredContent).toEqual({ messages: [], next_cursor: null });

    const read = await callTool(client, token, "read_mail", { id: mail.mail_id });
    expect(read.structuredContent).toEqual({
      id: mail.mail_id,
      subject: "Quarterly invoice",
      date: "2026-01-02T03:04:05.678Z",
      from: "Remote Sender <sender@remote.example>",
      to: box.address(),
      messageId: expect.any(String),
      text: "Please find the invoice attached.",
    });
    const stored = await server.db.one<{ read: boolean }>("mails", { mail_id: mail.mail_id });
    expect(stored!.read).toBe(false);

    const thread = await callTool(client, token, "get_thread", { id: mail.mail_id });
    expect(thread.structuredContent).toEqual({ messages: [row] });

    const accounts = await callTool(client, token, "list_accounts");
    expect(accounts.structuredContent).toEqual({
      received: [{ address: box.address(), messages: 1, unread: 1, latest: expect.any(String) }],
      sent: [],
      spam: [],
      shared: [],
    });
  });

  test("another user's mail is not found", async () => {
    const owner = await newMailbox(server);
    const mail = await owner.mail({ subject: "Private", text: "Not yours." });
    const other = await newMailbox(server);
    const { access_token: token } = await connect(other);
    const read = await callTool(server.client(), token, "read_mail", { id: mail.mail_id });
    expect(read).toEqual({ content: [{ type: "text", text: "No mail has this id." }], isError: true });
    const found = await callTool(server.client(), token, "search_mail", { query: "Private" });
    expect(found.structuredContent).toEqual({ total: 0, messages: [] });
  });
});

describe("a domain viewer", () => {
  test("reads the shared domain's mail as the app shows it, and nothing of the owner's beyond it", async () => {
    const shared = "mcp-shared.example";
    const owner = await newMailbox(server, "mcpowner");
    const viewer = await newMailbox(server, "mcpviewer");
    await giveDomains(server, owner.id, [shared]);
    const share = await owner.client.post("/api/domains/viewers", { name: shared, username: viewer.username });
    expect(share.body.status).toBe("success");
    const mail = await owner.mail({
      to: [addr(`info@${shared}`)],
      bcc: [addr("hidden@elsewhere.example")],
      envelope_to: [{ address: `info@${shared}` }],
      subject: "Shared kiwi report",
      text: "For the shared domain.",
      message_id: "<kiwi@remote.example>",
      date: "2026-01-02T00:00:00.000Z",
    });
    // The owner's own mail on another of their domains.
    await owner.mail({ subject: "Private kiwi note", text: "Owner only.", date: "2026-01-03T00:00:00.000Z" });

    const { access_token: token } = await connect(viewer);
    const client = server.client();
    const row = {
      id: mail.mail_id,
      subject: "Shared kiwi report",
      date: "2026-01-02T00:00:00.000Z",
      from: "Remote Sender <sender@remote.example>",
      to: `info@${shared}`,
      bcc: "hidden@elsewhere.example",
      snippet: "For the shared domain.",
    };

    // The app's list for the viewed account shows the same row, Bcc included.
    const inApp = await viewer.client.get(`/api/mails/headers/${encodeURIComponent(`info@${shared}`)}`);
    expect(inApp.body.body.map((header: { bcc?: { text: string } }) => header.bcc?.text)).toEqual(["hidden@elsewhere.example"]);

    const listed = await callTool(client, token, "list_mail", { account: `info@${shared}` });
    expect(listed.structuredContent).toEqual({ messages: [row], next_cursor: null });

    const read = await callTool(client, token, "read_mail", { id: mail.mail_id });
    expect(read.structuredContent).toEqual({
      id: mail.mail_id,
      subject: "Shared kiwi report",
      date: "2026-01-02T00:00:00.000Z",
      from: "Remote Sender <sender@remote.example>",
      to: `info@${shared}`,
      bcc: "hidden@elsewhere.example",
      messageId: "<kiwi@remote.example>",
      text: "For the shared domain.",
    });

    const thread = await callTool(client, token, "get_thread", { id: mail.mail_id });
    expect(thread.structuredContent).toEqual({ messages: [row] });

    const found = await callTool(client, token, "search_mail", { query: "kiwi" });
    expect(found.structuredContent).toEqual({ total: 0, messages: [] });
  });
});

describe("the sign-in mode", () => {
  test("a grant made with a password ends when password sign-in is turned off", async () => {
    const issuer = await startIssuer();
    const sso = await startServer({ env: issuer.env({ AUTH_LOCAL_LOGIN: "true" }) });
    try {
      const user = await createUser(sso, "mcpmode");
      const client = sso.client();
      const registration = await register(client);
      const { verifier, challenge } = pkce();
      const params = authorizeParams(registration.client_id, challenge);
      const page = await client.get(`/oauth/authorize?${form(params)}`);
      expect(page.text).toContain("leave these empty to sign in with single sign-on");
      const consent = await decide(client, params, { username: user.username, password: user.password });
      expect(consent.status).toBe(302);
      const tokens = await redeem(client, {
        grant_type: "authorization_code",
        code: codeOf(consent.headers.get("location")!),
        redirect_uri: CALLBACK,
        client_id: registration.client_id,
        code_verifier: verifier,
      });
      expect(tokens.status).toBe(200);
      expect((await rpc(sso.client(), tokens.body.access_token, "ping")).status).toBe(200);

      // Fields left empty mean single sign-on, as the page says, even from a
      // browser signed in with a password.
      const browser = sso.client();
      expect((await browser.login(user.username, user.password)).status).toBe(200);
      const empty = await decide(browser, params);
      expect(empty.status).toBe(302);
      expect(new URL(empty.headers.get("location")!).origin).toBe(issuer.issuer);

      await sso.restart({ AUTH_LOCAL_LOGIN: "false" });

      const { status, headers } = await rpc(sso.client(), tokens.body.access_token, "ping");
      expect(status).toBe(401);
      expect(headers.get("www-authenticate")).toEndWith(', error="invalid_token"');
      const refresh = await redeem(sso.client(), {
        grant_type: "refresh_token",
        refresh_token: tokens.body.refresh_token,
        client_id: registration.client_id,
      });
      expect(refresh.status).toBe(400);
      expect(refresh.body).toEqual({ error: "invalid_grant", error_description: "The grant has been revoked." });
    } finally {
      await sso.stop();
      await issuer.stop();
    }
  }, 90_000);
});

describe("a grant made through single sign-on", () => {
  const MINUTE = 60 * 1000;
  const DAY = 24 * 60 * MINUTE;
  const alice = person("mcpalice");
  let issuer: FakeIssuer;
  let sso: TestServer;

  beforeAll(async () => {
    issuer = await startIssuer();
    sso = await startServer({ env: issuer.env() });
  }, 90_000);
  afterAll(async () => {
    await sso?.stop();
    await issuer?.stop();
  });
  beforeEach(async () => {
    await sso.db.remove("sessions");
    issuer.resetReplies();
    issuer.rotateRefreshTokens = false;
    issuer.up();
    issuer.clearCalls();
  });

  interface Row {
    session_id: string;
    session_username: string;
    auth_sid: string | null;
    auth_refresh_token: string | null;
    auth_recheck_at: Date | null;
    cookie_expires: Date | null;
  }
  const rows = () =>
    sso.db.pick<Row>("sessions", [
      "session_id", "session_username", "auth_sid", "auth_refresh_token", "auth_recheck_at", "cookie_expires",
    ]);
  const grantRows = async () => (await rows()).filter((row) => row.session_id.startsWith("connector:"));
  const makeRecheckDue = async (minutesAgo = 1) => {
    for (const row of await grantRows()) {
      await sso.db.update("sessions", { session_id: row.session_id }, { auth_recheck_at: now().sub(minutes(minutesAgo)) });
    }
  };

  /**
   * Allows a connector from `client`'s browser, through the provider's sign-in
   * as `who`; `scope` is what the client asks for, `extra` what the form posts besides.
   */
  const allowThroughProvider = async (
    client: ApiClient,
    who: Identity,
    scope = "mail.read",
    extra: Record<string, string> = {}
  ) => {
    const registration = await register(client);
    const { verifier, challenge } = pkce();
    const params = authorizeParams(registration.client_id, challenge, "state-1", scope);
    const sent = await decide(client, params, extra);
    expect(sent.status).toBe(302);
    const authorizeUrl = new URL(sent.headers.get("location")!);
    expect(`${authorizeUrl.origin}${authorizeUrl.pathname}`).toBe(`${issuer.issuer}/oauth/authorize`);
    // Never a silent sign-in: the provider confirms the account.
    expect(authorizeUrl.searchParams.get("prompt")).toBe("login");
    const code = issuer.authorize(authorizeUrl, who);
    const back = await client.get(
      `/api/auth/callback?code=${encodeURIComponent(code)}&state=${encodeURIComponent(authorizeUrl.searchParams.get("state")!)}`
    );
    return { registration, verifier, back };
  };

  /** Connects as `who` and redeems the code: the tokens. */
  const connectThroughProvider = async (
    client: ApiClient,
    who: Identity = alice,
    scope = "mail.read",
    extra: Record<string, string> = {}
  ) => {
    const { registration, verifier, back } = await allowThroughProvider(client, who, scope, extra);
    expect(back.status).toBe(302);
    const location = new URL(back.headers.get("location")!);
    expect(`${location.origin}${location.pathname}`).toBe(CALLBACK);
    expect(location.searchParams.get("state")).toBe("state-1");
    expect(location.searchParams.get("iss")).toBe(BASE);
    const { status, body } = await redeem(client, {
      grant_type: "authorization_code",
      code: location.searchParams.get("code")!,
      redirect_uri: CALLBACK,
      client_id: registration.client_id,
      code_verifier: verifier,
    });
    expect(status).toBe(200);
    return {
      clientId: registration.client_id as string,
      ...(body as { access_token: string; refresh_token: string; scope: string }),
    };
  };

  const ping = async (token: string) => (await rpc(sso.client(), token, "ping")).status;
  const refresh = (clientId: string, refreshToken: string) =>
    redeem(sso.client(), { grant_type: "refresh_token", refresh_token: refreshToken, client_id: clientId });
  const REVOKED = { error: "invalid_grant", error_description: "The grant has been revoked." };

  test("signs in at the provider for the grant alone, starting no browser session", async () => {
    const client = sso.client();
    const page = await client.get(`/oauth/authorize?${form(authorizeParams((await register(client)).client_id, pkce().challenge))}`);
    expect(page.text).toContain("Allow asks you to sign in with single sign-on");
    expect(page.headers.get("content-security-policy")).toContain(`form-action 'self' https://claude.ai ${issuer.issuer}`);

    const before = Date.now();
    const tokens = await connectThroughProvider(client);
    const after = Date.now();
    expect(client.cookies.get("connect.sid")).toBeUndefined();
    expect(client.cookies.get("__Host-mcp-consent")).toBeUndefined();

    const all = await rows();
    expect(all.length).toBe(1);
    const [grant] = all;
    expect(grant!.session_id).toStartWith("connector:");
    expect(grant!.session_username).toBe("mcpalice");
    expect(grant!.auth_sid).toBe("ses_mcpalice");
    expect(issuer.refreshTokens.get(grant!.auth_refresh_token!)).toEqual({ who: alice, revoked: false });
    expect(grant!.auth_recheck_at!.getTime()).toBeGreaterThanOrEqual(before + 10 * MINUTE - 1000);
    expect(grant!.auth_recheck_at!.getTime()).toBeLessThanOrEqual(after + 10 * MINUTE);
    // Redeeming the code made the row last as long as the grant.
    expect(grant!.cookie_expires!.getTime()).toBeGreaterThanOrEqual(before + 30 * DAY - 1000);
    expect(grant!.cookie_expires!.getTime()).toBeLessThanOrEqual(after + 30 * DAY);

    expect(await ping(tokens.access_token)).toBe(200);
    const accounts = await callTool(sso.client(), tokens.access_token, "list_accounts");
    expect(accounts.isError).toBe(false);

    // The grant's row is never a browser session, even under a cookie signed with the server's secret.
    const asCookie = await sso.client().request("GET", "/api/users/login", {
      headers: { Cookie: sessionCookie(grant!.session_id, sessionSecret(sso)) },
    });
    expect(asCookie.body.body.user).toBeUndefined();
    expect((await grantRows()).length).toBe(1);
  });

  test("the access picked on the page survives the provider's sign-in, and its refresh", async () => {
    const toolNames = async (token: string) => {
      const { body } = await rpc(sso.client(), token, "tools/list");
      return (body.result.tools as { name: string }[]).map((tool) => tool.name);
    };
    for (const [access, scope, sends] of [
      ["read", "mail.read", false],
      ["send", "mail.read mail.send", true],
    ] as const) {
      const tokens = await connectThroughProvider(sso.client(), alice, "mail.read mail.send", { access });
      expect({ access, scope: tokens.scope }).toEqual({ access, scope });
      expect({ access, sends: (await toolNames(tokens.access_token)).includes("send_mail") }).toEqual({ access, sends });
      const refreshed = await refresh(tokens.clientId, tokens.refresh_token);
      expect({ access, status: refreshed.status, scope: refreshed.body.scope }).toEqual({ access, status: 200, scope });
    }
    // Nothing picked reads.
    expect((await connectThroughProvider(sso.client(), alice, "mail.read mail.send")).scope).toBe("mail.read");
  });

  test("leaves the browser's own single sign-on session as it was", async () => {
    const client = sso.client();
    const { done } = await signIn(client, issuer, { who: alice });
    expect(done.headers.get("location")).toBe("/");
    const [web] = await rows();
    const tokens = await connectThroughProvider(client);
    expect(await ping(tokens.access_token)).toBe(200);
    expect((await client.get("/api/users/login")).body.body.user.username).toBe("mcpalice");
    const after = await rows();
    expect(after.length).toBe(2);
    // Its own provider fields and token are untouched; its expiry rolls with each request, as any session's.
    const { cookie_expires: _rolled, ...kept } = after.find((row) => row.session_id === web!.session_id)!;
    const { cookie_expires: _was, ...was } = web!;
    expect(kept).toEqual(was);
    const grant = after.find((row) => row.session_id !== web!.session_id)!;
    expect(grant.auth_refresh_token).not.toBe(web!.auth_refresh_token);
  });

  test("a due re-check refreshes with the provider, and the next use asks nothing", async () => {
    issuer.rotateRefreshTokens = true;
    const tokens = await connectThroughProvider(sso.client());
    const [row] = await grantRows();
    await makeRecheckDue();
    issuer.clearCalls();

    expect(await ping(tokens.access_token)).toBe(200);
    const refreshes = issuer.seen("/oauth/token");
    expect(refreshes.length).toBe(1);
    expect(refreshes[0]!.form.get("refresh_token")).toBe(row!.auth_refresh_token);
    const [rechecked] = await grantRows();
    expect(rechecked!.auth_refresh_token).not.toBe(row!.auth_refresh_token);
    expect(rechecked!.auth_recheck_at!.getTime()).toBeGreaterThan(Date.now() + 9 * MINUTE);

    issuer.clearCalls();
    expect(await ping(tokens.access_token)).toBe(200);
    expect((await refresh(tokens.clientId, tokens.refresh_token)).status).toBe(200);
    expect(issuer.seen("/oauth/token")).toEqual([]);
  });

  test("parallel requests make one re-check", async () => {
    issuer.rotateRefreshTokens = true;
    const tokens = await connectThroughProvider(sso.client());
    await makeRecheckDue();
    issuer.clearCalls();
    const statuses = await Promise.all(Array.from({ length: 5 }, () => ping(tokens.access_token)));
    expect(statuses).toEqual([200, 200, 200, 200, 200]);
    expect(issuer.seen("/oauth/token").length).toBe(1);
  });

  test("ends when the provider refuses the re-check", async () => {
    const tokens = await connectThroughProvider(sso.client());
    const [row] = await grantRows();
    issuer.refreshTokens.get(row!.auth_refresh_token!)!.revoked = true;
    await makeRecheckDue();

    const { status, headers } = await rpc(sso.client(), tokens.access_token, "ping");
    expect(status).toBe(401);
    expect(headers.get("www-authenticate")).toEndWith(', error="invalid_token"');
    expect(await grantRows()).toEqual([]);
    const refused = await refresh(tokens.clientId, tokens.refresh_token);
    expect({ status: refused.status, body: refused.body }).toEqual({ status: 400, body: REVOKED });
  });

  test("serves while the provider is down, until the re-check is an hour late", async () => {
    const tokens = await connectThroughProvider(sso.client());
    await issuer.down();
    await makeRecheckDue(30);
    expect(await ping(tokens.access_token)).toBe(200);
    expect((await grantRows()).length).toBe(1);

    await makeRecheckDue(61);
    expect(await ping(tokens.access_token)).toBe(401);
    expect(await grantRows()).toEqual([]);
  });

  test("ends with the provider session it signed in with", async () => {
    const tokens = await connectThroughProvider(sso.client());
    const delivered = await sso.client().request("POST", "/api/auth/events", {
      body: issuer.eventToken({ "session.ended": { sid: "ses_mcpalice" } }),
      headers: { "Content-Type": "application/secevent+jwt" },
    });
    expect(delivered.status).toBe(202);
    expect(await grantRows()).toEqual([]);
    expect(await ping(tokens.access_token)).toBe(401);
    const refused = await refresh(tokens.clientId, tokens.refresh_token);
    expect({ status: refused.status, body: refused.body }).toEqual({ status: 400, body: REVOKED });
  });

  test("a code never redeemed leaves a row that expires with it", async () => {
    const before = Date.now();
    const { back } = await allowThroughProvider(sso.client(), alice);
    expect(back.status).toBe(302);
    const [grant] = await grantRows();
    expect(grant!.cookie_expires!.getTime()).toBeGreaterThanOrEqual(before + 5 * MINUTE - 1000);
    expect(grant!.cookie_expires!.getTime()).toBeLessThanOrEqual(Date.now() + 5 * MINUTE);
  });

  test("a browser sign-in never finishes a waiting consent, whatever it asks to return to", async () => {
    const client = sso.client();
    const registration = await register(client);
    const sent = await decide(client, authorizeParams(registration.client_id, pkce().challenge));
    expect(client.cookies.get("__Host-mcp-consent")).toBeDefined();

    for (const returnTo of ["/oauth/authorize/sso", "/OAUTH/authorize/sso/", "/oauth/authorize/sso?x=1"]) {
      const started = await client.get(`/api/auth/login?returnTo=${encodeURIComponent(returnTo)}`);
      expect(started.status).toBe(302);
      expect({ returnTo, kept: decodeLoginCookie(client.cookies.get(LOGIN_COOKIE)!).returnTo }).toEqual({ returnTo, kept: "/" });
    }
    // Signed in that way, the browser gets a session of its own and the consent stays waiting.
    const { done } = await signIn(client, issuer, { who: alice, returnTo: "/oauth/authorize/sso" });
    expect(done.headers.get("location")).toBe("/");
    expect(client.cookies.get("connect.sid")).toBeDefined();
    expect(await grantRows()).toEqual([]);
    expect(sent.status).toBe(302);
  });

  test("a provider sign-in that does not complete sends the client its error", async () => {
    const client = sso.client();
    const registration = await register(client);
    const sent = await decide(client, authorizeParams(registration.client_id, pkce().challenge));
    const authorizeUrl = new URL(sent.headers.get("location")!);
    const back = await client.get(
      `/api/auth/callback?error=access_denied&state=${encodeURIComponent(authorizeUrl.searchParams.get("state")!)}`
    );
    expect(back.status).toBe(302);
    const location = new URL(back.headers.get("location")!);
    expect(`${location.origin}${location.pathname}`).toBe(CALLBACK);
    expect(Object.fromEntries(location.searchParams)).toEqual({
      error: "access_denied",
      error_description: "Single sign-on did not sign in an account that can connect.",
      state: "state-1",
      iss: BASE,
    });
    expect(client.cookies.get("__Host-mcp-consent")).toBeUndefined();
    expect(client.cookies.get("__Host-login")).toBeUndefined();
    expect(await rows()).toEqual([]);
  });

  test("allowing needs proof the form came from this site, as no session cookie is read", async () => {
    const client = sso.client();
    const registration = await register(client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    const post = (headers: Record<string, string>) =>
      client.request("POST", "/oauth/authorize", { body: form({ ...params, decision: "allow" }), headers: { ...FORM, ...headers } });
    const forged: Record<string, string>[] = [{}, { Origin: "https://evil.example" }, { "Sec-Fetch-Site": "same-site", Origin: BASE }];
    for (const headers of forged) {
      const refused = await post(headers);
      expect({ headers, status: refused.status }).toEqual({ headers, status: 403 });
      expect(refused.text).toContain("The request did not come from this site&#39;s consent page.");
    }
    // A browser that sends no Sec-Fetch-Site still sends Origin.
    const allowed = await post({ Origin: BASE });
    expect(allowed.status).toBe(302);
    expect(new URL(allowed.headers.get("location")!).origin).toBe(issuer.issuer);
  });

  test("a provider sign-in that comes back without its consent grants nothing", async () => {
    const client = sso.client();
    const registration = await register(client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    const sent = await decide(client, params);
    const authorizeUrl = new URL(sent.headers.get("location")!);
    client.cookies.delete("__Host-mcp-consent");
    const code = issuer.authorize(authorizeUrl, alice);
    const back = await client.get(
      `/api/auth/callback?code=${encodeURIComponent(code)}&state=${encodeURIComponent(authorizeUrl.searchParams.get("state")!)}`
    );
    expect(back.status).toBe(400);
    expect(back.text).toContain("The connection request has expired.");
    expect(back.headers.get("location")).toBeNull();
    expect(await rows()).toEqual([]);
  });
});

describe("sending", () => {
  beforeEach(() => {
    server.mailgun.reset();
  });

  const SEND = "mail.read mail.send";
  const toolNames = async (token: string) => {
    const { body } = await rpc(server.client(), token, "tools/list");
    return (body.result.tools as { name: string }[]).map((tool) => tool.name);
  };

  test("a client asking to send is offered the choice, with reading picked to start", async () => {
    const client = server.client();
    const registration = await register(client);
    const asksToSend = await client.get(`/oauth/authorize?${form(authorizeParams(registration.client_id, pkce().challenge, "s", SEND))}`);
    expect(asksToSend.status).toBe(200);
    expect(asksToSend.text).toContain("Allow Claude to read your mail and send mail?");
    expect(asksToSend.text).toContain('<input type="radio" name="access" value="read" checked>');
    expect(asksToSend.text).toContain('<input type="radio" name="access" value="send">');

    const asksToRead = await client.get(`/oauth/authorize?${form(authorizeParams(registration.client_id, pkce().challenge))}`);
    expect(asksToRead.status).toBe(200);
    expect(asksToRead.text).toContain("Allow Claude to read your mail?");
    expect(asksToRead.text).not.toContain('name="access"');
  });

  test("allowing reading alone gives a connection that cannot send, though the client asked", async () => {
    const box = await newMailbox(server);
    const tokens = await connect(box, SEND, { access: "read" });
    expect(tokens.scope).toBe("mail.read");
    expect(await toolNames(tokens.access_token)).not.toContain("send_mail");

    const refused = await callTool(server.client(), tokens.access_token, "send_mail", {
      from: box.address(),
      to: "friend@remote.example",
      subject: "Hello",
      text: "Hi",
    });
    expect(refused.isError).toBe(true);
    expect(refused.content[0]!.text).toContain("This connection may only read mail");
    expect(server.mailgun.requests).toHaveLength(0);
    expect(await server.db.count("mails", { user_id: box.id })).toBe(0);
  });

  test("a form that picks sending the request did not ask for is refused, and gives no code", async () => {
    const box = await newMailbox(server);
    const registration = await register(box.client);
    const params = authorizeParams(registration.client_id, pkce().challenge);
    for (const access of ["send", "write"]) {
      const answer = await decide(box.client, params, { access });
      expect({ access, status: answer.status, location: answer.headers.get("location") }).toEqual({ access, status: 400, location: null });
      expect(answer.text).toContain("The form picked access the request did not ask for.");
    }
    const twice = await box.client.request("POST", "/oauth/authorize", {
      body: `${form({ ...authorizeParams(registration.client_id, pkce().challenge, "s", SEND), decision: "allow" })}&access=read&access=send`,
      headers: { ...FORM, "Sec-Fetch-Site": "same-origin" },
    });
    expect(twice.status).toBe(400);
  });

  test("allowing sending: send_mail sends through Mailgun from the user's address, and keeps a copy in Sent", async () => {
    const box = await newMailbox(server);
    const tokens = await connect(box, SEND, { access: "send" });
    expect(tokens.scope).toBe(SEND);
    expect(await toolNames(tokens.access_token)).toEqual([
      "search_mail",
      "list_mail",
      "read_mail",
      "get_thread",
      "list_accounts",
      "send_mail",
    ]);

    const sent = await callTool(server.client(), tokens.access_token, "send_mail", {
      from: box.address(),
      from_name: "Al Box",
      to: ["friend@remote.example", "other@remote.example"],
      cc: "copy@remote.example",
      subject: "Lunch on Friday",
      text: "Are you free?\nSay 12:30.",
    });
    expect(sent.isError).toBe(false);
    expect(sent.structuredContent).toEqual({
      sent: true,
      from: box.address(),
      to: "friend@remote.example, other@remote.example",
      cc: "copy@remote.example",
      subject: "Lunch on Friday",
    });

    expect(server.mailgun.requests).toHaveLength(1);
    const [request] = server.mailgun.requests;
    expect(request!.path).toBe("/v3/mail.test/messages");
    expect(request!.fields.from).toEqual([`Al Box <${box.address()}>`]);
    expect(request!.fields.to).toEqual(["friend@remote.example", "other@remote.example"]);
    expect(request!.fields.cc).toEqual(["copy@remote.example"]);
    expect(request!.fields.subject).toEqual(["Lunch on Friday"]);
    expect(request!.fields.html).toEqual(['<div style="white-space: pre-wrap">Are you free?\nSay 12:30.</div>']);
    // The text part is what the agent wrote: its line break stays.
    expect(request!.fields.text).toEqual(["Are you free?\nSay 12:30."]);

    const copy = await server.db.one<Record<string, any>>("mails", { user_id: box.id, sent: true });
    expect(copy).toMatchObject({ subject: "Lunch on Friday", sent: true, text: "Are you free?\nSay 12:30." });

    // A refresh keeps sending, as the user allowed it.
    const refreshed = await redeem(box.client, {
      grant_type: "refresh_token",
      refresh_token: tokens.refresh_token,
      client_id: tokens.clientId,
    });
    expect(refreshed.body.scope).toBe(SEND);
    expect(await toolNames(refreshed.body.access_token)).toContain("send_mail");
  });

  test("a reply goes out in the answered mail's conversation", async () => {
    const box = await newMailbox(server);
    const answered = await box.mail({
      subject: "Lunch?",
      text: "Friday?",
      message_id: "<question@remote.example>",
    });
    const { access_token: token } = await connect(box, SEND, { access: "send" });
    const sent = await callTool(server.client(), token, "send_mail", {
      from: box.address(),
      to: "sender@remote.example",
      subject: "Re: Lunch?",
      text: "Yes.",
      in_reply_to: answered.mail_id,
    });
    expect(sent.isError).toBe(false);
    expect(sent.structuredContent.in_reply_to).toBe(answered.mail_id);
    const [request] = server.mailgun.requests;
    expect(request!.fields["h:In-Reply-To"]).toEqual(["<question@remote.example>"]);
    expect(request!.fields["h:References"]).toEqual(["<question@remote.example>"]);

    const unknown = await callTool(server.client(), token, "send_mail", {
      from: box.address(),
      to: "sender@remote.example",
      subject: "Re: Lunch?",
      text: "Yes.",
      in_reply_to: crypto.randomUUID(),
    });
    expect(unknown).toEqual({ content: [{ type: "text", text: "No mail has the id in_reply_to names." }], isError: true });
    expect(server.mailgun.requests).toHaveLength(1);
  });

  test("nothing goes out from a domain the user does not own, or to an address that is not one", async () => {
    const box = await newMailbox(server);
    const other = await newMailbox(server);
    const { access_token: token } = await connect(box, SEND, { access: "send" });
    const send = (args: Record<string, unknown>) =>
      callTool(server.client(), token, "send_mail", { to: "friend@remote.example", subject: "Hi", text: "Hi", ...args });

    expect(await send({ from: other.address() })).toEqual({
      content: [{ type: "text", text: `You can't send from ${other.domain}.` }],
      isError: true,
    });
    expect((await send({ from: box.address(), to: "not an address" })).content[0]!.text).toBe(
      "Invalid recipient address: not an address",
    );
    expect((await send({ from: `two words@${box.domain}` })).content[0]!.text).toBe("Invalid sender format");
    // A name may not show another mailbox in From, nor break the header.
    for (const from_name of ["Support <support@bank.example>, x", "A\r\nBcc: x@y.example", "=?utf-8?b?c3VwcG9ydEBiYW5rLmV4YW1wbGU=?="]) {
      expect((await send({ from: box.address(), from_name })).content[0]!.text).toBe(
        'from_name may not hold < > @ , ; : " \\ ( ) [ ], =? or a control character.',
      );
    }
    expect(server.mailgun.requests).toHaveLength(0);
    expect(await server.db.count("mails", { user_id: box.id })).toBe(0);
  });
});
