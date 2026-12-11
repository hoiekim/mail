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
  insertMail,
  rfc822,
  SERVER_BINARY,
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
  });
});

describe("mail sent to oneself before sends filed it", () => {
  // A server of its own: the test takes `uid_inbox` away, which would unfile
  // the mail the other tests sent, and counts what the command files. The
  // helpers above read `server`, so it stands in for the shared one here.
  let shared: TestServer;
  beforeAll(async () => {
    shared = server;
    server = await startImapServer();
  }, 90_000);
  afterAll(async () => {
    await server?.stop();
    server = shared;
  });

  /** `mail-server file-sent-to-self` against `server`'s database. */
  const fileSentToSelf = async () => {
    const child = Bun.spawn([SERVER_BINARY, "file-sent-to-self"], {
      env: { ...server.env, LOG_LEVEL: "error" },
      stdout: "pipe",
      stderr: "pipe",
    });
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    return { exitCode, stdout, stderr };
  };

  test("is filed into INBOX and its account box by `mail-server file-sent-to-self`, once", async () => {
    const box = await account();
    await deliver(server, { to: box.hello, subject: "From outside" });
    await server.kill();
    // An older deployment: no `uid_inbox`, nor the indexes on it, and a mail
    // sent to oneself stored as Sent alone.
    await server.db.client.dropIndex("mails", "mails_user_inbox_uid");
    await server.db.client.dropIndex("mails", "mails_user_inbox_modseq");
    await server.db.client.dropColumn("mails", "uid_inbox");
    const old = await insertMail(server, box.user.id, {
      message_id: `<<old-note@${server.domain}>@${box.domain}>`,
      subject: "Old note",
      from: [addr(box.me)],
      to: [addr(box.hello)],
      envelope_from: [{ address: box.me }],
      sent: true,
      read: true,
      uid_domain: 1,
    });
    await server.db.insert("mail_mailbox_uid", {
      user_id: box.user.id,
      mailbox: "Sent Messages/accounts/me",
      mail_id: old.mail_id,
      uid: 1,
    });
    // Upgrading adds the column and leaves the old mail in Sent alone.
    await server.restart();
    const before = await session(box);
    expect(await listing(before, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())"]);
    before.close();
    expect(await fileSentToSelf()).toEqual({
      exitCode: 0,
      stdout: "filed 1 mail(s) sent to oneself into INBOX\n",
      stderr: "",
    });
    const [row] = await server.db.pick("mails", ["uid_inbox"], { mail_id: old.mail_id });
    expect(row).toEqual({ uid_inbox: 2 });
    const imap = await session(box);
    expect(await listing(imap, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())", "* 2 FETCH (UID 2 FLAGS (\\Seen))"]);
    expect(await listing(imap, "INBOX/accounts/hello")).toEqual([
      "* 1 FETCH (UID 1 FLAGS ())",
      "* 2 FETCH (UID 2 FLAGS (\\Seen))",
    ]);
    expect(await listing(imap, "Sent Messages")).toEqual(["* 1 FETCH (UID 1 FLAGS (\\Seen))"]);
    imap.close();
    // A second run files nothing again.
    expect(await fileSentToSelf()).toEqual({
      exitCode: 0,
      stdout: "filed 0 mail(s) sent to oneself into INBOX\n",
      stderr: "",
    });
    const again = await session(box);
    expect(await listing(again, "INBOX")).toEqual(["* 1 FETCH (UID 1 FLAGS ())", "* 2 FETCH (UID 2 FLAGS (\\Seen))"]);
    expect(await untagged(again, "STATUS INBOX (UIDNEXT)")).toEqual(['* STATUS "INBOX" (UIDNEXT 3)']);
    again.close();
  }, 60_000);
});
