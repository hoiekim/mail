import { describe, it, expect } from "bun:test";
import { createFifoSemaphore, FifoSemaphoreResetError } from "./fifo-semaphore";

const nextTick = () => new Promise<void>((r) => setImmediate(r));

describe("acquireWithin", () => {
  it("takes a free slot without waiting", async () => {
    const semaphore = createFifoSemaphore(1);
    expect(await semaphore.acquireWithin(50)).toBe(0);
    expect(semaphore.inFlight()).toBe(1);
  });

  it("is granted once a slot frees up before the deadline", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();

    const queued = semaphore.acquireWithin(5000);
    await nextTick();
    semaphore.release();

    expect(await queued).not.toBeNull();
    expect(semaphore.inFlight()).toBe(1);
  });

  it("gives up with null when no slot frees up in time", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();

    expect(await semaphore.acquireWithin(10)).toBeNull();
    // Only the original holder — a refused caller must not have taken one.
    expect(semaphore.inFlight()).toBe(1);
  });

  /**
   * The reason the expired waiter is spliced off the queue rather than merely
   * resolved: `release` wakes a waiter by CALLING it, so a waiter left queued
   * takes a slot nobody is listening for and never returns it. Capacity would
   * then erode by one for the life of the process, one timeout at a time.
   */
  it("does not strand a slot on a waiter that gave up", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    expect(await semaphore.acquireWithin(10)).toBeNull();

    semaphore.release();
    await nextTick();

    expect(semaphore.inFlight()).toBe(0);
    expect(semaphore.tryAcquire()).toBe(true);
  });

  it("wakes waiters in arrival order across both acquire forms", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const woken: string[] = [];

    const first = semaphore.acquire().then(() => void woken.push("acquire"));
    const second = semaphore
      .acquireWithin(5000)
      .then(() => void woken.push("acquireWithin"));
    await nextTick();

    semaphore.release();
    await first;
    semaphore.release();
    await second;

    expect(woken).toEqual(["acquire", "acquireWithin"]);
  });
});

describe("tryAcquire", () => {
  it("takes slots up to capacity and refuses the next", () => {
    const semaphore = createFifoSemaphore(2);

    expect([semaphore.tryAcquire(), semaphore.tryAcquire(), semaphore.tryAcquire()]).toEqual([
      true,
      true,
      false,
    ]);
    expect(semaphore.inFlight()).toBe(2);
  });

  it("does not jump a queued waiter when a slot is handed over", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const queued = semaphore.acquire();
    await nextTick();

    semaphore.release();

    expect(semaphore.tryAcquire()).toBe(false);
    await queued;
    expect(semaphore.inFlight()).toBe(1);
  });
});

describe("acquire", () => {
  it("resolves 0 without queueing while a slot is free", async () => {
    const semaphore = createFifoSemaphore(1);
    expect(await semaphore.acquire()).toBe(0);
    expect(semaphore.inFlight()).toBe(1);
  });

  it("wakes queued waiters one per release, in arrival order", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const woken: string[] = [];
    const waiters = ["A", "B", "C"].map((name) =>
      semaphore.acquire().then(() => void woken.push(name))
    );
    await nextTick();

    const wokenAfterEachRelease: string[][] = [];
    for (let i = 0; i < waiters.length; i++) {
      semaphore.release();
      await nextTick();
      wokenAfterEachRelease.push([...woken]);
    }

    expect(wokenAfterEachRelease).toEqual([["A"], ["A", "B"], ["A", "B", "C"]]);
    expect(semaphore.inFlight()).toBe(1);
  });
});

describe("release", () => {
  it("is a no-op with nothing held, so the count never goes negative", () => {
    const semaphore = createFifoSemaphore(2);
    semaphore.release();

    expect(semaphore.inFlight()).toBe(0);
    expect([semaphore.tryAcquire(), semaphore.tryAcquire(), semaphore.tryAcquire()]).toEqual([
      true,
      true,
      false,
    ]);
  });

  it("keeps the count at the number of live holders through a hand-over", async () => {
    const semaphore = createFifoSemaphore(2);
    let holders = 0;
    const take = () => semaphore.acquire().then(() => void holders++);
    const counts: Array<[number, number]> = [];
    const record = async () => {
      await nextTick();
      counts.push([semaphore.inFlight(), holders]);
    };

    await take();
    await take();
    const queued = take();
    await record();

    semaphore.release();
    holders--;
    await queued;
    await record();

    semaphore.release();
    holders--;
    await record();

    expect(counts).toEqual([
      [2, 2],
      [2, 2],
      [1, 1],
    ]);
  });
});

describe("reset", () => {
  it("rejects a queued acquire instead of leaving it pending forever", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const queued = semaphore.acquire();
    await nextTick();

    semaphore.reset();

    await expect(queued).rejects.toBeInstanceOf(FifoSemaphoreResetError);
    expect(semaphore.inFlight()).toBe(0);
  });

  it("rejects a queued acquireWithin before its deadline", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const queued = semaphore.acquireWithin(60_000);
    await nextTick();

    semaphore.reset();

    await expect(queued).rejects.toBeInstanceOf(FifoSemaphoreResetError);
  });

  it("leaves no waiter behind for a later release to grant", async () => {
    const semaphore = createFifoSemaphore(1);
    semaphore.tryAcquire();
    const queued = semaphore.acquire().catch(() => {});
    await nextTick();
    semaphore.reset();
    await queued;

    semaphore.tryAcquire();
    semaphore.release();
    await nextTick();

    expect(semaphore.inFlight()).toBe(0);
  });
});
