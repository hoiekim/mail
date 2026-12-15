import { useQuery } from "react-query";

import type { DirectGetResponse, DirectRecords } from "client/common";
import { call } from "client";

import RecordFields from "./RecordFields";
import { directSpfRecordOf, sendingRecordsOf } from "./records";

/** Where the records for mail this server delivers itself are read. */
export const directUrl = (name: string) => `/api/domains/${encodeURIComponent(name)}/direct`;

/** The records `name` needs for mail this server delivers itself; null when it doesn't. */
export const useDirectRecords = (name: string, enabled = true) => {
  const url = directUrl(name);
  return useQuery<DirectRecords | null>(
    url,
    async () => {
      const { status, body, message } = await call.get<DirectGetResponse>(url);
      if (status === "success") return body ?? null;
      throw new Error(message || "Couldn't read what this server needs to deliver mail itself.");
    },
    { enabled, retry: false, refetchOnWindowFocus: false, refetchInterval: false }
  );
};

/** Whether DNS has every record the domain needs for mail this server delivers. */
export const directRecordsInPlace = (records: DirectRecords) =>
  records.spf === "valid" && (records.dkim === null || records.dkim.valid === "valid");

interface Props {
  /** A domain the user owns that chooses how it sends: outside the server's own zone, or the zone. */
  name: string;
  /** Its owner chose to send over SMTP, rather than this server stepping in for Mailgun. */
  chosen?: boolean;
  /** What Mailgun's SPF record for the domain asks for, such as `include:mailgun.org`. */
  spfIncludes: string[];
  isOnline: boolean;
  offlineTitle?: string;
}

/**
 * The records a domain needs while this server delivers its mail itself,
 * because its owner chose SMTP or Mailgun doesn't send for it yet: nothing
 * when the server doesn't.
 */
const DirectDelivery = ({ name, chosen, spfIncludes, isOnline, offlineTitle }: Props) => {
  const query = useDirectRecords(name);

  if (query.error) {
    const message = query.error instanceof Error ? query.error.message : null;
    return (
      <div className="direct-delivery">
        <p className="domain-setup-note">
          {message || "Couldn't read what this server needs to deliver mail itself."}
        </p>
        <button
          className="text-button"
          disabled={!isOnline || query.isFetching}
          title={offlineTitle}
          onClick={() => query.refetch()}
        >
          Try again
        </button>
      </div>
    );
  }
  const records = query.data;
  if (!records) return null;
  const spf = directSpfRecordOf(name, records.spfTerm, spfIncludes);
  return (
    <div className="direct-delivery">
      <p className="domain-setup-note">
        {chosen ? (
          <>
            This server delivers mail from {name} itself, straight to each recipient&apos;s
            mail server. So that those servers trust it, add these records:
          </>
        ) : (
          <>
            Until Mailgun sends for {name}, this server delivers its mail itself. So that the
            servers it delivers to trust that mail, add these too:
          </>
        )}
      </p>
      {records.dkim ? (
        <RecordFields record={sendingRecordsOf(name, [records.dkim])[0]} check={records.dkim.valid} />
      ) : null}
      <RecordFields record={spf} check={records.spf} />
      <ul className="domain-tips">
        <li>
          {spfIncludes.length > 0 ? (
            <>
              This SPF record takes the place of Mailgun&apos;s above, with{" "}
              <code>{records.spfTerm}</code> added: a domain can have only one.
            </>
          ) : (
            <>
              A domain can have only one SPF record. If {name} has one already, add{" "}
              <code>{records.spfTerm}</code> to it, before the <code>all</code> at its end,
              instead of adding a second.
            </>
          )}
        </li>
      </ul>
    </div>
  );
};

export default DirectDelivery;
