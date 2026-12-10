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
import { Category, call } from "client";

// Select mode (selection.ts): the list header's Select button puts a checkbox
// on every row, a click picks a row instead of opening it, and the bulk bar
// acts on the picked rows through the same handlers as a row's own menu.
// Mounts the real Mails list.
beforeAll(() => {
  GlobalRegistrator.register();
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});
afterAll(() => GlobalRegistrator.unregister());

const address = (name: string, email: string) => ({ name, address: email });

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
  from: { value: [address("Alice", "alice@x.com")], text: "Alice" },
  to: { value: [address("Me", "maple@example.com")], text: "Me" },
  snippet: `snippet ${id}`,
  ...fields
});

// Four rows, newest first: a two-message conversation (m5 answers m1, and
// m5 is unread), then three single messages, one of them unread.
const list = [
  message("m5", 5, {
    subject: "Re: Subject m1",
    inReplyTo: "<m1@x>",
    references: ["<m1@x>"],
    read: false
  }),
  message("m4", 4),
  message("m3", 3, { read: false }),
  message("m2", 2),
  message("m1", 1)
];

let originalGet: typeof call.get;
let originalPost: typeof call.post;
let originalFetch: typeof fetch;
let deleted: string[];
let posted: { url: string; body: Record<string, unknown> }[];

beforeEach(() => {
  window.localStorage.clear();
  deleted = [];
  posted = [];
  originalGet = call.get;
  originalPost = call.post;
  originalFetch = globalThis.fetch;
  call.post = (async (url: string, body: Record<string, unknown>) => {
    posted.push({ url, body });
    return { status: "success" };
  }) as typeof call.post;
  call.get = (async (url: string) => {
    if (url.startsWith("/api/mails/headers/")) {
      return {
        status: "success",
        body: { next_cursor: null, headers: structuredClone(list) }
      };
    }
    return { status: "success", body: [] };
  }) as typeof call.get;
  globalThis.fetch = (async (url: string) => {
    deleted.push(url);
    return new Response("{}");
  }) as unknown as typeof fetch;
});

afterEach(async () => {
  // A delete a failed test left pending must not hide rows in the next one.
  (await import("./pendingDeletes")).flushDeletes();
  call.get = originalGet;
  call.post = originalPost;
  globalThis.fetch = originalFetch;
});

const mountMails = async (overrides: Record<string, unknown> = {}) => {
  const { createElement, act } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { QueryClientProvider } = await import("react-query");
  const { MemoryRouter } = await import("react-router-dom");
  const { FeedbackProvider } = await import("client/lib/feedback");
  const { Context, IsOnlineProvider, queryClient } = await import("client");
  const Mails = (await import("./index")).default;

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
    density: "comfortable",
    ...overrides
  };

  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  const render = (context: typeof contextValue) =>
    root.render(
      createElement(
        QueryClientProvider,
        { client: queryClient },
        createElement(
          IsOnlineProvider,
          null,
          createElement(
            Context.Provider,
            { value: context as never },
            createElement(
              FeedbackProvider,
              null,
              createElement(
                MemoryRouter,
                null,
                createElement(Mails, { page: 1, loadMoreIfShort: () => {} })
              )
            )
          )
        )
      )
    );
  await act(async () => render(contextValue));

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
  const button = (label: string) =>
    Array.from(container.querySelectorAll("button")).find(
      (b) => b.textContent === label || b.getAttribute("aria-label") === label
    ) as HTMLButtonElement | undefined;
  const click = async (el: Element | undefined | null, shiftKey = false) => {
    if (!el) throw new Error("nothing to click");
    await act(async () => {
      el.dispatchEvent(
        new MouseEvent("click", { bubbles: true, cancelable: true, shiftKey })
      );
    });
  };
  const checkbox = (i: number) => rows()[i].querySelector(".row-select");
  const pickedRows = () =>
    rows()
      .map((r, i) => (r.classList.contains("selected") ? i : -1))
      .filter((i) => i >= 0);
  const label = () =>
    container.querySelector(".bulk-bar .list-header-count")?.textContent;

  return {
    container,
    act,
    waitFor,
    rows,
    button,
    click,
    checkbox,
    pickedRows,
    label,
    startSelecting: () => click(button("Select")),
    switchAccount: (selectedAccount: string) =>
      act(async () => render({ ...contextValue, selectedAccount })),
    switchCategory: async (selectedCategory: Category) => {
      await act(async () => render({ ...contextValue, selectedCategory }));
      await waitFor(() => container.querySelector(".mailcard"));
    },
    queryClient,
    teardown: async () => {
      await act(async () => root.unmount());
      container.remove();
      queryClient.clear();
    }
  };
};

describe("select mode", () => {
  it("puts a checkbox on every row, and a click on a row picks it instead of opening it", async () => {
    const mount = await mountMails();
    try {
      expect(mount.rows().length).toBe(4);
      expect(mount.container.querySelector(".row-select")).toBeNull();

      await mount.startSelecting();
      expect(mount.rows().every((r) => r.querySelector(".row-select"))).toBe(
        true
      );
      // The row's own menu gives way to the bulk bar.
      expect(mount.button("More actions")).toBeUndefined();
      expect(mount.label()).toBe("Select mail");

      await mount.click(mount.rows()[0].querySelector(".header"));
      expect(mount.pickedRows()).toEqual([0]);
      expect(mount.label()).toBe("1 selected");
      // Opening would have marked the unread conversation read.
      expect(posted).toEqual([]);

      await mount.click(mount.rows()[0].querySelector(".header"));
      expect(mount.pickedRows()).toEqual([]);
    } finally {
      await mount.teardown();
    }
  });

  it("picks the run from the last click on a shift-click", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.checkbox(2), true);
      expect(mount.pickedRows()).toEqual([0, 1, 2]);
      expect(mount.label()).toBe("3 selected");

      // A shift-click on a picked row drops the run back to the anchor.
      await mount.click(mount.checkbox(1), true);
      expect(mount.pickedRows()).toEqual([2]);
    } finally {
      await mount.teardown();
    }
  });

  it("picks every row with select all, and none with it again", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      const all = () =>
        mount.container.querySelector(
          ".bulk-bar .row-select"
        ) as HTMLInputElement;
      await mount.click(all());
      expect(mount.pickedRows()).toEqual([0, 1, 2, 3]);
      expect(all().checked).toBe(true);
      await mount.click(all());
      expect(mount.pickedRows()).toEqual([]);
    } finally {
      await mount.teardown();
    }
  });

  it("deletes every message of the picked rows under one Undo window", async () => {
    const { flushDeletes, pendingDeleteCount } =
      await import("./pendingDeletes");
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.checkbox(1));
      await mount.click(mount.button("Delete"));

      expect(mount.rows().length).toBe(2);
      // The conversation's two messages and the single one.
      expect(pendingDeleteCount()).toBe(3);
      expect(document.querySelector(".feedback-toast")?.textContent).toContain(
        "2 conversations deleted."
      );
      // The rows left, and their picks with them.
      expect(mount.label()).toBe("Select mail");

      const undo = await mount.waitFor(() =>
        document.querySelector(".feedback-toast-action")
      );
      await mount.click(undo);
      expect(pendingDeleteCount()).toBe(0);
      expect(mount.rows().length).toBe(4);
      flushDeletes();
      expect(deleted).toEqual([]);
    } finally {
      await mount.teardown();
    }
  });

  it("sends the deletes once the Undo window passes", async () => {
    const { flushDeletes } = await import("./pendingDeletes");
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.checkbox(3));
      await mount.click(mount.button("Delete"));
      flushDeletes();
      expect(deleted.sort()).toEqual([
        "/api/mails/m1",
        "/api/mails/m2",
        "/api/mails/m5"
      ]);
    } finally {
      await mount.teardown();
    }
  });

  it("marks every unread message of the picked rows read", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      // Nothing unread picked: nothing to mark.
      await mount.click(mount.checkbox(1));
      expect(mount.button("Mark read")?.disabled).toBe(true);

      await mount.click(mount.checkbox(0));
      await mount.click(mount.checkbox(2));
      await mount.click(mount.button("Mark read"));
      expect(
        posted
          .filter(({ body }) => body.read === true)
          .map(({ body }) => body.mail_id)
          .sort()
      ).toEqual(["m3", "m5"]);
      // Marking leaves the rows, and the picks, where they were.
      expect(mount.pickedRows()).toEqual([0, 1, 2]);
    } finally {
      await mount.teardown();
    }
  });

  it("saves each picked row's newest message", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.checkbox(3));
      await mount.click(mount.button("Save"));
      expect(
        posted
          .filter(({ body }) => "save" in body)
          .map(({ body }) => [body.mail_id, body.save])
          .sort()
      ).toEqual([
        ["m2", true],
        ["m5", true]
      ]);
    } finally {
      await mount.teardown();
    }
  });

  it("moves the picked rows to spam", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(1));
      await mount.click(mount.checkbox(2));
      await mount.click(mount.button("Spam"));
      expect(
        posted
          .filter(({ url }) => url === "/api/mails/spam/mark")
          .map(({ body }) => [body.mail_id, body.is_spam])
          .sort()
      ).toEqual([
        ["m3", true],
        ["m4", true]
      ]);
      expect(mount.rows().length).toBe(2);
    } finally {
      await mount.teardown();
    }
  });

  it("leaves select mode with Done or Escape, dropping the picks", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.button("Done"));
      expect(mount.container.querySelector(".row-select")).toBeNull();
      expect(mount.button("Select")).toBeDefined();

      await mount.startSelecting();
      expect(mount.pickedRows()).toEqual([]);
      await mount.act(async () => {
        mount
          .checkbox(1)!
          .dispatchEvent(
            new KeyboardEvent("keydown", { key: "Escape", bubbles: true })
          );
      });
      expect(mount.container.querySelector(".row-select")).toBeNull();
    } finally {
      await mount.teardown();
    }
  });

  it("ends when the list changes to another account", async () => {
    const mount = await mountMails();
    try {
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.switchAccount("other@example.com");
      await mount.waitFor(() => mount.container.querySelector(".mailcard"));
      expect(mount.container.querySelector(".row-select")).toBeNull();
      expect(mount.container.querySelector(".mailcard.selected")).toBeNull();
    } finally {
      await mount.teardown();
    }
  });
});

describe("the unified folders' caches", () => {
  // The unified lists are not refetched on mount, so a folder visited
  // earlier shows what it cached unless a move refreshes or edits it.
  const ALL = "/api/mails/unified";
  const SAVED = "/api/mails/unified?saved=1";
  const SPAM = "/api/mails/unified?spam=1";
  const spamMail = message("s1", 6, { subject: "Spam s1" });
  let spamIds: Set<string>;
  let fetched: string[];

  beforeEach(() => {
    spamIds = new Set(["s1"]);
    fetched = [];
    // The list URL carries its paging after the folder's flag.
    const folderOf = (url: string) => {
      const query = new URL(url, "http://localhost").searchParams;
      return query.has("spam") ? SPAM : query.has("saved") ? SAVED : ALL;
    };
    const byFolder = (url: string) => {
      const all = [spamMail, ...list];
      if (url === SPAM) return all.filter((m) => spamIds.has(m.id));
      if (url === SAVED) {
        return all.filter(
          (m) => !spamIds.has(m.id) && (m.saved || m.id === "m4")
        );
      }
      return all.filter((m) => !spamIds.has(m.id));
    };
    call.get = (async (url: string) => {
      if (url.startsWith(ALL)) {
        const folder = folderOf(url);
        fetched.push(folder);
        return {
          status: "success",
          body: {
            next_cursor: null,
            headers: structuredClone(byFolder(folder))
          }
        };
      }
      return { status: "success", body: [] };
    }) as typeof call.get;
    call.post = (async (url: string, body: Record<string, unknown>) => {
      posted.push({ url, body });
      if (url === "/api/mails/spam/mark") {
        const id = body.mail_id as string;
        if (body.is_spam) spamIds.add(id);
        else spamIds.delete(id);
      }
      return { status: "success" };
    }) as typeof call.post;
  });

  const subjects = (rows: Element[]) =>
    rows.map((r) => r.querySelector(".subject")?.textContent ?? r.textContent);
  const cachedIds = (
    queryClient: { getQueryData: (key: string) => unknown },
    key: string
  ) =>
    ((queryClient.getQueryData(key) ?? []) as { id: string }[]).map(
      (m) => m.id
    );

  it("a mail moved to spam from All is in Spam when Spam opens again", async () => {
    const mount = await mountMails({
      isAllAccounts: true,
      selectedCategory: Category.SpamMails
    });
    try {
      expect(mount.rows().length).toBe(1);
      await mount.switchCategory(Category.AllMails);
      // m4 is the second row.
      await mount.startSelecting();
      await mount.click(mount.checkbox(1));
      await mount.click(mount.button("Spam"));
      await mount.waitFor(
        () => fetched.filter((url) => url === SPAM).length >= 2
      );
      await mount.switchCategory(Category.SpamMails);
      await mount.waitFor(() => mount.rows().length === 2);
      expect(
        subjects(mount.rows()).some((s) => s?.includes("Subject m4"))
      ).toBe(true);
    } finally {
      await mount.teardown();
    }
  });

  it("a mail marked Not spam is in All when All opens again", async () => {
    const mount = await mountMails({ isAllAccounts: true });
    try {
      const before = mount.rows().length;
      await mount.switchCategory(Category.SpamMails);
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.button("Not spam"));
      await mount.waitFor(
        () => fetched.filter((url) => url === ALL).length >= 2
      );
      await mount.switchCategory(Category.AllMails);
      await mount.waitFor(() => mount.rows().length === before + 1);
    } finally {
      await mount.teardown();
    }
  });

  it("deleting a row in All takes it out of the cached Saved folder, and Undo puts it back", async () => {
    const mount = await mountMails({
      isAllAccounts: true,
      selectedCategory: Category.SavedMails
    });
    try {
      expect(cachedIds(mount.queryClient, SAVED)).toEqual(["m4"]);
      await mount.switchCategory(Category.AllMails);
      await mount.startSelecting();
      await mount.click(mount.checkbox(1));
      await mount.click(mount.button("Delete"));
      expect(cachedIds(mount.queryClient, SAVED)).toEqual([]);
      await mount.click(mount.button("Undo"));
      expect(cachedIds(mount.queryClient, SAVED)).toEqual(["m4"]);
      expect(cachedIds(mount.queryClient, ALL)).toContain("m4");
    } finally {
      await mount.teardown();
    }
  });

  it("a star in Spam leaves the Saved folders alone", async () => {
    const mount = await mountMails({
      isAllAccounts: true,
      selectedCategory: Category.SavedMails
    });
    try {
      await mount.switchCategory(Category.SpamMails);
      await mount.startSelecting();
      await mount.click(mount.checkbox(0));
      await mount.click(mount.button("Save"));
      expect(posted.some(({ url }) => url === "/api/mails/mark")).toBe(true);
      expect(cachedIds(mount.queryClient, SAVED)).toEqual(["m4"]);
    } finally {
      await mount.teardown();
    }
  });

  it("saving a row the Saved folder already holds keeps it there", async () => {
    const mount = await mountMails({
      isAllAccounts: true,
      selectedCategory: Category.SavedMails
    });
    try {
      // All still shows m4 unstarred; Saved already holds it.
      await mount.switchCategory(Category.AllMails);
      await mount.startSelecting();
      await mount.click(mount.checkbox(1));
      await mount.click(mount.button("Save"));
      expect(cachedIds(mount.queryClient, SAVED)).toEqual(["m4"]);
    } finally {
      await mount.teardown();
    }
  });
});
