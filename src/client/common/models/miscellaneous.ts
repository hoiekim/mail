import type { PushSubscription } from "web-push";

/**
 * ISO format string that represents specific date and time.
 * For example, `2023-07-20T08:35:00.00Z`
 */
export type DateString = string;

export type UserId = string;
export type Username = string;
export type BadgeCount = { count: number; latest?: Date };

// eslint-disable-next-line @typescript-eslint/no-explicit-any
export type Constructor<T = object> = new (...args: any[]) => T;

export type StoredPushSubscription = PushSubscription & {
  lastNotified: DateString;
};
