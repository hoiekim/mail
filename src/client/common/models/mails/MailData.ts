import { getRandomId, DateString } from "client/common";
import { AttachmentType, MailAddressType } from "./Mail";
import { Insight } from "./Insight";
import { Model } from "../Model";

/**
 * Partial mail model for inbox list views. Only includes metadata fields —
 * excludes html, text, attachments to avoid loading full bodies into memory.
 * Corresponds to the partial SELECT performed by getMailHeaders().
 */
export interface MailHeaderDataType {
  id: string;
  read: boolean;
  saved: boolean;
  sent: boolean;
  date: DateString;
  subject: string;
  from?: MailAddressType;
  to?: MailAddressType;
  cc?: MailAddressType;
  bcc?: MailAddressType;
  // The SMTP envelope recipient the mail was delivered to. A BCC delivery
  // names no account in to/cc/bcc, so without this the client cannot tell
  // which account a unified-list row belongs to and falls back to the parked
  // account. Absent on rows from older caches.
  envelopeTo?: MailAddressType;
  insight?: Insight;
  highlight?: {
    subject?: string[];
    text?: string[];
  };
  // One-line body preview for list rows (design doc §5), quote-stripped.
  // Absent when the body has no unquoted content to show.
  snippet?: string;
  // Set on search results only: search spans the spam folder, so a spam
  // match is labelled in the result list rather than passing as inbox mail.
  spam?: boolean;
  // Threading ids, for grouping a folder's rows into conversations.
  // `references` may be trimmed to its root and last entries.
  messageId?: string;
  inReplyTo?: string;
  references?: string[];
}

export class MailHeaderData
  extends Model<MailHeaderData>
  implements MailHeaderDataType
{
  declare id: string;
  declare subject: string;
  declare date: DateString;
  declare read: boolean;
  declare saved: boolean;
  declare sent: boolean;
  declare from?: MailAddressType;
  declare to?: MailAddressType;
  declare cc?: MailAddressType;
  declare bcc?: MailAddressType;
  declare envelopeTo?: MailAddressType;
  declare insight?: Insight;
  declare highlight?: {
    subject?: string[];
    text?: string[];
  };
  declare snippet?: string;
  declare spam?: boolean;
  declare messageId?: string;
  declare inReplyTo?: string;
  declare references?: string[];

  constructor(data?: Partial<MailHeaderData>) {
    super(data);
    if (!data?.id) this.id = getRandomId();
    if (!data?.subject) this.subject = "";
    if (!data?.date) this.date = new Date().toISOString();
    if (!data?.read) this.read = false;
    if (!data?.saved) this.saved = false;
    if (!data?.sent) this.sent = false;
  }
}

export interface MailBodyDataType {
  id: string;
  html: string;
  attachments?: AttachmentType[];
  messageId: string;
  insight?: Insight;
}

export class MailBodyData
  extends Model<MailBodyData>
  implements MailBodyDataType
{
  declare id: string;
  declare html: string;
  declare attachments?: AttachmentType[];
  declare messageId: string;
  declare insight?: Insight;

  constructor(data?: Partial<MailBodyData>) {
    super(data);
    if (!data?.id) this.id = getRandomId();
    if (!data?.html) this.html = "";
    if (!data?.messageId) this.messageId = getRandomId();
  }
}

/**
 * Data structure used when composing a reply or forward email.
 * Contains the original email data needed to populate the composer.
 */
export interface ReplyData {
  id?: string;
  messageId?: string;
  date?: string;
  subject?: string;
  mode?: "reply" | "forward";
  from?: MailAddressType;
  to?: { address: string };
  cc?: MailAddressType;
  bcc?: MailAddressType;
  html?: string;
  insight?: Insight;
}

export interface MailDataToSendType {
  /** The local part of the address the mail is sent from. */
  sender: string;
  /**
   * The domain of that address: one the sender owns. Omitted, the sender's
   * default domain.
   */
  senderDomain?: string;
  senderFullName: string;
  to: string;
  cc?: string;
  bcc?: string;
  subject: string;
  html: string;
  inReplyTo?: string;
  /** Message-IDs of the conversation, oldest first, for `References`. */
  references?: string[];
}

export class MailDataToSend
  extends Model<MailDataToSend>
  implements MailDataToSendType
{
  declare sender: string;
  declare senderDomain?: string;
  declare senderFullName: string;
  declare to: string;
  declare cc?: string;
  declare bcc?: string;
  declare subject: string;
  declare html: string;
  declare inReplyTo?: string;
  declare references?: string[];

  constructor(data?: Partial<MailDataToSend>) {
    super(data);
    if (!data?.sender) this.sender = "";
    if (!data?.senderFullName) this.senderFullName = "";
    if (!data?.to) this.to = "";
    if (!data?.subject) this.subject = "No Subject";
    if (!data?.html) this.html = "";
  }
}
