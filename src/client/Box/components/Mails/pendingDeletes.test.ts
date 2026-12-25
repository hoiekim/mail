import { describe, it, expect, afterEach } from "bun:test";
import {
  cancelDelete,
  flushDeletes,
  pendingDeleteCount,
  scheduleDelete,
  scheduleDeleteBatch,
  withoutPendingDeletes
} from "./pendingDeletes";

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

afterEach(() => flushDeletes());

describe("pending deletes", () => {
  it("runs the delete once the undo window passes", async () => {
    const runs: string[] = [];
    scheduleDelete("a", () => runs.push("a"), 10);
    expect(runs).toEqual([]);
    await wait(30);
    expect(runs).toEqual(["a"]);
    expect(pendingDeleteCount()).toBe(0);
  });

  it("never runs a cancelled delete", async () => {
    const runs: string[] = [];
    scheduleDelete("a", () => runs.push("a"), 10);
    expect(cancelDelete("a")).toBe(true);
    await wait(30);
    expect(runs).toEqual([]);
    expect(cancelDelete("a")).toBe(false);
  });

  it("flush runs every waiting delete immediately, once", async () => {
    const runs: string[] = [];
    scheduleDelete("a", () => runs.push("a"), 1000);
    scheduleDelete("b", () => runs.push("b"), 1000);
    flushDeletes();
    expect(runs.sort()).toEqual(["a", "b"]);
    await wait(10);
    flushDeletes();
    expect(runs.length).toBe(2);
  });

  it("rescheduling the same mail replaces the earlier delete", async () => {
    const runs: string[] = [];
    scheduleDelete("a", () => runs.push("first"), 10);
    scheduleDelete("a", () => runs.push("second"), 10);
    await wait(30);
    expect(runs).toEqual(["second"]);
  });

  it("fires a batch once with all pending ids after the delay", async () => {
    const batches: string[][] = [];
    scheduleDeleteBatch(["a", "b", "a"], (ids) => batches.push(ids), 10);
    expect(pendingDeleteCount()).toBe(2);
    await wait(30);
    expect(batches).toEqual([["a", "b"]]);
    expect(pendingDeleteCount()).toBe(0);
  });

  it("flushes a batch once with all pending ids", async () => {
    const batches: string[][] = [];
    scheduleDeleteBatch(["a", "b"], (ids) => batches.push(ids), 1000);
    flushDeletes();
    expect(batches).toEqual([["a", "b"]]);
    await wait(10);
    flushDeletes();
    expect(batches.length).toBe(1);
  });

  it("keeps the remaining id when one id in a batch is cancelled or replaced", async () => {
    const batches: string[][] = [];
    const single: string[] = [];
    scheduleDeleteBatch(["a", "b"], (ids) => batches.push(ids), 10);
    scheduleDelete("a", () => single.push("a"), 10);
    expect(pendingDeleteCount()).toBe(2);
    await wait(30);
    expect(batches).toEqual([["b"]]);
    expect(single).toEqual(["a"]);
    expect(pendingDeleteCount()).toBe(0);
  });

  it("never fires a batch when every id in it is cancelled", async () => {
    const batches: string[][] = [];
    scheduleDeleteBatch(["a", "b"], (ids) => batches.push(ids), 10);
    expect(cancelDelete("a")).toBe(true);
    expect(cancelDelete("b")).toBe(true);
    expect(pendingDeleteCount()).toBe(0);
    await wait(30);
    expect(batches).toEqual([]);
  });
});

describe("withoutPendingDeletes", () => {
  it("drops mail inside its undo window and keeps the rest", () => {
    scheduleDelete("a", () => {}, 1000);
    expect(
      withoutPendingDeletes([{ id: "a" }, { id: "b" }]).map((m) => m.id)
    ).toEqual(["b"]);
    cancelDelete("a");
    expect(withoutPendingDeletes([{ id: "a" }]).map((m) => m.id)).toEqual(["a"]);
  });
});
