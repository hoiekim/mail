/**
 * Select mode for the mail list: which rows are picked, and what the bulk
 * bar offers for them. A row is known by its newest message's id, the same
 * key the list renders it under.
 */

import { Category, canMarkSpam } from "client";
import type { Conversation } from "./conversations";

/** The row's key in the selection. */
export const rowKey = (conversation: Conversation): string =>
  conversation.latest.id;

/** `selected` with `key` added, or taken out when it was there. */
export const toggleKey = (
  selected: ReadonlySet<string>,
  key: string
): Set<string> => {
  const next = new Set(selected);
  if (next.has(key)) next.delete(key);
  else next.add(key);
  return next;
};

/**
 * A shift-click: every row from the last one clicked (`from`) to this one
 * (`to`), in either direction, takes the state this click gives `to`.
 */
export const selectRange = (
  selected: ReadonlySet<string>,
  keys: readonly string[],
  from: number,
  to: number,
  value: boolean
): Set<string> => {
  const next = new Set(selected);
  const [start, end] = from <= to ? [from, to] : [to, from];
  keys.slice(Math.max(0, start), end + 1).forEach((key) => {
    if (value) next.add(key);
    else next.delete(key);
  });
  return next;
};

/** The rows of `rows` that are selected, in list order. */
export const selectedRows = (
  rows: readonly Conversation[],
  selected: ReadonlySet<string>
): Conversation[] => rows.filter((row) => selected.has(rowKey(row)));

export interface BulkState {
  count: number;
  /** Mark read has something to do. */
  anyUnread: boolean;
  /** Every selected row is saved, so the star action unsaves. */
  allSaved: boolean;
  /** At least one selected message may be moved to or from spam here. */
  canToggleSpam: boolean;
}

/** What the bulk bar offers for `rows` in the `category` list. */
export const bulkState = (
  rows: readonly Conversation[],
  category: Category
): BulkState => ({
  count: rows.length,
  anyUnread: rows.some((row) => row.unread),
  allSaved: rows.length > 0 && rows.every((row) => row.saved),
  canToggleSpam: rows.some((row) =>
    row.mails.some((mail) => canMarkSpam(mail, category))
  )
});

/** The Undo toast's text once `rows` are deleted. */
export const deletedMessage = (
  rows: readonly Conversation[],
  category: Category
): string => {
  if (rows.length === 1) {
    return rows[0].mails.length > 1 ? "Conversation deleted." : "Mail deleted.";
  }
  // Search lists messages one by one; a folder lists conversations.
  const noun = category === Category.Search ? "mails" : "conversations";
  return `${rows.length} ${noun} deleted.`;
};

/** The bulk bar's label: how many rows are picked. */
export const selectionLabel = (count: number): string =>
  count ? `${count} selected` : "Select mail";
