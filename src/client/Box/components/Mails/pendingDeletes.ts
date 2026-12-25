/**
 * Deferred deletes, so a delete can be undone. The mail leaves the list at
 * once, but the request that removes it for good waits out the undo window.
 * Undo cancels it; closing the page sends every waiting delete straight away
 * (with `keepalive`, so it outlives the page) rather than dropping it.
 */

import type { WriteOutcome } from "./refusedWrites";

export const UNDO_WINDOW_MS = 6000;

type Run = () => void;

interface PendingEntry {
  timer: ReturnType<typeof setTimeout>;
  run: Run;
  cancel: (id: string) => void;
}

const pending = new Map<string, PendingEntry>();

/**
 * Run `run` once after `delay` with every id in the batch that was neither
 * cancelled nor replaced. Each id stays tracked individually for counts and Undo.
 */
export const scheduleDeleteBatch = (
  ids: string[],
  run: (ids: string[]) => void,
  delay: number = UNDO_WINDOW_MS
) => {
  const uniqueIds = [...new Set(ids)];
  if (!uniqueIds.length) return;
  const remaining = new Set(uniqueIds);
  let fired = false;
  const entry: PendingEntry = {
    timer: setTimeout(() => fire(), delay),
    run: () => fire(),
    cancel: (id: string) => {
      remaining.delete(id);
      if (!remaining.size) clearTimeout(entry.timer);
    }
  };
  const fire = () => {
    if (fired) return;
    fired = true;
    const due = [...remaining];
    remaining.clear();
    clearTimeout(entry.timer);
    due.forEach((id) => {
      if (pending.get(id) === entry) pending.delete(id);
    });
    if (due.length) run(due);
  };
  uniqueIds.forEach((id) => {
    cancelDelete(id);
    pending.set(id, entry);
  });
};

/** Run `run` after `delay` unless cancelled first. Replaces any earlier one for `id`. */
export const scheduleDelete = (
  id: string,
  run: Run,
  delay: number = UNDO_WINDOW_MS
) => scheduleDeleteBatch([id], () => run(), delay);

/** Cancel a waiting delete. Whether one was waiting. */
export const cancelDelete = (id: string): boolean => {
  const entry = pending.get(id);
  if (!entry) return false;
  pending.delete(id);
  entry.cancel(id);
  return true;
};

/** Run every waiting delete now. */
export const flushDeletes = () => {
  const entries = [...pending.values()];
  pending.clear();
  entries.forEach(({ timer, run }) => {
    clearTimeout(timer);
    run();
  });
};

export const pendingDeleteCount = () => pending.size;

/** Whether `id` is deleted but still inside its undo window. */
export const isPendingDelete = (id: string) => pending.has(id);

/**
 * Drops mail whose delete is waiting out its undo window. The server still
 * holds such mail until the window ends, so anything fetched in the meantime
 * would otherwise show a mail the user has just deleted.
 */
export const withoutPendingDeletes = <T extends { id: string }>(mails: T[]) =>
  pending.size ? mails.filter((m) => !pending.has(m.id)) : mails;

/** The request itself; `keepalive` lets it finish while the page unloads. */
export const sendDelete = (mailId: string): Promise<WriteOutcome> =>
  fetch(`/api/mails/${mailId}`, { method: "DELETE", keepalive: true })
    .then((response) => response.json() as Promise<WriteOutcome>)
    .catch((error: unknown) => ({
      status: "error",
      message: error instanceof Error ? error.message : "Network or parse error"
    }));

if (typeof window !== "undefined") {
  window.addEventListener("pagehide", flushDeletes);
}
