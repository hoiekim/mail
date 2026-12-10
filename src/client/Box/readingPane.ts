/**
 * Widths at or above this read a mail beside the list instead of over it:
 * the rail and the accounts column (400px, shown from 1366px up), then a
 * list of at least 480px and a reading pane of 720px, in a 2 : 3 split of
 * the rest.
 */
export const READING_PANE_MIN_WIDTH = 1600;

/** Whether an open mail shows in a pane beside the list. */
export const hasReadingPane = (width: number): boolean =>
  width >= READING_PANE_MIN_WIDTH;
