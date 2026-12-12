/**
 * A mail a user sends to one of their own addresses is one row (one row per
 * Message-ID), shown by IMAP in INBOX, in the account box of the address it
 * was sent to and in the Sent views, as the web app shows it in the inbox and
 * in Sent. Each view numbers it by UIDs of its own; its flags are the row's.
 */
import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import {
  ADMIN_PASSWORD,
  addr,
  createUser,
  deliverMail,
  giveDomains,
  giveViewerRole,
  insertMail,
  rfc822,
  type TestServer,
  type TestUser,
} from "../harness";
import { ImapClient, openSession } from "../harness/imap";
import { closeAll, deliver, mailDomain, raws, responseCode, sendOverHttp, startImapServer } from "./support";

let server: TestServer;
let userCount = 0;

interface Account {
  user: TestUser;
  domain: string;
  /** `hello@` the account's domain: the address mail is delivered and sent to. */
  hello: string;
  /** `me@` the account's domain: the address it sends from. */
  me: string;
}

const account = async (): Promise<Account> => {
  const user = await createUser(server, `self${++userCount}`);
  const domain = mailDomain(server, user.username);
  return { user, domain, hello: `hello@${domain}`, me: `me@${domain}` };
};

/** Sends a note from `me@` to `to` (by default the account's own `hello@`). */
const sendNote = (box: Account, subject = "Note to self", to = box.hello) =>
  sendOverHttp(server, box.user, { sender: "me", to, subject, html: "<p>remember</p>" });

/**
 * A fresh account holding one mail delivered to `hello@` (INBOX UID 1), then
 * one it sent from `me@` to its own `hello@`.
 */
const selfSent = async (): Promise<Account> => {
  const box = await account();
  await deliver(server, { to: box.hello, subject: "From outside" });
  await sendNote(box);
  return box;
};

const session = (box: Account, mailbox?: string) => openSession(server, box.user.username, box.user.password, mailbox);

/** The untagged lines of a command, in the order they came. */
const untagged = async (imap: ImapClient, command: string) => (await imap.command(command)).untagged;

const select = async (imap: ImapClient, mailbox: string) => {
  const result = await imap.command(`SELECT "${mailbox}"`);
  expect(result.status).toBe("OK");
  return result;
};

/** How many messages `mailbox` holds: none when it is not there. */
const messages = async (imap: ImapClient, mailbox: string) => {
  const result = await imap.command(`STATUS "${mailbox}" (MESSAGES)`);
  return result.status === "OK" ? Number(/MESSAGES (\d+)/.exec(result.untagged[0]!)![1]) : 0;
};

/** `UID` and `FLAGS` of every message of `mailbox`. */
const listing = async (imap: ImapClient, mailbox: string) => {
  await select(imap, mailbox);
  return untagged(imap, "FETCH 1:* (UID FLAGS)");
};

beforeAll(async () => {
  server = await startImapServer();
}, 90_000);

afterAll(async () => {
  await server?.stop();
});

describe("a mail sent to oneself", () => {
  test("is one row, in INBOX, in the account box it was sent to and in the Sent views, under UIDs of their own", async () => {
    const box = await selfSent();
    expect(await server.db.count("mails", { user_id: box.user.id })).toBe(2);
    const sent = await server.db.one("mails", { user_id: box.user.id, sent: true });
    expect({ subject: sent!.subject, read: sent!.read, uid_domain: sent!.uid_domain, uid_inbox: sent!.uid_inbox }).toEqual({
      subject: "Note to self",
      read: true,
      uid_domain: 1,
      uid_inbox: 2,
    });
    const imap = await session(box);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())", "* 2 FETCH (UID 2 FLAGS (\\Seen))"]);
    expect(await listing(imap, `INBOX/accounts/hello`)).toEqual([
      "* 1 FETCH (UID 1 FLAGS ())",
      "* 2 FETCH (UID 2 FLAGS (\\Seen))",
    ]);
    expect(await listing(imap, "Sent Messages")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await listing(imap, "Sent Messages/accounts/me")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    // The account it was sent from received nothing.
    expect(await messages(imap, "INBOX/accounts/me")).toBe(0);
    imap.close();
  });

  test("is the same message in INBOX and in Sent Messages", async () => {
    const box = await selfSent();
    const imap = await session(box, "INBOX");
    const inInbox = await untagged(imap, "UID FETCH 2 (RFC822.SIZE BODY.PEEK[HEADER.FIELDS (SUBJECT FROM TO)])");
    await select(imap, "Sent Messages");
    const inSent = await untagged(imap, "UID FETCH 1 (RFC822.SIZE BODY.PEEK[HEADER.FIELDS (SUBJECT FROM TO)])");
    expect(inInbox).toHaveLength(1);
    expect(inInbox[0]).toContain("Subject: Note to self");
    expect(inInbox[0]).toContain(`To: ${box.hello}`);
    // Its sequence number and UID are the view's; the rest is the same.
    expect(inSent[0]!.replace(/^\* 1 FETCH \(UID 1 /, "")).toBe(inInbox[0]!.replace(/^\* 2 FETCH \(UID 2 /, ""));
    imap.close();
  });

  test("STATUS counts it in INBOX and the account box, read, with UIDNEXT past it", async () => {
    const box = await selfSent();
    const imap = await session(box);
    expect(await untagged(imap, "STATUS INBOX (MESSAGES UNSEEN UIDNEXT)")).toEqual([
      '* STATUS "INBOX" (MESSAGES 2 UNSEEN 1 UIDNEXT 3)',
    ]);
    expect(await untagged(imap, `STATUS "INBOX/accounts/hello" (MESSAGES UNSEEN UIDNEXT)`)).toEqual([
      '* STATUS "INBOX/accounts/hello" (MESSAGES 2 UNSEEN 1 UIDNEXT 3)',
    ]);
    expect(await untagged(imap, `STATUS "Sent Messages" (MESSAGES UNSEEN UIDNEXT)`)).toEqual([
      '* STATUS "Sent Messages" (MESSAGES 1 UNSEEN 0 UIDNEXT 2)',
    ]);
    const selected = await select(imap, "INBOX");
    expect(selected.untagged).toContain("* 2 EXISTS");
    expect(responseCode(selected, "UIDNEXT")).toBe(3);
    expect(responseCode(selected, "UNSEEN")).toBe(1);
    imap.close();
  });

  test("keeps its UIDs: in a later session, after a later delivery and after a restart", async () => {
    const box = await selfSent();
    const first = await session(box);
    const validity = responseCode(await select(first, "INBOX"), "UIDVALIDITY");
    first.close();
    await deliver(server, { to: box.hello, subject: "Later" });
    await sendNote(box, "Another note");
    const expected = [
      "* 1 FETCH (UID 1 FLAGS ())",
      "* 2 FETCH (UID 2 FLAGS (\\Seen))",
      "* 3 FETCH (UID 3 FLAGS ())",
      "* 4 FETCH (UID 4 FLAGS (\\Seen))",
    ];
    const second = await session(box);
    expect(responseCode(await select(second, "INBOX"), "UIDVALIDITY")).toBe(validity);
    expect(await untagged(second, "FETCH 1:* (UID FLAGS)")).toEqual(expected);
    expect(await listing(second, "Sent Messages")).toEqual([
      "* 1 FETCH (UID 1 FLAGS (\\Seen))",
      "* 2 FETCH (UID 2 FLAGS (\\Seen))",
    ]);
    second.close();
    await server.restart();
    const third = await session(box);
    expect(responseCode(await select(third, "INBOX"), "UIDVALIDITY")).toBe(validity);
    expect(await untagged(third, "FETCH 1:* (UID FLAGS)")).toEqual(expected);
    third.close();
  }, 60_000);

  test("SEARCH finds it in INBOX by its INBOX UID, and in Sent by its Sent UID", async () => {
    const box = await selfSent();
    const imap = await session(box, "INBOX");
    expect(await untagged(imap, 'UID SEARCH SUBJECT "Note to self"')).toEqual(["* SEARCH 2"]);
    expect(await untagged(imap, 'SEARCH SUBJECT "Note to self"')).toEqual(["* SEARCH 2"]);
    expect(await untagged(imap, "UID SEARCH SEEN")).toEqual(["* SEARCH 2"]);
    expect(await untagged(imap, "UID SEARCH UID 2:*")).toEqual(["* SEARCH 2"]);
    expect(await untagged(imap, `UID SEARCH FROM "${box.me}"`)).toEqual(["* SEARCH 2"]);
    await select(imap, "Sent Messages");
    expect(await untagged(imap, 'UID SEARCH SUBJECT "Note to self"')).toEqual(["* SEARCH 1"]);
    imap.close();
  });

  test("its flags are the row's: a STORE through one view shows in the others", async () => {
    const box = await selfSent();
    const inbox = await session(box, "INBOX");
    const sent = await session(box, "Sent Messages");
    expect(await untagged(inbox, "UID STORE 2 +FLAGS (\\Flagged)")).toEqual([
      "* 2 FETCH (UID 2 FLAGS (\\Seen \\Flagged))",
    ]);
    expect(await untagged(sent, "FETCH 1 (UID FLAGS)")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen \\Flagged))"]);
    expect(await untagged(sent, "STORE 1 -FLAGS.SILENT (\\Seen)")).toEqual([]);
    expect(await untagged(inbox, "FETCH 2 (UID FLAGS)")).toEqual(["* 2 FETCH (UID 2 FLAGS (\\Flagged))"]);
    expect(await untagged(inbox, "STATUS INBOX (UNSEEN)")).toEqual(['* STATUS "INBOX" (UNSEEN 2)']);
    const row = await server.db.one("mails", { user_id: box.user.id, sent: true });
    expect({ read: row!.read, saved: row!.saved }).toEqual({ read: false, saved: true });
    // Flagged, so it is starred: Starred shows it once.
    expect(await listing(sent, "Starred")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Flagged))"]);
    closeAll(inbox, sent);
  });

  test("CONDSTORE: a change through either view raises both views' HIGHESTMODSEQ and is found by CHANGEDSINCE", async () => {
    const box = await selfSent();
    const inbox = await session(box, "INBOX");
    const sent = await session(box, "Sent Messages");
    const before = responseCode(await inbox.command("SELECT INBOX (CONDSTORE)"), "HIGHESTMODSEQ")!;
    await sent.command("STORE 1 +FLAGS.SILENT (\\Answered)");
    const [row] = await server.db.pick("mails", ["modseq"], { user_id: box.user.id, sent: true });
    const changed = Number(row!.modseq);
    expect(changed).toBeGreaterThan(before);
    expect(await untagged(inbox, `FETCH 1:* (UID FLAGS) (CHANGEDSINCE ${before})`)).toEqual([
      `* 2 FETCH (UID 2 FLAGS (\\Seen \\Answered) MODSEQ (${changed}))`,
    ]);
    for (const mailbox of ["INBOX", "INBOX/accounts/hello", "Sent Messages", "Sent Messages/accounts/me"]) {
      expect(await untagged(inbox, `STATUS "${mailbox}" (HIGHESTMODSEQ)`)).toEqual([
        `* STATUS "${mailbox}" (HIGHESTMODSEQ ${changed})`,
      ]);
    }
    closeAll(inbox, sent);
  });

  test("IDLE: sessions on INBOX and on the account box see it arrive as it is sent", async () => {
    const box = await account();
    await deliver(server, { to: box.hello, subject: "From outside" });
    const watchers = await Promise.all(["INBOX", "INBOX/accounts/hello"].map((name) => session(box, name)));
    const tags = await Promise.all(watchers.map(async (imap) => (await imap.idle()).tag));
    await sendNote(box);
    for (const imap of watchers) expect(raws(await imap.waitFor(/^\* \d+ EXISTS$/)).at(-1)).toBe("* 2 EXISTS");
    await Promise.all(watchers.map((imap, i) => imap.done(tags[i]!)));
    expect(await untagged(watchers[0]!, "FETCH 2 (UID FLAGS)")).toEqual(["* 2 FETCH (UID 2 FLAGS (\\Seen))"]);
    closeAll(...watchers);
  });

  test("COPY out of INBOX names its INBOX UID as the source", async () => {
    const box = await selfSent();
    const imap = await session(box);
    expect((await imap.command("CREATE folder")).status).toBe("OK");
    const validity = responseCode(await select(imap, "INBOX"), "UIDVALIDITY");
    const copied = await imap.command("UID COPY 2 folder");
    expect(copied.lines).toEqual([`${copied.tag} OK [COPYUID ${validity} 2 1] COPY completed`]);
    // INBOX is as it was.
    expect(await untagged(imap, "FETCH 1:* (UID)")).toEqual(["* 1 FETCH (UID 1)", "* 2 FETCH (UID 2)"]);
    imap.close();
  });

  test("MOVE out of INBOX expunges the row from every view of it, the Sent views too", async () => {
    const box = await selfSent();
    const imap = await session(box, "INBOX");
    const validity = responseCode(await select(imap, "INBOX"), "UIDVALIDITY");
    const moved = await imap.command("UID MOVE 2 Trash");
    expect(moved.lines).toEqual(["* 2 EXPUNGE", `${moved.tag} OK [COPYUID ${validity} 2 1] MOVE completed`]);
    const sent = await server.db.one("mails", { user_id: box.user.id, sent: true });
    expect(sent!.expunged).toBe(true);
    expect(await messages(imap, "Sent Messages")).toBe(0);
    expect(await messages(imap, "Sent Messages/accounts/me")).toBe(0);
    expect(await messages(imap, "INBOX/accounts/hello")).toBe(1);
    expect(await listing(imap, "Trash")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen \\Deleted))"]);
    // As for any mail moved out of INBOX, the moved copy is received mail,
    // so INBOX shows it again under a new UID.
    expect(await listing(imap, "INBOX")).toEqual([
      "* 1 FETCH (UID 1 FLAGS ())",
      "* 2 FETCH (UID 3 FLAGS (\\Seen \\Deleted))",
    ]);
    imap.close();
  });

  test("EXPUNGE in INBOX expunges the row from Sent too", async () => {
    const box = await selfSent();
    const inbox = await session(box, "INBOX");
    const sent = await session(box, "Sent Messages");
    await inbox.command("UID STORE 2 +FLAGS.SILENT (\\Deleted)");
    expect((await inbox.command("EXPUNGE")).untagged).toEqual(["* 2 EXPUNGE"]);
    expect(await messages(inbox, "INBOX")).toBe(1);
    expect(await messages(inbox, "INBOX/accounts/hello")).toBe(1);
    expect(await messages(inbox, "Sent Messages")).toBe(0);
    // The session on Sent hears of it, as of any other session's removal,
    // at its own EXPUNGE.
    expect((await sent.command("EXPUNGE")).untagged).toEqual(["* 1 EXPUNGE"]);
    closeAll(inbox, sent);
  });

  test("a mail sent to someone else is not in INBOX", async () => {
    const box = await account();
    await sendNote(box, "Hello friend", "friend@remote.example");
    const imap = await session(box);
    expect(await untagged(imap, "STATUS INBOX (MESSAGES UIDNEXT)")).toEqual(['* STATUS "INBOX" (MESSAGES 0 UIDNEXT 1)']);
    expect(await listing(imap, "Sent Messages")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    const [row] = await server.db.pick("mails", ["uid_inbox"], { user_id: box.user.id });
    expect(row).toEqual({ uid_inbox: 0 });
    imap.close();
  });

  test("sent to oneself among others, it is filed under the first of one's own addresses", async () => {
    const box = await account();
    await sendOverHttp(server, box.user, {
      sender: "me",
      to: "friend@remote.example",
      cc: `Work@${box.domain}, ${box.hello}`,
      subject: "Copy to self",
      html: "<p>x</p>",
    });
    const imap = await session(box);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await listing(imap, "INBOX/accounts/work")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await messages(imap, "INBOX/accounts/hello")).toBe(0);
    imap.close();
  });

  test("on the served zone itself nothing goes to Mailgun, and the mail is in INBOX all the same", async () => {
    server.mailgun.reset();
    const admin = { username: "admin", password: ADMIN_PASSWORD };
    await sendOverHttp(server, admin, { sender: "me", to: `hello@${server.domain}`, subject: "Zone note", html: "<p>x</p>" });
    expect(server.mailgun.requests).toEqual([]);
    // Nothing else is delivered to admin in this file.
    const imap = await openSession(server, admin.username, admin.password);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await listing(imap, "INBOX/accounts/hello")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await untagged(imap, 'UID SEARCH SUBJECT "Zone note"')).toEqual(["* SEARCH 1"]);
    imap.close();
  });

  test("the copy Mailgun brings back is merged into it, not shown a second time", async () => {
    const box = await account();
    await deliver(server, { to: box.hello, subject: "From outside" });
    const mailgunId = `<returned-${box.user.username}@${server.domain}>`;
    server.mailgun.replyOnce(() => Response.json({ id: mailgunId, message: "Queued. Thank you." }));
    await sendNote(box, "Round trip");
    const result = await deliverMail(server, {
      from: box.me,
      to: [box.hello],
      data: rfc822({ from: box.me, to: box.hello, subject: "Round trip", text: "remember", messageId: mailgunId }),
    });
    expect(result.accepted).toBe(true);
    const rows = await server.db.rows("mails", { user_id: box.user.id }, "sent, mail_id");
    expect(rows.map((row) => [row.message_id, row.sent, row.uid_inbox])).toEqual([
      [expect.stringMatching(/@remote\.example>$/), false, 0],
      [`<${mailgunId}@${box.domain}>`, true, 2],
    ]);
    // The delivery's envelope is merged into the row.
    expect(rows[1]!.envelope_to).toEqual([{ address: box.hello }]);
    const imap = await session(box);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())", "* 2 FETCH (UID 2 FLAGS (\\Seen))"]);
    imap.close();
  });

  test("a delivery naming someone's sent mail is not merged into it unless that mail was sent to themselves", async () => {
    const box = await account();
    const mailgunId = `<outgoing-${box.user.username}@${server.domain}>`;
    server.mailgun.replyOnce(() => Response.json({ id: mailgunId, message: "Queued. Thank you." }));
    await sendNote(box, "To a friend", "friend@remote.example");
    // The friend writes back under the Message-ID they saw, posing as the sender.
    const result = await deliverMail(server, {
      from: "friend@remote.example",
      to: [box.hello],
      data: rfc822({ from: box.me, to: box.hello, subject: "Posing", text: "x", messageId: mailgunId }),
    });
    expect(result.accepted).toBe(true);
    const rows = await server.db.rows("mails", { user_id: box.user.id }, "sent, mail_id");
    expect(rows.map((row) => [row.message_id, row.sent, row.uid_inbox])).toEqual([
      [mailgunId, false, 0],
      [`<${mailgunId}@${box.domain}>`, true, 0],
    ]);
    // Nor is one naming the stored id itself, which the friend can work out:
    // it merges into the sent row and leaves it out of INBOX, so nothing in
    // INBOX can take the Sent record away.
    const stored = await deliverMail(server, {
      from: "friend@remote.example",
      to: [box.hello],
      data: rfc822({ from: "friend@remote.example", to: box.hello, subject: "Stored id", text: "x", messageId: `<${mailgunId}@${box.domain}>` }),
    });
    expect(stored.accepted).toBe(true);
    const [sent] = await server.db.pick("mails", ["sent", "uid_inbox"], { user_id: box.user.id, message_id: `<${mailgunId}@${box.domain}>` });
    expect(sent).toEqual({ sent: true, uid_inbox: 0 });
    const imap = await session(box);
    // INBOX holds the posing mail alone, received as a mail of its own.
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())"]);
    expect(await messages(imap, "INBOX/accounts/hello")).toBe(1);
    expect(await messages(imap, "Sent Messages")).toBe(1);
    imap.close();
  });

  test("sent with only Bcc to one's own address, it is filed under that address", async () => {
    const box = await account();
    await sendOverHttp(server, box.user, {
      sender: "me",
      to: "client@remote.example",
      bcc: box.hello,
      subject: "Bcc to self",
      html: "<p>x</p>",
    });
    const imap = await session(box);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await listing(imap, "INBOX/accounts/hello")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    expect(await listing(imap, "Sent Messages")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    imap.close();
  });

  test("a login scoped to the domain it was sent to, a viewer's included, does not see a mail sent from another domain", async () => {
    // The owner sends from their own domain to someone outside, with Bcc to
    // an address on a second domain of theirs that vera views, and to a
    // partner outside.
    const box = await account();
    const second = `second-${box.user.username}.test`;
    await giveDomains(server, box.user.id, [second]);
    const viewer = await createUser(server, `viewer-${box.user.username}`);
    await giveViewerRole(server, viewer.id, second);
    await sendOverHttp(server, box.user, {
      sender: "me",
      to: "client@remote.example",
      bcc: `hello@${second}, partner@remote2.example`,
      subject: "Quiet copy",
      html: "<p>x</p>",
    });
    // The owner finds it in INBOX, the Bcc list theirs to read.
    const owner = await session(box);
    expect(await listing(owner, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    owner.close();
    // A login scoped to the second domain, the viewer's or the owner's own,
    // reads a sent mail only where its sender is in scope: not this one,
    // whose Bcc list it would otherwise read.
    for (const [username, password] of [
      [`${viewer.username}@${second}`, viewer.password],
      [`${box.user.username}@${second}`, box.user.password],
    ] as const) {
      const scoped = await openSession(server, username, password);
      expect(await messages(scoped, "INBOX")).toBe(0);
      await select(scoped, "INBOX");
      expect(await untagged(scoped, 'UID SEARCH BCC "partner"')).toEqual(["* SEARCH "]);
      scoped.close();
    }
    // A login scoped to the domain it was sent from does not find it in its
    // INBOX either: it was not delivered there.
    const from = await openSession(server, `${box.user.username}@${box.domain}`, box.user.password);
    expect(await messages(from, "INBOX")).toBe(0);
    expect(await messages(from, "Sent Messages")).toBe(1);
    from.close();
  });
});
