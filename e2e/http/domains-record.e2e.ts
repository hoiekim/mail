/**
 * The verification record a verified domain keeps in DNS: how
 * `GET /api/domains` shows it to the domain's owner and to nobody else, and
 * what `POST /api/domains/record/check` refuses before it asks DNS.
 */
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { giveDomains, giveViewerRole, startServer, type TestServer } from "../harness";
import { NOT_LOGGED_IN } from "./core-helpers";
import { failed, newMailbox, type Mailbox } from "./mails-helpers";

const KEPT = "kept.example.org";
const ASSIGNED = "assigned.example.org";

let server: TestServer;
let owner: Mailbox;
let viewer: Mailbox;
let stranger: Mailbox;

beforeAll(async () => {
  server = await startServer();
  owner = await newMailbox(server, "keeper");
  viewer = await newMailbox(server, "onlooker");
  stranger = await newMailbox(server, "stranger");
  // Verified with a record that has since gone missing.
  await server.db.insert("domains", {
    name: KEPT,
    user_id: owner.id,
    verified_at: "2026-01-01T00:00:00.000Z",
    token: "tok",
    record_checked_at: "2026-03-02T12:00:00.000Z",
    record_missing_since: "2026-03-01T12:00:00.000Z",
  });
  // Given by the operator, never proved by a record.
  await giveDomains(server, owner.id, [ASSIGNED]);
  await giveViewerRole(server, viewer.id, KEPT);
}, 90_000);

afterAll(async () => {
  await server?.stop();
});

const entryOf = async (mailbox: Mailbox, name: string) => {
  const { body } = await mailbox.client.get("/api/domains");
  return body.body.domains.find((domain: { name: string }) => domain.name === name);
};

describe("a verified domain's record", () => {
  test("its owner sees it, what the last look found, and by when to put it back", async () => {
    expect((await entryOf(owner, KEPT)).verification).toEqual({
      record: { type: "TXT", host: `_mail-verification.${KEPT}`, value: "mail-verification=tok" },
      checkedAt: "2026-03-02T12:00:00.000Z",
      missingSince: "2026-03-01T12:00:00.000Z",
      releaseAt: "2026-03-15T12:00:00.000Z",
    });
  });

  test("a domain no record proved has none, and a viewer sees none", async () => {
    expect(await entryOf(owner, ASSIGNED)).not.toHaveProperty("verification");
    expect(await entryOf(owner, owner.domain)).not.toHaveProperty("verification");
    expect(await entryOf(viewer, KEPT)).not.toHaveProperty("verification");
  });
});

describe("checking a record now", () => {
  test("needs a session", async () => {
    const { status, body } = await server.client().post("/api/domains/record/check", { name: KEPT });
    expect({ status, body }).toEqual({ status: 401, body: NOT_LOGGED_IN });
  });

  test("is for the domain's owner only", async () => {
    for (const someone of [stranger, viewer]) {
      const { body } = await someone.client.post("/api/domains/record/check", { name: KEPT });
      expect(body).toEqual(failed("You can only check a domain you own."));
    }
    expect((await entryOf(owner, KEPT)).verification.checkedAt).toBe("2026-03-02T12:00:00.000Z");
  });

  test("is refused for a domain no record proved", async () => {
    for (const name of [ASSIGNED, owner.domain]) {
      const { body } = await owner.client.post("/api/domains/record/check", { name });
      expect(body).toEqual(failed(`${name} has no verification record to check.`));
    }
  });
});
