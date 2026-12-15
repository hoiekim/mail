import type { MailServer, SendingRecord, VerificationRecord } from "client/common";

/** A DNS record to publish, in the fields a DNS host's form asks for. */
export interface DnsRecord {
  /** TXT, MX or CNAME. */
  type: string;
  /**
   * The name without the domain at its end, the way most DNS hosts take it:
   * they add the domain themselves. "@" is the domain itself.
   */
  name: string;
  /** The whole name, for a DNS host that asks for it. */
  fullName: string;
  value: string;
  /** MX records only: lower is tried first. */
  priority?: number;
}

/**
 * `host` written relative to `domain`: "@" for the domain itself, the labels
 * in front of it for a name under it, and `host` as it is for any other name.
 */
export const relativeName = (host: string, domain: string): string => {
  const name = host.toLowerCase().replace(/\.$/, "");
  const zone = domain.toLowerCase().replace(/\.$/, "");
  if (name === zone) return "@";
  if (name.endsWith(`.${zone}`)) return name.slice(0, -(zone.length + 1));
  return host;
};

/**
 * The TXT record that proves a domain is its owner's: a claim's, to add
 * before it is verified, or a verified domain's, to keep.
 */
export const verificationRecordOf = (entry: {
  name: string;
  record: VerificationRecord;
}): DnsRecord => ({
  type: entry.record.type,
  name: relativeName(entry.record.host, entry.name),
  fullName: entry.record.host,
  value: entry.record.value
});

/** The MX records that deliver `domain`'s mail to the same hosts as the served zone's. */
export const mailRecordsOf = (domain: string, mailServers: MailServer[]): DnsRecord[] =>
  mailServers.map(({ priority, host }) => ({
    type: "MX",
    name: "@",
    fullName: domain,
    value: host,
    priority
  }));

/** The records Mailgun needs before it sends for `domain`, named the same way. */
export const sendingRecordsOf = (domain: string, records: SendingRecord[]): DnsRecord[] =>
  records.map(({ type, name, value }) => ({
    type,
    name: relativeName(name, domain),
    fullName: name,
    value
  }));

/**
 * The mechanisms an SPF record (a TXT value starting `v=spf1`) adds, such as
 * `include:mailgun.org`: what a domain's own SPF record takes on instead, as
 * a domain may have only one. Empty for any other record.
 */
export const spfIncludesOf = (record: { type: string; value: string }): string[] => {
  const [version, ...terms] = record.value.trim().split(/\s+/);
  if (record.type.toUpperCase() !== "TXT" || version.toLowerCase() !== "v=spf1") return [];
  return terms.filter((term) => !/^[-~+?]?all$/i.test(term));
};

/**
 * The SPF record that lets this server deliver `domain`'s mail itself: one
 * that holds `term`, along with the mechanisms Mailgun's SPF record asks
 * for, since a domain may have only one.
 */
export const directSpfRecordOf = (domain: string, term: string, includes: string[]): DnsRecord => {
  const others = includes.filter((include) => include.toLowerCase() !== term.toLowerCase());
  return {
    type: "TXT",
    name: "@",
    fullName: domain,
    value: ["v=spf1", term, ...others, "~all"].join(" ")
  };
};
