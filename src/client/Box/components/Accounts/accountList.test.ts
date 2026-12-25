import { describe, it, expect } from "bun:test";
import { Account } from "client/common";
import { Category } from "client";
import {
  accountBadge,
  accountBadgeCount,
  displayNameFor,
  duplicatedDisplayNames,
  filterAccounts,
  folderBadge,
  folderBadgeCounts,
  SortBy,
  sortAccounts
} from "./accountList";

const makeAccount = (key: string, unread = 0, saved = 0) =>
  new Account({
    key,
    updated: new Date("2026-01-01"),
    doc_count: 1,
    unread_doc_count: unread,
    saved_doc_count: saved
  });

describe("displayNameFor", () => {
  it("takes the local part of the address", () => {
    expect(displayNameFor("annie@x.com")).toBe("annie");
    expect(displayNameFor("maple@shop.example")).toBe("maple");
  });

  it("falls back to Unknown when there is no local part", () => {
    expect(displayNameFor("")).toBe("Unknown");
    expect(displayNameFor("@x.com")).toBe("Unknown");
  });
});

describe("duplicatedDisplayNames", () => {
  it("returns the display names that appear more than once", () => {
    const accounts = [
      makeAccount("annie@x.com"),
      makeAccount("annie@y.com"),
      makeAccount("maple@x.com")
    ];
    expect(duplicatedDisplayNames(accounts)).toEqual(new Set(["annie"]));
  });

  it("returns an empty set when every name is unique", () => {
    const accounts = [makeAccount("annie@x.com"), makeAccount("maple@x.com")];
    expect(duplicatedDisplayNames(accounts)).toEqual(new Set());
  });

  it("treats two Unknowns as duplicates", () => {
    const accounts = [makeAccount(""), makeAccount("@x.com")];
    expect(duplicatedDisplayNames(accounts)).toEqual(new Set(["Unknown"]));
  });
});

describe("filterAccounts", () => {
  const accounts = [
    makeAccount("annie@x.com"),
    makeAccount("Annie@y.com"),
    makeAccount("maple@shop.example")
  ];

  it("matches a case-insensitive substring of the address", () => {
    expect(filterAccounts(accounts, "ANNIE").map((a) => a.key)).toEqual([
      "annie@x.com",
      "Annie@y.com"
    ]);
    expect(filterAccounts(accounts, "shop").map((a) => a.key)).toEqual([
      "maple@shop.example"
    ]);
  });

  it("returns everything for an empty or blank filter", () => {
    expect(filterAccounts(accounts, "")).toEqual(accounts);
    expect(filterAccounts(accounts, "   ")).toEqual(accounts);
  });

  it("returns an empty list when nothing matches", () => {
    expect(filterAccounts(accounts, "zzz")).toEqual([]);
  });

  it("keeps the input order", () => {
    expect(filterAccounts(accounts, "x.com").map((a) => a.key)).toEqual([
      "annie@x.com"
    ]);
  });
});

describe("accountBadgeCount", () => {
  it("reads unread everywhere except Saved", () => {
    const account = makeAccount("me@x.com", 3, 2);
    expect(accountBadgeCount(account, Category.AllMails)).toBe(3);
    expect(accountBadgeCount(account, Category.SentMails)).toBe(3);
    expect(accountBadgeCount(account, Category.SpamMails)).toBe(3);
  });

  it("reads saved for Saved", () => {
    const account = makeAccount("me@x.com", 3, 2);
    expect(accountBadgeCount(account, Category.SavedMails)).toBe(2);
  });
});

describe("folderBadgeCounts", () => {
  it("sums the badge rule over each folder's bucket", () => {
    const data = {
      received: [
        makeAccount("maple@x.com", 2, 1),
        makeAccount("fern@x.com", 1, 0)
      ],
      sent: [makeAccount("maple@x.com", 1, 0)],
      spam: [makeAccount("spam@x.com", 3, 0)]
    };
    expect(folderBadgeCounts(data)).toEqual({
      [Category.AllMails]: 3,
      [Category.SavedMails]: 1,
      [Category.SentMails]: 1,
      [Category.SpamMails]: 3
    });
  });

  it("returns zeros when the payload has not loaded", () => {
    expect(folderBadgeCounts(undefined)).toEqual({
      [Category.AllMails]: 0,
      [Category.SavedMails]: 0,
      [Category.SentMails]: 0,
      [Category.SpamMails]: 0
    });
  });
});

describe("accountBadge", () => {
  const account = new Account({
    key: "a@x.com",
    updated: new Date("2026-01-01"),
    doc_count: 9,
    unread_doc_count: 3,
    saved_doc_count: 2
  });

  it("shows unread in red outside Saved and Search", () => {
    expect(accountBadge(account, Category.AllMails)).toEqual({
      count: 3,
      tone: "unread",
      label: "3 unread"
    });
  });

  it("shows saved in the neutral style for Saved", () => {
    expect(accountBadge(account, Category.SavedMails)).toEqual({
      count: 2,
      tone: "neutral",
      label: "2 saved"
    });
  });

  it("shows the match count in the neutral style for Search", () => {
    expect(accountBadge(account, Category.Search)).toEqual({
      count: 9,
      tone: "neutral",
      label: "9 matching"
    });
  });
});

describe("folderBadge", () => {
  const counts = {
    [Category.AllMails]: 4,
    [Category.SavedMails]: 6,
    [Category.SentMails]: 0,
    [Category.SpamMails]: 2
  };

  it("shows the received unread total on All", () => {
    expect(folderBadge(Category.AllMails, counts)).toEqual({
      count: 4,
      tone: "unread",
      label: "4 unread"
    });
  });

  it("shows saved mail in the neutral style", () => {
    expect(folderBadge(Category.SavedMails, counts).tone).toBe("neutral");
  });

  it("shows spam as unread", () => {
    expect(folderBadge(Category.SpamMails, counts)).toEqual({
      count: 2,
      tone: "unread",
      label: "2 unread"
    });
  });
});

describe("sortAccounts", () => {
  it("sorts by displayed local part rather than full address when sorting by Name", () => {
    const accounts = [
      makeAccount("alpha2@example.com"),
      makeAccount("alpha@example.com"),
      makeAccount("beta@example.com")
    ];
    const sorted = sortAccounts(accounts, SortBy.Name, true, Category.AllMails);
    expect(sorted.map((a) => a.key)).toEqual([
      "alpha@example.com",
      "alpha2@example.com",
      "beta@example.com"
    ]);
  });

  it("handles case-insensitivity and prefix sub-addresses in Name sort", () => {
    const accounts = [
      makeAccount("alice-test@example.com"),
      makeAccount("Bob@example.com"),
      makeAccount("alice@example.com")
    ];
    const sorted = sortAccounts(accounts, SortBy.Name, true, Category.AllMails);
    expect(sorted.map((a) => a.key)).toEqual([
      "alice@example.com",
      "alice-test@example.com",
      "Bob@example.com"
    ]);
  });

  it("breaks ties between identical local parts by the full key", () => {
    const accounts = [
      makeAccount("alice@z.example"),
      makeAccount("alice@a.example")
    ];
    const sorted = sortAccounts(accounts, SortBy.Name, true, Category.AllMails);
    expect(sorted.map((a) => a.key)).toEqual([
      "alice@a.example",
      "alice@z.example"
    ]);
  });

  it("sorts Name descending when sortAscending is false", () => {
    const accounts = [
      makeAccount("alpha@example.com"),
      makeAccount("beta@example.com"),
      makeAccount("alpha2@example.com")
    ];
    const sorted = sortAccounts(accounts, SortBy.Name, false, Category.AllMails);
    expect(sorted.map((a) => a.key)).toEqual([
      "beta@example.com",
      "alpha2@example.com",
      "alpha@example.com"
    ]);
  });

  it("sorts by updated timestamp when sorting by Date", () => {
    const a1 = new Account({
      key: "first@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 1,
      unread_doc_count: 0,
      saved_doc_count: 0
    });
    const a2 = new Account({
      key: "second@example.com",
      updated: new Date("2026-06-01"),
      doc_count: 1,
      unread_doc_count: 0,
      saved_doc_count: 0
    });
    const sortedAsc = sortAccounts([a2, a1], SortBy.Date, true, Category.AllMails);
    expect(sortedAsc.map((a) => a.key)).toEqual([
      "first@example.com",
      "second@example.com"
    ]);

    const sortedDesc = sortAccounts([a1, a2], SortBy.Date, false, Category.AllMails);
    expect(sortedDesc.map((a) => a.key)).toEqual([
      "second@example.com",
      "first@example.com"
    ]);
  });

  it("sorts by doc_count for standard categories and saved_doc_count for SavedMails", () => {
    const a1 = new Account({
      key: "few@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 5,
      unread_doc_count: 0,
      saved_doc_count: 20
    });
    const a2 = new Account({
      key: "many@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 10,
      unread_doc_count: 0,
      saved_doc_count: 2
    });

    const sortedSize = sortAccounts([a2, a1], SortBy.Size, true, Category.AllMails);
    expect(sortedSize.map((a) => a.key)).toEqual([
      "few@example.com",
      "many@example.com"
    ]);

    const sortedSaved = sortAccounts([a1, a2], SortBy.Size, true, Category.SavedMails);
    expect(sortedSaved.map((a) => a.key)).toEqual([
      "many@example.com",
      "few@example.com"
    ]);
  });

  it("does not mutate the original accounts array", () => {
    const accounts = [
      makeAccount("beta@example.com"),
      makeAccount("alpha@example.com")
    ];
    const accountsCopy = [...accounts];
    sortAccounts(accounts, SortBy.Name, true, Category.AllMails);
    expect(accounts).toEqual(accountsCopy);
  });
});
