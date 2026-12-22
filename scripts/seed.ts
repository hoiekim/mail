/**
 * Idempotent mock-data seeder for automated UI and API testing.
 *
 * Requires `DATABASE_URL` pointing at a migrated `hoie-database` instance
 * (`mail-server migrate` or a booted `mail-server`). Uses `EMAIL_DOMAIN`
 * (defaults to `inbox.app`) for generated addresses and owned domains.
 *
 * Usage:
 *   DATABASE_URL=database://mail:pass@localhost:5454 bun run seed
 */
import crypto from "crypto";
import {
  Client,
  Insert,
  KeyRange,
  Query,
  Timestamp,
  Uuid,
  configFromUrl,
  json,
  now,
  type Arg,
} from "@hoie/database-client";

const REPLY_MARKERS = /^\s*((re|fwd?|aw|wg|sv|vs|antw|tr|rv)\s*(\[\d+\])?\s*[:：]\s*)+/i;

export const threadSubjectKey = (subject: string): string => {
  const normalized = subject.replace(REPLY_MARKERS, "").split(/\s+/).filter(Boolean).join(" ").toLowerCase();
  return crypto.createHash("md5").update(normalized).digest("hex");
};

const hashPassword = (password: string): Promise<string> =>
  Bun.password.hash(new TextEncoder().encode(password).subarray(0, 72), {
    algorithm: "bcrypt",
    cost: 4,
  });

const ensureUser = async (
  client: Client,
  username: string,
  password: string,
  email: string,
  ownedDomains: string[]
): Promise<Uuid> => {
  const existing = await client.queryOpt(
    Query.table("users").index("users_username_key", KeyRange.eq([username]))
  );
  let userId: Uuid;
  if (existing) {
    userId = existing.get("user_id") as Uuid;
  } else {
    const inserted = await client.insert(
      Insert.into("users")
        .columns(["username", "password", "email", "updated"])
        .values([username, await hashPassword(password), email, now()])
        .returning(["user_id"])
    );
    userId = inserted.one().get("user_id") as Uuid;
  }

  for (const name of ownedDomains) {
    await client.insert(
      Insert.into("domains")
        .columns(["name", "user_id"])
        .values([name.toLowerCase(), userId])
        .onConflictDoNothing()
    );
  }
  return userId;
};

interface SeedMail {
  messageId: string;
  subject: string;
  text: string;
  html: string;
  from: { address: string; name?: string }[];
  to: { address: string; name?: string }[];
  cc?: { address: string; name?: string }[];
  minutesAgo: number;
  read?: boolean;
  saved?: boolean;
  sent?: boolean;
  deleted?: boolean;
  draft?: boolean;
  isSpam?: boolean;
  spamScore?: number;
  spamReasons?: string[];
  inReplyTo?: string;
  referenceIds?: string[];
  attachments?: { filename: string; contentType: string; size: number }[];
}

const formatAddresses = (list: { address: string; name?: string }[]): string =>
  list.map((a) => (a.name ? `${a.name} <${a.address}>` : a.address)).join(", ");

const buildSeedMails = (domain: string): SeedMail[] => [
  {
    messageId: "<seed-thread-1@mock.example>",
    subject: "Q1 Release Checklist",
    text: "Hi team, please review the release checklist before Friday.",
    html: "<p>Hi team, please review the release checklist before Friday.</p>",
    from: [{ address: "alex@partner.example", name: "Alex Rivera" }],
    to: [{ address: `admin@${domain}`, name: "Admin" }],
    minutesAgo: 240,
    read: true,
    saved: true,
  },
  {
    messageId: "<seed-thread-2@mock.example>",
    subject: "Re: Q1 Release Checklist",
    text: "Database migrations and smoke tests are green on staging.",
    html: "<p>Database migrations and smoke tests are green on staging.</p>",
    from: [{ address: "sam@partner.example", name: "Samira Patel" }],
    to: [{ address: `admin@${domain}`, name: "Admin" }],
    cc: [{ address: `team@${domain}` }],
    minutesAgo: 180,
    read: true,
    inReplyTo: "<seed-thread-1@mock.example>",
    referenceIds: ["<seed-thread-1@mock.example>"],
  },
  {
    messageId: "<seed-thread-3@mock.example>",
    subject: "Re: Q1 Release Checklist",
    text: "Great, I have signed off on the deployment window for 14:00 UTC.",
    html: "<p>Great, I have signed off on the deployment window for 14:00 UTC.</p>",
    from: [{ address: "alex@partner.example", name: "Alex Rivera" }],
    to: [{ address: `admin@${domain}`, name: "Admin" }],
    minutesAgo: 45,
    read: false,
    inReplyTo: "<seed-thread-2@mock.example>",
    referenceIds: ["<seed-thread-1@mock.example>", "<seed-thread-2@mock.example>"],
  },
  {
    messageId: "<seed-billing-1@mock.example>",
    subject: "Monthly Cloud Invoice #2026-12",
    text: "Your monthly cloud infrastructure invoice ($48.00) is ready.",
    html: "<p>Your monthly cloud infrastructure invoice (<strong>$48.00</strong>) is ready.</p>",
    from: [{ address: "invoices@cloud.example", name: "Cloud Billing" }],
    to: [{ address: `billing@${domain}` }],
    minutesAgo: 120,
    read: false,
  },
  {
    messageId: "<seed-support-1@mock.example>",
    subject: "API Webhook Delivery Notice",
    text: "All webhook endpoints responded with 200 OK over the past 24 hours.",
    html: "<p>All webhook endpoints responded with <code>200 OK</code> over the past 24 hours.</p>",
    from: [{ address: "alerts@status.example", name: "Status Monitor" }],
    to: [{ address: `support@${domain}` }],
    minutesAgo: 90,
    read: false,
    saved: true,
  },
  {
    messageId: "<seed-sent-1@mock.example>",
    subject: "Re: Welcome to the workspace",
    text: "Thanks for setting up the account — everything looks good on my end.",
    html: "<p>Thanks for setting up the account — everything looks good on my end.</p>",
    from: [{ address: `admin@${domain}`, name: "Admin" }],
    to: [{ address: "alex@partner.example", name: "Alex Rivera" }],
    minutesAgo: 60,
    read: true,
    sent: true,
  },
  {
    messageId: "<seed-draft-1@mock.example>",
    subject: "Draft: Quarterly Architecture Notes",
    text: "Outline for next quarter's storage and indexing improvements.",
    html: "<p>Outline for next quarter's storage and indexing improvements.</p>",
    from: [{ address: `admin@${domain}`, name: "Admin" }],
    to: [{ address: `team@${domain}` }],
    minutesAgo: 30,
    read: true,
    draft: true,
  },
  {
    messageId: "<seed-spam-1@mock.example>",
    subject: "URGENT: Claim your complimentary gift card now",
    text: "Click here to claim your prize before it expires.",
    html: "<p>Click here to claim your prize before it expires.</p>",
    from: [{ address: "promo@untrusted.example", name: "Promo Bot" }],
    to: [{ address: `admin@${domain}` }],
    minutesAgo: 300,
    read: false,
    isSpam: true,
    spamScore: 92,
    spamReasons: ["Suspicious promotional subject", "Untrusted sender domain"],
  },
  {
    messageId: "<seed-trash-1@mock.example>",
    subject: "Old Meeting Invite (Canceled)",
    text: "This calendar event has been canceled.",
    html: "<p>This calendar event has been canceled.</p>",
    from: [{ address: "calendar@partner.example", name: "Calendar" }],
    to: [{ address: `admin@${domain}` }],
    minutesAgo: 600,
    read: true,
    deleted: true,
  },
];

const mailboxesForSeedMail = (mail: SeedMail, domain: string): string[] => {
  const boxes: string[] = [];
  if (mail.saved && !mail.deleted && !mail.isSpam) boxes.push("Starred");
  if (mail.deleted) boxes.push("Trash");
  if (mail.sent) {
    boxes.push("Sent Messages/accounts/admin");
  } else if (!mail.draft && !mail.isSpam && !mail.deleted) {
    for (const rcpt of mail.to) {
      const [local, host] = rcpt.address.toLowerCase().split("@");
      if (local && host === domain) boxes.push(`INBOX/accounts/${local}`);
    }
  }
  return boxes;
};

export const seedMail = async (databaseUrl: string, rawDomain: string): Promise<{ created: number }> => {
  const domain = rawDomain.trim().toLowerCase();
  const client = await Client.connect(configFromUrl(databaseUrl));
  try {
    const adminPassword = process.env.ADMIN_PASSWORD || "inbox";
    const adminId = await ensureUser(client, "admin", adminPassword, `admin@${domain}`, [
      domain,
      `admin.${domain}`,
    ]);
    await ensureUser(client, "alice", "alice", `alice@${domain}`, [`alice.${domain}`]);

    const existing = await client.query(
      Query.table("mails").index("mails_user_message_unique", KeyRange.eq([adminId]))
    );
    const seenIds = new Set(existing.rows.map((r) => r.get("message_id") as string));
    let nextUid = existing.rows.reduce((max, r) => Math.max(max, Number(r.get("uid_domain") ?? 0)), 0);

    const existingBoxRows = await client.query(
      Query.table("mail_mailbox_uid").index("mail_mailbox_uid_user_id_mailbox_uid_key", KeyRange.eq([adminId]))
    );
    const boxMaxUid = new Map<string, number>();
    for (const row of existingBoxRows.rows) {
      const box = row.get("mailbox") as string;
      const uid = Number(row.get("uid") ?? 0);
      boxMaxUid.set(box, Math.max(boxMaxUid.get(box) ?? 0, uid));
    }

    const nowMs = Date.now();
    let created = 0;

    for (const mail of buildSeedMails(domain)) {
      if (seenIds.has(mail.messageId)) continue;
      nextUid += 1;
      const date = Timestamp.fromDate(new Date(nowMs - mail.minutesAgo * 60_000));
      const columns = [
        "user_id",
        "message_id",
        "subject",
        "date",
        "html",
        "text",
        "from_address",
        "from_text",
        "to_address",
        "to_text",
        "envelope_from",
        "envelope_to",
        "read",
        "saved",
        "sent",
        "deleted",
        "draft",
        "is_spam",
        "spam_score",
        "uid_domain",
        "updated",
        "thread_subject_key",
      ];
      const values: Arg[] = [
        adminId,
        mail.messageId,
        mail.subject,
        date,
        mail.html,
        mail.text,
        json(mail.from),
        formatAddresses(mail.from),
        json(mail.to),
        formatAddresses(mail.to),
        json([{ address: mail.from[0]!.address }]),
        json(mail.to.map((a) => ({ address: a.address }))),
        mail.read ?? false,
        mail.saved ?? false,
        mail.sent ?? false,
        mail.deleted ?? false,
        mail.draft ?? false,
        mail.isSpam ?? false,
        mail.spamScore ?? 0,
        nextUid,
        now(),
        threadSubjectKey(mail.subject),
      ];
      if (mail.cc) {
        columns.push("cc_address", "cc_text");
        values.push(json(mail.cc), formatAddresses(mail.cc));
      }
      if (mail.spamReasons) {
        columns.push("spam_reasons");
        values.push(json(mail.spamReasons));
      }
      if (mail.inReplyTo) {
        columns.push("in_reply_to");
        values.push(mail.inReplyTo);
      }
      if (mail.referenceIds) {
        columns.push("reference_ids");
        values.push(json(mail.referenceIds));
      }
      if (mail.attachments) {
        columns.push("attachments");
        values.push(json(mail.attachments));
      }

      const inserted = await client.insert(
        Insert.into("mails").columns(columns).values(values).onConflictDoNothing().returning(["mail_id"])
      );
      if (inserted.affected > 0) {
        created += inserted.affected;
        const mailId = inserted.one().get("mail_id") as Uuid;
        for (const mailbox of mailboxesForSeedMail(mail, domain)) {
          const boxUid = (boxMaxUid.get(mailbox) ?? 0) + 1;
          boxMaxUid.set(mailbox, boxUid);
          await client.insert(
            Insert.into("mail_mailbox_uid")
              .columns(["user_id", "mailbox", "mail_id", "uid"])
              .values([adminId, mailbox, mailId, boxUid])
              .onConflictDoNothing()
          );
        }
      }
    }

    return { created };
  } finally {
    await client.close();
  }
};

if (import.meta.main) {
  const databaseUrl = process.env.DATABASE_URL;
  if (!databaseUrl) {
    console.error("ERROR: DATABASE_URL is required (e.g. database://mail:pass@localhost:5454)");
    process.exit(2);
  }
  const domain = (process.env.EMAIL_DOMAIN || "inbox.app").trim().toLowerCase();
  const { created } = await seedMail(databaseUrl, domain);
  console.log(`Seeded mail mock data for @${domain} (${created} new messages inserted).`);
}
