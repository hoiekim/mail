/**
 * Contract violations: requests the server made to a fake of an outside
 * service (Mailgun, the Discord alarm webhook, the OpenID Connect provider, a
 * push service) that the real service would refuse. Each fake checks every
 * request the way its real service does, answers a violating one with that
 * service's error, and records it here; `preload.ts` fails the test that was
 * running when any is left over, even if the server coped with the error.
 *
 * A test that makes the server send a malformed request on purpose says so
 * first, with `expectViolation`.
 */

export interface ContractViolation {
  /** The service the fake stands in for. */
  service: string;
  /** `METHOD /path` of the request. */
  request: string;
  /** What the real service would refuse it for. */
  problems: string[];
}

interface Expectation {
  service: string;
  problem: RegExp;
  met: boolean;
}

const violations: ContractViolation[] = [];
const expectations: Expectation[] = [];

/** Records a refused request. A fake calls this when its checks find problems. */
export const reportViolation = (violation: ContractViolation) => {
  const expected = expectations.find(
    (expectation) =>
      expectation.service === violation.service &&
      violation.problems.some((problem) => expectation.problem.test(problem))
  );
  if (expected) {
    expected.met = true;
    return;
  }
  violations.push(violation);
};

/**
 * Lets the current test's requests to `service` violate its contract in a
 * way matching `problem`, and fails the test if none does.
 *
 * ```ts
 * expectViolation("Mailgun", /'to' parameter is missing/);
 * ```
 */
export const expectViolation = (service: string, problem: RegExp) => {
  expectations.push({ service, problem, met: false });
};

/** What is left at the end of a test: unexpected violations and unmet expectations. Clears both. */
export const settleContracts = (): string[] => {
  const left = [
    ...violations.map((v) => `${v.service} would refuse ${v.request}: ${v.problems.join("; ")}`),
    ...expectations
      .filter((e) => !e.met)
      .map((e) => `no request to ${e.service} violated its contract as expected (${e.problem})`),
  ];
  violations.length = 0;
  expectations.length = 0;
  return left;
};
