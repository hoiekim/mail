/**
 * POST /api/mails/send with `SMTP_FALLBACK` on: when Mailgun refuses a
 * message for good, or the domain's owner chose SMTP, the server delivers it
 * itself, signed, here to a sink that `SMTP_RELAY` names in place of each
 * recipient's mail server.
 */
import { createHash, createPublicKey, generateKeyPairSync, verify } from "crypto";
import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import {
  ADMIN_PASSWORD,
  DOMAIN,
  giveDomains,
  startServer,
  startSmtpSink,
  waitFor,
  type ApiClient,
  type SmtpSink,
  type TestServer,
} from "../harness";
import { countMails, failed, latestMail, multipart, newMailbox, type Mailbox } from "./mails-helpers";

const OWN = "direct.example.org";
const HELO = "out.direct.test";

let server: TestServer;
let sink: SmtpSink;
let box: Mailbox;
/** The DKIM key's public half, as its TXT record's `p=` carries it. */
let publicKey: string;

beforeAll(async () => {
  sink = await startSmtpSink();
  const keys = generateKeyPairSync("rsa", {
    modulusLength: 2048,
    privateKeyEncoding: { type: "pkcs8", format: "pem" },
    publicKeyEncoding: { type: "spki", format: "pem" },
  });
  const { privateKey } = keys;
  publicKey = keys.publicKey.replace(/-----[A-Z ]+-----|\s/g, "");
  server = await startServer({
    env: {
      SMTP_FALLBACK: "true",
      SMTP_RELAY: `127.0.0.1:${sink.port}`,
      SMTP_HELO_NAME: HELO,
      DKIM_SELECTOR: "e2e",
      DKIM_PRIVATE_KEY: privateKey,
    },
  });
  box = await newMailbox(server, "direct");
  await giveDomains(server, box.id, [OWN]);
}, 90_000);

afterAll(async () => {
  await server?.stop();
  await sink?.stop();
});

beforeEach(() => {
  server.mailgun.reset();
  server.alarms.reset();
  sink.reset();
});

const MAIL = { sender: "box", to: "friend@remote.example", subject: "Hello", html: "<p>Hi</p>" };

/** A header of the message as the sink took it, unfolded. */
const header = (data: string, name: string) =>
  new RegExp(`^${name}: (.*(?:\\r\\n[ \\t].*)*)`, "im").exec(data)?.[1]?.replace(/\r\n/g, "");

/** A header in relaxed canonical form (RFC 6376 §3.4.2). */
const relaxedHeader = (name: string, value: string) =>
  `${name.trim().toLowerCase()}:${value.replace(/\r\n/g, "").replace(/[ \t]+/g, " ").trim()}\r\n`;

/**
 * Whether the message's DKIM signature verifies, checked as a receiving
 * server does (RFC 6376 §6.1.3) and apart from the server's own code: the
 * body hash over the relaxed body, and the signature over the headers `h=`
 * names and the signature's own header with its `b=` value emptied.
 */
const dkimVerifies = (data: string, publicKey: string) => {
  const end = data.indexOf("\r\n\r\n");
  const fields = data
    .slice(0, end)
    .split(/\r\n(?![ \t])/)
    .map((field) => [field.slice(0, field.indexOf(":")), field.slice(field.indexOf(":") + 1)] as const);
  const lines = data.slice(end + 4).split("\r\n").map((line) => line.replace(/[ \t]+/g, " ").replace(/ $/, ""));
  while (lines.length && lines.at(-1) === "") lines.pop();
  const body = lines.length ? `${lines.join("\r\n")}\r\n` : "";
  const signature = fields.find(([name]) => name.toLowerCase() === "dkim-signature")![1];
  const tags = new Map(
    signature
      .split(";")
      .filter((tag) => tag.trim())
      .map((tag) => [tag.slice(0, tag.indexOf("=")).trim(), tag.slice(tag.indexOf("=") + 1).replace(/\s/g, "")])
  );
  if (createHash("sha256").update(body, "latin1").digest("base64") !== tags.get("bh")) return false;
  const signed = tags
    .get("h")!
    .split(":")
    .map((wanted) => fields.find(([name]) => name.toLowerCase() === wanted.toLowerCase())!)
    .map(([name, value]) => relaxedHeader(name, value))
    .join("");
  const emptied = relaxedHeader("DKIM-Signature", signature.replace(/(^|;)(\s*b\s*=)[^;]*$/, "$1$2")).slice(0, -2);
  const key = createPublicKey({ key: Buffer.from(publicKey, "base64"), format: "der", type: "spki" });
  return verify("sha256", Buffer.from(signed + emptied, "latin1"), key, Buffer.from(tags.get("b")!, "base64"));
};

describe("POST /api/mails/send — delivered over SMTP when Mailgun refuses", () => {
  test("a domain Mailgun lacks still sends, signed for that domain, and is kept in Sent", async () => {
    server.mailgun.replyAlways(() => Response.json({ message: "Domain not found" }, { status: 404 }));
    const before = await countMails(server, box.id);
    const { body } = await box.client.post("/api/mails/send", { ...MAIL, senderDomain: OWN, cc: "pal@remote.example" });
    expect(body).toEqual({ status: "success" });
    expect(server.mailgun.requests.length).toBe(1);

    expect(sink.messages.length).toBe(1);
    const [message] = sink.messages;
    expect(message!.from).toBe(`box@${OWN}`);
    expect(message!.to).toEqual(["friend@remote.example", "pal@remote.example"]);
    const signature = header(message!.data, "DKIM-Signature")!;
    expect(signature).toContain(`d=${OWN}; s=e2e;`);
    expect(message!.data.startsWith("DKIM-Signature: ")).toBe(true);
    expect(header(message!.data, "Subject")).toBe("Hello");
    expect(dkimVerifies(message!.data, publicKey)).toBe(true);
    expect(dkimVerifies(message!.data.replace("\r\n\r\n", "\r\n\r\nX"), publicKey)).toBe(false);

    const messageId = header(message!.data, "Message-ID")!;
    expect(messageId).toMatch(new RegExp(`^<[0-9a-f]{32}@${OWN.replace(/\./g, "\\.")}>$`));
    expect(await countMails(server, box.id)).toBe(before + 1);
    // As with Mailgun's id, the stored one wraps the id again.
    expect((await latestMail(server, box.id)).message_id).toBe(`<${messageId}@${OWN}>`);
  });

  test("a refusal from the recipient's server is what the sender reads, and nothing is kept", async () => {
    server.mailgun.replyAlways(() => new Response("Forbidden", { status: 401 }));
    sink.rcpt = () => "550 5.1.1 No such user";
    const before = await countMails(server, box.id);
    const { body } = await box.client.post("/api/mails/send", MAIL);
    expect(body).toEqual(
      failed("Couldn't deliver this mail to friend@remote.example: 127.0.0.1 answered 550 5.1.1 No such user")
    );
    expect(sink.messages).toEqual([]);
    expect(await countMails(server, box.id)).toBe(before);

    // Mailgun refusing the server's own zone is the operator's to fix, even
    // with the mail delivered; and so may be a server turning it away.
    const alarms = await waitFor(() => server.alarms.alarms.length >= 2 && server.alarms.alarms, {
      what: "both alarms",
    });
    expect(alarms.map((alarm) => alarm.title).sort()).toEqual([
      "🚨 Mail Server Error: Mail Not Delivered",
      "🚨 Mail Server Error: Mail Sent Without Mailgun",
    ]);
    const bypassed = alarms.find((alarm) => alarm.title.endsWith("Mail Sent Without Mailgun"))!;
    expect(bypassed.description).toBe(
      `**Domain:** ${DOMAIN}\n**Error:** 401 Unauthorized\n**Details:** Forbidden\n` +
        "Mailgun refused this mail, so this server is delivering it over SMTP itself. Check that the domain is " +
        "added and verified in Mailgun and that `MAILGUN_KEY` can send for it: mail this server sends itself is " +
        "likelier to land in spam. This alarm repeats at most once a day per domain."
    );
  });

  test("mail larger than Mailgun takes is refused before any connection, in words the sender can act on", async () => {
    server.mailgun.replyAlways(() => Response.json({ message: "Domain not found" }, { status: 404 }));
    const before = await countMails(server, box.id);
    const form = multipart([
      ...Object.entries({ ...MAIL, senderDomain: OWN }).map(([name, value]) => ({ name, value })),
      // 19 MiB comes to just over 26 MB in base64 lines, over the 25 MB this server delivers itself.
      { name: "attachments", filename: "big.bin", value: new Uint8Array(19 * 1024 * 1024), contentType: "application/octet-stream" },
    ]);
    const { body } = await box.client.request("POST", "/api/mails/send", { body: form.body, headers: form.headers });
    expect(body).toEqual({
      status: "failed",
      message: expect.stringMatching(
        /^This mail is too large for this server to send: with its attachments encoded it comes to 26\.1 MB, and the most is 25 MB\. Send it with smaller or fewer attachments\.$/
      ),
    });
    expect(server.mailgun.requests.length).toBe(1);
    expect(sink.messages).toEqual([]);
    expect(await countMails(server, box.id)).toBe(before);
  });

  test("mail just under the most is delivered whole, its signature valid over every line", async () => {
    server.mailgun.replyAlways(() => Response.json({ message: "Domain not found" }, { status: 404 }));
    const file = new Uint8Array(18 * 1024 * 1024).map((_, i) => (i * 7) % 251);
    const form = multipart([
      ...Object.entries({ ...MAIL, senderDomain: OWN }).map(([name, value]) => ({ name, value })),
      { name: "attachments", filename: "large.bin", value: file, contentType: "application/octet-stream" },
    ]);
    const { body } = await box.client.request("POST", "/api/mails/send", { body: form.body, headers: form.headers });
    expect(body).toEqual({ status: "success" });

    expect(sink.messages.length).toBe(1);
    const { data } = sink.messages[0]!;
    expect(data.length).toBeGreaterThan(24 * 1024 * 1024);
    expect(dkimVerifies(data, publicKey)).toBe(true);
    const part = data.slice(data.indexOf('filename="large.bin"'));
    const encoded = part.slice(part.indexOf("\r\n\r\n") + 4, part.indexOf("\r\n--"));
    expect(Buffer.from(encoded.replace(/\r\n/g, ""), "base64").equals(Buffer.from(file))).toBe(true);
  }, 60_000);

  test("a Mailgun failure that may have sent the mail is not delivered again", async () => {
    server.mailgun.replyAlways(() => new Response("Bad Gateway", { status: 502 }));
    const { body } = await box.client.post("/api/mails/send", MAIL);
    expect(body).toEqual(failed("Failed to send email. Please try again."));
    expect(sink.messages).toEqual([]);
  });

  test("mail Mailgun takes never reaches the sink", async () => {
    const { body } = await box.client.post("/api/mails/send", MAIL);
    expect(body).toEqual({ status: "success" });
    expect(server.mailgun.requests.length).toBe(1);
    expect(sink.messages).toEqual([]);
  });
});

describe("GET /api/domains/:name/direct", () => {
  test("lists the DKIM key's record and the relay's SPF term, each checked", async () => {
    const { body } = await box.client.get(`/api/domains/${OWN}/direct`);
    // Real DNS has neither for this name, or can't be asked here.
    const unpublished = expect.stringMatching(/^(invalid|unknown)$/);
    expect(body).toEqual({
      status: "success",
      body: {
        dkim: { type: "TXT", name: `e2e._domainkey.${OWN}`, value: `v=DKIM1; k=rsa; p=${publicKey}`, valid: unpublished },
        // SMTP_RELAY names where the mail leaves from, not SMTP_HELO_NAME.
        spfTerm: "ip4:127.0.0.1",
        spf: unpublished,
      },
    });
  });

  test("answers only for a domain the user owns outside the served zone, or the zone", async () => {
    const { body } = await box.client.get(`/api/domains/${box.domain}/direct`);
    expect(body).toEqual(failed(`${box.domain} sends as ${DOMAIN} does, which its owner chooses.`));
    const stranger = await newMailbox(server, "stranger");
    expect((await stranger.client.get(`/api/domains/${OWN}/direct`)).body).toEqual(
      failed("You can only choose how a domain you own sends.")
    );
  });
});

describe("a domain whose owner chose SMTP", () => {
  /** The owner's entry for OWN, as `GET /api/domains` and the route answer it. */
  const entry = (sendsVia: "mailgun" | "smtp") => ({
    name: OWN,
    role: "owner",
    owner: box.username,
    managedByServer: false,
    verifiedAt: null,
    viewers: [],
    sendsVia,
  });
  /** Sets OWN to SMTP, and checks that it took, so a later Mailgun request means something. */
  const chooseSmtp = async () => {
    const { body } = await box.client.post("/api/domains/sends-via", { name: OWN, via: "smtp" });
    expect(body).toEqual({ status: "success", body: entry("smtp") });
  };

  test("the owner is told SMTP can be chosen, and chooses it", async () => {
    const listed = await box.client.get("/api/domains");
    expect(listed.body.body.smtpDelivery).toBe(true);
    expect(listed.body.body.domains).toContainEqual(entry("mailgun"));
    try {
      const { body } = await box.client.post("/api/domains/sends-via", { name: OWN, via: "smtp" });
      expect(body).toEqual({ status: "success", body: entry("smtp") });
      expect((await box.client.get("/api/domains")).body.body.domains).toContainEqual(entry("smtp"));
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("sends its mail over SMTP without asking Mailgun, signed for the domain, and is kept in Sent", async () => {
    await chooseSmtp();
    try {
      const before = await countMails(server, box.id);
      const { body } = await box.client.post("/api/mails/send", { ...MAIL, senderDomain: OWN, cc: "pal@remote.example" });
      expect(body).toEqual({ status: "success" });
      expect(server.mailgun.requests).toEqual([]);
      expect(sink.messages.length).toBe(1);
      const [message] = sink.messages;
      expect(message!.from).toBe(`box@${OWN}`);
      expect(message!.to).toEqual(["friend@remote.example", "pal@remote.example"]);
      expect(header(message!.data, "DKIM-Signature")).toContain(`d=${OWN}; s=e2e;`);
      expect(dkimVerifies(message!.data, publicKey)).toBe(true);
      expect(await countMails(server, box.id)).toBe(before + 1);
      // Nothing was refused, so there is nothing for the operator to fix.
      expect(server.alarms.alarms).toEqual([]);
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("sends one message per Bcc address over SMTP too", async () => {
    await chooseSmtp();
    try {
      // With no To or Cc outside the served zone, each Bcc address gets its own message.
      const { body } = await box.client.post("/api/mails/send", {
        sender: MAIL.sender,
        subject: MAIL.subject,
        html: MAIL.html,
        senderDomain: OWN,
        bcc: "one@remote.example, two@remote.example",
      });
      expect(body).toEqual({ status: "success" });
      expect(server.mailgun.requests).toEqual([]);
      expect(sink.messages.map((message) => message.to).sort()).toEqual([["one@remote.example"], ["two@remote.example"]]);
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("leaves the account's own name, which sends as the served zone does, with Mailgun", async () => {
    await chooseSmtp();
    try {
      const { body } = await box.client.post("/api/mails/send", MAIL);
      expect(body).toEqual({ status: "success" });
      expect(server.mailgun.requests.length).toBe(1);
      expect(sink.messages).toEqual([]);
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("sends through Mailgun again once its owner chooses Mailgun", async () => {
    await chooseSmtp();
    const { body } = await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    expect(body).toEqual({ status: "success", body: entry("mailgun") });
    expect((await box.client.post("/api/mails/send", { ...MAIL, senderDomain: OWN })).body).toEqual({ status: "success" });
    expect(server.mailgun.requests.length).toBe(1);
    expect(sink.messages).toEqual([]);
  });
});

describe("the served zone, when its owner chose SMTP", () => {
  let admin: ApiClient;
  // The zone's whole entry, as its owner sees it.
  const zoneEntry = (sendsVia: "mailgun" | "smtp") => ({
    name: DOMAIN,
    role: "owner",
    owner: "admin",
    managedByServer: true,
    verifiedAt: null,
    viewers: [],
    sendsVia,
  });

  beforeAll(async () => {
    admin = server.client();
    await admin.login("admin", ADMIN_PASSWORD);
  });

  test("only the zone's owner chooses for it", async () => {
    expect((await box.client.post("/api/domains/sends-via", { name: DOMAIN, via: "smtp" })).body).toEqual(
      failed("You can only choose how a domain you own sends.")
    );
    const { body } = await admin.get("/api/domains");
    expect(body.body.domains).toContainEqual(zoneEntry("mailgun"));
  });

  test("every account's own name sends over SMTP, signed for the zone, without asking Mailgun", async () => {
    const chosen = await admin.post("/api/domains/sends-via", { name: DOMAIN, via: "smtp" });
    expect(chosen.body).toEqual({
      status: "success",
      body: zoneEntry("smtp"),
    });
    try {
      const { body } = await box.client.post("/api/mails/send", MAIL);
      expect(body).toEqual({ status: "success" });
      expect(server.mailgun.requests).toEqual([]);
      expect(sink.messages.length).toBe(1);
      const [message] = sink.messages;
      expect(message!.from).toBe(`box@${box.domain}`);
      expect(header(message!.data, "DKIM-Signature")).toContain(`d=${DOMAIN}; s=e2e;`);
      expect(dkimVerifies(message!.data, publicKey)).toBe(true);
      // A domain outside the zone keeps its own choice: Mailgun.
      server.mailgun.reset();
      sink.reset();
      expect((await box.client.post("/api/mails/send", { ...MAIL, senderDomain: OWN })).body).toEqual({
        status: "success",
      });
      expect(server.mailgun.requests.length).toBe(1);
      expect(sink.messages).toEqual([]);
    } finally {
      await admin.post("/api/domains/sends-via", { name: DOMAIN, via: "mailgun" });
    }
  });

  test("the zone's owner reads the records the zone needs", async () => {
    const { body } = await admin.get(`/api/domains/${DOMAIN}/direct`);
    const unpublished = expect.stringMatching(/^(invalid|unknown)$/);
    expect(body).toEqual({
      status: "success",
      body: {
        dkim: { type: "TXT", name: `e2e._domainkey.${DOMAIN}`, value: `v=DKIM1; k=rsa; p=${publicKey}`, valid: unpublished },
        spfTerm: "ip4:127.0.0.1",
        spf: unpublished,
      },
    });
  });
});

describe("a server whose SMTP settings can't be used", () => {
  const BAD_HELO = "not a host";
  const reason = `SMTP_HELO_NAME "${BAD_HELO}" is not a host name`;
  /** Sets OWN to SMTP, which SMTP_FALLBACK still allows, and checks that it took. */
  const chooseSmtp = async () => {
    const { body } = await box.client.post("/api/domains/sends-via", { name: OWN, via: "smtp" });
    expect(body).toEqual({
      status: "success",
      body: {
        name: OWN,
        role: "owner",
        owner: box.username,
        managedByServer: false,
        verifiedAt: null,
        viewers: [],
        sendsVia: "smtp",
      },
    });
  };

  beforeAll(async () => {
    await server.restart({ SMTP_HELO_NAME: BAD_HELO });
  }, 60_000);

  afterAll(async () => {
    await server.restart({ SMTP_HELO_NAME: HELO });
  }, 60_000);

  test("sends a domain set to SMTP through Mailgun, and tells whoever runs the server", async () => {
    await chooseSmtp();
    try {
      const { body } = await box.client.post("/api/mails/send", { ...MAIL, senderDomain: OWN });
      expect(body).toEqual({ status: "success" });
      expect(server.mailgun.requests.length).toBe(1);
      expect(sink.messages).toEqual([]);
      await waitFor(() => server.alarms.alarms.length > 0, { what: "the alarm" });
      expect(server.alarms.alarms.map(({ title, description }) => ({ title, description }))).toEqual([
        {
          title: "🚨 Mail Server Error: SMTP Delivery Can't Be Used",
          description:
            `**Reason:** ${reason}\n\nSMTP_FALLBACK is on, but this server can't deliver mail itself. ` +
            "Until this is fixed, domains set to SMTP send through Mailgun, and a send Mailgun refuses fails.",
        },
      ]);
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("tells the owner of a domain set to SMTP that it sends through Mailgun for now", async () => {
    await chooseSmtp();
    try {
      const { body } = await box.client.get(`/api/domains/${OWN}/direct`);
      expect(body).toEqual(
        failed(
          "This server is set to deliver mail itself, but one of its settings can't be used, " +
            "so it sends through Mailgun for now. Whoever runs it can find which in the server's log."
        )
      );
    } finally {
      await box.client.post("/api/domains/sends-via", { name: OWN, via: "mailgun" });
    }
  });

  test("tells the owner of a domain set to Mailgun that this server can't step in", async () => {
    const { body } = await box.client.get(`/api/domains/${OWN}/direct`);
    expect(body).toEqual(
      failed(
        "This server can't deliver this domain's mail itself while one of its settings can't be used, " +
          "so its mail goes out only once Mailgun sends for it. Whoever runs this server can find which " +
          "setting in its log."
      )
    );
  });
});
