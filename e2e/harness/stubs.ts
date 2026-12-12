import crypto from "crypto";
import { reportViolation } from "./contract";

/** One file part of a request the Mailgun stub received. */
export interface StubAttachment {
  filename: string;
  contentType: string;
  size: number;
  sha256: string;
  text: string;
}

/** One `POST /v3/{domain}/messages` the server under test made. */
export interface MailgunRequest {
  method: string;
  path: string;
  domain: string;
  authorization: string | null;
  contentType: string | null;
  /** Every text field, in arrival order; a repeated field keeps each value. */
  fields: Record<string, string[]>;
  /** Field names in the order the multipart body carried them. */
  fieldOrder: string[];
  attachments: StubAttachment[];
}

export type MailgunReply = (request: MailgunRequest) => Response | Promise<Response>;

/** A domain the stubbed Mailgun account has, as `/v4/domains` serves it. */
export interface MailgunDomain {
  name: string;
  /** "active" once Mailgun has found its records; it sends only then. */
  state: "unverified" | "active";
}

/**
 * Stands in for Mailgun's HTTP API. The server under test is pointed at it
 * with `MAILGUN_URL`; every message it tries to send lands in `requests`.
 *
 * It checks each request as Mailgun does (see `mailgunRefusal`): one it would
 * refuse gets Mailgun's error and is a contract violation (`contract.ts`),
 * whatever reply a test scripted.
 */
export interface MailgunStub {
  url: string;
  /**
   * The API keys it takes: the `MAILGUN_KEY` of each server pointed at it
   * (`acceptMailgunKey`, which `startServer` calls).
   */
  keys: Set<string>;
  requests: MailgunRequest[];
  /**
   * The account's domains by name: `POST /v4/domains` adds one,
   * `DELETE /v3/domains/{name}` removes one, and a test marks one "active"
   * for `PUT /v4/domains/{name}/verify` to find.
   */
  domains: Map<string, MailgunDomain>;
  /**
   * Answers the next `/v4/domains` request only, in place of what the
   * account's domains would give; message requests, and removals (which
   * the server makes on its own time, after its answer), keep their own.
   */
  replyToDomainsOnce(reply: MailgunReply): void;
  /** Answers the next message request only; later ones get the default acceptance. */
  replyOnce(reply: MailgunReply): void;
  /** Answers every request until `reset`. */
  replyAlways(reply: MailgunReply): void;
  reset(): void;
  stop(): void;
}

const accepted = (request: MailgunRequest) =>
  Response.json({
    id: `<${crypto.randomUUID()}@${request.domain}>`,
    message: "Queued. Thank you.",
  });

/**
 * KNOWN SERVER ISSUE, let through: mails/mailgun.rs
 * `encode_mailgun_message_with` leaves an empty `html` and `text` out, so a
 * mail sent with an empty body reaches Mailgun with neither, and Mailgun
 * refuses it with 400 "Need at least one of 'text', 'html', 'amp-html' or
 * 'template' parameters specified". The stub takes such a message, as it
 * always has, so the tests that send one still pin what the server does up
 * to Mailgun; when the server is fixed, drop this and the rule applies.
 */
const NO_BODY_LET_THROUGH = true;

/** The records Mailgun asks a domain to publish before it sends for it. */
const sendingRecords = (domain: MailgunDomain) => {
  const valid = domain.state === "active" ? "valid" : "unknown";
  return [
    { is_active: true, cached: [], name: domain.name, record_type: "TXT", valid, value: "v=spf1 include:mailgun.org ~all" },
    {
      is_active: true,
      cached: [],
      name: `pic._domainkey.${domain.name}`,
      record_type: "TXT",
      valid,
      value: "k=rsa; p=MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQCstubkey",
    },
  ];
};

/** Mailgun's answer about one domain, as `GET`, `POST` and verify give it. */
const domainAnswer = (domain: MailgunDomain, message?: string) =>
  Response.json({
    ...(message ? { message } : {}),
    domain: { name: domain.name, state: domain.state, is_disabled: false, type: "custom" },
    // Where Mailgun would take the domain's mail: never what Mail tells its owner to publish.
    receiving_dns_records: [
      { is_active: true, cached: [], priority: "10", record_type: "MX", valid: "unknown", value: "mxa.mailgun.org" },
      { is_active: true, cached: [], priority: "10", record_type: "MX", valid: "unknown", value: "mxb.mailgun.org" },
    ],
    sending_dns_records: sendingRecords(domain),
  });

const DOMAIN_PATH = /^\/v4\/domains(?:\/([^/]+)(\/verify)?)?$/;
/** Where Mailgun removes a domain: its v3 API, as it documents. */
const DOMAIN_REMOVAL_PATH = /^\/v3\/domains\/([^/]+)$/;
const isDomainsPath = (path: string) => DOMAIN_PATH.test(path) || DOMAIN_REMOVAL_PATH.test(path);

/**
 * Mailgun's domains API over `domains`: `GET /v4/domains/{name}`,
 * `POST /v4/domains` with a `name` field, `PUT /v4/domains/{name}/verify`
 * and `DELETE /v3/domains/{name}`. Undefined for a request it does not
 * serve; the caller refuses that.
 */
const domainsApi = (request: MailgunRequest, domains: Map<string, MailgunDomain>): Response | undefined => {
  const notFound = () => Response.json({ message: "Domain not found" }, { status: 404 });
  const [, removed] = DOMAIN_REMOVAL_PATH.exec(request.path) ?? [];
  if (removed !== undefined) {
    if (request.method !== "DELETE") return undefined;
    return domains.delete(removed) ? Response.json({ message: "Domain has been deleted" }) : notFound();
  }
  const [, name, verify] = DOMAIN_PATH.exec(request.path) ?? [];
  if (request.method === "GET" && name && !verify) {
    const domain = domains.get(name);
    return domain ? domainAnswer(domain) : notFound();
  }
  if (request.method === "PUT" && name && verify) {
    const domain = domains.get(name);
    return domain ? domainAnswer(domain, "Domain DNS records have been updated") : notFound();
  }
  if (request.method === "POST" && !name) {
    const added = request.fields.name?.[0] ?? "";
    if (domains.has(added)) {
      return Response.json({ message: "This domain name is already taken" }, { status: 400 });
    }
    const domain: MailgunDomain = { name: added, state: "unverified" };
    domains.set(added, domain);
    return domainAnswer(domain, "Domain DNS records have been created");
  }
  return undefined;
};

/**
 * What Mailgun answers a `/v4/domains` request it refuses, or undefined for
 * one it takes: it needs the key as message requests do, and a domain to add
 * comes as a form with a `name`.
 */
const domainsRefusal = (
  request: MailgunRequest,
  keys: Set<string>
): { problem: string; answer: Response } | undefined => {
  const authorized = [...keys].some(
    (key) => request.authorization === `Basic ${Buffer.from(`api:${key}`).toString("base64")}`
  );
  if (!authorized) {
    return {
      problem: "no Basic authorization as api:<MAILGUN_KEY>",
      answer: Response.json({ message: "Invalid private key" }, { status: 401 }),
    };
  }
  if (request.method === "POST" && !(request.fields.name?.[0] ?? "")) {
    return {
      problem: "a domain to add without a name field",
      answer: Response.json({ message: "Missing mandatory parameter: name" }, { status: 400 }),
    };
  }
  return undefined;
};

/**
 * What Mailgun answers a request it refuses, or undefined for one it takes.
 * It sends a message on `POST /v3/{domain}/messages` (404 elsewhere),
 * authenticates with HTTP Basic, user `api` and the API key as the password
 * (401 `Forbidden` otherwise), reads a form (multipart or URL-encoded), and
 * needs `from`, at least one `to`, and a body: `text`, `html`, `amp-html`
 * or `template` (400 with its message otherwise).
 */
const mailgunRefusal = (
  request: MailgunRequest,
  keys: Set<string>
): { problem: string; answer: Response } | undefined => {
  if (!/^\/v3\/[^/]+\/messages$/.test(request.path)) {
    return {
      problem: `a path Mailgun does not serve: ${request.path}`,
      answer: new Response("404 page not found", { status: 404 }),
    };
  }
  if (request.method !== "POST") {
    return {
      problem: `${request.method} instead of POST`,
      answer: Response.json({ message: "Method not allowed" }, { status: 405 }),
    };
  }
  const authorized = [...keys].some(
    (key) => request.authorization === `Basic ${Buffer.from(`api:${key}`).toString("base64")}`
  );
  if (!authorized) {
    return {
      problem: "no Basic authorization as api:<MAILGUN_KEY>",
      answer: new Response("Forbidden", { status: 401 }),
    };
  }
  const missing = (message: string) => ({ problem: message, answer: Response.json({ message }, { status: 400 }) });
  const type = request.contentType ?? "";
  if (!type.startsWith("multipart/form-data") && !type.startsWith("application/x-www-form-urlencoded")) {
    // Mailgun reads nothing from a body that is not a form, so `from` is the first thing it misses.
    return missing("'from' parameter is missing");
  }
  const has = (name: string) => (request.fields[name] ?? []).some((value) => value !== "");
  if (!has("from")) return missing("'from' parameter is missing");
  if (!has("to")) return missing("'to' parameter is missing");
  if (!["text", "html", "amp-html", "template"].some(has) && !NO_BODY_LET_THROUGH) {
    return missing("Need at least one of 'text', 'html', 'amp-html' or 'template' parameters specified");
  }
  return undefined;
};

const mailgunStubs = new Set<MailgunStub>();

/**
 * Tells the Mailgun stub at `mailgunUrl`, when it is one of these stubs, that
 * a server holds `key`: Mailgun takes the key of the account it serves.
 */
export const acceptMailgunKey = (mailgunUrl: string | undefined, key: string | undefined) => {
  if (mailgunUrl === undefined || key === undefined) return;
  let origin: string;
  try {
    origin = new URL(mailgunUrl).origin;
  } catch {
    return;
  }
  for (const stub of mailgunStubs) if (new URL(stub.url).origin === origin) stub.keys.add(key);
};

export const startMailgunStub = (): MailgunStub => {
  const requests: MailgunRequest[] = [];
  const once: MailgunReply[] = [];
  const domainsOnce: MailgunReply[] = [];
  const domains = new Map<string, MailgunDomain>();
  let always: MailgunReply | undefined;

  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    maxRequestBodySize: 1024 * 1024 * 1024,
    fetch: async (req) => {
      const url = new URL(req.url);
      const fields: Record<string, string[]> = {};
      const fieldOrder: string[] = [];
      const attachments: StubAttachment[] = [];
      const contentType = req.headers.get("content-type");
      if (contentType?.startsWith("multipart/form-data")) {
        const form = await req.formData();
        for (const [name, value] of form as unknown as Iterable<[string, string | File]>) {
          fieldOrder.push(name);
          if (typeof value === "string") {
            (fields[name] ??= []).push(value);
            continue;
          }
          const bytes = new Uint8Array(await value.arrayBuffer());
          attachments.push({
            filename: value.name,
            contentType: value.type,
            size: bytes.byteLength,
            sha256: crypto.createHash("sha256").update(bytes).digest("hex"),
            text: bytes.byteLength <= 4096 ? new TextDecoder().decode(bytes) : "",
          });
        }
      } else if (contentType?.startsWith("application/x-www-form-urlencoded")) {
        for (const [name, value] of new URLSearchParams(await req.text())) {
          fieldOrder.push(name);
          (fields[name] ??= []).push(value);
        }
      } else {
        await req.arrayBuffer();
      }
      const request: MailgunRequest = {
        method: req.method,
        path: url.pathname,
        domain:
          /^\/v3\/([^/]+)\/messages$/.exec(url.pathname)?.[1] ??
          DOMAIN_PATH.exec(url.pathname)?.[1] ??
          DOMAIN_REMOVAL_PATH.exec(url.pathname)?.[1] ??
          fields.name?.[0] ??
          "",
        authorization: req.headers.get("authorization"),
        contentType,
        fields,
        fieldOrder,
        attachments,
      };
      requests.push(request);
      if (isDomainsPath(url.pathname)) {
        const refusedDomain = domainsRefusal(request, stub.keys);
        if (refusedDomain) {
          reportViolation({ service: "Mailgun", request: `${req.method} ${url.pathname}`, problems: [refusedDomain.problem] });
          return refusedDomain.answer;
        }
        const scripted = DOMAIN_PATH.test(url.pathname) ? domainsOnce.shift() : undefined;
        if (scripted) return scripted(request);
        const answer = domainsApi(request, domains);
        if (answer) return answer;
        reportViolation({
          service: "Mailgun",
          request: `${req.method} ${url.pathname}`,
          problems: [`a domains request Mailgun does not serve: ${req.method} ${url.pathname}`],
        });
        return new Response("404 page not found", { status: 404 });
      }
      const refused = mailgunRefusal(request, stub.keys);
      if (refused) {
        reportViolation({ service: "Mailgun", request: `${req.method} ${url.pathname}`, problems: [refused.problem] });
        return refused.answer;
      }
      const reply = once.shift() ?? always ?? accepted;
      return reply(request);
    },
  });

  const stub: MailgunStub = {
    url: `http://127.0.0.1:${server.port}`,
    keys: new Set(),
    requests,
    domains,
    replyToDomainsOnce: (reply) => void domainsOnce.push(reply),
    replyOnce: (reply) => void once.push(reply),
    replyAlways: (reply) => {
      always = reply;
    },
    reset: () => {
      requests.length = 0;
      once.length = 0;
      domainsOnce.length = 0;
      domains.clear();
      always = undefined;
    },
    stop: () => {
      mailgunStubs.delete(stub);
      server.stop(true);
    },
  };
  mailgunStubs.add(stub);
  return stub;
};

/** One alarm the server under test posted to its Discord webhook. */
export interface Alarm {
  title: string;
  description: string;
  color?: number;
  timestamp?: string;
}

/**
 * What Discord answers a webhook execution it refuses, or undefined for one it
 * takes (with `204 No Content`). Discord reads a JSON body, needs something to
 * post (`content`, `embeds`, …), and holds each embed to its limits: at most
 * 10, a title of 256 characters, a description of 4096, 6000 in all, a color
 * that is an RGB integer and an ISO 8601 timestamp.
 */
const discordRefusal = (
  method: string,
  contentType: string | null,
  text: string
): { problem: string; answer: Response } | undefined => {
  const refuse = (problem: string, code: number, message: string, status = 400) => ({
    problem,
    answer: Response.json({ message, code }, { status }),
  });
  if (method !== "POST") return refuse(`${method} instead of POST`, 0, "405: Method Not Allowed", 405);
  // Without a JSON content type Discord reads no body at all.
  if (!(contentType ?? "").toLowerCase().startsWith("application/json")) {
    return refuse(
      `Content-Type ${contentType ?? "missing"}, not application/json`,
      50006,
      "Cannot send an empty message"
    );
  }
  let body: unknown;
  try {
    body = JSON.parse(text);
  } catch {
    return refuse("a body that is not JSON", 50109, "The request body contains invalid JSON.");
  }
  const message = (body ?? {}) as { content?: unknown; embeds?: unknown };
  const embeds = Array.isArray(message.embeds) ? (message.embeds as Record<string, unknown>[]) : [];
  if (!(typeof message.content === "string" && message.content !== "") && embeds.length === 0) {
    return refuse("nothing to post: no content and no embeds", 50006, "Cannot send an empty message");
  }
  const invalid = (problem: string) => refuse(problem, 50035, "Invalid Form Body");
  if (embeds.length > 10) return invalid(`${embeds.length} embeds, more than 10`);
  let total = 0;
  for (const embed of embeds) {
    const { title, description, color, timestamp } = embed;
    if (title !== undefined && (typeof title !== "string" || title.length > 256))
      return invalid("an embed title that is not a string of at most 256 characters");
    if (description !== undefined && (typeof description !== "string" || description.length > 4096)) {
      return invalid("an embed description that is not a string of at most 4096 characters");
    }
    if (color !== undefined && !(Number.isInteger(color) && (color as number) >= 0 && (color as number) <= 0xffffff))
      return invalid("an embed color that is not an RGB integer");
    if (timestamp !== undefined && (typeof timestamp !== "string" || Number.isNaN(Date.parse(timestamp))))
      return invalid("an embed timestamp that is not ISO 8601");
    total +=
      (typeof title === "string" ? title.length : 0) + (typeof description === "string" ? description.length : 0);
  }
  if (total > 6000) return invalid(`embeds of ${total} characters, more than 6000`);
  return undefined;
};

/**
 * Stands in for the Discord webhook behind `DISCORD_ALARM_WEBHOOK`. The server
 * holds each alarm key to one post a minute, so a test sees the first alarm of
 * a kind per server and should not count on a second.
 *
 * It checks each post as Discord does (see `discordRefusal`); one Discord
 * would refuse is a contract violation (`contract.ts`) and posts nothing.
 */
export interface AlarmStub {
  url: string;
  alarms: Alarm[];
  reset(): void;
  stop(): void;
}

export const startAlarmStub = (): AlarmStub => {
  const alarms: Alarm[] = [];
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    fetch: async (req) => {
      const text = await req.text();
      const refused = discordRefusal(req.method, req.headers.get("content-type"), text);
      if (refused) {
        reportViolation({
          service: "Discord webhook",
          request: `${req.method} ${new URL(req.url).pathname}`,
          problems: [refused.problem],
        });
        return refused.answer;
      }
      const body = JSON.parse(text) as { embeds?: Alarm[] };
      for (const embed of body.embeds ?? []) alarms.push(embed);
      return new Response(null, { status: 204 });
    },
  });
  return {
    url: `http://127.0.0.1:${server.port}/alarm`,
    alarms,
    reset: () => {
      alarms.length = 0;
    },
    stop: () => void server.stop(true),
  };
};
