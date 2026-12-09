import {
  describe,
  it,
  expect,
  beforeAll,
  afterAll,
  beforeEach,
  afterEach
} from "bun:test";
import path from "path";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { Category, call } from "client";
import { READING_PANE_MIN_WIDTH, hasReadingPane } from "../../readingPane";
import { ACCOUNTS_COLUMN_MIN_WIDTH } from "../Accounts/accountsMenu";

// The reading pane (readingPane.ts): on the widest screens an open mail
// reads beside the list, so the list stays on screen with the open
// conversation's row marked, and picking another row swaps the open mail in
// place instead of stacking history. Mounts the real Mails list under the
// app's two routes.
beforeAll(() => {
  GlobalRegistrator.register();
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});
afterAll(() => GlobalRegistrator.unregister());

const message = (
  id: string,
  day: number,
  fields: Record<string, unknown> = {}
) => ({
  id,
  messageId: `<${id}@x>`,
  subject: `Subject ${id}`,
  date: new Date(`2026-11-0${day}T10:00:00Z`).toISOString(),
  read: true,
  saved: false,
  sent: false,
  from: { value: [{ name: "Alice", address: "alice@x.com" }], text: "Alice" },
  to: { value: [{ name: "Me", address: "maple@example.com" }], text: "Me" },
  snippet: `snippet ${id}`,
  ...fields
});

// Three rows, newest first: a conversation (m3 answers m1), then m2... in
// date order m3, m2, m1 — so the rows are [m3 + m1] and [m2].
const list = [
  message("m3", 3, {
    subject: "Re: Subject m1",
    inReplyTo: "<m1@x>",
    references: ["<m1@x>"]
  }),
  message("m2", 2),
  message("m1", 1)
];

let originalGet: typeof call.get;
let originalPost: typeof call.post;
let originalFetch: typeof fetch;

beforeEach(() => {
  window.localStorage.clear();
  originalGet = call.get;
  originalPost = call.post;
  originalFetch = globalThis.fetch;
  call.post = (async () => ({ status: "success" })) as typeof call.post;
  call.get = (async (url: string) => {
    if (url.startsWith("/api/mails/headers/")) {
      return {
        status: "success",
        body: { next_cursor: null, headers: structuredClone(list) }
      };
    }
    // The open conversation: the mail itself.
    const thread = url.match(/^\/api\/mails\/thread\/(.+)$/)?.[1];
    if (thread) {
      return {
        status: "success",
        body: structuredClone(list.filter((m) => m.id === thread))
      };
    }
    return { status: "success", body: [] };
  }) as typeof call.get;
  globalThis.fetch = (async () =>
    new Response("{}")) as unknown as typeof fetch;
});

afterEach(async () => {
  // A delete a test left pending must not hide rows in the next one.
  (await import("./pendingDeletes")).flushDeletes();
  call.get = originalGet;
  call.post = originalPost;
  globalThis.fetch = originalFetch;
});

type Entry = string | { pathname: string; state?: unknown };

/** Mounts the list on both routes; `withThread` opens the mail beside it, as the app does. */
const mountList = async (entries: Entry[], { withThread = false } = {}) => {
  const { createElement, act, Fragment } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { QueryClientProvider } = await import("react-query");
  const { MemoryRouter, Routes, Route, useLocation, useNavigate, useParams } =
    await import("react-router-dom");
  const { FeedbackProvider } = await import("client/lib/feedback");
  const { Context, IsOnlineProvider, queryClient } = await import("client");
  const Mails = (await import("./index")).default;
  const Thread = (await import("../Thread")).default;

  queryClient.clear();
  const contextValue = {
    viewSize: { width: 1920, height: 1080 },
    domainName: "example.com",
    userInfo: undefined,
    selectedAccount: "maple@example.com",
    setSelectedAccount: () => {},
    selectedCategory: Category.AllMails,
    setSelectedCategory: () => {},
    preSearchAccount: { current: "" },
    preSearchCategory: { current: Category.AllMails },
    enterSearch: () => {},
    exitSearch: () => {},
    setReplyData: () => {},
    setIsWriterOpen: () => {},
    density: "comfortable"
  };

  let location = { pathname: "", state: undefined as unknown };
  let navigate: (delta: number) => void = () => {};
  const Probe = () => {
    const current = useLocation();
    location = { pathname: current.pathname, state: current.state };
    navigate = useNavigate();
    return null;
  };
  // As in the app, the list is mounted on both routes.
  const list = createElement(Mails, { page: 1, loadMoreIfShort: () => {} });
  const OpenMail = () => {
    const { mailId = "" } = useParams();
    return createElement(Thread, { mailId });
  };
  const listAndMail = withThread
    ? createElement(Fragment, null, list, createElement(OpenMail))
    : list;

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
            createElement(
              FeedbackProvider,
              null,
              createElement(
                MemoryRouter,
                { initialEntries: entries, initialIndex: entries.length - 1 },
                createElement(Probe),
                createElement(
                  Routes,
                  null,
                  createElement(Route, { path: "/", element: list }),
                  createElement(Route, {
                    path: "/mail/:mailId",
                    element: listAndMail
                  })
                )
              )
            )
          )
        )
      )
    );
  });

  const waitFor = async <T>(fn: () => T | null | undefined): Promise<T> => {
    for (let i = 0; i < 100; i++) {
      const value = fn();
      if (value) return value;
      await act(async () => {
        await new Promise((r) => setTimeout(r, 10));
      });
    }
    throw new Error("waitFor timed out");
  };
  await waitFor(() => container.querySelector(".mailcard"));

  const rows = () => Array.from(container.querySelectorAll(".mailcard"));
  const openRows = () =>
    rows()
      .map((r, i) => (r.classList.contains("open") ? i : -1))
      .filter((i) => i >= 0);
  const openRow = async (i: number) => {
    await act(async () => {
      (rows()[i].querySelector(".header") as HTMLElement).click();
    });
  };
  const back = async () => {
    await act(async () => navigate(-1));
  };
  const button = (label: string) =>
    Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === label || b.getAttribute("aria-label") === label
    ) as HTMLButtonElement | undefined;
  const click = async (el: Element | undefined | null) => {
    if (!el) throw new Error("nothing to click");
    await act(async () => {
      el.dispatchEvent(
        new MouseEvent("click", { bubbles: true, cancelable: true })
      );
    });
  };
  // Picks row `i` in select mode and runs the bulk bar's `action` on it.
  const actOnRow = async (i: number, action: string) => {
    await click(button("Select"));
    await click(rows()[i].querySelector(".row-select"));
    await click(button(action));
  };
  const pressEscape = async (target: EventTarget = document.body) => {
    await act(async () => {
      target.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Escape",
          bubbles: true,
          cancelable: true
        })
      );
    });
  };

  return {
    container,
    queryClient,
    waitFor,
    rows,
    openRows,
    openRow,
    back,
    button,
    click,
    actOnRow,
    pressEscape,
    isSelecting: () => !!container.querySelector(".row-select"),
    location: () => location,
    teardown: async () => {
      await act(async () => root.unmount());
      container.remove();
    }
  };
};

describe("the list beside an open mail", () => {
  it("marks the open conversation's row, whichever of its mails is open", async () => {
    const mount = await mountList([
      "/",
      { pathname: "/mail/m1", state: { fromList: true } }
    ]);
    try {
      expect(mount.rows().length).toBe(2);
      // m1 is the older message of the first row's conversation.
      expect(mount.openRows()).toEqual([0]);
      const header = mount.rows()[0].querySelector(".header");
      expect(header?.getAttribute("aria-current")).toBe("true");
      expect(
        mount.rows()[1].querySelector(".header")?.getAttribute("aria-current")
      ).toBeNull();
    } finally {
      await mount.teardown();
    }
  });

  it("marks no row with no mail open", async () => {
    const mount = await mountList(["/"]);
    try {
      expect(mount.openRows()).toEqual([]);
    } finally {
      await mount.teardown();
    }
  });

  it("opening a row from the bare list adds a page Back returns from", async () => {
    const mount = await mountList(["/"]);
    try {
      await mount.openRow(1);
      expect(mount.location().pathname).toBe("/mail/m2");
      expect(mount.location().state).toEqual({ fromList: true });
      await mount.back();
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });

  it("picking another row swaps the open mail, so one step closes it", async () => {
    const mount = await mountList([
      "/",
      { pathname: "/mail/m2", state: { fromList: true } }
    ]);
    try {
      await mount.openRow(0);
      expect(mount.location().pathname).toBe("/mail/m3");
      // Still the page the list opened: Close steps back to it.
      expect(mount.location().state).toEqual({ fromList: true });
      expect(mount.openRows()).toEqual([0]);
      await mount.back();
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });
});

describe("the mail open beside the list, as the list changes", () => {
  const opened = [
    "/",
    { pathname: "/mail/m2", state: { fromList: true } }
  ] as Entry[];

  it("Escape leaves select mode and keeps the mail open; the next one closes it", async () => {
    const mount = await mountList(opened, { withThread: true });
    try {
      await mount.waitFor(() => mount.container.querySelector(".thread-back"));
      await mount.click(mount.button("Select"));
      // The Select button is gone, so focus is on the page.
      await mount.pressEscape();
      expect(mount.isSelecting()).toBe(false);
      expect(mount.location().pathname).toBe("/mail/m2");
      await mount.pressEscape();
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });

  it("Escape on a row's checkbox leaves select mode, not the open mail", async () => {
    const mount = await mountList(opened, { withThread: true });
    try {
      await mount.click(mount.button("Select"));
      await mount.pressEscape(mount.rows()[0].querySelector(".row-select")!);
      expect(mount.isSelecting()).toBe(false);
      expect(mount.location().pathname).toBe("/mail/m2");
    } finally {
      await mount.teardown();
    }
  });

  it("deleting the open mail's row closes it", async () => {
    const mount = await mountList(opened);
    try {
      await mount.actOnRow(1, "Delete");
      expect(mount.rows().length).toBe(1);
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });

  it("moving the open mail's row to spam closes it", async () => {
    const mount = await mountList(opened);
    try {
      await mount.actOnRow(1, "Spam");
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });

  it("closes it when the removed row holds the open mail as an older message", async () => {
    const mount = await mountList([
      "/",
      { pathname: "/mail/m1", state: { fromList: true } }
    ]);
    try {
      await mount.actOnRow(0, "Delete");
      expect(mount.location().pathname).toBe("/");
    } finally {
      await mount.teardown();
    }
  });

  it("leaves it open when another row is deleted", async () => {
    const mount = await mountList(opened);
    try {
      await mount.actOnRow(0, "Delete");
      expect(mount.location().pathname).toBe("/mail/m2");
      expect(mount.openRows()).toEqual([0]);
    } finally {
      await mount.teardown();
    }
  });

  it("starring its row stars it in the open conversation too", async () => {
    const mount = await mountList(opened, { withThread: true });
    try {
      const { threadQueryUrl } = await import("../Thread/threadState");
      const thread = () =>
        mount.queryClient.getQueryData<{ id: string; saved: boolean }[]>(
          threadQueryUrl("m2")
        );
      await mount.waitFor(() => thread()?.length);
      expect(thread()?.[0].saved).toBe(false);
      await mount.actOnRow(1, "Save");
      expect(thread()?.[0].saved).toBe(true);
    } finally {
      await mount.teardown();
    }
  });
});

describe("hasReadingPane", () => {
  it("starts above the accounts column's breakpoint", () => {
    expect(READING_PANE_MIN_WIDTH).toBeGreaterThan(ACCOUNTS_COLUMN_MIN_WIDTH);
    expect(hasReadingPane(READING_PANE_MIN_WIDTH - 1)).toBe(false);
    expect(hasReadingPane(READING_PANE_MIN_WIDTH)).toBe(true);
    expect(hasReadingPane(2560)).toBe(true);
  });

  it("leaves the list and the pane their minimum widths at the breakpoint", async () => {
    // happy-dom has no layout engine, so the split is pinned in the
    // stylesheet: the rail and the column, then the list and the mail in
    // a 2 : 3 split of the rest, the header over both.
    const scss = await Bun.file(
      path.join(import.meta.dir, "../../index.scss")
    ).text();
    const block = scss.match(
      /&\.accounts-column\.reading-beside\s*\{([\s\S]*?)\n  \}/
    )?.[1];
    expect(block).toBeDefined();
    expect(block).toContain(
      "grid-template-columns: 80px 320px minmax(400px, 2fr) minmax(0, 3fr);"
    );
    expect(block).toMatch(/> #title_bar\s*\{\s*grid-column: 3 \/ -1;/);
    expect(block).toMatch(/> \.center-col\.thread-col\s*\{\s*grid-column: 4;/);
    const rest = READING_PANE_MIN_WIDTH - 80 - 320;
    expect((rest * 2) / 5).toBeGreaterThanOrEqual(400);
    expect((rest * 3) / 5).toBeGreaterThanOrEqual(640);
  });
});
