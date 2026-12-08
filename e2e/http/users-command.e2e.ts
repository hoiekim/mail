import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { createUser, runUserCommand, type TestServer } from "../harness";
import { ImapClient } from "../harness/imap";
import { ANONYMOUS_LOGIN_TEXT, INVALID_CREDENTIALS, startServer } from "./core-helpers";

// `mail-server user …` run next to a live server, on its database, the way an
// operator runs it in the container.
let server: TestServer;

beforeAll(async () => {
  server = await startServer();
}, 120_000);

afterAll(async () => {
  await server?.stop();
});

const CHANGED = { status: "NO", text: "[AUTHENTICATIONFAILED] Credential changed, please re-authenticate" };

const answerTo = async (imap: ImapClient, command: string) => {
  const { status, text } = await imap.command(command);
  return { status, text };
};

const ownedDomains = async (username: string): Promise<string[]> => {
  const user = await server.db.one("users", { username });
  if (!user) return [];
  return (await server.db.rows<{ name: string }>("domains", { user_id: user.user_id }, "name")).map((row) => row.name);
};

const signInAnswer = async (username: string, password: string) =>
  (await server.client().post("/api/users/login", { username, password })).body;

/** A web session and a selected IMAP connection, both signed in as `username`. */
const signedIn = async (username: string, password: string) => {
  const web = server.client();
  await web.login(username, password);
  const imap = await ImapClient.connect(server);
  await imap.login(username, password);
  expect((await imap.command("SELECT INBOX")).status).toBe("OK");
  return { web, imap };
};

describe("mail-server user create", () => {
  test("makes an account that signs in on the web and over IMAP and owns its domains", async () => {
    const result = await runUserCommand(
      server,
      ["create", "dora", "--domain", "Dora.Example", "--email", "dora@elsewhere.example"],
      "password-of-dora\n"
    );
    expect(result).toEqual({
      exitCode: 0,
      stdout: `Created dora (dora@elsewhere.example), receiving mail for dora.${server.domain}, dora.example.\n`,
      stderr: "",
    });
    expect(await ownedDomains("dora")).toEqual([`dora.${server.domain}`, "dora.example"].sort());

    const { imap } = await signedIn("dora", "password-of-dora");
    imap.close();
  });

  test("refuses a name that is taken, and leaves that account as it was", async () => {
    const frank = await createUser(server, "frank");
    const result = await runUserCommand(server, ["create", "frank"], "another-password\n");
    expect(result).toEqual({ exitCode: 1, stdout: "", stderr: "An account named frank already exists.\n" });
    const { imap } = await signedIn("frank", frank.password);
    imap.close();
  });
});

describe("mail-server user set-password", () => {
  test("ends the account's web sessions and IMAP sign-ins; only the new password signs in", async () => {
    const erin = await createUser(server, "erin");
    const { web, imap } = await signedIn("erin", erin.password);

    const result = await runUserCommand(server, ["set-password", "erin"], "new-password-of-erin\n");
    expect(result).toEqual({ exitCode: 0, stdout: "Set a new password for erin.\n", stderr: "" });

    expect((await web.get("/api/users/login")).text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(await answerTo(imap, "NOOP")).toEqual(CHANGED);
    imap.close();
    expect(await signInAnswer("erin", erin.password)).toEqual(INVALID_CREDENTIALS);
    const { imap: again } = await signedIn("erin", "new-password-of-erin");
    again.close();
  });

  test("refuses a short password and an unknown account", async () => {
    expect(await runUserCommand(server, ["set-password", "erin"], "short\n")).toEqual({
      exitCode: 1,
      stdout: "",
      stderr: "The password must be at least 8 characters.\n",
    });
    expect(await runUserCommand(server, ["set-password", "nobody"], "long-enough\n")).toEqual({
      exitCode: 1,
      stdout: "",
      stderr: "There is no account named nobody.\n",
    });
  });
});

describe("mail-server user add-domain", () => {
  test("gives the account a further domain, lower-cased, and refuses one another account owns", async () => {
    await createUser(server, "gina");
    await createUser(server, "hank");
    expect(await runUserCommand(server, ["add-domain", "gina", "Gina.Example.ORG"])).toEqual({
      exitCode: 0,
      stdout: "gina now owns gina.example.org.\n",
      stderr: "",
    });
    expect(await ownedDomains("gina")).toEqual([`gina.${server.domain}`, "gina.example.org"].sort());

    expect(await runUserCommand(server, ["add-domain", "hank", "gina.example.org"])).toEqual({
      exitCode: 1,
      stdout: "",
      stderr: "gina.example.org already belongs to another account.\n",
    });
    expect(await ownedDomains("hank")).toEqual([`hank.${server.domain}`]);
  });
});

describe("mail-server user disable", () => {
  test("ends the account's sessions and its password sign-in, and keeps the account", async () => {
    const ivan = await createUser(server, "ivan");
    const { web, imap } = await signedIn("ivan", ivan.password);

    expect(await runUserCommand(server, ["disable", "ivan"])).toEqual({
      exitCode: 0,
      stdout: "ivan can no longer sign in with a password; its sessions ended.\n",
      stderr: "",
    });

    expect((await web.get("/api/users/login")).text).toBe(ANONYMOUS_LOGIN_TEXT);
    expect(await answerTo(imap, "NOOP")).toEqual(CHANGED);
    imap.close();
    expect(await signInAnswer("ivan", ivan.password)).toEqual(INVALID_CREDENTIALS);
    expect(await ownedDomains("ivan")).toEqual([`ivan.${server.domain}`]);
  });
});

test("an unknown command answers the usage and exits 1", async () => {
  const result = await runUserCommand(server, ["frobnicate", "alice"]);
  expect(result.exitCode).toBe(1);
  expect(result.stdout).toBe("");
  expect(result.stderr).toStartWith("Usage:\n  mail-server user create <username>");
});
