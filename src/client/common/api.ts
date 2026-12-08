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
}

export interface DomainClaimEntry {
  name: string;
  record: { type: "TXT"; host: string; value: string };
  createdAt: string;
}

export interface DomainsGetResponse {
  /** The served zone: every account receives mail at `<username>.<zone>`. */
  zone: string;
  domains: DomainEntry[];
  claims: DomainClaimEntry[];
}
