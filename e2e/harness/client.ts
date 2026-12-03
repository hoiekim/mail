import net from "net";
import { checkAnswer, type AnsweredRequest, type HeaderPolicyExemption, type ReceivedAnswer } from "./header-policy";
import type { TestServer } from "./server";

export interface ClientOptions {
  /**
   * The client address to claim through `X-Forwarded-For`, which the server
   * believes from loopback, as from a reverse proxy; `X-Forwarded-Proto:
   * https` goes with it. Defaults to a fresh address per client, so one
   * client's rate-limit buckets are its own.
   */
  ip?: string;
  /**
   * Set false to send no forwarding headers at all: the request is then a
   * plain-HTTP one from 127.0.0.1, which gets no session cookie back.
   */
  forwarded?: boolean;
  /** Headers added to every request. */
  headers?: Record<string, string>;
}

export interface RequestOptions {
  /** Sent as an `application/json` body. */
  json?: unknown;
  /** Sent as is; set the content type in `headers`. */
  body?: BodyInit | null;
  headers?: Record<string, string>;
  /** Set false to leave the cookie jar out of this request. */
  sendCookies?: boolean;
  /**
   * Documented exceptions to the header policy that this request checks on
   * purpose (see `header-policy.ts`). Every other answer that departs from
   * the policy fails the request. Keep these rare.
   */
  exempt?: HeaderPolicyExemption[];
}

/** One answer from the server, read to the end. */
export interface ApiResult<T = any> {
  status: number;
  headers: Headers;
  /** The raw body, decoded as UTF-8. */
  text: string;
  /** The raw body, undecoded. */
  bytes: Uint8Array;
  /** The body parsed as JSON, or undefined when it is not JSON. */
  body: T;
  /** Each `Set-Cookie` value the response carried. */
  setCookies: string[];
}

/** http/request.rs `is_secure_request`: the first `X-Forwarded-Proto` value, from a trusted (loopback) peer. */
const arrivedOverHttps = (headers: Headers) =>
  (headers.get("x-forwarded-proto") ?? "").split(",")[0]!.trim() === "https";

/** What the header guard throws. */
export class HeaderPolicyError extends Error {}

/**
 * The header guard: throws when `answer` departs from the server's header
 * policy (`header-policy.ts`), so the request that got it fails its test
 * whatever the test asserts itself.
 */
const guard = (request: AnsweredRequest, answer: ReceivedAnswer, exempt?: HeaderPolicyExemption[]) => {
  const problems = checkAnswer(request, answer, exempt);
  if (problems.length) {
    throw new HeaderPolicyError(
      `${request.method} ${request.pathname} got a ${answer.status} that breaks the header policy (e2e/harness/header-policy.ts):\n` +
        problems.map((problem) => `  - ${problem}`).join("\n")
    );
  }
};

/** What `fetch` put on the wire for `method` to `url`: `headers` and the Host header it adds itself. */
const fetched = (method: string, url: URL, headers?: HeadersInit): AnsweredRequest => {
  const sent = new Headers(headers);
  sent.set("host", url.host);
  return { method, pathname: url.pathname, headers: sent, secure: arrivedOverHttps(sent) };
};

/**
 * Holds an answer a test fetched itself, outside `ApiClient`, to the header
 * policy as `ApiClient` holds its own: throws a `HeaderPolicyError` when it
 * departs. `request` is what the test passed `fetch`. It reads a clone, so
 * `response` can still be read.
 *
 * ```ts
 * const response = await fetch(`${server.url}/api/health`);
 * await checkResponse({ url: `${server.url}/api/health` }, response);
 * ```
 */
export const checkResponse = async (
  request: { method?: string; url: string | URL; headers?: HeadersInit },
  response: Response,
  exempt?: HeaderPolicyExemption[]
): Promise<void> => {
  const body = new Uint8Array(await response.clone().arrayBuffer());
  const sent = fetched(request.method ?? "GET", new URL(request.url), request.headers);
  guard(sent, { status: response.status, headers: response.headers, body }, exempt);
};

let nextAddress = 1;

/** A distinct address in the documentation ranges, for a client to claim. */
export const uniqueClientIp = (): string => {
  const n = nextAddress++;
  return `198.51.${100 + (Math.floor(n / 250) % 100)}.${(n % 250) + 1}`;
};

const parseSetCookie = (line: string) => {
  const [pair, ...attributes] = line.split(";");
  const eq = pair!.indexOf("=");
  const name = pair!.slice(0, eq).trim();
  const value = pair!.slice(eq + 1).trim();
  const attrs = new Map<string, string>();
  for (const attribute of attributes) {
    const [key, ...rest] = attribute.trim().split("=");
    attrs.set(key!.toLowerCase(), rest.join("="));
  }
  return { name, value, attrs };
};

/**
 * An HTTP client for the server under test that keeps cookies between
 * requests the way a browser would, and never follows a redirect.
 *
 * ```ts
 * const client = server.client();
 * await client.login("admin", ADMIN_PASSWORD);
 * const { status, body } = await client.get("/api/mails/accounts");
 * ```
 */
export class ApiClient {
  readonly cookies = new Map<string, string>();
  readonly ip: string;
  private readonly forwarded: boolean;
  private readonly defaults: Record<string, string>;

  constructor(
    readonly server: TestServer,
    options: ClientOptions = {}
  ) {
    this.ip = options.ip ?? uniqueClientIp();
    this.forwarded = options.forwarded ?? true;
    this.defaults = options.headers ?? {};
  }

  /** The `Cookie` header this client would send now, or undefined with an empty jar. */
  cookieHeader(): string | undefined {
    if (!this.cookies.size) return undefined;
    return [...this.cookies].map(([name, value]) => `${name}=${value}`).join("; ");
  }

  private store(setCookies: string[]) {
    for (const line of setCookies) {
      const { name, value, attrs } = parseSetCookie(line);
      const expires = attrs.get("expires");
      const expired =
        attrs.get("max-age") === "0" || (expires !== undefined && Date.parse(expires) <= Date.now());
      if (expired || value === "") this.cookies.delete(name);
      else this.cookies.set(name, value);
    }
  }

  async request<T = any>(method: string, path: string, options: RequestOptions = {}): Promise<ApiResult<T>> {
    const headers = new Headers(this.defaults);
    if (this.forwarded) {
      headers.set("X-Forwarded-For", this.ip);
      headers.set("X-Forwarded-Proto", "https");
    }
    const cookie = options.sendCookies === false ? undefined : this.cookieHeader();
    if (cookie) headers.set("Cookie", cookie);

    let body: BodyInit | null | undefined = options.body;
    if (options.json !== undefined) {
      body = JSON.stringify(options.json);
      headers.set("Content-Type", "application/json");
    }
    for (const [name, value] of Object.entries(options.headers ?? {})) headers.set(name, value);

    const response = await fetch(`${this.server.url}${path}`, {
      method,
      headers,
      body,
      redirect: "manual",
    });
    const bytes = new Uint8Array(await response.arrayBuffer());
    const text = new TextDecoder().decode(bytes);
    const sent = fetched(method, new URL(path, this.server.url), headers);
    guard(sent, { status: response.status, headers: response.headers, body: bytes }, options.exempt);
    const setCookies = response.headers.getSetCookie();
    this.store(setCookies);

    let parsed: unknown;
    try {
      parsed = text === "" ? undefined : JSON.parse(text);
    } catch {
      parsed = undefined;
    }
    return { status: response.status, headers: response.headers, text, bytes, body: parsed as T, setCookies };
  }

  get<T = any>(path: string, options?: RequestOptions) {
    return this.request<T>("GET", path, options);
  }

  head<T = any>(path: string, options?: RequestOptions) {
    return this.request<T>("HEAD", path, options);
  }

  post<T = any>(path: string, json?: unknown, options?: RequestOptions) {
    return this.request<T>("POST", path, { ...options, json: json === undefined ? options?.json : json });
  }

  delete<T = any>(path: string, options?: RequestOptions) {
    return this.request<T>("DELETE", path, options);
  }

  /** Signs in with a password and fails loudly if the server refuses. */
  async login(username: string, password: string): Promise<ApiResult> {
    const result = await this.post("/api/users/login", { username, password });
    if (result.body?.status !== "success") {
      throw new Error(`Could not sign in as ${username}: ${result.status} ${result.text}`);
    }
    return result;
  }
}

export interface RawResponse {
  status: number;
  statusText: string;
  headers: Record<string, string>;
  body: string;
  /** Everything the server sent, undecoded. */
  raw: string;
}

/** One request's line and headers as the server reads them, or undefined when they do not parse. */
const readRawHead = (head: string): AnsweredRequest | undefined => {
  const [line = "", ...lines] = head.split("\r\n");
  const match = /^([!#$%&'*+.^_`|~0-9A-Za-z-]+) (\S+) (HTTP\/1\.[01])$/.exec(line);
  if (!match) return undefined;
  try {
    const headers = new Headers();
    for (const header of lines) {
      const colon = header.indexOf(":");
      if (colon <= 0) return undefined;
      headers.append(header.slice(0, colon), header.slice(colon + 1).trim());
    }
    // http/mod.rs `request_target`: the target as a URL parser resolves it.
    const pathname = new URL(match[2]!, "http://localhost").pathname;
    return { method: match[1]!, pathname, headers, secure: arrivedOverHttps(headers), version: match[3]! };
  } catch {
    return undefined;
  }
};

/**
 * How long a chunked body at the start of `text` is, or undefined when it is
 * not all there or does not parse.
 */
const chunkedLength = (text: string): number | undefined => {
  let at = 0;
  for (;;) {
    const size = /^([0-9a-fA-F]+)(;[^\r\n]*)?\r\n/.exec(text.slice(at));
    if (!size) return undefined;
    at += size[0].length;
    const length = parseInt(size[1]!, 16);
    if (length === 0) {
      // The last chunk, then any trailer lines, then an empty line.
      const trailerEnd = text.startsWith("\r\n", at) ? at : text.indexOf("\r\n\r\n", at) + 2;
      return trailerEnd < at ? undefined : trailerEnd + 2;
    }
    if (text.slice(at + length, at + length + 2) !== "\r\n") return undefined;
    at += length + 2;
  }
};

/** The chunks of a chunked body, joined. */
const unchunk = (text: string): string => {
  let body = "";
  for (let at = 0; ; ) {
    const lineEnd = text.indexOf("\r\n", at);
    const size = lineEnd === -1 ? 0 : parseInt(text.slice(at, lineEnd), 16);
    if (!size) return body;
    body += text.slice(lineEnd + 2, lineEnd + 2 + size);
    at = lineEnd + 2 + size + 2;
  }
};

/**
 * The requests written in `request`, in order, each as the server reads its
 * line and headers. It stops at the first it cannot read back (a malformed
 * line or header), and after the first whose end it cannot tell for certain
 * (both `Content-Length` and `Transfer-Encoding`, a length that is not a
 * number, a body not all there), so no answer is held against the wrong
 * request.
 */
const readRawRequests = (request: string | Uint8Array): AnsweredRequest[] => {
  let text = typeof request === "string" ? request : Buffer.from(request).toString("latin1");
  const requests: AnsweredRequest[] = [];
  while (text) {
    const end = text.indexOf("\r\n\r\n");
    const read = readRawHead(text.slice(0, end === -1 ? text.length : end));
    if (!read) break;
    requests.push(read);
    if (end === -1) break;
    const rest = text.slice(end + 4);
    const declared = read.headers.get("content-length");
    const encoding = read.headers.get("transfer-encoding");
    let length: number | undefined = 0;
    if (encoding !== null) length = declared === null && encoding === "chunked" ? chunkedLength(rest) : undefined;
    else if (declared !== null) length = /^\d+$/.test(declared) ? Number(declared) : undefined;
    if (length === undefined || length > rest.length) break;
    text = rest.slice(length);
  }
  return requests;
};

/**
 * The final answers in `raw` to `requests`, in order, each cut at its end.
 * An interim (1xx) answer is skipped; an answer to HEAD, a 204 and a 304
 * have no body; otherwise the chunked framing or `Content-Length` says where
 * the body ends, and without either it runs to the end of `raw`. An answer
 * not all there is left out.
 */
const readRawAnswers = (raw: string, requests: AnsweredRequest[]): ReceivedAnswer[] => {
  const answers: ReceivedAnswer[] = [];
  let rest = raw;
  while (rest && answers.length < requests.length) {
    const split = rest.indexOf("\r\n\r\n");
    if (split === -1) break;
    const [statusLine = "", ...lines] = rest.slice(0, split).split("\r\n");
    const status = Number(/^HTTP\/\d\.\d (\d{3})/.exec(statusLine)?.[1]);
    if (!status) break;
    const headers = new Headers();
    for (const line of lines) {
      const colon = line.indexOf(":");
      if (colon > 0) headers.append(line.slice(0, colon), line.slice(colon + 1).trim());
    }
    rest = rest.slice(split + 4);
    if (status < 200) continue;
    let body = "";
    if (requests[answers.length]!.method === "HEAD" || status === 204 || status === 304) body = "";
    else if (headers.get("transfer-encoding")?.toLowerCase() === "chunked") {
      const length = chunkedLength(rest);
      if (length === undefined) break;
      body = unchunk(rest.slice(0, length));
      rest = rest.slice(length);
    } else if (headers.has("content-length")) {
      const length = Number(headers.get("content-length"));
      if (rest.length < length) break;
      body = rest.slice(0, length);
      rest = rest.slice(length);
    } else {
      body = rest;
      rest = "";
    }
    answers.push({ status, headers, body: Buffer.from(body, "latin1") });
  }
  return answers;
};

/**
 * Holds each answer in `raw` to the request in `request` it answers to the
 * header policy, as `rawHttp` does: for a test that talks to the server over
 * its own socket. `request` is what the test wrote (a body written later
 * can be left out), `raw` what came back so far, as Latin-1. Throws when an
 * answer departs from the policy; returns how many whole answers it held.
 * Answers to requests it cannot read back are not checked (see
 * `readRawRequests`).
 */
export const checkRawAnswers = (
  request: string | Uint8Array,
  raw: string,
  exempt?: HeaderPolicyExemption[]
): number => {
  const requests = readRawRequests(request);
  const answers = readRawAnswers(raw, requests);
  answers.forEach((answer, i) => guard(requests[i]!, answer, exempt));
  return answers.length;
};

export interface RawOptions {
  timeoutMs?: number;
  /** As `RequestOptions.exempt`. */
  exempt?: HeaderPolicyExemption[];
}

/**
 * Sends `request` byte for byte over a fresh connection and reads until the
 * server closes it. For request lines `fetch` would normalize away: an
 * undecodable escape, a path with `..`, an unusual method.
 *
 * Each answer is held to the header policy as `ApiClient`'s are (see
 * `checkRawAnswers`), except those to requests the harness cannot read back
 * (a malformed request line or header, and any request after it or after
 * one whose end it cannot tell).
 *
 * ```ts
 * await rawHttp(server.ports.http, "GET /api/mails/body/%E0%A4%A HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
 * ```
 */
export const rawHttp = (port: number, request: string | Uint8Array, options: RawOptions = {}): Promise<RawResponse> =>
  new Promise((resolve, reject) => {
    const socket = net.createConnection({ port, host: "127.0.0.1" });
    const chunks: Buffer[] = [];
    const timer = setTimeout(() => {
      socket.destroy();
      finish();
    }, options.timeoutMs ?? 10_000);
    let finished = false;
    const finish = () => {
      if (finished) return;
      finished = true;
      clearTimeout(timer);
      const raw = Buffer.concat(chunks).toString("latin1");
      const split = raw.indexOf("\r\n\r\n");
      const head = split === -1 ? raw : raw.slice(0, split);
      const [statusLine = "", ...headerLines] = head.split("\r\n");
      const match = /^HTTP\/\d\.\d (\d{3}) ?(.*)$/.exec(statusLine);
      const headers: Record<string, string> = {};
      for (const line of headerLines) {
        const colon = line.indexOf(":");
        if (colon > 0) headers[line.slice(0, colon).trim().toLowerCase()] = line.slice(colon + 1).trim();
      }
      let body = split === -1 ? "" : raw.slice(split + 4);
      if (headers["transfer-encoding"]?.toLowerCase() === "chunked") body = unchunk(body);
      try {
        checkRawAnswers(request, raw, options.exempt);
      } catch (error) {
        reject(error);
        return;
      }
      resolve({
        status: match ? Number(match[1]) : 0,
        statusText: match?.[2] ?? "",
        headers,
        body: Buffer.from(body, "latin1").toString("utf8"),
        raw,
      });
    };
    socket.on("connect", () => socket.write(request));
    socket.on("data", (chunk) => chunks.push(Buffer.from(chunk)));
    socket.on("end", finish);
    socket.on("close", finish);
    socket.on("error", (error) => {
      clearTimeout(timer);
      if (chunks.length) finish();
      else reject(error);
    });
  });
