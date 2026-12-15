/**
 * The server's header policy: what every HTTP answer carries, by kind of
 * answer, as `src/server/src/http` sets it. The harness checks each answer
 * a test receives against it (see `checkAnswer`), so a route that loses a
 * security header, its content type, its validator or its cookie attributes
 * fails the test that made the request, whatever that test asserts itself.
 *
 * The policy is read from the server code, not from what the server answers
 * today: each rule names the function that makes it so. Changing a rule is a
 * deliberate change to what the server promises every client.
 */
import crypto from "crypto";

/**
 * `security_headers()` in `http/mod.rs`, which `HttpApp::finish` sets on every
 * answer that went through the request pipeline — routed or not, error or
 * not, over HTTPS or plain HTTP (HSTS included: the server has one posture).
 */
export const SECURITY_HEADERS = {
  "content-security-policy":
    "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; " +
    "img-src 'self' data: blob: https:; connect-src 'self'; frame-src 'self'; " +
    "font-src 'self' data:; object-src 'none'; base-uri 'self'; form-action 'self'",
  "x-content-type-options": "nosniff",
  "x-frame-options": "DENY",
  "referrer-policy": "strict-origin-when-cross-origin",
  "strict-transport-security": "max-age=31536000; includeSubDomains",
} as const;

/** The kinds of answer the server builds, and where. */
export type AnswerKind = "json" | "text" | "xml" | "file" | "attachment" | "redirect" | "oauth" | "html" | "empty";

export interface AnswerRule {
  /** The server function that builds this kind of answer. */
  builtBy: string;
  /** The exact `Content-Type`; `"any"` for a type chosen by file name; null for none. */
  contentType: string | "any" | null;
  /** `body`: a weak validator over the body's bytes; `file`: over size and modification time. */
  etag: "body" | "file" | null;
  cacheControl: string | null;
  lastModified: boolean;
  location: boolean;
  /** `whole`: `Accept-Ranges: bytes` unless the request asked for a range; `parts`: only on a 206 or 416. */
  acceptRanges: "whole" | "parts" | null;
  /** `Content-Disposition: filename="…"` on a GET for a type a browser does not show itself. */
  disposition: boolean;
}

/** One row per kind of answer: the headers beyond the security headers. */
export const ANSWER_RULES: Record<AnswerKind, AnswerRule> = {
  // respond.rs `json` and `JsonList::finish`: every /api answer but the two below.
  json: {
    builtBy: "respond.rs json, JsonList",
    contentType: "application/json; charset=utf-8",
    etag: "body",
    cacheControl: null,
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
  // respond.rs `text`: a refusal outside /api (error_handler.rs, the 404 in HttpApp::route).
  text: {
    builtBy: "respond.rs text",
    contentType: "text/plain; charset=utf-8",
    etag: "body",
    cacheControl: null,
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
  // http/mod.rs `autoconfig`: the mail-client discovery document.
  xml: {
    builtBy: "http/mod.rs autoconfig",
    contentType: "application/xml; charset=utf-8",
    etag: "body",
    cacheControl: null,
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
  // static_files.rs `file_response`: a file of the built client, and the single-page fallback.
  file: {
    builtBy: "static_files.rs file_response",
    contentType: "any",
    etag: "file",
    cacheControl: "public, max-age=0",
    lastModified: true,
    location: false,
    acceptRanges: "whole",
    disposition: true,
  },
  // respond.rs `send_file`: GET /api/mails/attachment/:id when the file is there.
  attachment: {
    builtBy: "respond.rs send_file",
    contentType: "application/octet-stream",
    etag: "file",
    cacheControl: null,
    lastModified: false,
    location: false,
    acceptRanges: "parts",
    disposition: true,
  },
  // respond.rs `redirect`: the single sign-on routes' 302s, and the connector consent page's.
  redirect: {
    builtBy: "respond.rs redirect",
    contentType: null,
    etag: null,
    cacheControl: "no-store",
    lastModified: false,
    location: true,
    acceptRanges: null,
    disposition: false,
  },
  // mcp/oauth.rs `oauth_json`: the connector's OAuth answers, which no cache may keep.
  oauth: {
    builtBy: "mcp/oauth.rs oauth_json",
    contentType: "application/json; charset=utf-8",
    etag: "body",
    cacheControl: "no-store",
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
  // mcp/oauth.rs `html`: the connector's consent page, and its error page.
  html: {
    builtBy: "mcp/oauth.rs html",
    contentType: "text/html; charset=utf-8",
    etag: "body",
    cacheControl: "no-store",
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
  // mcp/server.rs `answer`: the 202 that accepts a JSON-RPC notification.
  empty: {
    builtBy: "mcp/server.rs answer",
    contentType: null,
    etag: null,
    cacheControl: null,
    lastModified: false,
    location: false,
    acceptRanges: null,
    disposition: false,
  },
};

/**
 * The headers the rules above and the cookie checks decide, on every answer:
 * each must have the value its rule gives, or be absent where the rule says
 * none. A second copy of one with a fixed value (a security header, the
 * content type) reads as a joined value and fails too.
 */
const POLICY_HEADERS = new Set([
  ...Object.keys(SECURITY_HEADERS),
  "content-type",
  "etag",
  "cache-control",
  "last-modified",
  "location",
  "accept-ranges",
  "content-range",
  "content-disposition",
  "set-cookie",
  // The connector's challenges and 405s: see `checkConnectorHeaders`.
  "www-authenticate",
  "allow",
]);

/**
 * The only other headers an answer may carry: those the server's HTTP stack
 * (hyper 1, `proto/h1/role.rs` and `conn.rs`) writes on its own, never the
 * server's code. Any header in neither set fails the answer, so a header the
 * server starts sending (`Access-Control-Allow-Origin`, `Vary`, a `Server`
 * banner) is a change to this policy. hyper sends no `Server` and no
 * `Keep-Alive` header, so neither is here.
 */
const TRANSPORT_HEADERS = new Map<string, RegExp>(
  Object.entries({
    // Every answer is stamped with the time it was written.
    date: /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d{2}:\d{2}:\d{2} GMT$/,
    // The body's framing: its length when it is known up front…
    "content-length": /^\d+$/,
    // …or chunks when it is streamed (http/mod.rs into_wire streams a long JSON list).
    "transfer-encoding": /^chunked$/,
    // `close` when the connection ends after this answer (serve() also sets it on its own refusals);
    // `keep-alive` when hyper keeps an HTTP/1.0 client's connection open.
    connection: /^(close|keep-alive)$/,
  })
);

/**
 * Answers the guard lets through when a test names them on its request:
 * documented exceptions a test checks on purpose. Keep them rare.
 */
export type HeaderPolicyExemption =
  /**
   * A session cookie whose attributes are read from a session row the test
   * edited: `HttpSession::serialize_cookie` (http/session.rs) writes the
   * attributes stored with the session, not those of a fresh one.
   */
  "stored-cookie-attributes";

/**
 * Documented exceptions the guard knows by itself:
 *
 * - Answers given before the request pipeline, in `serve()` (http/mod.rs): an
 *   HTTP/1.1 request without `Host` (400) and a declared body over
 *   `MAX_REQUEST_BODY_SIZE` (413) are answered with `Connection: close` and
 *   no other header of the server's: no security headers, no type. See
 *   `refusedBeforeRouting`. Only a raw request (`rawHttp`, or a test's own
 *   socket checked with `checkRawAnswers`) can send either.
 * - A method `serve()` does not know (`KNOWN_METHODS`) gets no answer at all,
 *   so there is nothing to check.
 * - Event streams: the server has none.
 */

/** upload.rs `MAX_REQUEST_BODY_SIZE`: 21 files of 25 MiB and 64 MiB besides. */
const MAX_REQUEST_BODY_SIZE = 21 * 25 * 1024 * 1024 + 64 * 1024 * 1024;

/** The request an answer was for, as the guard needs it. */
export interface AnsweredRequest {
  method: string;
  /** The path the server saw (dot segments resolved), without the query. */
  pathname: string;
  headers: Headers;
  /** True when the request said it arrived over HTTPS through a trusted proxy (http/request.rs is_secure_request). */
  secure: boolean;
  /** The request line's protocol, `HTTP/1.1` unless a raw request said otherwise. */
  version?: string;
}

/**
 * http/mod.rs `serve()`: the two refusals made before the request reaches
 * `HttpApp::handle`, and so before `finish` adds the security headers.
 */
export const refusedBeforeRouting = (request: AnsweredRequest, status: number): boolean => {
  const http11 = (request.version ?? "HTTP/1.1") === "HTTP/1.1";
  if (status === 400 && http11 && !request.headers.has("host")) return true;
  const declared = Number((request.headers.get("content-length") ?? "").trim());
  return status === 413 && request.headers.has("content-length") && declared > MAX_REQUEST_BODY_SIZE;
};

/** What `serve()` answers its own refusals with, besides the HTTP library's `date` and `content-length`. */
const checkRefusedBeforeRouting = (answer: ReceivedAnswer): string[] => {
  const problems: string[] = [];
  if (answer.headers.get("connection") !== "close")
    problems.push(`connection: expected "close", got ${JSON.stringify(answer.headers.get("connection"))}`);
  answer.headers.forEach((_value, name) => {
    if (!["connection", "content-length", "date"].includes(name))
      problems.push(`${name}: a refusal before routing carries no other header`);
  });
  if (answer.body.byteLength > 0) problems.push("a refusal before routing has no body");
  return problems;
};

export interface ReceivedAnswer {
  status: number;
  headers: Headers;
  /** The body's bytes; empty for HEAD. */
  body: Uint8Array;
}

/** `mounted_path(path, "/api")` (routes/route.rs): `/api` and below, in any letter case. */
const isApi = (pathname: string) => /^\/api(\/|$)/i.test(pathname);

/** The routes that answer a GET (or HEAD) with a redirect: routes/auth.rs. */
const isSignInRoute = (pathname: string) => /^\/api\/auth\/(login|callback)\/?$/i.test(pathname);

/** GET /api/mails/attachment/:id (routes/mails.rs); its param, still encoded. */
const attachmentId = (pathname: string) => /^\/api\/mails\/attachment\/([^/]+?)\/?$/i.exec(pathname)?.[1];

/** http/mod.rs `is_autoconfig_path`. */
const isAutoconfig = (pathname: string) =>
  pathname.toLowerCase().replace(/\/$/, "") === "/.well-known/autoconfig/mail/config-v1.1.xml";

/** mcp/mod.rs `is_mcp_path`: the connector's paths, lower-cased and without a trailing slash. */
const connectorPath = (pathname: string): string | null => {
  const lower = pathname.toLowerCase();
  const path = lower.length > 1 ? lower.replace(/\/$/, "") : lower;
  return [
    "/.well-known/oauth-protected-resource",
    "/.well-known/oauth-protected-resource/mcp",
    "/.well-known/oauth-authorization-server",
    "/oauth/register",
    "/oauth/authorize",
    "/oauth/token",
    "/mcp",
  ].includes(path)
    ? path
    : null;
};

/** mcp/mod.rs `handle`: the kinds each connector path answers with. */
const connectorKinds = (path: string, request: AnsweredRequest, status: number): AnswerKind[] => {
  const readsBack = request.method === "GET" || request.method === "HEAD";
  // A refusal before the handler (a malformed body, a store fault) is error_handler.rs's text.
  const refusal: AnswerKind[] = status >= 400 ? ["text"] : [];
  if (path === "/mcp") return status === 202 ? ["empty"] : ["json", ...refusal];
  if (path === "/oauth/authorize") return status === 302 ? ["redirect"] : ["html", "oauth", ...refusal];
  if (path.startsWith("/.well-known/") && readsBack && status === 200) return ["json"];
  return ["oauth", ...refusal];
};

/**
 * The kinds an answer may be, from the request and its status. Two when the
 * route decides at run time (the attachment route answers JSON when there is
 * no file); the answer's own headers then pick one.
 */
export const answerKinds = (request: AnsweredRequest, status: number): AnswerKind[] => {
  const readsBack = request.method === "GET" || request.method === "HEAD";
  if (isApi(request.pathname)) {
    if (readsBack && status === 302 && isSignInRoute(request.pathname)) return ["redirect"];
    // mcp/oauth.rs `finish_sso_consent`: a connector's consent that cannot be finished is a page.
    if (readsBack && status === 400 && isCallback(request)) return ["html", "json"];
    if (readsBack && [200, 206, 304, 416].includes(status) && attachmentId(request.pathname))
      return ["attachment", "json"];
    // Routing reads /api in any letter case, but error_handler.rs `is_api_path`
    // takes only a lower-case /api for the API: a refusal it writes for /API is text.
    if (status >= 400 && !/^\/api(\/|$)/.test(request.pathname)) return ["json", "text"];
    return ["json"];
  }
  const connector = connectorPath(request.pathname);
  if (connector) return connectorKinds(connector, request, status);
  // HttpApp::route: outside /api only GET and HEAD are served; the rest is a text 404,
  // and any refusal on the way (a malformed body, a store fault) is text too.
  if (!readsBack || ![200, 206, 304, 416].includes(status)) return ["text"];
  return isAutoconfig(request.pathname) ? ["xml"] : ["file"];
};

/** http/mod.rs `is_viewable_type`: a body a browser shows itself gets no `Content-Disposition`. */
const isViewable = (contentType: string) => {
  const essence = contentType.split(";")[0]!.trim().toLowerCase();
  const [type, subtype] = essence.split("/");
  if (subtype === undefined) return false;
  if (["text", "image", "audio", "video", "font"].includes(type!)) return true;
  return type === "application" && ["json", "geo+json", "wasm"].includes(subtype);
};

/**
 * http/mod.rs `content_disposition`: the file name, when the header can carry
 * it. Its UTF-8 bytes go out as they are, and a client reads header bytes as
 * Latin-1, so that is how the value reads here.
 */
const dispositionFor = (fileName: string): string | null => {
  const bytes = Buffer.from(fileName, "utf8");
  const sendable = [...bytes].every((byte) => byte === 0x09 || (byte >= 0x20 && byte !== 0x7f && byte !== 0x22));
  return fileName !== "" && sendable ? `filename="${bytes.toString("latin1")}"` : null;
};

const decode = (segment: string) => {
  try {
    return decodeURIComponent(segment);
  } catch {
    return segment;
  }
};

/** The name of the file a file answer streams, as the server resolves it. */
const servedFileName = (request: AnsweredRequest, kind: AnswerKind): string => {
  if (kind === "attachment") {
    // mails/util.rs get_attachment_file_path: attachments/<id>, the param decoded.
    return decode(attachmentId(request.pathname)!).split("/").pop()!;
  }
  // static_files.rs serve_static: the decoded path, index.html for a directory.
  const decoded = decode(request.pathname);
  return decoded.endsWith("/") ? "index.html" : decoded.split("/").pop()!;
};

/** respond.rs `etag_of`: `W/"<length in hex>-<first 27 characters of the base64 SHA-1>"`. */
export const bodyEtag = (body: string | Uint8Array) => {
  const bytes = typeof body === "string" ? Buffer.from(body, "utf8") : Buffer.from(body);
  return `W/"${bytes.byteLength.toString(16)}-${crypto.createHash("sha1").update(bytes).digest("base64").slice(0, 27)}"`;
};

const BODY_ETAG = /^W\/"[0-9a-f]+-[A-Za-z0-9+/]{27}"$/;
const FILE_ETAG = /^W\/"([0-9a-f]+)-[0-9a-f]+"$/;
const HTTP_DATE =
  /^(Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} (Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) \d{4} \d{2}:\d{2}:\d{2} GMT$/;

/**
 * http/session.rs `fresh_cookie` and `serialize_cookie`: `Path=/`, an expiry
 * seven days out, `HttpOnly`, `Secure`, `SameSite=Strict`, in that order.
 */
const SESSION_MAX_AGE_MS = 7 * 24 * 60 * 60 * 1000;
const SESSION_COOKIE = /^connect\.sid=s%3A[^;]+; Path=\/; Expires=([^;]+); HttpOnly; Secure; SameSite=Strict$/;
/** auth_client.rs `COOKIE_ATTRIBUTES` and `LOGIN_TTL_S`; sso/sign_in.rs `CLEAR_LOGIN_COOKIE`. */
const LOGIN_COOKIE = /^__Host-login=[A-Za-z0-9_-]+; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/;
const CLEAR_LOGIN_COOKIE = "__Host-login=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0";
/**
 * mcp/oauth.rs `consent_cookie`: a consent waiting on its provider sign-in,
 * set by the consent form's answer and cleared by the callback that finishes it.
 */
const CONSENT_COOKIE = /^__Host-mcp-consent=mcp1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+; Path=\/; Secure; HttpOnly; SameSite=Lax; Max-Age=300$/;
const CLEAR_CONSENT_COOKIE = "__Host-mcp-consent=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0";
const isConsentAnswer = (request: AnsweredRequest) =>
  request.method === "POST" && connectorPath(request.pathname) === "/oauth/authorize";
const isCallback = (request: AnsweredRequest) => /^\/api\/auth\/callback\/?$/i.test(request.pathname);

const checkCookies = (
  request: AnsweredRequest,
  answer: ReceivedAnswer,
  exempt: Set<HeaderPolicyExemption>,
  problems: string[]
) => {
  for (const line of answer.headers.getSetCookie()) {
    const name = line.slice(0, line.indexOf("="));
    if (name === "connect.sid") {
      if (exempt.has("stored-cookie-attributes")) continue;
      const match = SESSION_COOKIE.exec(line);
      if (!match || !HTTP_DATE.test(match[1]!)) problems.push(`a session cookie unlike a fresh one: ${line}`);
      // http/session.rs `SESSION_MAX_AGE_MS`: every renewal pushes the expiry seven days out.
      else if (Math.abs(Date.parse(match[1]!) - (Date.now() + SESSION_MAX_AGE_MS)) > 120_000)
        problems.push(`a session cookie that does not expire seven days from now: ${line}`);
      // http/session.rs commit: a Secure cookie never goes back over plain HTTP.
      else if (!request.secure)
        problems.push(`a Secure session cookie on a request that did not arrive over HTTPS: ${line}`);
    } else if (name === "__Host-login") {
      // A connector's consent starts a sign-in of its own (mcp/oauth.rs `start_sso_consent`).
      const starts = /^\/api\/auth\/login\/?$/i.test(request.pathname) || isConsentAnswer(request);
      const clears = isCallback(request);
      if (!(starts && LOGIN_COOKIE.test(line)) && !(clears && line === CLEAR_LOGIN_COOKIE)) {
        problems.push(`a login cookie unlike the one ${request.pathname} sets: ${line}`);
      }
    } else if (name === "__Host-mcp-consent") {
      if (!(isConsentAnswer(request) && CONSENT_COOKIE.test(line)) && !(isCallback(request) && line === CLEAR_CONSENT_COOKIE)) {
        problems.push(`a consent cookie unlike the one ${request.pathname} sets: ${line}`);
      }
    } else {
      problems.push(`a cookie the server never sets: ${line}`);
    }
  }
};

/** Every way `answer` departs from the policy for `kind`. */
const departures = (request: AnsweredRequest, answer: ReceivedAnswer, kind: AnswerKind): string[] => {
  const rule = ANSWER_RULES[kind];
  const problems: string[] = [];
  const header = (name: string) => answer.headers.get(name);
  const expect = (name: string, wanted: string | null) => {
    const got = header(name);
    if (got !== wanted)
      problems.push(
        `${name}: expected ${wanted === null ? "none" : JSON.stringify(wanted)}, got ${got === null ? "none" : JSON.stringify(got)}`
      );
  };
  const { status } = answer;
  const get = request.method === "GET";
  // respond.rs `conditional`: a 304 keeps every header but the body's type and length.
  const notModified = status === 304;

  // Content-Type.
  if (notModified || rule.contentType === null) expect("content-type", null);
  else if (rule.contentType === "any") {
    if (!/^[\w.+-]+\/[\w.+-]+/.test(header("content-type") ?? ""))
      problems.push(`content-type: expected a media type, got ${JSON.stringify(header("content-type"))}`);
  } else expect("content-type", rule.contentType);

  // ETag.
  const etag = header("etag");
  if (rule.etag === null) expect("etag", null);
  else if (etag === null) problems.push("etag: expected one, got none");
  else if (rule.etag === "body") {
    if (get && !notModified) {
      if (etag !== bodyEtag(answer.body)) problems.push(`etag: ${etag} is not the body's (${bodyEtag(answer.body)})`);
    } else if (!BODY_ETAG.test(etag)) problems.push(`etag: ${etag} is not a body validator`);
  } else if (!FILE_ETAG.test(etag)) problems.push(`etag: ${etag} is not a file validator`);

  expect("cache-control", rule.cacheControl);

  if (rule.lastModified) {
    if (!HTTP_DATE.test(header("last-modified") ?? ""))
      problems.push(`last-modified: expected an HTTP date, got ${JSON.stringify(header("last-modified"))}`);
  } else expect("last-modified", null);

  if (rule.location) {
    if (!header("location")) problems.push("location: expected one, got none");
  } else expect("location", null);

  // Ranges (http/mod.rs into_wire): a 206 or 416 names the range it answers.
  const rangeRequested = request.headers.has("range");
  const ranged = status === 206 || status === 416;
  const acceptRanges = ranged ? rule.acceptRanges !== null : rule.acceptRanges === "whole" && !rangeRequested;
  expect("accept-ranges", acceptRanges ? "bytes" : null);
  if (status === 206) {
    if (!/^bytes \d+-\d+\/\d+$/.test(header("content-range") ?? ""))
      problems.push(`content-range: expected a range, got ${JSON.stringify(header("content-range"))}`);
  } else if (status === 416) {
    if (!/^bytes \*\/\d+$/.test(header("content-range") ?? ""))
      problems.push(`content-range: expected bytes */<size>, got ${JSON.stringify(header("content-range"))}`);
  } else expect("content-range", null);

  // Content-Disposition (http/mod.rs into_wire): only with the file itself.
  const contentType = header("content-type") ?? "";
  const named = rule.disposition && get && (status === 200 || status === 206) && !isViewable(contentType);
  expect("content-disposition", named ? dispositionFor(servedFileName(request, kind)) : null);

  return problems;
};

/**
 * mcp/oauth.rs `html`: the consent page's policy is the app's with one more
 * origin in `form-action`, the one its form sends the browser back to.
 */
const CONSENT_PAGE_POLICY = new RegExp(
  "^" +
    SECURITY_HEADERS["content-security-policy"]
      .replace(/[.*+?^${}()|[\]\\]/g, "\\$&")
      .replace(/form-action 'self'$/, "form-action 'self'( https?://[^\\s;']+| [a-z][a-z0-9+.-]*:){0,2}") +
    "$"
);

const isConsentPage = (request: AnsweredRequest, answer: ReceivedAnswer) =>
  connectorPath(request.pathname) === "/oauth/authorize" &&
  (answer.headers.get("content-type") ?? "").startsWith("text/html");

/** mcp/server.rs `unauthorized` and mcp/oauth.rs `bearer_challenge`. */
const BEARER_CHALLENGE =
  /^Bearer resource_metadata="https?:\/\/[^"]+\/\.well-known\/oauth-protected-resource", scope="mail\.read mail\.send"(, error="invalid_token")?$/;

/** mcp/mod.rs `handle`: the methods each connector path answers, which a 405 names. */
const CONNECTOR_ALLOW: Record<string, string> = {
  "/.well-known/oauth-protected-resource": "GET",
  "/.well-known/oauth-protected-resource/mcp": "GET",
  "/.well-known/oauth-authorization-server": "GET",
  "/oauth/register": "POST",
  "/oauth/authorize": "GET, POST",
  "/oauth/token": "POST",
  "/mcp": "POST",
};

/** `WWW-Authenticate` and `Allow`: only on the connector's 401s and 405s. */
const checkConnectorHeaders = (request: AnsweredRequest, answer: ReceivedAnswer, problems: string[]) => {
  const path = connectorPath(request.pathname);
  const challenge = answer.headers.get("www-authenticate");
  if (challenge !== null) {
    const bearer = path === "/mcp" && answer.status === 401 && BEARER_CHALLENGE.test(challenge);
    // mcp/oauth.rs `invalid_client`: a client that authenticated with Basic is answered in kind.
    const basic = path === "/oauth/token" && answer.status === 401 && challenge === 'Basic realm="Mail"';
    if (!bearer && !basic) problems.push(`www-authenticate: ${JSON.stringify(challenge)} is not a challenge the server makes here`);
  } else if (path === "/mcp" && answer.status === 401) problems.push("www-authenticate: expected a Bearer challenge, got none");
  const allow = answer.headers.get("allow");
  const wanted = path && answer.status === 405 ? CONNECTOR_ALLOW[path]! : null;
  if (allow !== wanted)
    problems.push(`allow: expected ${wanted === null ? "none" : JSON.stringify(wanted)}, got ${JSON.stringify(allow)}`);
};

/**
 * Every way an answer departs from the policy; empty when it keeps it.
 *
 * ```ts
 * const problems = checkAnswer(request, answer);
 * if (problems.length) throw new Error(problems.join("\n"));
 * ```
 */
export const checkAnswer = (
  request: AnsweredRequest,
  answer: ReceivedAnswer,
  exemptions: HeaderPolicyExemption[] = []
): string[] => {
  if (refusedBeforeRouting(request, answer.status)) return checkRefusedBeforeRouting(answer);
  const problems: string[] = [];
  for (const [name, value] of Object.entries(SECURITY_HEADERS)) {
    const got = answer.headers.get(name);
    if (name === "content-security-policy" && isConsentPage(request, answer) && CONSENT_PAGE_POLICY.test(got ?? "")) continue;
    if (got !== value) problems.push(`${name}: expected ${JSON.stringify(value)}, got ${JSON.stringify(got)}`);
  }
  checkConnectorHeaders(request, answer, problems);
  answer.headers.forEach((value, name) => {
    const transport = TRANSPORT_HEADERS.get(name);
    if (transport && !transport.test(value))
      problems.push(`${name}: ${JSON.stringify(value)} is not one the HTTP stack writes`);
    else if (!transport && !POLICY_HEADERS.has(name)) problems.push(`${name}: a header the policy does not cover`);
  });
  checkCookies(request, answer, new Set(exemptions), problems);

  // Of the kinds the request allows, the one the answer keeps best.
  const candidates = answerKinds(request, answer.status).map((kind) => departures(request, answer, kind));
  const best = candidates.reduce((a, b) => (b.length < a.length ? b : a));
  problems.push(...best);
  return problems;
};
