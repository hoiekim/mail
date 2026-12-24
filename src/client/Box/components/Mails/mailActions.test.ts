import { describe, it, expect } from "bun:test";
import { MailHeaderData } from "client/common";
import { buildReplyData } from "./mailActions";

const address = (email: string, name = "") => ({ address: email, name });

const makeMail = (overrides: Partial<MailHeaderData> = {}) =>
  new MailHeaderData({
    id: "m1",
    read: true,
    saved: false,
    sent: false,
    date: "2026-01-02T03:04:05.000Z",
    subject: "Budget",
    from: { value: [address("alice@x.com", "Alice")], text: "Alice <alice@x.com>" },
    to: { value: [address("maple@example.com", "Maple")], text: "Maple" },
    cc: { value: [address("bob@x.com", "Bob")], text: "Bob" },
    bcc: { value: [address("carol@x.com", "Carol")], text: "Carol" },
    ...overrides
  });

describe("buildReplyData", () => {
  const domains = ["example.com", "other.example"];

  it("marks a received-mail forward with mode forward and preserves the own address", () => {
    const mail = makeMail();
    const out = buildReplyData(mail, "forward", domains, "fallback@example.com");
    expect(out.mode).toBe("forward");
    expect(out.to).toEqual({ address: "maple@example.com" });
    expect(out.from).toEqual(mail.from);
  });

  it("marks a sent-mail forward with mode forward, keeps own sender, and keeps original from for quoting", () => {
    const mail = makeMail({
      sent: true,
      from: { value: [address("maple@other.example", "Maple")], text: "Maple" },
      to: { value: [address("alice@x.com", "Alice")], text: "Alice" }
    });
    const out = buildReplyData(mail, "forward", domains, "fallback@example.com");
    expect(out.mode).toBe("forward");
    expect(out.to).toEqual({ address: "maple@other.example" });
    expect(out.from).toEqual(mail.from);
  });

  it("falls back to the selected account when a forwarded mail has no own-domain recipient", () => {
    const mail = makeMail({
      to: { value: [address("list@x.com")], text: "list@x.com" },
      cc: { value: [], text: "" },
      bcc: { value: [], text: "" }
    });
    const out = buildReplyData(mail, "forward", domains, "fallback@example.com");
    expect(out.mode).toBe("forward");
    expect(out.to).toEqual({ address: "fallback@example.com" });
  });

  it("keeps reply mode and recipients for received and sent mail", () => {
    const received = makeMail();
    const receivedReply = buildReplyData(received, "reply", domains, "fallback@example.com");
    expect(receivedReply.mode).toBe("reply");
    expect(receivedReply.to).toEqual({ address: "maple@example.com" });
    expect(receivedReply.from).toEqual(received.from);

    const sent = makeMail({
      sent: true,
      from: { value: [address("maple@example.com", "Maple")], text: "Maple" },
      to: { value: [address("alice@x.com", "Alice")], text: "Alice" }
    });
    const sentReply = buildReplyData(sent, "reply", domains, "fallback@example.com");
    expect(sentReply.mode).toBe("reply");
    expect(sentReply.to).toEqual({ address: "maple@example.com" });
    expect(sentReply.from).toEqual(sent.to);
  });
});
