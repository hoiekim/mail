/**
 * The shapes of the server's `/api` requests and responses, as the web client
 * reads and sends them.
 */
import type { PushSubscription } from "web-push";
import type {
  Account,
  MailBodyDataType,
  MailDataToSendType,
  MailHeaderDataType,
  MaskedUser,
  SignedUser
} from "./models";

export interface ApiResponse<T = undefined> {
  status: "loading" | "streaming" | "success" | "failed" | "error";
  body?: T;
  message?: string;
}

// /api/users

/** How the browser may sign in: what the sign-in page shows. */
export interface SsoMode {
  enabled: boolean;
  localLogin: boolean;
}

export interface LoginGetResponse {
  user?: SignedUser;
  app: { version: string };
  /** How the sign-in page may sign in. */
  sso: SsoMode;
}

export type LoginPostResponse = MaskedUser;

export type LoginDeleteResponse =
  | {
      /** Where to send the browser to end the single sign-on session too. */
      logoutUrl: string;
    }
  | undefined;

export type TokenPostResponse = undefined;

export type SetInfoPostResponse = MaskedUser;

// /api/mails

export type DomainGetResponse = string;

export interface AccountsGetResponse {
  received: Account[];
  sent: Account[];
  // Spam is grouped per receiving account, like received/sent — each entry
  // carries that account's spam doc/unread counts for the sidebar list + badge.
  spam: Account[];
  /**
   * The domains the user holds the viewer role on, each with its accounts.
   * Their mail is the owner's, read-only, so they are listed apart from the
   * user's own.
   */
  shared: SharedDomainAccounts[];
  /**
   * The user's own unread mail, counted once per message. Summing the
   * accounts' `unread_doc_count` counts a mail once per own address it names,
   * so the app badge and the all-accounts totals read this instead. It is the
   * count the new-mail push sends as its badge, from the same query.
   */
  unread_mail_count: number;
}

export interface SharedDomainAccounts {
  domain: string;
  owner: string;
  received: Account[];
  sent: Account[];
}

export interface ListPageResponse<T> {
  /** Pass back as `?cursor=` for the rows after these; null on the last page. */
  next_cursor: string | null;
  headers: T[];
}

export type HeadersPageGetResponse = ListPageResponse<MailHeaderDataType>;

export type BodyGetResponse = MailBodyDataType;

export type ThreadGetResponse = MailHeaderDataType[];

export type SearchGetResponse = MailHeaderDataType[];

export type SearchAccountsGetResponse = Account[];

export type MarkMailPostResponse = undefined;

export interface MarkMailPostBody {
  mail_id: string;
  read?: boolean;
  save?: boolean;
}

export type SendMailPostResponse =
  | { status: "success" }
  | { status: "failed"; message: string };

export type SendMailPostBody = Omit<MailDataToSendType, "references">;

export type MailDeleteResponse = undefined;

export type SpamMarkPostResponse = undefined;

export interface SpamMarkPostBody {
  mail_id: string;
  is_spam: boolean;
}

/**
 * Allowlist entry response type
 */
export interface AllowlistEntryResponse {
  id: string;
  pattern: string;
  createdAt: string;
}

export type AllowlistGetResponse = AllowlistEntryResponse[];

export interface AllowlistAddBody {
  pattern: string;
}

export type AllowlistAddResponse = AllowlistEntryResponse | null;

export type AllowlistDeleteResponse = undefined;

// /api/push

export type PublicKeyGetResponse = string;

export type RefreshGetResponse = undefined;

export type SubscribePostResponse = string;

export interface SubscribePostBody {
  subscription: PushSubscription;
}

// /api/domains

export type DomainRole = "owner" | "viewer";

/** The TXT record that proves a domain is someone's. */
export interface VerificationRecord {
  type: "TXT";
  host: string;
  value: string;
}

/** The record a verified domain keeps in DNS, and what the server last found of it. */
export interface DomainVerification {
  record: VerificationRecord;
  /** When the server last looked for it; null before its first look. */
  checkedAt: string | null;
  /** Since when it has been missing; null while it is in place. */
  missingSince: string | null;
  /** When the domain stops being the owner's, unless the record is back by then. */
  releaseAt: string | null;
}

export interface DomainEntry {
  name: string;
  role: DomainRole;
  /** The owner's username. */
  owner: string;
  /** True for an account's own name under the served zone, which the server assigns. */
  managedByServer: boolean;
  /** When its DNS record was proved; null for a domain the server assigned. */
  verifiedAt: string | null;
  /** The people with the viewer role on it; listed to its owner only. */
  viewers?: string[];
  /** How its mail goes out; told to its owner only. */
  sendsVia?: SendsVia;
  /** The record it keeps in DNS: listed to its owner, for a domain proved by one. */
  verification?: DomainVerification;
}

export interface DomainClaimEntry {
  name: string;
  record: VerificationRecord;
  createdAt: string;
}

export interface DomainsGetResponse {
  /** The served zone: every account receives mail at `<username>.<zone>`. */
  zone: string;
  domains: DomainEntry[];
  claims: DomainClaimEntry[];
  /** Whether this server delivers mail itself, so SMTP can be chosen. */
  smtpDelivery: boolean;
}

/** A host that takes a domain's mail, as an MX record names it. */
export interface MailServer {
  priority: number;
  host: string;
}

// /api/domains/:name/sending (GET), /api/domains/sending and
// /api/domains/sending/verify (POST)

/**
 * How far Mailgun is with a domain: "active" sends, "unverified" waits for
 * its DNS records, "disabled" was stopped by Mailgun, and "notAdded" is not
 * in the Mailgun account yet.
 */
export type SendingState = "active" | "unverified" | "disabled" | "notAdded";

/** What Mailgun's last look at a record found: "unknown" before it looked. */
export type SendingRecordCheck = "valid" | "invalid" | "unknown";

/** A DNS record Mailgun needs before it sends for a domain. */
export interface SendingRecord {
  type: string;
  /** The whole name, such as `mx._domainkey.example.com`. */
  name: string;
  value: string;
  valid: SendingRecordCheck;
}

export interface SendingStatus {
  name: string;
  state: SendingState;
  records: SendingRecord[];
}

export type SendingGetResponse = SendingStatus;

export interface SendingPostBody {
  name: string;
}

export type SendingPostResponse = SendingStatus;

// /api/domains/sends-via

/**
 * How a domain's mail goes out: "mailgun" through Mailgun's API, "smtp"
 * delivered by this server itself to each recipient's mail server. The
 * served zone's choice covers every name under it.
 */
export type SendsVia = "mailgun" | "smtp";

export interface SendsViaPostBody {
  name: string;
  via: SendsVia;
}

export type SendsViaPostResponse = DomainEntry;

// /api/domains/:name/direct

/**
 * The records a domain needs before receiving servers trust the mail this
 * server delivers for it itself, when its owner chose SMTP or Mailgun won't
 * send it, and what DNS has of each now.
 */
export interface DirectRecords {
  /** The TXT record of the key that signs the mail; null when unsigned. */
  dkim: SendingRecord | null;
  /** What the domain's SPF record must hold, such as `a:mail.example.com`. */
  spfTerm: string;
  /** Whether the domain's SPF record holds it. */
  spf: SendingRecordCheck;
}

/** Null when this server doesn't deliver mail itself. */
export type DirectGetResponse = DirectRecords | null;

// /api/domains/mail-servers

export interface MailServersGetResponse {
  /**
   * The served zone's most preferred mail servers (its MX records at their
   * lowest priority number, leaving out any backup): where a domain added here
   * points its MX records. Empty when the zone has no MX record; null when the
   * server could not ask DNS.
   */
  mailServers: MailServer[] | null;
}
