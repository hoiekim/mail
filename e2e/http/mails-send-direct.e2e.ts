/**
 * POST /api/mails/send with `SMTP_FALLBACK` on: when Mailgun refuses a
 * message for good, the server delivers it itself, signed, here to a sink
 * that `SMTP_RELAY` names in place of each recipient's mail server.
 */
import { generateKeyPairSync } from "crypto";
import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import { giveDomains, startServer, startSmtpSink, type SmtpSink, type TestServer } from "../harness";
import { countMails, failed, latestMail, newMailbox, type Mailbox } from "./mails-helpers";

const OWN = "direct.example.org";
const HELO = "out.direct.test";

let server: TestServer;
let sink: SmtpSink;
let box: Mailbox;

beforeAll(async () => {
  sink = await startSmtpSink();
  const { privateKey } = generateKeyPairSync("rsa", {
    modulusLength: 2048,
    privateKeyEncoding: { type: "pkcs8", format: "pem" },
    publicKeyEncoding: { type: "spki", format: "pem" },
  });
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
  sink.reset();
});

const MAIL = { sender: "box", to: "friend@remote.example", subject: "Hello", html: "<p>Hi</p>" };

/** A header of the message as the sink took it, unfolded. */
const header = (data: string, name: string) =>
  new RegExp(`^${name}: (.*(?:\\r\\n[ \\t].*)*)`, "im").exec(data)?.[1]?.replace(/\r\n/g, "");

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
  });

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
  test("lists the DKIM key's record and this server's SPF term, each checked", async () => {
    const { body } = await box.client.get(`/api/domains/${OWN}/direct`);
    expect(body.status).toBe("success");
    const records = body.body;
    expect(records.spfTerm).toBe(`a:${HELO}`);
    expect(records.dkim.type).toBe("TXT");
    expect(records.dkim.name).toBe(`e2e._domainkey.${OWN}`);
    expect(records.dkim.value).toMatch(/^v=DKIM1; k=rsa; p=[A-Za-z0-9+/]+=*$/);
    // Real DNS has neither for this name, or can't be asked here.
    expect(["invalid", "unknown"]).toContain(records.dkim.valid);
    expect(["invalid", "unknown"]).toContain(records.spf);
  });

  test("answers only for a domain the user owns outside the served zone", async () => {
    const { body } = await box.client.get(`/api/domains/${box.domain}/direct`);
    expect(body.status).toBe("failed");
    const stranger = await newMailbox(server, "stranger");
    expect((await stranger.client.get(`/api/domains/${OWN}/direct`)).body).toEqual(
      failed("You can only set up sending for a domain you own.")
    );
  });
});
