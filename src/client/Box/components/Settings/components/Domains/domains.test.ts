import { describe, it, expect, beforeAll, afterAll, beforeEach, afterEach } from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { call } from "client";
import type {
  ApiResponse,
  DirectGetResponse,
  DomainEntry,
  DomainsGetResponse,
  MailServersGetResponse,
  SendingStatus
} from "client/common";

beforeAll(() => {
  GlobalRegistrator.register();
  // React 18 only lets `act` flush work when this flag is set.
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});
afterAll(() => GlobalRegistrator.unregister());

const claim = {
  name: "example.org",
  record: {
    type: "TXT" as const,
    host: "_mail-verification.example.org",
    value: "mail-verification=tok"
  },
  createdAt: "2026-01-01T00:00:00.000Z"
};

const ownName = {
  name: "alice.example.com",
  role: "owner" as const,
  owner: "alice",
  managedByServer: true,
  verifiedAt: null,
  viewers: []
};

const ownDomain = {
  ...ownName,
  name: "example.org",
  managedByServer: false,
  verifiedAt: "2026-01-02"
};

const spf = { type: "TXT", name: "example.org", value: "v=spf1 include:mailgun.org ~all" };
const dkim = { type: "TXT", name: "pic._domainkey.example.org", value: "k=rsa; p=MIIB" };

const unverified: SendingStatus = {
  name: "example.org",
  state: "unverified",
  records: [
    { ...spf, valid: "valid" },
    { ...dkim, valid: "invalid" }
  ]
};

const active: SendingStatus = {
  ...unverified,
  state: "active",
  records: unverified.records.map((record) => ({ ...record, valid: "valid" }))
};

let originalGet: typeof call.get;
let originalPost: typeof call.post;
let requested: string[];
let posted: { path: string; body: unknown }[];
let domains: DomainsGetResponse;
let mailServers: MailServersGetResponse;
/** What `GET /api/domains/example.org/sending` answers, or a promise of it to hold the answer back. */
let sending: ApiResponse<SendingStatus> | Promise<ApiResponse<SendingStatus>>;
/** What each `POST` answers, in turn. */
let postAnswers: ApiResponse<SendingStatus | DomainEntry>[];
/** What `GET /api/domains/example.org/direct` answers. */
let direct: ApiResponse<DirectGetResponse>;

const directRecords = {
  dkim: {
    type: "TXT",
    name: "out._domainkey.example.org",
    value: "v=DKIM1; k=rsa; p=MIIB",
    valid: "invalid" as const
  },
  spfTerm: "a:mail.example.com",
  spf: "invalid" as const
};

beforeEach(() => {
  originalGet = call.get;
  requested = [];
  domains = { zone: "example.com", domains: [ownName], claims: [], smtpDelivery: false };
  mailServers = { mailServers: [{ priority: 10, host: "mail.example.com" }] };
  call.get = (async (path: string) => {
    requested.push(path);
    if (path === "/api/domains") return { status: "success", body: domains };
    if (path === "/api/domains/mail-servers") return { status: "success", body: mailServers };
    if (path === "/api/domains/example.org/sending") return sending;
    if (path === "/api/domains/example.org/direct") return direct;
    return { status: "failed", message: `unexpected ${path}` };
  }) as typeof call.get;
  originalPost = call.post;
  posted = [];
  sending = { status: "success", body: unverified };
  direct = { status: "success", body: null };
  postAnswers = [];
  call.post = (async (path: string, body: unknown) => {
    posted.push({ path, body });
    return postAnswers.shift() ?? { status: "failed", message: `unexpected ${path}` };
  }) as typeof call.post;
});

afterEach(() => {
  call.get = originalGet;
  call.post = originalPost;
});

const mountDomains = async () => {
  const { createElement, act } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { QueryClient, QueryClientProvider } = await import("react-query");
  const { Context, IsOnlineProvider } = await import("client");
  const Domains = (await import("./index")).default;

  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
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
            { value: { refreshDomains: () => {} } as never },
            createElement(Domains)
          )
        )
      )
    );
  });
  for (let i = 0; i < 5; i++) {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  }

  /** Each record's fields as "Label: value" lines. */
  const records = (scope: ParentNode = container) =>
    Array.from(scope.querySelectorAll(".dns-record")).map((record) =>
      Array.from(record.querySelectorAll(":scope > div")).map(
        (row) => `${row.querySelector("dt")?.textContent}: ${row.querySelector("code")?.textContent}`
      )
    );

  /** Lets the page settle after something changed. */
  const settle = async () => {
    for (let i = 0; i < 5; i++) {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 0));
      });
    }
  };

  /** Presses the button in `scope` that reads `label`. */
  const press = async (scope: ParentNode, label: string) => {
    const button = Array.from(scope.querySelectorAll("button")).find(
      (candidate) => candidate.textContent === label
    );
    if (!button) throw new Error(`no ${label} button`);
    await act(async () => button.click());
    await settle();
  };

  /** The sending section, with each record's fields and what was found for it. */
  const sendingSection = () => {
    const section = container.querySelector(".domain-sending") as HTMLDetailsElement | null;
    const rows = Array.from(section?.querySelectorAll(".dns-record") ?? []).map((record) =>
      Array.from(record.querySelectorAll(":scope > div")).map((row) => {
        const value = row.querySelector("code")?.textContent ?? row.querySelector("dd")?.textContent;
        return `${row.querySelector("dt")?.textContent}: ${value}`;
      })
    );
    // The choice of how it sends is read on its own, below.
    const buttons = Array.from(section?.querySelectorAll("button") ?? [])
      .filter((button) => !button.closest(".domain-sends-via"))
      .map((button) => button.textContent)
      .filter((label) => label !== "Copy");
    const choice = Array.from(section?.querySelectorAll(".domain-sends-via button") ?? []).map(
      (button) => {
        const { textContent, disabled } = button as HTMLButtonElement;
        return `${textContent}${button.getAttribute("aria-pressed") === "true" ? " (chosen)" : ""}${disabled ? " (off)" : ""}`;
      }
    );
    return { section, rows, buttons, choice, text: section?.textContent ?? "" };
  };

  return {
    container,
    records,
    press,
    settle,
    sendingSection,
    teardown: async () => {
      await act(async () => root.unmount());
      container.remove();
      queryClient.clear();
    }
  };
};

describe("Settings › Domains", () => {
  it("lists both records a new domain needs, then the Verify button", async () => {
    domains = { ...domains, claims: [claim] };
    const { container, records, teardown } = await mountDomains();
    try {
      const steps = Array.from(container.querySelectorAll(".domain-steps > li"));
      expect(steps.map((step) => step.querySelector(".domain-step-title")?.textContent)).toEqual([
        "Prove the domain is yours",
        "Send its mail to this server"
      ]);
      expect(records()).toEqual([
        ["Type: TXT", "Name: _mail-verification", "Value: mail-verification=tok"],
        ["Type: MX", "Name: @", "Value: mail.example.com", "Priority: 10"]
      ]);
      // The whole name is there for a DNS host that wants it.
      expect(container.querySelector(".domain-tips")?.textContent).toContain(
        "_mail-verification.example.org"
      );
      const buttons = Array.from(container.querySelectorAll(".domain-setup button")).map(
        (button) => button.textContent
      );
      expect(buttons[buttons.length - 1]).toBe("Verify");
    } finally {
      await teardown();
    }
  });

  it("says where the MX record points when DNS could not be asked", async () => {
    domains = { ...domains, claims: [claim] };
    mailServers = { mailServers: null };
    const { container, records, teardown } = await mountDomains();
    try {
      expect(records()).toEqual([
        ["Type: TXT", "Name: _mail-verification", "Value: mail-verification=tok"]
      ]);
      const steps = container.querySelectorAll(".domain-steps > li");
      expect(steps[1].textContent).toContain(
        "points to the same mail server as example.com"
      );
    } finally {
      await teardown();
    }
  });

  it("keeps the MX record of a verified domain at hand", async () => {
    domains = {
      ...domains,
      domains: [
        ownName,
        { ...ownName, name: "example.org", managedByServer: false, verifiedAt: "2026-01-02" }
      ]
    };
    const { container, records, teardown } = await mountDomains();
    try {
      const details = container.querySelectorAll(".domain-dns");
      expect(details[0].querySelector("summary")?.textContent).toBe("Receiving");
      // The server's own name for the account has no record to set up.
      expect(details.length).toBe(1);
      expect(records(details[0])).toEqual([
        ["Type: MX", "Name: @", "Value: mail.example.com", "Priority: 10"]
      ]);
    } finally {
      await teardown();
    }
  });

  const kept = {
    record: claim.record,
    checkedAt: "2026-03-14T12:00:00.000Z",
    missingSince: null,
    releaseAt: null
  };

  /** The verification section, its records and its text. */
  const verificationOf = (container: HTMLElement) => {
    const section = container.querySelector(".domain-verification") as HTMLDetailsElement | null;
    const rows = Array.from(section?.querySelectorAll(".dns-record > div") ?? []).map((row) => {
      const value = row.querySelector("code")?.textContent ?? row.querySelector("dd")?.textContent;
      return `${row.querySelector("dt")?.textContent}: ${value}`;
    });
    return { section, rows, text: section?.textContent ?? "" };
  };

  it("keeps a verified domain's record in view, as one to keep in place", async () => {
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: kept }] };
    const { container, teardown } = await mountDomains();
    try {
      const { section, rows, text } = verificationOf(container);
      expect(section?.querySelector("summary")?.textContent).toBe("Verification");
      expect(section?.open).toBe(false);
      expect(rows).toEqual([
        "Type: TXT",
        "Name: _mail-verification",
        "Value: mail-verification=tok",
        "Status: Found"
      ]);
      expect(text).toContain("Keep this record in place: it shows example.org is still yours.");
      // Then how its mail comes here.
      const sections = Array.from(container.querySelectorAll(".domain-dns > summary"));
      expect(sections.map((summary) => summary.textContent)).toEqual(["Verification", "Receiving"]);
    } finally {
      await teardown();
    }
  });

  it("says a record not looked for yet is not checked", async () => {
    const unchecked = { ...kept, checkedAt: null };
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: unchecked }] };
    const { container, teardown } = await mountDomains();
    try {
      expect(verificationOf(container).rows).toContain("Status: Not checked yet");
    } finally {
      await teardown();
    }
  });

  it("warns, open, when the record has gone missing, and says by when to put it back", async () => {
    const missing = {
      ...kept,
      missingSince: "2026-03-01T12:00:00.000Z",
      releaseAt: "2026-03-15T12:00:00.000Z"
    };
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: missing }] };
    const { container, teardown } = await mountDomains();
    try {
      const { section, rows, text } = verificationOf(container);
      expect(section?.open).toBe(true);
      expect(rows).toContain("Status: Missing");
      expect(section?.querySelector(".domain-warning")?.textContent).toBe(
        "This record has been missing since March 1, 2026. Put it back by March 15, 2026, or " +
          "example.org is removed from your domains: new mail to it is refused, as if you had removed it."
      );
      expect(text).not.toContain("Keep this record in place");
    } finally {
      await teardown();
    }
  });

  it("checks the record now, and re-reads the list whatever it found", async () => {
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: kept }] };
    const refusal =
      "No TXT record _mail-verification.example.org with the value mail-verification=tok was found.";
    postAnswers = [
      { status: "failed", message: refusal },
      { status: "success", body: { ...ownDomain, verification: kept } } as never
    ];
    const { container, press, teardown } = await mountDomains();
    try {
      const reads = () => requested.filter((path) => path === "/api/domains").length;
      const before = reads();
      await press(verificationOf(container).section!, "Check now");
      expect(posted).toEqual([{ path: "/api/domains/record/check", body: { name: "example.org" } }]);
      // Under the button pressed, which may be far down the page.
      const { section } = verificationOf(container);
      expect(section?.querySelector("[role=alert]")?.textContent).toBe(refusal);
      expect(container.querySelectorAll("[role=alert]").length).toBe(1);
      expect(reads()).toBe(before + 1);

      await press(verificationOf(container).section!, "Check now");
      expect(container.querySelector("[role=alert]")).toBeNull();
      expect(verificationOf(container).section?.querySelector("[role=status]")?.textContent).toBe(
        "example.org's verification record is in place."
      );
      expect(reads()).toBe(before + 2);
    } finally {
      await teardown();
    }
  });

  it("keeps the section open when a check finds a missing record back", async () => {
    const missing = { ...kept, missingSince: "2026-03-01T12:00:00.000Z", releaseAt: "2026-03-15T12:00:00.000Z" };
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: missing }] };
    postAnswers = [{ status: "success", body: { ...ownDomain, verification: kept } } as never];
    const { container, press, teardown } = await mountDomains();
    try {
      expect(verificationOf(container).section?.open).toBe(true);
      // The re-read list has it in place again.
      domains = { ...domains, domains: [ownName, { ...ownDomain, verification: kept }] };
      await press(verificationOf(container).section!, "Check now");
      const { section, rows } = verificationOf(container);
      expect(rows).toContain("Status: Found");
      expect(section?.open).toBe(true);
      expect(section?.querySelector("[role=status]")?.textContent).toBe(
        "example.org's verification record is in place."
      );
    } finally {
      await teardown();
    }
  });

  it("opens the section when a check finds the record gone", async () => {
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: kept }] };
    const refusal = "No TXT record _mail-verification.example.org with the value mail-verification=tok was found.";
    postAnswers = [{ status: "failed", message: refusal }];
    const { container, press, teardown } = await mountDomains();
    try {
      expect(verificationOf(container).section?.open).toBe(false);
      const missing = { ...kept, missingSince: "2026-03-16T12:00:00.000Z", releaseAt: "2026-03-30T12:00:00.000Z" };
      domains = { ...domains, domains: [ownName, { ...ownDomain, verification: missing }] };
      await press(verificationOf(container).section!, "Check now");
      const { section, rows } = verificationOf(container);
      expect(rows).toContain("Status: Missing");
      expect(section?.open).toBe(true);
      expect(section?.querySelector("[role=alert]")?.textContent).toBe(refusal);
    } finally {
      await teardown();
    }
  });

  it("says at the top of the page why a domain the check released is gone", async () => {
    domains = { ...domains, domains: [ownName, { ...ownDomain, verification: kept }] };
    const released = "example.org's verification record was missing for 14 days, so it is no longer yours.";
    postAnswers = [{ status: "failed", message: released }];
    const { container, press, teardown } = await mountDomains();
    try {
      const section = verificationOf(container).section!;
      // The re-read list no longer has it.
      domains = { ...domains, domains: [ownName] };
      await press(section, "Check now");
      expect(verificationOf(container).section).toBeNull();
      const alerts = Array.from(container.querySelectorAll("[role=alert]"));
      expect(alerts.map((alert) => alert.textContent)).toEqual([released]);
      expect(alerts[0].closest(".domain-verification")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("shows no record to keep for a domain that has none, nor for one shared with the user", async () => {
    domains = {
      ...domains,
      domains: [
        ownName,
        ownDomain,
        { ...ownDomain, name: "shared.example", role: "viewer", owner: "bob", verification: kept }
      ]
    };
    const { container, teardown } = await mountDomains();
    try {
      expect(verificationOf(container).section).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("does not look up mail servers without a domain of the user's own", async () => {
    // Someone else's domain, shared read-only, has no record to show here.
    domains = {
      ...domains,
      domains: [
        ownName,
        { ...ownName, name: "shared.example", role: "viewer", owner: "bob", managedByServer: false }
      ]
    };
    const { teardown } = await mountDomains();
    try {
      expect(requested).toEqual(["/api/domains"]);
    } finally {
      await teardown();
    }
  });

  it("asks nothing about sending for the server's own name for the account", async () => {
    const { sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().section).toBeNull();
      expect(requested.filter((path) => path.endsWith("/sending"))).toEqual([]);
    } finally {
      await teardown();
    }
  });

  it("lists the records a domain needs to send, what Mailgun found, and the SPF tip", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    const { sendingSection, teardown } = await mountDomains();
    try {
      const { section, rows, buttons, text } = sendingSection();
      expect(requested).toContain("/api/domains/example.org/sending");
      expect(section?.open).toBe(true);
      expect(section?.querySelector("summary")?.textContent).toBe("Sending");
      expect(rows).toEqual([
        ["Type: TXT", "Name: @", `Value: ${spf.value}`, "Status: Found"],
        ["Type: TXT", "Name: pic._domainkey", `Value: ${dkim.value}`, "Status: Not found yet"]
      ]);
      expect(text).toContain("If example.org has one already, add include:mailgun.org to it");
      expect(buttons).toEqual(["Check now"]);
    } finally {
      await teardown();
    }
  });

  it("asks Mailgun to check now, and shows a domain that can send folded away", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    postAnswers = [{ status: "success", body: active }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      await press(sendingSection().section!, "Check now");
      expect(posted).toEqual([{ path: "/api/domains/sending/verify", body: { name: "example.org" } }]);
      const { section, rows, buttons, text } = sendingSection();
      expect(text).toContain("Mail from example.org goes out.");
      expect(rows.map((row) => row[3])).toEqual(["Status: Found", "Status: Found"]);
      expect(buttons).toEqual([]);
      expect(section?.open).toBe(false);
    } finally {
      await teardown();
    }
  });

  it("sets up sending for a domain Mailgun doesn't have yet", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    sending = { status: "success", body: { name: "example.org", state: "notAdded", records: [] } };
    postAnswers = [{ status: "success", body: unverified }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().text).toContain("Sending from example.org isn't set up yet.");
      expect(sendingSection().rows).toEqual([]);
      await press(sendingSection().section!, "Set up sending");
      expect(posted).toEqual([{ path: "/api/domains/sending", body: { name: "example.org" } }]);
      expect(sendingSection().rows.length).toBe(2);
      expect(sendingSection().buttons).toEqual(["Check now"]);
    } finally {
      await teardown();
    }
  });

  it("keeps what it showed and says why when Mailgun refuses", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    const refusal = "Mailgun could not be reached. Try again in a minute.";
    postAnswers = [{ status: "failed", message: refusal }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      await press(sendingSection().section!, "Check now");
      const { section, rows } = sendingSection();
      expect(section?.querySelector("[role=alert]")?.textContent).toBe(refusal);
      expect(rows.length).toBe(2);
    } finally {
      await teardown();
    }
  });

  it("says why sending can't be read, and offers to try again", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    const keyRefused = "This server's Mailgun key can only send mail, so it can't set up sending for your domain.";
    sending = { status: "failed", message: keyRefused };
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().text).toContain(keyRefused);
      expect(sendingSection().buttons).toEqual(["Try again"]);
      sending = { status: "success", body: unverified };
      await press(sendingSection().section!, "Try again");
      expect(sendingSection().rows.length).toBe(2);
    } finally {
      await teardown();
    }
  });
  it("lists the records for mail this server delivers itself until Mailgun sends", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    direct = { status: "success", body: directRecords };
    const { sendingSection, teardown } = await mountDomains();
    try {
      const { rows, text } = sendingSection();
      expect(text).toContain("Until Mailgun sends for example.org, this server delivers its mail itself.");
      expect(rows.slice(2)).toEqual([
        ["Type: TXT", "Name: out._domainkey", "Value: v=DKIM1; k=rsa; p=MIIB", "Status: Not found yet"],
        // One SPF record for both: Mailgun's include joins this server's name.
        ["Type: TXT", "Name: @", "Value: v=spf1 a:mail.example.com include:mailgun.org ~all", "Status: Not found yet"]
      ]);
      expect(text).toContain("This SPF record takes the place of Mailgun's above, with a:mail.example.com added");
    } finally {
      await teardown();
    }
  });

  it("lists them on their own when Mailgun can't be asked, and not once Mailgun sends", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    sending = { status: "failed", message: "Mailgun could not be reached. Try again in a minute." };
    direct = { status: "success", body: { ...directRecords, dkim: null, spf: "valid" } };
    postAnswers = [{ status: "success", body: active }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().rows).toEqual([
        ["Type: TXT", "Name: @", "Value: v=spf1 a:mail.example.com ~all", "Status: Found"]
      ]);
      expect(sendingSection().text).toContain("If example.org has one already, add a:mail.example.com to it");
      sending = { status: "success", body: unverified };
      await press(sendingSection().section!, "Try again");
      await press(sendingSection().section!, "Check now");
      expect(sendingSection().section?.querySelector(".direct-delivery")).toBeNull();
      expect(sendingSection().rows.length).toBe(2);
    } finally {
      await teardown();
    }
  });

  it("asks what direct delivery needs only once Mailgun has said it doesn't send yet", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    direct = { status: "success", body: directRecords };
    let answer: (response: ApiResponse<SendingStatus>) => void = () => {};
    sending = new Promise((resolve) => (answer = resolve));
    const { sendingSection, settle, teardown } = await mountDomains();
    try {
      expect(sendingSection().section?.querySelector(".direct-delivery")).toBeNull();
      expect(requested).not.toContain("/api/domains/example.org/direct");
      answer({ status: "success", body: active });
      await settle();
      expect(sendingSection().rows.length).toBe(2);
      expect(sendingSection().section?.querySelector(".direct-delivery")).toBeNull();
      expect(requested).not.toContain("/api/domains/example.org/direct");
    } finally {
      await teardown();
    }
  });

  it("says why it can't read what direct delivery needs, and offers to try again", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    direct = { status: "failed", message: "You can only set up sending for a domain you own." };
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      const block = () => sendingSection().section?.querySelector(".direct-delivery") as HTMLElement;
      expect(block().textContent).toContain("You can only set up sending for a domain you own.");
      direct = { status: "success", body: directRecords };
      await press(block(), "Try again");
      expect(sendingSection().rows.length).toBe(4);
    } finally {
      await teardown();
    }
  });

  it("drops what Mailgun refused once SMTP is chosen", async () => {
    domains = { ...domains, domains: [ownName, ownDomain], smtpDelivery: true };
    direct = { status: "success", body: directRecords };
    const refusal = "Mailgun could not be reached. Try again in a minute.";
    const chosen = { ...ownDomain, sendsVia: "smtp" as const };
    postAnswers = [
      { status: "failed", message: refusal },
      { status: "success", body: chosen },
      { status: "success", body: ownDomain }
    ];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      await press(sendingSection().section!, "Check now");
      expect(sendingSection().section?.querySelector("[role=alert]")?.textContent).toBe(refusal);
      domains = { ...domains, domains: [ownName, chosen] };
      await press(sendingSection().section!, "SMTP, from this server");
      const { section, choice } = sendingSection();
      expect(choice).toEqual(["Mailgun", "SMTP, from this server (chosen)"]);
      expect(section?.querySelector("[role=alert]")).toBeNull();
      // Nor does it come back with Mailgun.
      domains = { ...domains, domains: [ownName, ownDomain] };
      await press(sendingSection().section!, "Mailgun");
      expect(sendingSection().choice).toEqual(["Mailgun (chosen)", "SMTP, from this server"]);
      expect(sendingSection().section?.querySelector("[role=alert]")).toBeNull();
    } finally {
      await teardown();
    }
  });

  it("says why a domain set to SMTP lists no records when this server's settings can't be used", async () => {
    const unusable =
      "This server is set to deliver mail itself, but one of its settings can't be used, " +
      "so it sends through Mailgun for now, and a send Mailgun doesn't take fails. " +
        "Whoever runs it can find which in the server's log.";
    domains = { ...domains, domains: [ownName, { ...ownDomain, sendsVia: "smtp" }], smtpDelivery: true };
    direct = { status: "failed", message: unusable };
    const { sendingSection, teardown } = await mountDomains();
    try {
      const { section, rows, buttons, text } = sendingSection();
      expect(text).toContain(unusable);
      expect(rows).toEqual([]);
      expect(buttons).toEqual(["Try again"]);
      expect(section?.open).toBe(true);
      expect(requested.filter((path) => path.endsWith("/sending"))).toEqual([]);
    } finally {
      await teardown();
    }
  });

  it("says this server can't step in for a domain Mailgun doesn't send for yet, when its settings can't be used", async () => {
    const unusable =
      "This server can't deliver this domain's mail itself while one of its settings can't be used, " +
      "so its mail goes out only once Mailgun sends for it. Whoever runs this server can find which " +
      "setting in its log.";
    domains = { ...domains, domains: [ownName, ownDomain], smtpDelivery: true };
    direct = { status: "failed", message: unusable };
    const { sendingSection, teardown } = await mountDomains();
    try {
      const block = sendingSection().section?.querySelector(".direct-delivery") as HTMLElement | null;
      expect(block?.textContent).toContain(unusable);
      // Mailgun's own records still show above it.
      expect(sendingSection().rows.length).toBe(2);
      expect(sendingSection().buttons).toEqual(["Check now", "Try again"]);
    } finally {
      await teardown();
    }
  });

  it("offers Mailgun or SMTP for a domain, Mailgun chosen until its owner picks", async () => {
    domains = { ...domains, domains: [ownName, ownDomain], smtpDelivery: true };
    const { sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().choice).toEqual(["Mailgun (chosen)", "SMTP, from this server"]);
      expect(requested).toContain("/api/domains/example.org/sending");
    } finally {
      await teardown();
    }
  });

  it("chooses SMTP, then lists only what mail this server delivers itself needs", async () => {
    domains = { ...domains, domains: [ownName, ownDomain], smtpDelivery: true };
    direct = { status: "success", body: directRecords };
    const chosen = { ...ownDomain, sendsVia: "smtp" as const };
    postAnswers = [{ status: "success", body: chosen }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      // What the server lists once it has the choice.
      domains = { ...domains, domains: [ownName, chosen] };
      await press(sendingSection().section!, "SMTP, from this server");
      expect(posted).toEqual([{ path: "/api/domains/sends-via", body: { name: "example.org", via: "smtp" } }]);
      const { section, rows, buttons, choice, text } = sendingSection();
      expect(choice).toEqual(["Mailgun", "SMTP, from this server (chosen)"]);
      expect(text).toContain("This server delivers mail from example.org itself");
      expect(text).not.toContain("Until Mailgun sends");
      // No Mailgun include: Mailgun sends nothing for it.
      expect(rows).toEqual([
        ["Type: TXT", "Name: out._domainkey", "Value: v=DKIM1; k=rsa; p=MIIB", "Status: Not found yet"],
        ["Type: TXT", "Name: @", "Value: v=spf1 a:mail.example.com ~all", "Status: Not found yet"]
      ]);
      expect(buttons).toEqual([]);
      expect(section?.open).toBe(true);
    } finally {
      await teardown();
    }
  });

  it("asks Mailgun nothing for a domain that sends over SMTP, and folds it away once its records are in place", async () => {
    domains = {
      ...domains,
      domains: [ownName, { ...ownDomain, sendsVia: "smtp" }],
      smtpDelivery: true
    };
    direct = {
      status: "success",
      body: { ...directRecords, dkim: { ...directRecords.dkim, valid: "valid" }, spf: "valid" }
    };
    const { sendingSection, teardown } = await mountDomains();
    try {
      expect(requested).not.toContain("/api/domains/example.org/sending");
      expect(requested).toContain("/api/domains/example.org/direct");
      expect(sendingSection().rows.map((row) => row[3])).toEqual(["Status: Found", "Status: Found"]);
      expect(sendingSection().section?.open).toBe(false);
    } finally {
      await teardown();
    }
  });

  it("goes back to Mailgun", async () => {
    const chosen = { ...ownDomain, sendsVia: "smtp" as const };
    domains = { ...domains, domains: [ownName, chosen], smtpDelivery: true };
    direct = { status: "success", body: directRecords };
    postAnswers = [{ status: "success", body: { ...chosen, sendsVia: "mailgun" } }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      domains = { ...domains, domains: [ownName, { ...chosen, sendsVia: "mailgun" }] };
      await press(sendingSection().section!, "Mailgun");
      expect(posted).toEqual([{ path: "/api/domains/sends-via", body: { name: "example.org", via: "mailgun" } }]);
      expect(requested).toContain("/api/domains/example.org/sending");
      expect(sendingSection().buttons).toEqual(["Check now"]);
      expect(sendingSection().text).toContain("Until Mailgun sends for example.org");
    } finally {
      await teardown();
    }
  });

  it("says why the choice didn't take, and keeps what was chosen", async () => {
    domains = { ...domains, domains: [ownName, ownDomain], smtpDelivery: true };
    const refusal = "This domain's owner changed. Reload and try again.";
    postAnswers = [{ status: "failed", message: refusal }];
    const { press, sendingSection, teardown } = await mountDomains();
    try {
      await press(sendingSection().section!, "SMTP, from this server");
      const { section, choice } = sendingSection();
      expect(section?.querySelector(".domain-sends-via [role=alert]")?.textContent).toBe(refusal);
      expect(choice).toEqual(["Mailgun (chosen)", "SMTP, from this server"]);
    } finally {
      await teardown();
    }
  });

  it("doesn't offer SMTP while this server doesn't deliver mail itself", async () => {
    domains = { ...domains, domains: [ownName, ownDomain] };
    const { sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().choice).toEqual(["Mailgun (chosen)", "SMTP, from this server (off)"]);
      expect(sendingSection().text).toContain("This server doesn't deliver mail itself, so SMTP can't be chosen.");
    } finally {
      await teardown();
    }
  });

  it("says mail goes through Mailgun when SMTP was chosen but this server stopped delivering mail itself", async () => {
    domains = { ...domains, domains: [ownName, { ...ownDomain, sendsVia: "smtp" }] };
    const { sendingSection, teardown } = await mountDomains();
    try {
      expect(sendingSection().choice).toEqual(["Mailgun", "SMTP, from this server (chosen)"]);
      expect(sendingSection().text).toContain("so mail goes out through Mailgun");
      expect(requested).toContain("/api/domains/example.org/sending");
      expect(sendingSection().buttons).toEqual(["Check now"]);
    } finally {
      await teardown();
    }
  });

  it("lets the served zone's owner choose for every account, without asking Mailgun", async () => {
    const zone = { ...ownName, name: "example.com", sendsVia: "mailgun" as const };
    domains = { ...domains, domains: [ownName, zone], smtpDelivery: true };
    const { container, sendingSection, teardown } = await mountDomains();
    try {
      // Only the zone's: the account's own name sends as the zone does.
      expect(container.querySelectorAll(".domain-sending").length).toBe(1);
      const { choice, text, section } = sendingSection();
      expect(choice).toEqual(["Mailgun (chosen)", "SMTP, from this server"]);
      expect(text).toContain("This choice covers mail from every account on example.com.");
      expect(text).toContain("Mail from example.com goes out through Mailgun");
      expect(section?.open).toBe(false);
      expect(requested.filter((path) => path.endsWith("/sending"))).toEqual([]);
    } finally {
      await teardown();
    }
  });
});
