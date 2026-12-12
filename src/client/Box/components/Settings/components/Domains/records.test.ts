import { describe, it, expect } from "bun:test";
import {
  directSpfRecordOf,
  mailRecordsOf,
  relativeName,
  sendingRecordsOf,
  spfIncludesOf,
  verificationRecordOf
} from "./records";

describe("relativeName", () => {
  it("writes the domain itself as @", () => {
    expect(relativeName("example.org", "example.org")).toBe("@");
  });

  it("drops the domain from a name under it", () => {
    expect(relativeName("_mail-verification.example.org", "example.org")).toBe(
      "_mail-verification"
    );
    expect(relativeName("a.b.example.org", "example.org")).toBe("a.b");
  });

  it("ignores case and a trailing dot", () => {
    expect(relativeName("_Mail-Verification.Example.org.", "example.ORG")).toBe(
      "_mail-verification"
    );
    expect(relativeName("example.org.", "Example.org")).toBe("@");
  });

  it("keeps a name that is not under the domain whole", () => {
    expect(relativeName("_mail-verification.other.org", "example.org")).toBe(
      "_mail-verification.other.org"
    );
    // Only a whole label matches: notexample.org is not under example.org.
    expect(relativeName("notexample.org", "example.org")).toBe("notexample.org");
  });
});

describe("verificationRecordOf", () => {
  it("names the TXT record relative to the claimed domain and keeps the whole name", () => {
    const record = verificationRecordOf({
      name: "example.org",
      record: {
        type: "TXT",
        host: "_mail-verification.example.org",
        value: "mail-verification=tok"
      },
      createdAt: "2026-01-01T00:00:00.000Z"
    });
    expect(record).toEqual({
      type: "TXT",
      name: "_mail-verification",
      fullName: "_mail-verification.example.org",
      value: "mail-verification=tok"
    });
  });
});

describe("mailRecordsOf", () => {
  it("gives the domain one MX record per mail server, in the order given", () => {
    expect(
      mailRecordsOf("example.org", [
        { priority: 10, host: "mail.example.com" },
        { priority: 20, host: "backup.example.com" }
      ])
    ).toEqual([
      {
        type: "MX",
        name: "@",
        fullName: "example.org",
        value: "mail.example.com",
        priority: 10
      },
      {
        type: "MX",
        name: "@",
        fullName: "example.org",
        value: "backup.example.com",
        priority: 20
      }
    ]);
  });

  it("gives no records without a mail server", () => {
    expect(mailRecordsOf("example.org", [])).toEqual([]);
  });
});

describe("sendingRecordsOf", () => {
  it("names each record the way DNS hosts take it, and keeps the whole name", () => {
    expect(
      sendingRecordsOf("example.org", [
        { type: "TXT", name: "example.org", value: "v=spf1 include:mailgun.org ~all", valid: "valid" },
        { type: "TXT", name: "pic._domainkey.example.org", value: "k=rsa; p=MIIB", valid: "unknown" },
        { type: "CNAME", name: "email.example.org", value: "mailgun.org", valid: "invalid" }
      ])
    ).toEqual([
      { type: "TXT", name: "@", fullName: "example.org", value: "v=spf1 include:mailgun.org ~all" },
      {
        type: "TXT",
        name: "pic._domainkey",
        fullName: "pic._domainkey.example.org",
        value: "k=rsa; p=MIIB"
      },
      { type: "CNAME", name: "email", fullName: "email.example.org", value: "mailgun.org" }
    ]);
  });
});

describe("spfIncludesOf", () => {
  it("gives what an SPF record adds, without its version or its all", () => {
    expect(spfIncludesOf({ type: "TXT", value: "v=spf1 include:mailgun.org ~all" })).toEqual([
      "include:mailgun.org"
    ]);
    expect(
      spfIncludesOf({ type: "txt", value: " V=SPF1 include:a.example ip4:192.0.2.1 -all " })
    ).toEqual(["include:a.example", "ip4:192.0.2.1"]);
  });

  it("gives nothing for any other record", () => {
    expect(spfIncludesOf({ type: "TXT", value: "k=rsa; p=MIIB" })).toEqual([]);
    expect(spfIncludesOf({ type: "CNAME", value: "v=spf1 include:mailgun.org ~all" })).toEqual([]);
    expect(spfIncludesOf({ type: "TXT", value: "v=spf10 include:x ~all" })).toEqual([]);
  });
});

describe("directSpfRecordOf", () => {
  it("names this server in the one SPF record, beside what Mailgun asks for", () => {
    expect(directSpfRecordOf("example.org", "a:mail.example.com", ["include:mailgun.org"])).toEqual({
      type: "TXT",
      name: "@",
      fullName: "example.org",
      value: "v=spf1 a:mail.example.com include:mailgun.org ~all"
    });
    expect(directSpfRecordOf("example.org", "a:mail.example.com", []).value).toBe(
      "v=spf1 a:mail.example.com ~all"
    );
    expect(
      directSpfRecordOf("example.org", "a:mail.example.com", ["A:Mail.Example.com", "mx"]).value
    ).toBe("v=spf1 a:mail.example.com mx ~all");
  });
});
