import { describe, it, expect, beforeAll, afterAll, beforeEach, afterEach } from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import { call } from "client";
import type { DomainsGetResponse, MailServersGetResponse } from "client/common";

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

let originalGet: typeof call.get;
let requested: string[];
let domains: DomainsGetResponse;
let mailServers: MailServersGetResponse;

beforeEach(() => {
  originalGet = call.get;
  requested = [];
  domains = { zone: "example.com", domains: [ownName], claims: [] };
  mailServers = { mailServers: [{ priority: 10, host: "mail.example.com" }] };
  call.get = (async (path: string) => {
    requested.push(path);
    if (path === "/api/domains") return { status: "success", body: domains };
    if (path === "/api/domains/mail-servers") return { status: "success", body: mailServers };
    return { status: "failed", message: `unexpected ${path}` };
  }) as typeof call.get;
});

afterEach(() => {
  call.get = originalGet;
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

  return {
    container,
    records,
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
      // The server's own name for the account has no record to set up.
      expect(details.length).toBe(1);
      expect(records(details[0])).toEqual([
        ["Type: MX", "Name: @", "Value: mail.example.com", "Priority: 10"]
      ]);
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
});
