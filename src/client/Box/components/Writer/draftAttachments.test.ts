import "fake-indexeddb/auto";
import { describe, it, expect, beforeEach } from "bun:test";
import {
  idbClearDraftAttachments,
  idbPutDraftAttachment
} from "client/lib/idbStore";
import {
  missingAttachmentNames,
  restoreDraftAttachments
} from "./draftAttachments";

const file = (name: string, text: string) =>
  new File([text], name, { type: "application/pdf" });

beforeEach(async () => {
  await idbClearDraftAttachments();
});

describe("restoreDraftAttachments", () => {
  it("reads back the stored files with their name, type and bytes", async () => {
    await idbPutDraftAttachment({ key: "1-0", file: file("a.txt", "alpha") });
    await idbPutDraftAttachment({ key: "1-1", file: file("b.txt", "beta") });

    const restored = await restoreDraftAttachments({
      "1-0": "a.txt",
      "1-1": "b.txt"
    });

    expect(Object.keys(restored).sort()).toEqual(["1-0", "1-1"]);
    expect(restored["1-0"].name).toBe("a.txt");
    expect(restored["1-0"].type).toBe("application/pdf");
    expect(await restored["1-0"].text()).toBe("alpha");
    expect(await restored["1-1"].text()).toBe("beta");
  });

  it("leaves out stored files the manifest does not name", async () => {
    await idbPutDraftAttachment({ key: "1-0", file: file("a.txt", "alpha") });
    await idbPutDraftAttachment({ key: "9-0", file: file("old.txt", "old") });

    const restored = await restoreDraftAttachments({ "1-0": "a.txt" });

    expect(Object.keys(restored)).toEqual(["1-0"]);
  });

  it("restores nothing for an empty manifest", async () => {
    await idbPutDraftAttachment({ key: "1-0", file: file("a.txt", "alpha") });
    expect(await restoreDraftAttachments({})).toEqual({});
  });
});

describe("missingAttachmentNames", () => {
  it("names the manifest entries with no file", () => {
    expect(
      missingAttachmentNames(
        { "1-0": "a.txt", "1-1": "b.txt", "1-2": "c.txt" },
        { "1-1": file("b.txt", "beta") }
      )
    ).toEqual(["a.txt", "c.txt"]);
  });

  it("is empty when every listed file is present", () => {
    expect(
      missingAttachmentNames({ "1-0": "a.txt" }, { "1-0": file("a.txt", "x") })
    ).toEqual([]);
  });
});
