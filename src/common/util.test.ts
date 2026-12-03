import { describe, it, expect } from "bun:test";
import { isUuid } from "./util";

const VALID = "3f2b8c1e-9a4d-4e7f-8b6a-1c2d3e4f5a6b";

describe("isUuid", () => {
  it("accepts canonical lowercase, uppercase and mixed-case UUIDs", () => {
    const inputs = [
      VALID,
      VALID.toUpperCase(),
      "3F2b8C1e-9A4d-4E7f-8B6a-1C2d3E4f5A6b",
      "00000000-0000-0000-0000-000000000000",
      crypto.randomUUID(),
    ];
    expect(inputs.map(isUuid)).toEqual(inputs.map(() => true));
  });

  it("rejects strings that differ from a valid UUID by one defect", () => {
    const inputs = [
      VALID.slice(0, -1),
      `${VALID}0`,
      VALID.replace("3f2b", "3g2b"),
      VALID.replace("-9a4d", "_9a4d"),
      VALID.replaceAll("-", ""),
      "3f2b8c1e9-a4d-4e7f-8b6a-1c2d3e4f5a6b",
      ` ${VALID}`,
      `${VALID} `,
      `${VALID}\n`,
      `{${VALID}}`,
      `urn:uuid:${VALID}`,
      `${VALID}' OR '1'='1`,
      "",
    ];
    expect(inputs.map(isUuid)).toEqual(inputs.map(() => false));
  });

  it("rejects non-string inputs, including ones that stringify to a UUID", () => {
    const inputs: unknown[] = [
      undefined,
      null,
      0,
      123,
      true,
      [VALID],
      { toString: () => VALID },
      new String(VALID),
    ];
    expect(inputs.map(isUuid)).toEqual(inputs.map(() => false));
  });
});
