/**
 * GET /api/domains/mail-servers: the served zone's MX hosts, which Settings ›
 * Domains tells someone adding a domain to point its MX record at.
 *
 * The server asks real DNS here, so the answer for the test zone depends on
 * the network: `[]` where DNS says it has no MX record, `null` where DNS can't
 * be reached. Either way the shape on the wire is the one the client reads.
 * The three outcomes themselves are unit tests in src/server/src/domains.rs.
 */
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { startServer, type TestServer } from "../harness";
import { NOT_LOGGED_IN } from "./core-helpers";
import { newMailbox } from "./mails-helpers";

let server: TestServer;

beforeAll(async () => {
  server = await startServer();
}, 90_000);

afterAll(async () => {
  await server?.stop();
});

describe("GET /api/domains/mail-servers", () => {
  test("needs a session", async () => {
    const { status, body } = await server.client().get("/api/domains/mail-servers");
    expect({ status, body }).toEqual({ status: 401, body: NOT_LOGGED_IN });
  });

  test("answers the zone's mail servers, or null when DNS can't be asked", async () => {
    const { client } = await newMailbox(server, "mx");
    const { status, body } = await client.get("/api/domains/mail-servers");
    expect(status).toBe(200);
    expect(body.status).toBe("success");
    expect(Object.keys(body.body)).toEqual(["mailServers"]);
    const { mailServers } = body.body;
    if (mailServers !== null) {
      expect(Array.isArray(mailServers)).toBe(true);
      for (const server of mailServers) {
        expect(Object.keys(server).sort()).toEqual(["host", "priority"]);
      }
    }
  });
});
