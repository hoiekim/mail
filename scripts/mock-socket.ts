import { EventEmitter } from "events";

/**
 * What `end()` does to a mock socket — each is a different model of how the
 * peer goes away, so the one a suite depends on is named at its call site.
 *
 * - `"destroy"`: a full close. `destroyed` is set and `close` is emitted
 *   synchronously, as a real socket with an empty write queue would.
 * - `"half-close"`: Node's write-side half-close. `writable` clears, while
 *   `destroyed` stays false and no `close` is emitted. `closeSocket` only
 *   forces `destroy()` after `CLOSE_FLUSH_TIMEOUT_MS`, so a server-initiated
 *   teardown leaves a real socket in this state for up to that long — the
 *   likeliest window for a queued command to be woken into.
 * - `"noop"`: `end()` changes nothing.
 */
export type MockSocketEnd = "destroy" | "half-close" | "noop";

export type MockSocket = EventEmitter & {
  writes: string[];
  timeouts: number[];
  writable: boolean;
  destroyed: boolean;
  paused: boolean;
  write: (data: string) => boolean;
  setTimeout: (ms: number) => void;
  pause: () => void;
  resume: () => void;
  destroy: () => void;
  end: () => void;
};

/**
 * A socket stand-in for driving `ImapRequestHandler` without a network:
 * records every write and `setTimeout` value, tracks pause state, and models
 * `end()` per `opts.end` (default `"destroy"`). `destroy()` only marks the
 * socket destroyed unless `opts.closeOnDestroy` also emits `close`.
 *
 * @example
 * const socket = makeMockSocket({ end: "half-close" });
 */
export const makeMockSocket = (
  opts: { end?: MockSocketEnd; closeOnDestroy?: boolean } = {}
): MockSocket => {
  const { end = "destroy", closeOnDestroy = false } = opts;
  const socket = new EventEmitter() as MockSocket;
  socket.writes = [];
  socket.timeouts = [];
  socket.writable = true;
  socket.destroyed = false;
  socket.paused = false;
  socket.write = (data: string) => {
    socket.writes.push(data);
    return true;
  };
  socket.setTimeout = (ms: number) => {
    socket.timeouts.push(ms);
  };
  socket.pause = () => {
    socket.paused = true;
  };
  socket.resume = () => {
    socket.paused = false;
  };
  socket.destroy = () => {
    socket.destroyed = true;
    if (closeOnDestroy) socket.emit("close");
  };
  socket.end = () => {
    if (end === "half-close") {
      socket.writable = false;
    } else if (end === "destroy") {
      socket.destroyed = true;
      socket.emit("close");
    }
  };
  return socket;
};
