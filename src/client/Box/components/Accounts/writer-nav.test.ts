import {
  describe,
  it,
  expect,
  beforeAll,
  afterAll,
  beforeEach,
  afterEach
} from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { Account } from "client/common";
import { Category, call } from "client";
import path from "path";

// Navigating while the writer is open used to leave the writer covering the
// screen — the taps reached the rail and the list underneath switched, but
// nothing closed the writer (design doc §4; the fix is in `onClickCategory`).
// These tests mount the real Accounts component (same harness as
// `accounts-logout.test.ts`) and drive the rail.
beforeAll(() => {
  GlobalRegistrator.register();
  // React 18 only lets `act` flush work when this flag is set.
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});
afterAll(() => GlobalRegistrator.unregister());

const accountsPayload = {
  received: [
    new Account({
      key: "maple@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 5,
      unread_doc_count: 3,
      saved_doc_count: 1
    }),
    new Account({
      key: "fern@example.com",
      updated: new Date("2026-01-02"),
      doc_count: 2,
      unread_doc_count: 1,
      saved_doc_count: 0
    })
  ],
  sent: [
    new Account({
      key: "sent@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 4,
      unread_doc_count: 2,
      saved_doc_count: 0
    })
  ],
  spam: [
    new Account({
      key: "spam@example.com",
      updated: new Date("2026-01-01"),
      doc_count: 3,
      unread_doc_count: 2,
      saved_doc_count: 0
    })
  ],
  // One of maple's unread mails also names fern: 3 + 1 address rows, 3 mails.
  unread_mail_count: 3
};

let originalGet: typeof call.get;

beforeEach(() => {
  window.localStorage.clear();
  originalGet = call.get;
  // The search side-tab is fed by /api/mails/search-accounts/<term>, which
  // answers an Account array — not the accounts-payload object the main
  // accounts query answers. Route the mock by URL so a Search mount lists
  // the found account.
  call.get = (async (url: string) => ({
    status: "success",
    body: url.includes("/api/mails/search-accounts/")
      ? accountsPayload.received
      : accountsPayload
  })) as typeof call.get;
});

afterEach(() => {
  call.get = originalGet;
});

type MountOptions = {
  width?: number;
  writerOpen?: boolean;
  settingsOpen?: boolean;
  accountsOpen?: boolean;
  category?: Category;
  selectedAccount?: string;
  allAccounts?: boolean;
  newMailsTotal?: number;
};

const mountAccounts = async (options: MountOptions = {}) => {
  const {
    width = 1920,
    writerOpen = false,
    settingsOpen = false,
    accountsOpen = true,
    category = Category.AllMails,
    selectedAccount = "",
    allAccounts = false,
    newMailsTotal = 0
  } = options;

  const { createElement, act } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { QueryClient, QueryClientProvider } = await import("react-query");
  const { Context, IsOnlineProvider } = await import("client");
  const Accounts = (await import("./index")).default;

  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } }
  });

  // The setters are recorded, not stubbed away: the fix under test is
  // exactly which setters `onClickCategory` calls.
  const writerOpenCalls: boolean[] = [];
  const settingsOpenCalls: boolean[] = [];
  const accountsOpenCalls: boolean[] = [];
  const categoryCalls: Category[] = [];
  const selectedAccountCalls: string[] = [];
  const allAccountsCalls: boolean[] = [];
  const enterSearchCalls: number[] = [];
  const newMailsTotalCalls: number[] = [];

  // Minimum context `Accounts` reads.
  const contextValue = {
    viewSize: { width, height: 1080 },
    domainName: "example.com",
    userInfo: undefined,
    setUserInfo: () => {},
    isAccountsOpen: accountsOpen,
    setIsAccountsOpen: (value: boolean) => {
      accountsOpenCalls.push(value);
    },
    isWriterOpen: writerOpen,
    setIsWriterOpen: (value: boolean) => {
      writerOpenCalls.push(value);
    },
    isSettingsOpen: settingsOpen,
    setIsSettingsOpen: (value: boolean) => {
      settingsOpenCalls.push(value);
    },
    replyData: {},
    setReplyData: () => {},
    selectedAccount: selectedAccount,
    setSelectedAccount: (value: string) => {
      selectedAccountCalls.push(value);
    },
    selectedCategory: category,
    setSelectedCategory: (value: Category) => {
      categoryCalls.push(value);
    },
    isAllAccounts: allAccounts,
    setIsAllAccounts: (value: boolean) => {
      allAccountsCalls.push(value);
    },
    newMailsTotal,
    setNewMailsTotal: (value: number) => {
      newMailsTotalCalls.push(value);
    },
    preSearchAccount: { current: "" },
    preSearchCategory: { current: Category.AllMails },
    enterSearch: () => {
      enterSearchCalls.push(1);
    },
    exitSearch: () => {},
    density: "comfortable",
    setDensity: () => {},
    hasDraft: false,
    setHasDraft: () => {}
  };

  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);

  await act(async () => {
    root.render(
      createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(
          IsOnlineProvider,
          null,
          createElement(
            Context.Provider,
            { value: contextValue as never },
            createElement(Accounts, { setPage: () => {} })
          )
        )
      )
    );
  });

  // The rail renders once the accounts query resolves; poll until it is
  // there (or fail loudly — a missing rail is the finding).
  const waitForRail = async () => {
    for (let i = 0; i < 100; i++) {
      const items = container.querySelectorAll(".categories .rail-item");
      if (items.length > 0) return items;
      await act(async () => {
        await new Promise((r) => setTimeout(r, 10));
      });
    }
    throw new Error("Rail items never rendered");
  };

  const clickRailItem = async (label: string) => {
    const items = await waitForRail();
    const item = Array.from(items).find((el) =>
      el.textContent?.includes(label)
    ) as HTMLElement;
    expect(item).not.toBeUndefined();
    await act(async () => {
      item.click();
    });
    for (let i = 0; i < 5; i++) {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 0));
      });
    }
  };

  // The side-tab account rows render once the search query resolves; poll
  // until the row is there (or fail loudly — a missing row is the finding).
  const clickAccountRow = async (name: string) => {
    for (let i = 0; i < 100; i++) {
      const row = Array.from(
        container.querySelectorAll(".accounts .tag")
      ).find((el) => el.textContent?.includes(name)) as
        | HTMLElement
        | undefined;
      if (row) {
        await act(async () => {
          row.click();
        });
        for (let j = 0; j < 5; j++) {
          await act(async () => {
            await new Promise((r) => setTimeout(r, 0));
          });
        }
        return;
      }
      await act(async () => {
        await new Promise((r) => setTimeout(r, 10));
      });
    }
    throw new Error(`Account row ${name} never rendered`);
  };

  // The unified "All accounts" entry lives in the sticky accounts header,
  // above the filter box — not among the account rows.
  const clickAllAccounts = async () => {
    for (let i = 0; i < 100; i++) {
      const entry = container.querySelector(
        ".accounts_header .tag"
      ) as HTMLElement | null;
      if (entry) {
        await act(async () => {
          entry.click();
        });
        for (let j = 0; j < 5; j++) {
          await act(async () => {
            await new Promise((r) => setTimeout(r, 0));
          });
        }
        return;
      }
      await act(async () => {
        await new Promise((r) => setTimeout(r, 10));
      });
    }
    throw new Error("All accounts entry never rendered");
  };

  return {
    container,
    writerOpenCalls,
    settingsOpenCalls,
    accountsOpenCalls,
    categoryCalls,
    selectedAccountCalls,
    allAccountsCalls,
    enterSearchCalls,
    newMailsTotalCalls,
    waitForRail,
    clickRailItem,
    clickAccountRow,
    clickAllAccounts,
    teardown: async () => {
      await act(async () => root.unmount());
      container.remove();
      queryClient.clear();
    }
  };
};

describe("Writer closes on navigation", () => {
  it("tapping a folder with the writer open closes the writer", async () => {
    const { writerOpenCalls, categoryCalls, clickRailItem, teardown } =
      await mountAccounts({ writerOpen: true });
    try {
      await clickRailItem("Saved");
      expect(categoryCalls).toContain(Category.SavedMails);
      expect(writerOpenCalls).toContain(false);
    } finally {
      await teardown();
    }
  });

  it("tapping a folder with the writer closed does not reopen it", async () => {
    const { writerOpenCalls, clickRailItem, teardown } = await mountAccounts({
      writerOpen: false
    });
    try {
      await clickRailItem("Saved");
      expect(writerOpenCalls).not.toContain(true);
    } finally {
      await teardown();
    }
  });
});

describe("Settings page", () => {
  it("the rail's Settings item opens the page, and tapping it again closes it", async () => {
    const opened = await mountAccounts({ settingsOpen: false });
    try {
      await opened.clickRailItem("Settings");
      expect(opened.settingsOpenCalls).toEqual([true]);
    } finally {
      await opened.teardown();
    }
    const closed = await mountAccounts({ settingsOpen: true });
    try {
      await closed.clickRailItem("Settings");
      expect(closed.settingsOpenCalls).toEqual([false]);
    } finally {
      await closed.teardown();
    }
  });

  const railState = async (settingsOpen: boolean) => {
    const { container, waitForRail, teardown } = await mountAccounts({
      settingsOpen,
      category: Category.AllMails
    });
    try {
      const items = Array.from(await waitForRail());
      const newTab = items.find((el) => el.textContent?.startsWith("All"))!;
      const settings = items.find(
        (el) => el.getAttribute("aria-label") === "Settings"
      )!;
      return {
        clicked: Array.from(
          container.querySelectorAll(".categories .rail-item.clicked")
        ).map((el) => el.textContent),
        selectedTabs: items
          .filter((el) => el.getAttribute("aria-selected") === "true")
          .map((el) => el.textContent),
        newBadge: newTab.querySelector(".numberBall")?.textContent ?? null,
        settingsPressed: settings.getAttribute("aria-pressed")
      };
    } finally {
      await teardown();
    }
  };

  it("marks Settings, not the folder, as current while the page is open", async () => {
    const open = await railState(true);
    expect(open.clicked).toEqual(["Settings"]);
    expect(open.selectedTabs).toEqual([]);
    expect(open.settingsPressed).toBe("true");
    expect(open.newBadge).toBe("3");

    // The current folder keeps its count too: badges never come and go as
    // the reader moves between folders. (textContent is label + badge.)
    const closed = await railState(false);
    expect(closed.clicked).toEqual(["All3"]);
    expect(closed.selectedTabs).toEqual(["All3"]);
    expect(closed.settingsPressed).toBe("false");
    expect(closed.newBadge).toBe("3");
  });

  it("opening it closes the writer", async () => {
    const { writerOpenCalls, settingsOpenCalls, clickRailItem, teardown } =
      await mountAccounts({ writerOpen: true });
    try {
      await clickRailItem("Settings");
      expect(settingsOpenCalls).toEqual([true]);
      expect(writerOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("an account found by search closes the page", async () => {
    const { settingsOpenCalls, clickAccountRow, teardown } =
      await mountAccounts({
        settingsOpen: true,
        category: Category.Search,
        selectedAccount: "maple"
      });
    try {
      await clickAccountRow("maple");
      expect(settingsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("the Folders sheet marks no folder current while the page is open", async () => {
    const { clickRailItem, teardown } = await mountAccounts({
      width: 390,
      accountsOpen: false,
      settingsOpen: true
    });
    try {
      await clickRailItem("Folders");
      expect(document.querySelectorAll(".folders-sheet-row").length).toBe(4);
      expect(
        document.querySelectorAll(".folders-sheet-row[aria-current]").length
      ).toBe(0);
    } finally {
      await teardown();
    }
  });

  it("tapping a folder closes the page", async () => {
    const { settingsOpenCalls, categoryCalls, clickRailItem, teardown } =
      await mountAccounts({ settingsOpen: true });
    try {
      await clickRailItem("Saved");
      expect(categoryCalls).toEqual([Category.SavedMails]);
      expect(settingsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("tapping the selected account closes the page", async () => {
    const { settingsOpenCalls, selectedAccountCalls, clickAccountRow, teardown } =
      await mountAccounts({
        settingsOpen: true,
        selectedAccount: "maple@example.com"
      });
    try {
      await clickAccountRow("maple");
      expect(settingsOpenCalls).toEqual([false]);
      expect(selectedAccountCalls).toEqual([]);
    } finally {
      await teardown();
    }
  });

  it("opening it at 390px closes the accounts overlay that covers the page", async () => {
    const { settingsOpenCalls, accountsOpenCalls, clickRailItem, teardown } =
      await mountAccounts({ width: 390, accountsOpen: true });
    try {
      await clickRailItem("Settings");
      expect(settingsOpenCalls).toEqual([true]);
      expect(accountsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  // The accounts list is a popover menu at every width now, so opening a
  // page under it closes it at 1920px too.
  it("opening it at 1920px closes the accounts menu", async () => {
    const { accountsOpenCalls, clickRailItem, teardown } = await mountAccounts({
      width: 1920,
      accountsOpen: true
    });
    try {
      await clickRailItem("Settings");
      expect(accountsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });
});

// The writer-close on search entry is covered by the real App test in
// `src/client/search-reentry.test.ts` ("entering search closes the writer"),
// not here: this file's `enterSearch` is a stub, so an assertion on it
// would only test the double itself.
describe("Search no longer opens the accounts panel", () => {
  it("tapping Search at 390px does not open the panel", async () => {
    const { accountsOpenCalls, enterSearchCalls, clickRailItem, teardown } =
      await mountAccounts({
        width: 390,
        writerOpen: false,
        accountsOpen: false
      });
    try {
      await clickRailItem("Search");
      // The search box moved to the center column (design doc §9), so the
      // input is reachable without the panel — opening the overlay would
      // cover the box at ≤1050px.
      expect(enterSearchCalls.length).toBe(1);
      expect(accountsOpenCalls).toEqual([]);
    } finally {
      await teardown();
    }
  });

  it("tapping Search at 1920px with the panel closed leaves it closed", async () => {
    const { accountsOpenCalls, enterSearchCalls, clickRailItem, teardown } =
      await mountAccounts({
        width: 1920,
        writerOpen: false,
        accountsOpen: false
      });
    try {
      await clickRailItem("Search");
      expect(enterSearchCalls.length).toBe(1);
      expect(accountsOpenCalls).toEqual([]);
    } finally {
      await teardown();
    }
  });
});

describe("Folder tabs show numeric unread counts", () => {
  const badgeFor = async (label: string, category = Category.SavedMails) => {
    const { container, teardown } = await mountAccounts({ category });
    try {
      const items = await (async () => {
        for (let i = 0; i < 100; i++) {
          const found = container.querySelectorAll(".categories .rail-item");
          if (found.length > 0) return found;
          await new Promise((r) => setTimeout(r, 10));
        }
        throw new Error("Rail items never rendered");
      })();
      const item = Array.from(items).find((el) =>
        el.textContent?.includes(label)
      ) as HTMLElement;
      expect(item).not.toBeUndefined();
      return item.querySelector(".numberBall")?.textContent ?? null;
    } finally {
      await teardown();
    }
  };

  it("All shows the unread mail count, not the per-account sum", async () => {
    expect(await badgeFor("All")).toBe("3");
  });

  it("Sent and Spam show their own unread totals", async () => {
    expect(await badgeFor("Sent")).toBe("2");
    expect(await badgeFor("Spam")).toBe("2");
  });

  it("Saved shows the saved total, selected or not", async () => {
    expect(await badgeFor("Saved", Category.AllMails)).toBe("1");
    // SavedMails is the selected category in badgeFor's default mount.
    expect(await badgeFor("Saved")).toBe("1");
  });

  it("Search shows no badge", async () => {
    expect(await badgeFor("Search")).toBeNull();
  });
});

describe("Writer closes when picking an account", () => {
  // The accounts column is on screen with the writer open, so a pick
  // happens without the header path that closes the writer first.
  it("picking an account in the column with the writer open closes the writer", async () => {
    const { writerOpenCalls, selectedAccountCalls, clickAccountRow, teardown } =
      await mountAccounts({ width: 1920, writerOpen: true, accountsOpen: false });
    try {
      await clickAccountRow("fern");
      expect(writerOpenCalls).toEqual([false]);
      expect(selectedAccountCalls).toContain("fern@example.com");
    } finally {
      await teardown();
    }
  });
});

describe("Writer closes when tapping a found account in Search", () => {
  it("tapping a found account with the writer open closes the writer and jumps to its folder", async () => {
    const {
      writerOpenCalls,
      categoryCalls,
      selectedAccountCalls,
      clickAccountRow,
      teardown
    } = await mountAccounts({
      width: 1920,
      writerOpen: true,
      accountsOpen: true,
      category: Category.Search,
      selectedAccount: "maple"
    });
    try {
      await clickAccountRow("maple");
      expect(writerOpenCalls).toContain(false);
      expect(categoryCalls).toContain(Category.AllMails);
      expect(selectedAccountCalls).toContain("maple@example.com");
    } finally {
      await teardown();
    }
  });
});

describe("Closed writer does not block clicks", () => {
  it("the closed pane is visibility:hidden with an opacity fade, not a slide", async () => {
    // happy-dom has no layout engine, so the hide rules themselves are
    // pinned here in the stylesheet: the closed pane is invisible AND out
    // of the hit-test tree, and the open pane fades in. The sandbox
    // screenshots verify the rendered result at both widths.
    const scss = await Bun.file(
      path.join(import.meta.dir, "../../index.scss")
    ).text();
    expect(scss).toMatch(
      /\.writer-pane\s*\{[^}]*?opacity:\s*0;/s
    );
    expect(scss).toMatch(
      /\.writer-pane\s*\{[^}]*?visibility:\s*hidden;/s
    );
    expect(scss).toMatch(
      /\.writer-pane\s*\{[^}]*?&\.open\s*\{[^}]*?opacity:\s*1;/s
    );
    expect(scss).toMatch(
      /\.writer-pane\s*\{[^}]*?&\.open\s*\{[^}]*?visibility:\s*visible;/s
    );
    // The old hide mechanism was a transform slide — a closed pane
    // translated off-screen still covers the right 600px in the hit-test
    // tree if the transform is ever dropped. No translateX remains.
    expect(scss).not.toContain("translateX");
  });
});

describe("Folder changes and the accounts menu", () => {
  // The folder opens across every account, so there is no account to pick
  // first: the menu stays closed on a phone too.
  it("moving to another folder at 390px leaves it closed", async () => {
    const { accountsOpenCalls, clickRailItem, teardown } = await mountAccounts({
      width: 390,
      accountsOpen: false,
      category: Category.AllMails
    });
    try {
      await clickRailItem("Spam");
      expect(accountsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("moving to another folder at 1920px leaves it closed", async () => {
    const { accountsOpenCalls, clickRailItem, teardown } = await mountAccounts({
      width: 1920,
      accountsOpen: false,
      category: Category.AllMails
    });
    try {
      await clickRailItem("Spam");
      expect(accountsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("picking an account closes the menu at any width", async () => {
    const { accountsOpenCalls, clickAccountRow, teardown } = await mountAccounts({
      width: 1920,
      accountsOpen: true
    });
    try {
      await clickAccountRow("fern");
      expect(accountsOpenCalls).toEqual([false]);
    } finally {
      await teardown();
    }
  });
});

describe("All accounts entry", () => {
  it("renders at the top of the accounts column with the unread total", async () => {
    const { container, teardown } = await mountAccounts({
      newMailsTotal: 4
    });
    try {
      const entry = container.querySelector(
        ".accounts_header .tag"
      ) as HTMLElement | null;
      expect(entry).not.toBeNull();
      expect(entry!.textContent).toContain("All accounts");
      expect(entry!.querySelector(".count-badge")?.textContent).toBe("4");
      // First entry of the sticky header: under the column's title row,
      // above the filter box.
      expect(entry!.previousElementSibling?.className).toBe("accounts_title");
      expect(entry!.nextElementSibling?.className).toBe("filter_box");
    } finally {
      await teardown();
    }
  });

  it("hides the badge when nothing is unread", async () => {
    const { container, teardown } = await mountAccounts({
      newMailsTotal: 0
    });
    try {
      const entry = container.querySelector(
        ".accounts_header .tag"
      ) as HTMLElement | null;
      expect(entry).not.toBeNull();
      expect(entry!.querySelector(".count-badge")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("marks the entry selected while the unified view is open", async () => {
    const { container, teardown } = await mountAccounts({
      allAccounts: true
    });
    try {
      const entry = container.querySelector(
        ".accounts_header .tag"
      ) as HTMLElement | null;
      expect(entry).not.toBeNull();
      expect(entry!.classList.contains("clicked")).toBe(true);
      expect(entry!.getAttribute("aria-current")).toBe("true");
    } finally {
      await teardown();
    }
  });

  it("picking it enters the unified view without touching the selected account", async () => {
    const mounted = await mountAccounts({
      selectedAccount: "maple@example.com"
    });
    try {
      await mounted.clickAllAccounts();
      expect(mounted.allAccountsCalls).toContain(true);
      expect(mounted.categoryCalls).toContain(Category.AllMails);
      // The parked account is untouched: leaving the view restores it.
      expect(mounted.selectedAccountCalls).toEqual([]);
    } finally {
      await mounted.teardown();
    }
  });

  it("picking an account leaves the unified view", async () => {
    const mounted = await mountAccounts({
      allAccounts: true,
      selectedAccount: "maple@example.com"
    });
    try {
      await mounted.clickAccountRow("fern");
      expect(mounted.allAccountsCalls).toContain(false);
    } finally {
      await mounted.teardown();
    }
  });

  it("a folder opens across all accounts, the account parked", async () => {
    const mounted = await mountAccounts({
      selectedAccount: "maple@example.com"
    });
    try {
      await mounted.clickRailItem("Saved");
      expect(mounted.allAccountsCalls).toEqual([true]);
      expect(mounted.categoryCalls).toEqual([Category.SavedMails]);
      expect(mounted.selectedAccountCalls).toEqual([]);
    } finally {
      await mounted.teardown();
    }
  });

  it("switching folders stays in the unified view", async () => {
    const mounted = await mountAccounts({ allAccounts: true });
    try {
      await mounted.clickRailItem("Sent");
      expect(mounted.allAccountsCalls).not.toContain(false);
      expect(mounted.categoryCalls).toEqual([Category.SentMails]);
    } finally {
      await mounted.teardown();
    }
  });

  it("is the selection in any folder, not the parked account", async () => {
    const { container, teardown } = await mountAccounts({
      allAccounts: true,
      category: Category.SavedMails,
      selectedAccount: "maple@example.com"
    });
    try {
      const entry = container.querySelector(
        ".accounts_header .tag"
      ) as HTMLElement | null;
      expect(entry!.getAttribute("aria-current")).toBe("true");
      // The account rows render once the accounts query resolves.
      const { act } = await import("react");
      const mapleRow = () =>
        Array.from(container.querySelectorAll(".tags_container .tag")).find(
          (el) => el.textContent?.includes("maple")
        );
      for (let i = 0; i < 100 && !mapleRow(); i++) {
        await act(async () => {
          await new Promise((r) => setTimeout(r, 10));
        });
      }
      expect(mapleRow()).not.toBeUndefined();
      expect(mapleRow()!.classList.contains("clicked")).toBe(false);
      expect(mapleRow()!.getAttribute("aria-current")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("picking it keeps the current folder", async () => {
    const mounted = await mountAccounts({ category: Category.SpamMails });
    try {
      await mounted.clickAllAccounts();
      expect(mounted.allAccountsCalls).toEqual([true]);
      expect(mounted.categoryCalls).toEqual([Category.SpamMails]);
    } finally {
      await mounted.teardown();
    }
  });

  it("sets newMailsTotal from unread_mail_count instead of summing accounts", async () => {
    const mounted = await mountAccounts();
    try {
      await mounted.waitForRail();
      expect(mounted.newMailsTotalCalls).toEqual([3]);
    } finally {
      await mounted.teardown();
    }
  });
});
