import { describe, it, expect } from "bun:test";
import { QueryClient } from "react-query";
import { REFUSED_FALLBACK, refetchMailData, refusalMessage } from "./refusedWrites";

describe("refusalMessage", () => {
  it("is null when every write landed", () => {
    expect(refusalMessage([{ status: "success" }, { status: "success" }])).toBeNull();
  });

  it("carries the first refusal's own message", () => {
    expect(
      refusalMessage([
        { status: "success" },
        { status: "failed", message: "not yours" },
        { status: "error", message: "offline" }
      ])
    ).toBe("not yours");
  });

  it("falls back when a refusal gives no reason", () => {
    expect(refusalMessage([{ status: "error" }])).toBe(REFUSED_FALLBACK);
  });
});

describe("refetchMailData", () => {
  it("evicts inactive thread, unified, and search caches without touching bodies or headers", () => {
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } }
    });
    const keys = {
      thread: "/api/mails/thread/m1",
      unified: "/api/mails/unified",
      unifiedSaved: "/api/mails/unified?saved=1",
      search: "/api/mails/search/budget",
      body: "/api/mails/body/m1",
      headers: "/api/mails/headers/maple@example.com"
    };
    queryClient.setQueryData(keys.thread, []);
    queryClient.setQueryData(keys.unified, []);
    queryClient.setQueryData(keys.unifiedSaved, []);
    queryClient.setQueryData(keys.search, []);
    queryClient.setQueryData(keys.body, { id: "m1" });
    queryClient.setQueryData(keys.headers, [{ id: "m1" }]);

    refetchMailData(queryClient);

    expect(queryClient.getQueryData(keys.thread)).toBeUndefined();
    expect(queryClient.getQueryData(keys.unified)).toBeUndefined();
    expect(queryClient.getQueryData(keys.unifiedSaved)).toBeUndefined();
    expect(queryClient.getQueryData(keys.search)).toBeUndefined();
    expect(queryClient.getQueryData(keys.body)).toEqual({ id: "m1" });
    expect(queryClient.getQueryData(keys.headers)).toEqual([{ id: "m1" }]);
  });
});
