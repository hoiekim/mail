/**
 * A bounded-concurrency FIFO gate: up to `capacity` acquires proceed
 * immediately, further acquires queue and are woken in arrival order as
 * slots free up. Shared by the IMAP body and command budgets and by the SMTP
 * DATA budget, which differ only in what they gate, how long they are willing
 * to wait, and how they report wait time.
 */
export interface FifoSemaphore {
  /** Resolves once a slot is held. Resolves to the number of ms spent waiting (0 if a slot was free). */
  acquire(): Promise<number>;
  /**
   * Like {@link acquire}, but gives up after `timeoutMs` and resolves `null`
   * instead of holding a slot. For a caller whose peer will not wait
   * indefinitely — an SMTP sender behind a socket timeout — where queueing
   * past the deadline would hand back a slot nobody is still listening for.
   */
  acquireWithin(timeoutMs: number): Promise<number | null>;
  /** Synchronously take a slot if one is free; `false` means the caller must `acquire()` and wait. */
  tryAcquire(): boolean;
  release(): void;
  readonly capacity: number;
  inFlight(): number;
  /** Forgets every slot and rejects every queued acquire with {@link FifoSemaphoreResetError}. For tests. */
  reset(): void;
}

export class FifoSemaphoreResetError extends Error {
  constructor() {
    super("semaphore was reset while this acquire was queued");
  }
}

interface Waiter {
  grant: () => void;
  abandon: () => void;
}

export const createFifoSemaphore = (capacity: number): FifoSemaphore => {
  let inFlight = 0;
  const waitQueue: Waiter[] = [];

  const tryAcquire = (): boolean => {
    if (inFlight >= capacity) return false;
    inFlight++;
    return true;
  };

  const acquire = async (): Promise<number> => {
    if (tryAcquire()) return 0;
    const start = performance.now();
    await new Promise<void>((resolve, reject) => {
      waitQueue.push({
        grant: () => {
          inFlight++;
          resolve();
        },
        abandon: () => reject(new FifoSemaphoreResetError()),
      });
    });
    return performance.now() - start;
  };

  const acquireWithin = async (timeoutMs: number): Promise<number | null> => {
    if (tryAcquire()) return 0;
    const start = performance.now();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const granted = await new Promise<boolean>((resolve, reject) => {
      const waiter: Waiter = {
        grant: () => {
          clearTimeout(timer);
          inFlight++;
          resolve(true);
        },
        abandon: () => {
          clearTimeout(timer);
          reject(new FifoSemaphoreResetError());
        },
      };
      waitQueue.push(waiter);
      timer = setTimeout(() => {
        const queued = waitQueue.indexOf(waiter);
        // Already woken: the slot is held and `waiter` has resolved, so
        // expiring here would strand it. `release` wakes a waiter by granting
        // it, which is why presence in the queue is what says "not yet
        // granted" — and why the waiter must be dequeued before giving up,
        // or a later `release` would hand it a slot never returned.
        if (queued === -1) return;
        waitQueue.splice(queued, 1);
        resolve(false);
      }, timeoutMs);
    });
    return granted ? performance.now() - start : null;
  };

  const release = (): void => {
    // Floored only so the count never goes negative. While slots are held a
    // count cannot tell an unmatched release from a matched one, so an extra
    // release then hands a waiter a slot nobody returned: callers must pair
    // every release with exactly one acquire.
    if (inFlight === 0) return;
    inFlight--;
    waitQueue.shift()?.grant();
  };

  return {
    acquire,
    acquireWithin,
    tryAcquire,
    release,
    capacity,
    inFlight: () => inFlight,
    reset: () => {
      inFlight = 0;
      for (const waiter of waitQueue.splice(0)) waiter.abandon();
    },
  };
};
