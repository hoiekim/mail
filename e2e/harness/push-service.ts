import crypto from "crypto";
import { reportViolation } from "./contract";
import type { TestCertificate } from "./tls";

/** One push message the server under test sent to the fake push service. */
export interface PushRequest {
  method: string;
  path: string;
  headers: Headers;
  body: Uint8Array;
}

export type PushReply = (request: PushRequest) => Response | Promise<Response>;

/** The largest payload every push service must take (RFC 8030 §7.2); one over it may be refused with 413. */
const MAX_PAYLOAD = 4096;

const b64url = (value: string) => Buffer.from(value, "base64url");

/**
 * Why a push service would refuse a push's VAPID authorization (RFC 8292),
 * with the status it answers. The value is `vapid t=<JWT>, k=<key>` (§3);
 * the JWT is signed with ES256 by that key, names the push resource's origin
 * in `aud` and expires within 24 hours (§2); and a subscription made with an
 * application server key takes only pushes signed by that key (§4.2).
 */
const vapidProblem = (
  authorization: string | null,
  origin: string,
  subscribedKey: string
): [string, number] | undefined => {
  const match = /^vapid t=([\w-]+)\.([\w-]+)\.([\w-]+), ?k=([\w-]+)$/.exec(authorization ?? "");
  if (!match) return [`an Authorization that is not "vapid t=<JWT>, k=<key>": ${authorization ?? "none"}`, 401];
  const [, header, payload, signature, k] = match as unknown as [string, string, string, string, string];
  if (k !== subscribedKey) return ["a VAPID key other than the one the subscription was made with", 403];
  const point = b64url(k);
  if (point.byteLength !== 65 || point[0] !== 4) return ["a VAPID key that is not an uncompressed P-256 point", 401];
  let claims: { aud?: unknown; exp?: unknown };
  try {
    if (JSON.parse(b64url(header).toString("utf8")).alg !== "ES256")
      return ["a VAPID token not signed with ES256", 401];
    claims = JSON.parse(b64url(payload).toString("utf8"));
  } catch {
    return ["a VAPID token that is not JSON", 401];
  }
  const key = crypto.createPublicKey({
    key: {
      kty: "EC",
      crv: "P-256",
      x: point.subarray(1, 33).toString("base64url"),
      y: point.subarray(33).toString("base64url"),
    },
    format: "jwk",
  });
  const signed = crypto.verify(
    "sha256",
    Buffer.from(`${header}.${payload}`),
    { key, dsaEncoding: "ieee-p1363" },
    b64url(signature)
  );
  if (!signed) return ["a VAPID token whose signature does not verify with its key", 401];
  if (claims.aud !== origin) return [`a VAPID token for ${JSON.stringify(claims.aud)}, not ${origin}`, 401];
  const now = Date.now() / 1000;
  if (typeof claims.exp !== "number" || claims.exp <= now || claims.exp > now + 24 * 60 * 60) {
    return ["a VAPID token whose exp is not within the next 24 hours", 401];
  }
  return undefined;
};

/**
 * Why a push service would refuse `request`, with its answer, or undefined
 * for one it takes: a POST (RFC 8030 §5) with a `TTL` (400 without one,
 * §5.2), a payload encrypted as `aes128gcm` (RFC 8291 §4) of at most 4096
 * bytes (413), and VAPID authorization by the subscription's key.
 */
const pushRefusal = (
  request: PushRequest,
  origin: string,
  subscribedKey: string
): { problem: string; answer: Response } | undefined => {
  const refuse = (problem: string, status: number) => ({ problem, answer: new Response(problem, { status }) });
  if (request.method !== "POST") return refuse(`${request.method} instead of POST`, 405);
  const ttl = request.headers.get("ttl");
  if (ttl === null || !/^\d+$/.test(ttl)) return refuse(`a TTL that is not a number of seconds: ${ttl ?? "none"}`, 400);
  if (request.body.byteLength > 0 && request.headers.get("content-encoding") !== "aes128gcm") {
    return refuse(
      `a payload whose Content-Encoding is not aes128gcm: ${request.headers.get("content-encoding") ?? "none"}`,
      400
    );
  }
  if (request.body.byteLength > MAX_PAYLOAD) return refuse(`a payload of ${request.body.byteLength} bytes`, 413);
  const vapid = vapidProblem(request.headers.get("authorization"), origin, subscribedKey);
  if (vapid) return refuse(vapid[0], vapid[1]);
  return undefined;
};

/**
 * A push service, the endpoint of a browser's push subscription, on
 * `127.0.0.1` (over HTTPS with `tls`). Its subscriptions are made with the
 * application server key `vapidPublicKey`. It takes a push with `201
 * Created` unless a test scripts another answer.
 *
 * It checks each push as a push service does (see `pushRefusal`); one it
 * would refuse gets the service's error and is a contract violation
 * (`contract.ts`), whatever reply a test scripted.
 *
 * ```ts
 * const service = startPushService({ vapidPublicKey: vapid.publicKey });
 * // subscribe with `${service.url}/push` …
 * expect(service.requests[0]!.headers.get("urgency")).toBe("normal");
 * ```
 */
export const startPushService = (options: { vapidPublicKey: string; tls?: TestCertificate }) => {
  const requests: PushRequest[] = [];
  const once: PushReply[] = [];
  let always: PushReply | undefined;
  const tls = options.tls ? { cert: Bun.file(options.tls.certPath), key: Bun.file(options.tls.keyPath) } : undefined;
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    tls,
    fetch: async (req) => {
      const url = new URL(req.url);
      const request: PushRequest = {
        method: req.method,
        path: url.pathname,
        headers: req.headers,
        body: new Uint8Array(await req.arrayBuffer()),
      };
      requests.push(request);
      const refused = pushRefusal(request, url.origin, options.vapidPublicKey);
      if (refused) {
        reportViolation({
          service: "push service",
          request: `${req.method} ${url.pathname}`,
          problems: [refused.problem],
        });
        return refused.answer;
      }
      const reply = once.shift() ?? always;
      return reply ? reply(request) : new Response(null, { status: 201 });
    },
  });
  return {
    /** `http(s)://127.0.0.1:<port>`; a subscription's endpoint is any path under it. */
    url: `${tls ? "https" : "http"}://127.0.0.1:${server.port}`,
    /** Every push received, oldest first. */
    requests,
    /** Answers the next push only. */
    replyOnce: (reply: PushReply) => void once.push(reply),
    /** Answers every push. */
    replyAlways: (reply: PushReply) => {
      always = reply;
    },
    stop: () => void server.stop(true),
  };
};

export type PushService = ReturnType<typeof startPushService>;

/** A browser's side of a push subscription: its key pair and auth secret. */
export interface PushSubscriber {
  ecdh: crypto.ECDH;
  /** `keys.p256dh` of the subscription. */
  p256dh: string;
  /** `keys.auth` of the subscription. */
  auth: string;
}

export const newPushSubscriber = (): PushSubscriber => {
  const ecdh = crypto.createECDH("prime256v1");
  ecdh.generateKeys();
  return {
    ecdh,
    p256dh: ecdh.getPublicKey().toString("base64url"),
    auth: crypto.randomBytes(16).toString("base64url"),
  };
};

/**
 * What the browser reads from a push (RFC 8291 §3.4 and RFC 8188): the
 * payload, decrypted with the subscriber's private key and auth secret.
 */
export const decryptPush = (body: Uint8Array, subscriber: PushSubscriber): string => {
  const data = Buffer.from(body);
  const salt = data.subarray(0, 16);
  const idLength = data[20]!;
  const senderPublic = data.subarray(21, 21 + idLength);
  const ciphertext = data.subarray(21 + idLength);
  const shared = subscriber.ecdh.computeSecret(senderPublic);
  const keyInfo = Buffer.concat([Buffer.from("WebPush: info\0"), subscriber.ecdh.getPublicKey(), senderPublic]);
  const ikm = Buffer.from(crypto.hkdfSync("sha256", shared, b64url(subscriber.auth), keyInfo, 32));
  const key = Buffer.from(crypto.hkdfSync("sha256", ikm, salt, Buffer.from("Content-Encoding: aes128gcm\0"), 16));
  const nonce = Buffer.from(crypto.hkdfSync("sha256", ikm, salt, Buffer.from("Content-Encoding: nonce\0"), 12));
  const decipher = crypto.createDecipheriv("aes-128-gcm", key, nonce);
  decipher.setAuthTag(ciphertext.subarray(ciphertext.byteLength - 16));
  const record = Buffer.concat([decipher.update(ciphertext.subarray(0, ciphertext.byteLength - 16)), decipher.final()]);
  // Padding is zeros after the delimiter, which is 2 in the last record.
  let end = record.byteLength - 1;
  while (end >= 0 && record[end] === 0) end--;
  if (record[end] !== 2) throw new Error("the push is not a single final record");
  return record.subarray(0, end).toString("utf8");
};
