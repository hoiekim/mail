import {
  describe,
  it,
  expect,
  beforeAll,
  afterAll,
  beforeEach
} from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { ReplyData } from "client/common";

// Compose behavior (design doc §7): pre-filled From, labeled Cc/Bcc,
// Discard, formatting toolbar, placeholder copy, editable/removable quote.
// Mounts the real Writer (same harness as `writer-listener.test.ts`).
beforeAll(() => {
  GlobalRegistrator.register();
  // React 18 only lets `act` flush work when this flag is set.
  (
    globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }
  ).IS_REACT_ACT_ENVIRONMENT = true;
});
afterAll(() => GlobalRegistrator.unregister());

beforeEach(() => {
  window.localStorage.clear();
  // Discard asks before throwing a draft away; outside the app's feedback
  // provider that falls back to the browser's confirm.
  window.confirm = () => true;
});

const { Editor } = await import("client/lib/editor");
const { selectAll } = await import("client/lib/editor/commands");

type EditorInstance = InstanceType<typeof Editor>;

const mountWriter = async (overrides: Record<string, unknown> = {}) => {
  const { createElement, act } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { QueryClient, QueryClientProvider } = await import("react-query");
  const { Context, Category } = await import("client");
  const Writer = (await import("./index")).default;

  // Captures the editor instance the Writer creates, for driving edits.
  let editor: EditorInstance | null = null;
  const originalOnUpdate = Editor.prototype.onUpdate;
  Editor.prototype.onUpdate = function (this: EditorInstance, fn: () => void) {
    if (!editor) editor = this;
    return originalOnUpdate.call(this, fn);
  };

  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } }
  });

  const contextValue: Record<string, unknown> = {
    domainName: "example.com",
    isWriterOpen: true,
    setIsWriterOpen: () => {},
    replyData: {},
    setReplyData: () => {},
    selectedAccount: "",
    setSelectedAccount: () => {},
    selectedCategory: Category.AllMails,
    setSelectedCategory: () => {},
    hasDraft: false,
    setHasDraft: () => {},
    ...overrides
  };

  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);

  const render = async () =>
    act(async () => {
      root.render(
        createElement(
          QueryClientProvider,
          { client: queryClient },
          createElement(
            Context.Provider,
            // A fresh object per render, so a changed field reaches the Writer.
            { value: { ...contextValue } as never },
            createElement(Writer)
          )
        )
      );
    });

  await render();

  return {
    act,
    container,
    editor: () => editor as unknown as EditorInstance,
    rerender: render,
    /** Changes context fields and re-renders, like the app updating state. */
    update: async (fields: Record<string, unknown>) => {
      Object.assign(contextValue, fields);
      await render();
    },
    teardown: async () => {
      await act(async () => root.unmount());
      container.remove();
      Editor.prototype.onUpdate = originalOnUpdate;
    }
  };
};

const inputByPlaceholder = (container: HTMLElement, placeholder: string) =>
  container.querySelector(
    `input[placeholder="${placeholder}"]`
  ) as HTMLInputElement;

const setInputValue = (el: HTMLInputElement, value: string) => {
  // Drive the field the way real typing does: focus, then the value change
  // with an input event and a key event. React's change-event polyfill —
  // the path taken when react-dom was first evaluated before the DOM
  // globals existed, so the `input` event is treated as unsupported —
  // only notices a changed value on keyup/keydown of the focused element,
  // so the key event keeps this working in both modes (in the normal mode
  // the input event already fired onChange and the keyup is a no-op).
  el.focus();
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value"
  )!.set!;
  setter.call(el, value);
  el.dispatchEvent(new Event("input", { bubbles: true }));
  el.dispatchEvent(
    new KeyboardEvent("keyup", {
      bubbles: true,
      key: value.slice(-1) || "a"
    })
  );
};

const buttonByLabel = (container: HTMLElement, label: string) =>
  container.querySelector(
    `button[aria-label="${label}"]`
  ) as HTMLButtonElement;

const buttonByText = (container: HTMLElement, text: string) =>
  Array.from(container.querySelectorAll("button")).find(
    (b) => b.textContent === text
  ) as HTMLButtonElement;

// Sends through the real Send button and returns what was posted.
const send = async (mount: Awaited<ReturnType<typeof mountWriter>>) => {
  const { call } = await import("client");
  const original = {
    postFormData: call.postFormData,
    confirm: window.confirm,
    alert: window.alert
  };
  let posted: FormData | null = null;
  call.postFormData = (async (_url: string, data: FormData) => {
    posted = data;
    return { status: "success" };
  }) as typeof call.postFormData;
  window.confirm = () => true;
  window.alert = () => {};
  try {
    await mount.act(async () => {
      buttonByText(mount.container, "Send").click();
    });
    await mount.act(async () => {});
  } finally {
    call.postFormData = original.postFormData;
    window.confirm = original.confirm;
    window.alert = original.alert;
  }
  return posted as FormData | null;
};

describe("Writer compose (design doc §7)", () => {
  it("pre-fills From from the selected mailbox on fresh compose", async () => {
    const { container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com"
    });
    try {
      expect(inputByPlaceholder(container, "Your name").value).toBe("maple");
      expect(inputByPlaceholder(container, "account").value).toBe("maple");
    } finally {
      await teardown();
    }
  });

  it("does not pre-fill over an existing draft", async () => {
    window.localStorage.setItem("sender", JSON.stringify("fern"));
    window.localStorage.setItem("name", JSON.stringify("Fern"));
    const { container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com"
    });
    try {
      expect(inputByPlaceholder(container, "Your name").value).toBe("Fern");
      expect(inputByPlaceholder(container, "account").value).toBe("fern");
    } finally {
      await teardown();
    }
  });

  it("does not pre-fill while searching, where the account holds a query", async () => {
    const { Category } = await import("client");
    const { container, teardown } = await mountWriter({
      selectedAccount: "invoice",
      selectedCategory: Category.Search
    });
    try {
      expect(inputByPlaceholder(container, "account").value).toBe("");
    } finally {
      await teardown();
    }
  });

  it("opens Cc and Bcc independently from labeled buttons", async () => {
    const { act, container, teardown } = await mountWriter();
    try {
      const cc = () =>
        inputByPlaceholder(container, "Cc recipients, separated by commas");
      const bcc = () =>
        inputByPlaceholder(container, "Bcc recipients, separated by commas");
      // A closed field is not rendered at all, so it can't be tabbed into.
      expect(cc()).toBeNull();
      expect(bcc()).toBeNull();
      await act(async () => {
        buttonByText(container, "Cc").click();
      });
      expect(cc()).not.toBeNull();
      expect(bcc()).toBeNull();
      await act(async () => {
        buttonByText(container, "Bcc").click();
      });
      expect(bcc()).not.toBeNull();
    } finally {
      await teardown();
    }
  });

  it("Discard clears the draft fields", async () => {
    const { act, container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com"
    });
    try {
      const to = inputByPlaceholder(container, "Recipients, separated by commas");
      const subject = inputByPlaceholder(container, "Subject");
      const name = inputByPlaceholder(container, "Your name");
      await act(async () => {
        setInputValue(to, "bob@example.com");
        setInputValue(subject, "Hello");
      });
      expect(to.value).toBe("bob@example.com");
      expect(name.value).toBe("maple");
      await act(async () => {
        buttonByText(container, "Discard").click();
      });
      // Discard clears the whole draft, including the pre-filled From name,
      // so the rail draft dot goes away too.
      expect(to.value).toBe("");
      expect(subject.value).toBe("");
      expect(name.value).toBe("");
    } finally {
      await teardown();
    }
  });

  it("draft dot stays off for pre-fill alone, lights on input, clears on Discard", async () => {
    const setHasDraftCalls: unknown[] = [];
    const { act, container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com",
      setHasDraft: (v: unknown) => {
        setHasDraftCalls.push(v);
      }
    });
    try {
      // Fresh compose pre-fills From but the user typed nothing: no draft.
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(false);
      const to = inputByPlaceholder(container, "Recipients, separated by commas");
      await act(async () => {
        setInputValue(to, "bob@example.com");
      });
      await act(async () => {});
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(true);
      await act(async () => {
        buttonByText(container, "Discard").click();
      });
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(false);
    } finally {
      await teardown();
    }
  });

  it("toolbar bolds the selected text and shows the pressed state", async () => {
    const { act, container, editor, teardown } = await mountWriter();
    try {
      await act(async () => {
        editor().insertText("hello");
        editor().run(selectAll);
      });
      const bold = buttonByLabel(container, "Bold");
      await act(async () => {
        bold.click();
      });
      expect(editor().getHTML()).toContain("<strong>hello</strong>");
      expect(bold.classList.contains("active")).toBe(true);
    } finally {
      await teardown();
    }
  });

  it("shows the new placeholder copy", async () => {
    const { container, teardown } = await mountWriter();
    try {
      expect(
        container.querySelector('[data-placeholder="Write your message…"]')
      ).not.toBeNull();
    } finally {
      await teardown();
    }
  });
});

describe("Writer reply quote", () => {
  const replyData: ReplyData = {
    id: "mail-1",
    messageId: "<abc@host>",
    date: "2026-01-02T03:04:05.000Z",
    subject: "Hello",
    from: {
      text: "Alice <alice@x.com>",
      value: [{ address: "alice@x.com", name: "Alice" }]
    } as ReplyData["from"],
    to: { address: "maple@example.com" } as ReplyData["to"],
    html: "<p>quoted body</p>"
  };

  it("renders the quoted body and removes it on Remove quote", async () => {
    const { act, container, teardown } = await mountWriter({ replyData });
    try {
      const quote = container.querySelector(".original_message");
      expect(quote).not.toBeNull();
      expect(quote!.textContent).toContain("quoted body");
      await act(async () => {
        buttonByLabel(container, "Remove quote").click();
      });
      expect(container.querySelector(".original_message")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("renders the original subject line in the quote", async () => {
    const { container, teardown } = await mountWriter({ replyData });
    try {
      const quote = container.querySelector(".original_message");
      expect(quote).not.toBeNull();
      const subject = quote!.querySelector(".quote-subject");
      expect(subject).not.toBeNull();
      expect(subject!.textContent).toBe("Hello");
    } finally {
      await teardown();
    }
  });

  it("renders no subject blockquote for a subject-less original", async () => {
    const { container, teardown } = await mountWriter({
      replyData: { ...replyData, subject: "" }
    });
    try {
      const quote = container.querySelector(".original_message");
      expect(quote).not.toBeNull();
      expect(quote!.querySelector(".quote-subject")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("keeps edited quote text across a re-render", async () => {
    const { act, container, rerender, teardown } = await mountWriter({
      replyData
    });
    try {
      const body = container.querySelector(
        ".original_message_body"
      ) as HTMLDivElement;
      expect(body.textContent).toContain("quoted body");
      await act(async () => {
        body.innerHTML = "<p>edited quote</p>";
        body.dispatchEvent(new Event("input", { bubbles: true }));
      });
      await rerender();
      expect(body.innerHTML).toContain("edited quote");
    } finally {
      await teardown();
    }
  });

  it("clicking the quote does not close the writer", async () => {
    const setIsWriterOpenCalls: unknown[] = [];
    const { act, container, teardown } = await mountWriter({
      replyData,
      setIsWriterOpen: (v: unknown) => {
        setIsWriterOpenCalls.push(v);
      }
    });
    try {
      const quote = container.querySelector(
        ".original_message"
      ) as HTMLDivElement;
      await act(async () => {
        quote.click();
      });
      expect(setIsWriterOpenCalls).toEqual([]);
      expect(container.querySelector(".original_message")).not.toBeNull();
    } finally {
      await teardown();
    }
  });
});

describe("Writer compose settings", () => {
  const reply: ReplyData = {
    id: "mail-1",
    messageId: "<abc@host>",
    date: "2026-01-02T03:04:05.000Z",
    subject: "Hello",
    from: {
      text: "Alice <alice@x.com>",
      value: [{ address: "alice@x.com", name: "Alice" }]
    } as ReplyData["from"],
    to: { address: "maple@example.com" } as ReplyData["to"],
    html: "<p>quoted body</p>"
  };
  const forward: ReplyData = { ...reply, to: undefined };

  it("fills From with the default From when no mailbox is selected", async () => {
    const setHasDraftCalls: unknown[] = [];
    const { container, teardown } = await mountWriter({
      defaultFrom: "billing@example.com",
      setHasDraft: (v: unknown) => {
        setHasDraftCalls.push(v);
      }
    });
    try {
      expect(inputByPlaceholder(container, "Your name").value).toBe("billing");
      expect(inputByPlaceholder(container, "account").value).toBe("billing");
      // The pre-fill alone is not a draft.
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(false);
    } finally {
      await teardown();
    }
  });

  it("keeps filling From from the selected mailbox over the default", async () => {
    const { container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com",
      defaultFrom: "billing@example.com"
    });
    try {
      expect(inputByPlaceholder(container, "account").value).toBe("maple");
    } finally {
      await teardown();
    }
  });

  it("uses the default From while searching, where the account holds a query", async () => {
    const { Category } = await import("client");
    const { container, teardown } = await mountWriter({
      selectedAccount: "invoice",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      expect(inputByPlaceholder(container, "account").value).toBe("billing");
    } finally {
      await teardown();
    }
  });

  it("drops a default-From name left from a closed compose when replying", async () => {
    const { Category } = await import("client");
    const mount = await mountWriter({
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("billing");
      // Closed without Discard: the pre-filled From stays in the form.
      await mount.update({ isWriterOpen: false });
      await mount.update({ isWriterOpen: true, replyData: reply });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("");
      expect(inputByPlaceholder(mount.container, "account").value).toBe("maple");
    } finally {
      await mount.teardown();
    }
  });

  it("drops the default-From name once a mailbox is selected again before replying", async () => {
    const { Category } = await import("client");
    const mount = await mountWriter({
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      await mount.update({ isWriterOpen: false });
      // Clearing the search restores the parked mailbox.
      await mount.update({
        selectedAccount: "maple@example.com",
        selectedCategory: Category.AllMails
      });
      await mount.update({ isWriterOpen: true, replyData: reply });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("");
      expect(inputByPlaceholder(mount.container, "account").value).toBe("maple");
    } finally {
      await mount.teardown();
    }
  });

  it("keeps the default-From name on a reply sent from that address", async () => {
    const { Category } = await import("client");
    const mount = await mountWriter({
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      await mount.update({ isWriterOpen: false });
      await mount.update({
        isWriterOpen: true,
        replyData: {
          ...reply,
          to: { address: "billing@example.com" } as ReplyData["to"]
        }
      });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("billing");
      expect(inputByPlaceholder(mount.container, "account").value).toBe(
        "billing"
      );
    } finally {
      await mount.teardown();
    }
  });

  it("keeps the default-From name on a reply to its address in other casing", async () => {
    const { Category } = await import("client");
    const mount = await mountWriter({
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      await mount.update({ isWriterOpen: false });
      await mount.update({
        isWriterOpen: true,
        replyData: {
          ...reply,
          to: { address: "Billing@Example.com" } as ReplyData["to"]
        }
      });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("billing");
    } finally {
      await mount.teardown();
    }
  });

  it("keeps the name on a forward from the default From's own mailbox", async () => {
    const mount = await mountWriter({
      selectedAccount: "billing@example.com",
      defaultFrom: "billing@example.com"
    });
    try {
      await mount.update({ isWriterOpen: false });
      await mount.update({ isWriterOpen: true, replyData: forward });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("billing");
    } finally {
      await mount.teardown();
    }
  });

  it("keeps a name the user typed when replying", async () => {
    const { Category } = await import("client");
    const mount = await mountWriter({
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      await mount.act(async () => {
        setInputValue(inputByPlaceholder(mount.container, "Your name"), "Maple Lee");
      });
      await mount.update({ isWriterOpen: false });
      await mount.update({ isWriterOpen: true, replyData: reply });
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("Maple Lee");
    } finally {
      await mount.teardown();
    }
  });

  it("leaves the default From out of a reply", async () => {
    const { Category } = await import("client");
    const { container, teardown } = await mountWriter({
      replyData: reply,
      selectedAccount: "",
      selectedCategory: Category.Search,
      defaultFrom: "billing@example.com"
    });
    try {
      expect(inputByPlaceholder(container, "Your name").value).toBe("");
      expect(inputByPlaceholder(container, "account").value).toBe("maple");
    } finally {
      await teardown();
    }
  });

  it("starts a reply without the quote when including the original is off, and still threads it", async () => {
    const mount = await mountWriter({
      replyData: reply,
      includeOriginal: false
    });
    try {
      expect(mount.container.querySelector(".original_message")).toBeNull();
      const posted = await send(mount);
      expect(posted).not.toBeNull();
      expect(posted!.get("inReplyTo")).toBe("<abc@host>");
      const html = String(posted!.get("html"));
      expect(html).not.toContain("quoted body");
      expect(html).not.toContain("wrote:");
      expect(html).not.toContain("replace_with_details");
    } finally {
      await mount.teardown();
    }
  });

  it("still quotes a forward when including the original is off", async () => {
    const { container, teardown } = await mountWriter({
      replyData: forward,
      includeOriginal: false
    });
    try {
      expect(
        container.querySelector(".original_message")?.textContent
      ).toContain("quoted body");
    } finally {
      await teardown();
    }
  });

  it("clears To, Cc, and Bcc and preserves the sending account on forward", async () => {
    const mount = await mountWriter({
      selectedAccount: "",
      defaultFrom: "billing@example.com",
      includeOriginal: false
    });
    try {
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("billing");
      await mount.update({ isWriterOpen: false });
      await mount.update({
        isWriterOpen: true,
        replyData: {
          ...reply,
          mode: "forward",
          to: { address: "maple@example.com" } as ReplyData["to"],
          cc: {
            text: "Bob <bob@x.com>",
            value: [{ address: "bob@x.com", name: "Bob" }]
          } as ReplyData["cc"],
          bcc: {
            text: "Carol <carol@x.com>",
            value: [{ address: "carol@x.com", name: "Carol" }]
          } as ReplyData["bcc"],
          insight: { suggested_reply: "Thanks, see you then" }
        }
      });
      expect(inputByPlaceholder(mount.container, "account").value).toBe("maple");
      expect(inputByPlaceholder(mount.container, "Your name").value).toBe("");
      expect(
        inputByPlaceholder(mount.container, "Recipients, separated by commas").value
      ).toBe("");
      expect(inputByPlaceholder(mount.container, "Subject").value).toBe("Fwd: Hello");
      expect(mount.editor().getHTML()).not.toContain("Thanks, see you then");
      expect(
        mount.container.querySelector(".original_message")?.textContent
      ).toContain("quoted body");
      expect(
        inputByPlaceholder(mount.container, "Cc recipients, separated by commas")
      ).toBeNull();
      expect(
        inputByPlaceholder(mount.container, "Bcc recipients, separated by commas")
      ).toBeNull();
      await mount.act(async () => {
        buttonByText(mount.container, "Cc").click();
        buttonByText(mount.container, "Bcc").click();
      });
      expect(
        inputByPlaceholder(mount.container, "Cc recipients, separated by commas").value
      ).toBe("");
      expect(
        inputByPlaceholder(mount.container, "Bcc recipients, separated by commas").value
      ).toBe("");
    } finally {
      await mount.teardown();
    }
  });

  it("keeps the selected mailbox when forwarding without an explicit address", async () => {
    const { container, teardown } = await mountWriter({
      selectedAccount: "billing@example.com",
      replyData: forward
    });
    try {
      expect(inputByPlaceholder(container, "account").value).toBe("billing");
      expect(
        inputByPlaceholder(container, "Recipients, separated by commas").value
      ).toBe("");
      expect(inputByPlaceholder(container, "Subject").value).toBe("Fwd: Hello");
    } finally {
      await teardown();
    }
  });

  it("quotes a reply by default", async () => {
    const { container, teardown } = await mountWriter({ replyData: reply });
    try {
      expect(container.querySelector(".original_message")).not.toBeNull();
    } finally {
      await teardown();
    }
  });

  it("keeps a reply without its quote a draft after its fields are cleared", async () => {
    const setHasDraftCalls: unknown[] = [];
    // From is the selected mailbox's pre-fill, so only the reply itself can
    // keep the dot on once To and Subject are cleared.
    const mount = await mountWriter({
      selectedAccount: "maple@example.com",
      replyData: reply,
      includeOriginal: false,
      setHasDraft: (v: unknown) => {
        setHasDraftCalls.push(v);
      }
    });
    try {
      await mount.act(async () => {
        setInputValue(
          inputByPlaceholder(mount.container, "Recipients, separated by commas"),
          ""
        );
        setInputValue(
          inputByPlaceholder(mount.container, "Subject"),
          ""
        );
      });
      await mount.act(async () => {});
      // Still threads as a reply, so it is still a draft until Discard.
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(true);
      await mount.act(async () => {
        buttonByText(mount.container, "Discard").click();
      });
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(false);
    } finally {
      await mount.teardown();
    }
  });

  it("sends a new mail as what was written, with no empty quote after it", async () => {
    const mount = await mountWriter({ selectedAccount: "maple@example.com" });
    try {
      await mount.act(async () => {
        setInputValue(
          inputByPlaceholder(mount.container, "Recipients, separated by commas"),
          "bob@example.com"
        );
      });
      const posted = await send(mount);
      expect(posted).not.toBeNull();
      const html = String(posted!.get("html"));
      expect(html).not.toContain("replace_with_details");
      expect(html).not.toContain("\n\n\n");
    } finally {
      await mount.teardown();
    }
  });

  it("shows the signature under the editor and sends it after the message", async () => {
    const mount = await mountWriter({
      replyData: { ...reply, insight: { suggested_reply: "Thanks, see you then" } },
      signature: "Maple\n<maple@example.com>"
    });
    try {
      expect(
        mount.container.querySelector(".signature-preview")?.textContent
      ).toBe("Maple\n<maple@example.com>");
      const posted = await send(mount);
      const html = String(posted!.get("html"));
      const signatureAt = html.indexOf(
        "<p>Maple<br>&lt;maple@example.com&gt;</p>"
      );
      expect(html.indexOf("Thanks, see you then")).toBeGreaterThan(-1);
      expect(html.indexOf("Thanks, see you then")).toBeLessThan(signatureAt);
      expect(signatureAt).toBeLessThan(html.indexOf("quoted body"));
    } finally {
      await mount.teardown();
    }
  });

  it("shows and sends no signature when it is empty", async () => {
    const mount = await mountWriter({ replyData: reply, signature: "  " });
    try {
      expect(mount.container.querySelector(".signature-preview")).toBeNull();
      const posted = await send(mount);
      expect(String(posted!.get("html"))).not.toContain("<p>  </p>");
    } finally {
      await mount.teardown();
    }
  });
});

describe("Writer close, validation and send feedback", () => {
  it("the close button closes the writer and keeps the draft", async () => {
    const closes: unknown[] = [];
    const { act, container, teardown } = await mountWriter({
      setIsWriterOpen: (v: unknown) => closes.push(v)
    });
    try {
      const to = inputByPlaceholder(container, "Recipients, separated by commas");
      await act(async () => {
        setInputValue(to, "bob@example.com");
      });
      await act(async () => {
        buttonByLabel(container, "Close compose (draft is kept)").click();
      });
      expect(closes).toEqual([false]);
      expect(to.value).toBe("bob@example.com");
    } finally {
      await teardown();
    }
  });

  it("Escape closes the writer", async () => {
    const closes: unknown[] = [];
    const { act, teardown } = await mountWriter({
      setIsWriterOpen: (v: unknown) => closes.push(v)
    });
    try {
      await act(async () => {
        window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape" }));
      });
      expect(closes).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("Discard closes the writer after clearing the draft", async () => {
    const closes: unknown[] = [];
    const { act, container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com",
      setIsWriterOpen: (v: unknown) => closes.push(v)
    });
    try {
      await act(async () => {
        setInputValue(
          inputByPlaceholder(container, "Recipients, separated by commas"),
          "bob@example.com"
        );
      });
      await act(async () => {
        buttonByText(container, "Discard").click();
      });
      await act(async () => {});
      expect(closes).toEqual([false]);
    } finally {
      await teardown();
    }
  });

  it("keeps the draft when the discard is cancelled", async () => {
    const { act, container, teardown } = await mountWriter();
    window.confirm = () => false;
    try {
      const to = inputByPlaceholder(container, "Recipients, separated by commas");
      await act(async () => {
        setInputValue(to, "bob@example.com");
      });
      await act(async () => {
        buttonByText(container, "Discard").click();
      });
      await act(async () => {});
      expect(to.value).toBe("bob@example.com");
    } finally {
      await teardown();
    }
  });

  it("shows invalid recipients in the form and does not send", async () => {
    const { call } = await import("client");
    const originalPost = call.postFormData;
    let posted = false;
    call.postFormData = (async () => {
      posted = true;
      return { status: "success" };
    }) as typeof call.postFormData;
    const { act, container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com"
    });
    try {
      await act(async () => {
        setInputValue(
          inputByPlaceholder(container, "Recipients, separated by commas"),
          "not-an-email, bob@example.com"
        );
      });
      await act(async () => {
        buttonByText(container, "Send").click();
      });
      await act(async () => {});
      const errors = container.querySelector(".writer-errors");
      expect(errors?.getAttribute("role")).toBe("alert");
      expect(errors?.textContent).toContain(
        "This address isn't valid: not-an-email"
      );
      expect(posted).toBe(false);
    } finally {
      call.postFormData = originalPost;
      await teardown();
    }
  });

  it("keeps the writer open with the reason when the send fails", async () => {
    const { call } = await import("client");
    const originalPost = call.postFormData;
    call.postFormData = (async () => ({
      status: "failed",
      message: "Mailgun refused the message."
    })) as typeof call.postFormData;
    const closes: unknown[] = [];
    const { act, container, teardown } = await mountWriter({
      selectedAccount: "maple@example.com",
      setIsWriterOpen: (v: unknown) => closes.push(v)
    });
    try {
      const to = inputByPlaceholder(container, "Recipients, separated by commas");
      await act(async () => {
        setInputValue(to, "bob@example.com");
      });
      await act(async () => {
        buttonByText(container, "Send").click();
      });
      await act(async () => {});
      await act(async () => {});
      expect(container.querySelector(".writer-errors")?.textContent).toContain(
        "Mailgun refused the message."
      );
      expect(closes).toEqual([]);
      expect(to.value).toBe("bob@example.com");
    } finally {
      call.postFormData = originalPost;
      await teardown();
    }
  });

  it("keeps the draft dot off after the selection moves on from a pre-filled compose", async () => {
    const setHasDraftCalls: unknown[] = [];
    const { update, teardown } = await mountWriter({
      selectedAccount: "maple@example.com",
      setHasDraft: (v: unknown) => setHasDraftCalls.push(v)
    });
    try {
      // Entering search empties the selection; the pre-filled From is still
      // only a pre-fill, not something the user typed.
      const { Category } = await import("client");
      await update({ selectedAccount: "", selectedCategory: Category.Search });
      expect(setHasDraftCalls[setHasDraftCalls.length - 1]).toBe(false);
    } finally {
      await teardown();
    }
  });
});

describe("Writer reply over an existing draft", () => {
  const reply: ReplyData = {
    id: "mail-9",
    messageId: "<reply@host>",
    date: "2026-01-02T03:04:05.000Z",
    subject: "Status",
    from: {
      text: "Alice <alice@x.com>",
      value: [{ address: "alice@x.com", name: "Alice" }]
    } as ReplyData["from"],
    to: { address: "maple@example.com" } as ReplyData["to"],
    html: "<p>quoted body</p>"
  };

  const recipients = "Recipients, separated by commas";

  const writeDraft = async (mount: Awaited<ReturnType<typeof mountWriter>>) => {
    await mount.act(async () => {
      setInputValue(inputByPlaceholder(mount.container, recipients), "colleague@example.com");
    });
    await mount.act(async () => {
      setInputValue(inputByPlaceholder(mount.container, "Subject"), "Quarterly numbers");
    });
    await mount.act(async () => {
      mount.editor().insertText("Here are the numbers");
    });
  };

  const countConfirms = (answer: boolean) => {
    const asked: string[] = [];
    window.confirm = (message?: string) => {
      asked.push(String(message));
      return answer;
    };
    return asked;
  };

  it("keeps every field of the draft when the replacement is declined", async () => {
    const mount = await mountWriter();
    try {
      await writeDraft(mount);
      await mount.update({ isWriterOpen: false });
      const asked = countConfirms(false);
      await mount.update({ isWriterOpen: true, replyData: reply });
      await mount.act(async () => {});
      expect(asked.length).toBe(1);
      expect(asked[0]).toContain("Replace your draft?");
      expect(inputByPlaceholder(mount.container, recipients).value).toBe("colleague@example.com");
      expect(inputByPlaceholder(mount.container, "Subject").value).toBe("Quarterly numbers");
      expect(mount.editor().getHTML()).toBe("<p>Here are the numbers</p>");
      expect(JSON.parse(localStorage.getItem("initialContent") || '""')).toBe(
        "<p>Here are the numbers</p>"
      );
      expect(mount.container.querySelector(".original_message")).toBeNull();
    } finally {
      await mount.teardown();
    }
  });

  it("replaces the draft with the reply once the user agrees", async () => {
    const mount = await mountWriter();
    try {
      await writeDraft(mount);
      const asked = countConfirms(true);
      await mount.update({ replyData: reply });
      await mount.act(async () => {});
      expect(asked.length).toBe(1);
      expect(inputByPlaceholder(mount.container, recipients).value).toBe("alice@x.com");
      expect(inputByPlaceholder(mount.container, "Subject").value).toBe("Re: Status");
      expect(mount.editor().getHTML()).not.toContain("Here are the numbers");
      expect(mount.container.querySelector(".original_message")).not.toBeNull();
    } finally {
      await mount.teardown();
    }
  });

  it("fills an empty or only pre-filled form without asking", async () => {
    const asked = countConfirms(false);
    const mount = await mountWriter({ selectedAccount: "maple@example.com" });
    try {
      await mount.update({ isWriterOpen: false });
      await mount.update({ isWriterOpen: true, replyData: reply });
      await mount.act(async () => {});
      expect(asked.length).toBe(0);
      expect(inputByPlaceholder(mount.container, recipients).value).toBe("alice@x.com");
      expect(inputByPlaceholder(mount.container, "Subject").value).toBe("Re: Status");
    } finally {
      await mount.teardown();
    }
  });

  it("asks once for one Reply, however often the writer re-renders", async () => {
    const mount = await mountWriter();
    try {
      await writeDraft(mount);
      const asked = countConfirms(false);
      await mount.update({ replyData: reply });
      await mount.act(async () => {});
      await mount.act(async () => {
        setInputValue(inputByPlaceholder(mount.container, "Subject"), "Quarterly numbers v2");
      });
      await mount.rerender();
      expect(asked.length).toBe(1);
      expect(inputByPlaceholder(mount.container, "Subject").value).toBe("Quarterly numbers v2");
    } finally {
      await mount.teardown();
    }
  });
});

describe("Writer Cc/Bcc recipients", () => {
  const ccInput = (container: HTMLElement) =>
    inputByPlaceholder(container, "Cc recipients, separated by commas");
  const bccInput = (container: HTMLElement) =>
    inputByPlaceholder(container, "Bcc recipients, separated by commas");

  it("sends no Cc or Bcc after their fields are closed, and keeps the values for reopening", async () => {
    const mount = await mountWriter({ selectedAccount: "maple@example.com" });
    const { act, container } = mount;
    try {
      await act(async () => {
        setInputValue(
          inputByPlaceholder(container, "Recipients, separated by commas"),
          "visible@example.com"
        );
      });
      await act(async () => {
        buttonByText(container, "Cc").click();
        buttonByText(container, "Bcc").click();
      });
      await act(async () => {
        setInputValue(ccInput(container), "cc-person@example.com");
      });
      await act(async () => {
        setInputValue(bccInput(container), "bcc-person@example.com");
      });
      await act(async () => {
        buttonByText(container, "Cc").click();
        buttonByText(container, "Bcc").click();
      });
      expect(ccInput(container)).toBeNull();
      expect(bccInput(container)).toBeNull();

      await act(async () => {
        buttonByText(container, "Cc").click();
      });
      expect(ccInput(container).value).toBe("cc-person@example.com");
      await act(async () => {
        buttonByText(container, "Cc").click();
      });

      const posted = await send(mount);
      expect(posted).not.toBeNull();
      expect(posted!.get("to")).toBe("visible@example.com");
      expect(posted!.has("cc")).toBe(false);
      expect(posted!.has("bcc")).toBe(false);
    } finally {
      await mount.teardown();
    }
  });

  it("opens the Cc and Bcc fields for a reply that carries them, so every recipient is shown", async () => {
    const reply: ReplyData = {
      id: "mail-2",
      messageId: "<cc@host>",
      date: "2026-01-02T03:04:05.000Z",
      subject: "Team thread",
      from: {
        text: "alice@x.com",
        value: [{ address: "alice@x.com", name: "" }]
      } as ReplyData["from"],
      to: { address: "maple@example.com" } as ReplyData["to"],
      cc: {
        text: "carol@x.com, dave@x.com",
        value: [
          { address: "carol@x.com", name: "" },
          { address: "dave@x.com", name: "" }
        ]
      } as ReplyData["cc"],
      bcc: {
        text: "erin@x.com",
        value: [{ address: "erin@x.com", name: "" }]
      } as ReplyData["bcc"],
      html: "<p>quoted body</p>"
    };
    const mount = await mountWriter({ replyData: reply });
    try {
      expect(ccInput(mount.container).value).toBe("carol@x.com, dave@x.com");
      expect(bccInput(mount.container).value).toBe("erin@x.com");
      const posted = await send(mount);
      expect(posted!.get("cc")).toBe("carol@x.com, dave@x.com");
      expect(posted!.get("bcc")).toBe("erin@x.com");
    } finally {
      await mount.teardown();
    }
  });
});
