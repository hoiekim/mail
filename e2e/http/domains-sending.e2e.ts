/**
 * Sending from a domain a user added: `GET /api/domains/:name/sending`,
 * `POST /api/domains/sending` and `POST /api/domains/sending/verify`, and
 * what `DELETE /api/domains/:name` leaves in Mailgun, against the stubbed
 * Mailgun account's domains (`/v4/domains`, and `/v3/domains` to remove).
 */
import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import { DOMAIN, giveDomains, giveViewerRole, sleep, startServer, waitFor, type TestServer } from "../harness";
import { NOT_LOGGED_IN } from "./core-helpers";
import { failed, newMailbox, type Mailbox } from "./mails-helpers";

const OWN = "sending.example.org";
const SPF = "v=spf1 include:mailgun.org ~all";
const DKIM = "k=rsa; p=MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQCstubkey";

let server: TestServer;
let owner: Mailbox;
let viewer: Mailbox;

beforeAll(async () => {
  server = await startServer();
  owner = await newMailbox(server, "sender");
  viewer = await newMailbox(server, "reader");
  await giveDomains(server, owner.id, [OWN]);
  await giveViewerRole(server, viewer.id, OWN);
}, 90_000);

afterAll(async () => {
  await server?.stop();
});

beforeEach(() => {
  server.mailgun.reset();
});

/** Each Mailgun request so far, as method and path. */
const mailgunCalls = () => server.mailgun.requests.map(({ method, path }) => `${method} ${path}`);

const records = (valid: "valid" | "unknown") => [
  { type: "TXT", name: OWN, value: SPF, valid },
  { type: "TXT", name: `pic._domainkey.${OWN}`, value: DKIM, valid },
];

describe("sending setup for a domain the user owns", () => {
  test("needs a session", async () => {
    const { status, body } = await server.client().get(`/api/domains/${OWN}/sending`);
    expect({ status, body }).toEqual({ status: 401, body: NOT_LOGGED_IN });
    expect(mailgunCalls()).toEqual([]);
  });

  test("a domain Mailgun lacks reads as not added, and reading adds nothing", async () => {
    const { body } = await owner.client.get(`/api/domains/${OWN}/sending`);
    expect(body).toEqual({ status: "success", body: { name: OWN, state: "notAdded", records: [] } });
    expect(mailgunCalls()).toEqual([`GET /v4/domains/${OWN}`]);
    expect(server.mailgun.domains.size).toBe(0);
  });

  test("setting it up adds it to Mailgun and lists only the records for sending", async () => {
    const { body } = await owner.client.post("/api/domains/sending", { name: OWN });
    // Mailgun's MX records would take the domain's mail away from this server.
    expect(body).toEqual({ status: "success", body: { name: OWN, state: "unverified", records: records("unknown") } });
    expect(mailgunCalls()).toEqual([`GET /v4/domains/${OWN}`, "POST /v4/domains"]);
    expect(server.mailgun.requests[1].fields).toEqual({ name: [OWN] });
    expect([...server.mailgun.domains.keys()]).toEqual([OWN]);

    // Asking again reads the domain back and adds nothing.
    server.mailgun.requests.length = 0;
    const again = await owner.client.post("/api/domains/sending", { name: OWN });
    expect(again.body).toEqual(body);
    expect(mailgunCalls()).toEqual([`GET /v4/domains/${OWN}`]);
  });

  test("checking asks Mailgun to look now, and a domain it found sends", async () => {
    server.mailgun.domains.set(OWN, { name: OWN, state: "unverified" });
    const waiting = await owner.client.post("/api/domains/sending/verify", { name: OWN });
    expect(waiting.body.body.state).toBe("unverified");
    server.mailgun.domains.set(OWN, { name: OWN, state: "active" });
    const { body } = await owner.client.post("/api/domains/sending/verify", { name: OWN });
    expect(body).toEqual({ status: "success", body: { name: OWN, state: "active", records: records("valid") } });
    expect(mailgunCalls()).toEqual([`PUT /v4/domains/${OWN}/verify`, `PUT /v4/domains/${OWN}/verify`]);
  });

  test("only the owner asks, and only for a domain outside the server's zone", async () => {
    const notOwned = failed("You can only set up sending for a domain you own.");
    expect((await viewer.client.get(`/api/domains/${OWN}/sending`)).body).toEqual(notOwned);
    expect((await viewer.client.post("/api/domains/sending", { name: OWN })).body).toEqual(notOwned);
    expect((await viewer.client.post("/api/domains/sending/verify", { name: OWN })).body).toEqual(notOwned);
    expect((await owner.client.post("/api/domains/sending", { name: "nobody.example" })).body).toEqual(notOwned);
    expect((await owner.client.post("/api/domains/sending", {})).body).toEqual(notOwned);

    const ownName = `${owner.username}.${DOMAIN}`;
    expect((await owner.client.get(`/api/domains/${ownName}/sending`)).body).toEqual(
      failed(`${ownName} sends through ${DOMAIN}, which this server sets up itself.`)
    );
    expect(mailgunCalls()).toEqual([]);
  });

  test("a key that may only send is refused in words the owner can pass on", async () => {
    server.mailgun.replyToDomainsOnce(() => Response.json({ message: "Invalid private key" }, { status: 401 }));
    const { body } = await owner.client.post("/api/domains/sending", { name: OWN });
    expect(body).toEqual(
      failed(
        "This server's Mailgun key can only send mail, so it can't set up sending for your domain. " +
          "Ask whoever runs this server to use the Mailgun account's primary API key."
      )
    );
    // Refused at the first read: nothing was created.
    expect(mailgunCalls()).toEqual([`GET /v4/domains/${OWN}`]);
    expect(server.mailgun.domains.size).toBe(0);
  });

  test("Mailgun refusing the add is passed on with its reason", async () => {
    server.mailgun.replyToDomainsOnce(() => Response.json({ message: "Domain not found" }, { status: 404 }));
    server.mailgun.replyToDomainsOnce(() =>
      Response.json({ message: "You have reached the domain limit of your plan" }, { status: 400 })
    );
    const { body } = await owner.client.post("/api/domains/sending", { name: OWN });
    expect(body).toEqual(failed(`Mailgun refused ${OWN}: You have reached the domain limit of your plan`));
    // A refused add is read back once, in case another request added it meanwhile.
    expect(mailgunCalls()).toEqual([`GET /v4/domains/${OWN}`, "POST /v4/domains", `GET /v4/domains/${OWN}`]);
  });

  test("Mailgun not answering is said as such", async () => {
    server.mailgun.replyToDomainsOnce(() => new Response("upstream down", { status: 502 }));
    const { body } = await owner.client.get(`/api/domains/${OWN}/sending`);
    expect(body).toEqual(failed("Mailgun could not be reached. Try again in a minute."));
  });
});

describe("choosing how a domain sends", () => {
  // The domain's whole entry, as its owner sees it.
  const ownEntry = (sendsVia: "mailgun" | "smtp") => ({
    name: OWN,
    role: "owner",
    owner: owner.username,
    managedByServer: false,
    verifiedAt: null,
    viewers: [viewer.username],
    sendsVia,
  });

  test("needs a session", async () => {
    const { status, body } = await server.client().post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    expect({ status, body }).toEqual({ status: 401, body: NOT_LOGGED_IN });
  });

  test("the owner is told it sends through Mailgun, and that SMTP can't be chosen here", async () => {
    const { body } = await owner.client.get("/api/domains");
    expect(body.body.smtpDelivery).toBe(false);
    expect(body.body.domains).toContainEqual(ownEntry("mailgun"));
    // Only the owner chooses, so only the owner is told.
    const viewed = (await viewer.client.get("/api/domains")).body.body.domains.find(
      (domain: { name: string }) => domain.name === OWN
    );
    expect(viewed).toEqual({
      name: OWN,
      role: "viewer",
      owner: owner.username,
      managedByServer: false,
      verifiedAt: null,
    });
  });

  test("SMTP is refused while this server doesn't deliver mail itself, and nothing is stored", async () => {
    const { body } = await owner.client.post("/api/domains/sends-via", { name: OWN, via: "smtp" });
    expect(body).toEqual(
      failed(
        "This server doesn't deliver mail itself, so it can only send through Mailgun. " +
          "Whoever runs it can turn that on with SMTP_FALLBACK."
      )
    );
    expect((await server.db.one("domains", { name: OWN }))!.sends_via).toBeNull();
    const chosen = await owner.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    expect(chosen.body).toEqual({ status: "success", body: ownEntry("mailgun") });
    expect(mailgunCalls()).toEqual([]);
  });

  test("a domain set to SMTP sends through Mailgun while this server doesn't deliver mail itself", async () => {
    // As SMTP_FALLBACK was on when its owner chose, and is off now.
    await server.db.update("domains", { name: OWN }, { sends_via: "smtp" });
    try {
      const { body } = await owner.client.post("/api/mails/send", {
        sender: "box",
        senderDomain: OWN,
        to: "friend@remote.example",
        subject: "Hello",
        html: "<p>Hi</p>",
      });
      expect(body).toEqual({ status: "success" });
      expect(mailgunCalls()).toEqual([`POST /v3/${OWN}/messages`]);
      const listed = (await owner.client.get("/api/domains")).body.body.domains;
      expect(listed).toContainEqual(ownEntry("smtp"));
    } finally {
      await server.db.update("domains", { name: OWN }, { sends_via: null });
    }
  });

  test("only the owner chooses, only for a domain outside the server's zone, and only Mailgun or SMTP", async () => {
    const notOwned = failed("You can only choose how a domain you own sends.");
    expect((await viewer.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" })).body).toEqual(notOwned);
    expect((await owner.client.post("/api/domains/sends-via", { name: "nobody.example", via: "mailgun" })).body).toEqual(
      notOwned
    );
    expect((await owner.client.post("/api/domains/sends-via", { via: "mailgun" })).body).toEqual(notOwned);
    const ownName = `${owner.username}.${DOMAIN}`;
    expect((await owner.client.post("/api/domains/sends-via", { name: ownName, via: "mailgun" })).body).toEqual(
      failed(`${ownName} sends as ${DOMAIN} does, which its owner chooses.`)
    );
    for (const via of ["SMTP", "sendgrid", "", 1, null]) {
      expect((await owner.client.post("/api/domains/sends-via", { name: OWN, via })).body).toEqual(
        failed("Choose Mailgun or SMTP.")
      );
    }
  });
});

describe("removing a domain", () => {
  const GONE = "removed.example.org";

  test("takes it out of Mailgun once it is gone here", async () => {
    await giveDomains(server, owner.id, [GONE]);
    server.mailgun.domains.set(GONE, { name: GONE, state: "active" });
    server.mailgun.domains.set(OWN, { name: OWN, state: "active" });
    const { body } = await owner.client.delete(`/api/domains/${GONE}`);
    expect(body).toEqual({ status: "success" });
    await waitFor(() => !server.mailgun.domains.has(GONE), { what: "Mailgun to lose the domain" });
    expect(mailgunCalls()).toEqual([`DELETE /v3/domains/${GONE}`]);
    expect([...server.mailgun.domains.keys()]).toEqual([OWN]);
    expect(await server.db.count("domains", { name: GONE })).toBe(0);
  });

  test("leaves Mailgun alone when nothing here was removed", async () => {
    const ownName = `${owner.username}.${DOMAIN}`;
    expect((await owner.client.delete(`/api/domains/${ownName}`)).body).toEqual(
      failed(`${ownName} is assigned by this server and cannot be removed.`)
    );
    expect((await viewer.client.delete(`/api/domains/${OWN}`)).body).toEqual(failed(`You don't own ${OWN}.`));
    // A removal would follow the answer; give one the time to arrive.
    await sleep(300);
    expect(mailgunCalls()).toEqual([]);
  });
});
