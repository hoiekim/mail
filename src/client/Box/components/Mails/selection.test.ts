import { describe, it, expect } from "bun:test";
import { Category } from "client";
import { MailHeaderData } from "client/common";
import type { Conversation } from "./conversations";
import {
  bulkState,
  deletedMessage,
  rowKey,
  selectRange,
  selectedRows,
  selectionLabel,
  toggleKey
} from "./selection";

const mail = (id: string, fields: Partial<MailHeaderData> = {}) =>
  new MailHeaderData({ id, read: true, ...fields });

const row = (
  mails: MailHeaderData[],
  fields: Partial<Conversation> = {}
): Conversation => ({
  latest: mails[0],
  mails,
  unread: mails.some((m) => !m.read),
  saved: mails.some((m) => m.saved),
  ...fields
});

describe("toggleKey", () => {
  it("adds a key that isn't picked and drops one that is", () => {
    const picked = new Set(["a"]);
    expect([...toggleKey(picked, "b")].sort()).toEqual(["a", "b"]);
    expect([...toggleKey(picked, "a")]).toEqual([]);
  });

  it("leaves the set it was given alone", () => {
    const picked = new Set(["a"]);
    toggleKey(picked, "b");
    expect([...picked]).toEqual(["a"]);
  });
});

describe("selectRange", () => {
  const keys = ["a", "b", "c", "d", "e"];

  it("picks every row from the anchor to the clicked one", () => {
    expect([...selectRange(new Set(["b"]), keys, 1, 3, true)].sort()).toEqual([
      "b",
      "c",
      "d"
    ]);
  });

  it("runs upward as well as downward", () => {
    expect([...selectRange(new Set(), keys, 4, 2, true)].sort()).toEqual([
      "c",
      "d",
      "e"
    ]);
  });

  it("drops the run when the clicked row is being dropped", () => {
    const picked = new Set(keys);
    expect([...selectRange(picked, keys, 0, 2, false)].sort()).toEqual([
      "d",
      "e"
    ]);
  });

  it("keeps picks outside the run", () => {
    expect([...selectRange(new Set(["a"]), keys, 3, 4, true)].sort()).toEqual([
      "a",
      "d",
      "e"
    ]);
  });
});

describe("selectedRows", () => {
  it("returns the picked rows in list order, ignoring keys no row has", () => {
    const rows = [row([mail("1")]), row([mail("2")]), row([mail("3")])];
    const picked = new Set(["3", "gone", "1"]);
    expect(selectedRows(rows, picked).map(rowKey)).toEqual(["1", "3"]);
  });
});

describe("bulkState", () => {
  it("offers Mark read only when a picked row is unread", () => {
    expect(bulkState([row([mail("1")])], Category.AllMails).anyUnread).toBe(
      false
    );
    expect(
      bulkState(
        [row([mail("1")]), row([mail("2", { read: false })])],
        Category.AllMails
      ).anyUnread
    ).toBe(true);
  });

  it("unsaves only when every picked row is saved", () => {
    const saved = row([mail("1", { saved: true })]);
    const unsaved = row([mail("2")]);
    expect(bulkState([saved], Category.AllMails).allSaved).toBe(true);
    expect(bulkState([saved, unsaved], Category.AllMails).allSaved).toBe(false);
    expect(bulkState([], Category.AllMails).allSaved).toBe(false);
  });

  it("offers spam for received mail but not for sent mail", () => {
    const sent = row([mail("1", { sent: true })]);
    const received = row([mail("2")]);
    expect(bulkState([sent], Category.AllMails).canToggleSpam).toBe(false);
    expect(bulkState([sent, received], Category.AllMails).canToggleSpam).toBe(
      true
    );
    // In the spam view every row can go back.
    expect(bulkState([sent], Category.SpamMails).canToggleSpam).toBe(true);
  });

  it("counts the picked rows", () => {
    expect(
      bulkState([row([mail("1")]), row([mail("2")])], Category.AllMails).count
    ).toBe(2);
  });
});

describe("deletedMessage", () => {
  it("names one mail or one conversation as before", () => {
    expect(deletedMessage([row([mail("1")])], Category.AllMails)).toBe(
      "Mail deleted."
    );
    expect(
      deletedMessage([row([mail("1"), mail("2")])], Category.AllMails)
    ).toBe("Conversation deleted.");
  });

  it("counts conversations in a folder and mails in search", () => {
    const rows = [row([mail("1")]), row([mail("2")])];
    expect(deletedMessage(rows, Category.AllMails)).toBe(
      "2 conversations deleted."
    );
    expect(deletedMessage(rows, Category.Search)).toBe("2 mails deleted.");
  });
});

describe("selectionLabel", () => {
  it("says how many rows are picked, or invites a pick", () => {
    expect(selectionLabel(0)).toBe("Select mail");
    expect(selectionLabel(3)).toBe("3 selected");
  });
});
