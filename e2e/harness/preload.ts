/**
 * Loaded before every test file (`bunfig.toml`). After each test it fails
 * that test for every request the server made to a fake of an outside
 * service that the real service would have refused (`contract.ts`), and for
 * every `expectViolation` no request met, even when the server coped with
 * the error it got back.
 */
import { afterEach } from "bun:test";
import { settleContracts } from "./contract";

afterEach(() => {
  const left = settleContracts();
  if (left.length) {
    throw new Error(
      `The server broke the contract of a service it calls (e2e/harness/contract.ts):\n${left.map((line) => `  - ${line}`).join("\n")}`
    );
  }
});
