import { useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "react-query";

import type {
  ApiResponse,
  SendingGetResponse,
  SendingPostBody,
  SendingPostResponse,
  SendingStatus,
  SendsVia as SendsViaChoice
} from "client/common";
import { call } from "client";

import DirectDelivery, { directRecordsInPlace, useDirectRecords } from "./DirectDelivery";
import SendsVia from "./SendsVia";
import RecordFields from "./RecordFields";
import { sendingRecordsOf, spfIncludesOf } from "./records";

/** Where a domain's sending setup is read. */
export const sendingUrl = (name: string) => `/api/domains/${encodeURIComponent(name)}/sending`;
const addUrl = "/api/domains/sending";
const checkUrl = "/api/domains/sending/verify";

interface Props {
  /** A domain the user owns that chooses how it sends: outside the server's own zone, or the zone. */
  name: string;
  /** It is the served zone, whose choice every account's name under it sends by. */
  isZone: boolean;
  /** How its owner chose to send its mail; Mailgun when not told. */
  sendsVia?: SendsViaChoice;
  /** This server delivers mail itself, so SMTP can be chosen. */
  smtpDelivery: boolean;
  isOnline: boolean;
  offlineTitle?: string;
}

/**
 * How mail from one of the user's own domains goes out, and the DNS records
 * that need to be in place for it: Mailgun's, or the ones for mail this
 * server delivers itself.
 */
const Sending = ({ name, isZone, sendsVia, smtpDelivery, isOnline, offlineTitle }: Props) => {
  const url = sendingUrl(name);
  const queryClient = useQueryClient();
  const [error, setError] = useState<string | null>(null);

  // SMTP goes out only while this server delivers mail itself; otherwise the
  // server sends through Mailgun, as before the choice.
  const viaSmtp = sendsVia === "smtp" && smtpDelivery;
  // The zone's Mailgun domain is the server's own, which its operator sets up.
  const asksMailgun = !viaSmtp && !isZone;

  const query = useQuery<SendingStatus>(
    url,
    async () => {
      const { status, body, message } = await call.get<SendingGetResponse>(url);
      if (status === "success" && body) return body;
      throw new Error(message || "Couldn't read how sending is set up.");
    },
    { enabled: asksMailgun, retry: false, refetchOnWindowFocus: false, refetchInterval: false }
  );
  const direct = useDirectRecords(name, viaSmtp);

  // What Mailgun answered to Set up sending or Check now stops applying once
  // the domain stops asking Mailgun.
  useEffect(() => {
    if (!asksMailgun) setError(null);
  }, [asksMailgun]);

  // Mailgun's answer replaces what the page shows only once it arrived.
  const settle = (res: ApiResponse<SendingPostResponse>) => {
    if (res.status === "success" && res.body) {
      setError(null);
      queryClient.setQueryData(url, res.body);
      return;
    }
    setError(res.message || "Something went wrong. Try again.");
  };

  const add = useMutation(
    () => call.post<SendingPostResponse, SendingPostBody>(addUrl, { name }),
    { onSuccess: settle }
  );
  const check = useMutation(
    () => call.post<SendingPostResponse, SendingPostBody>(checkUrl, { name }),
    { onSuccess: settle }
  );
  const disabled = add.isLoading || check.isLoading || !isOnline;

  const renderRecords = (status: SendingStatus) => {
    const spf = status.records.map(spfIncludesOf).find((includes) => includes.length > 0);
    return (
      <>
        {sendingRecordsOf(name, status.records).map((record, index) => (
          <RecordFields
            key={`${record.type} ${record.fullName} ${record.value}`}
            record={record}
            check={status.records[index].valid}
          />
        ))}
        {spf ? (
          <ul className="domain-tips">
            <li>
              A domain can have only one SPF record: a TXT record whose value starts with{" "}
              <code>v=spf1</code>. If {name} has one already, add{" "}
              {spf.map((term, index) => (
                <span key={term}>
                  {index > 0 ? " " : null}
                  <code>{term}</code>
                </span>
              ))}{" "}
              to it, before the <code>all</code> at its end, instead of adding a second.
            </li>
          </ul>
        ) : null}
      </>
    );
  };

  const renderStatus = () => {
    if (query.isLoading || query.isIdle) {
      return <p className="domain-setup-note">Checking whether {name} can send…</p>;
    }
    if (query.error || !query.data) {
      const message = query.error instanceof Error ? query.error.message : null;
      return (
        <>
          <p className="domain-setup-note">{message || "Couldn't read how sending is set up."}</p>
          <button
            className="text-button"
            disabled={disabled || query.isFetching}
            title={offlineTitle}
            onClick={() => query.refetch()}
          >
            Try again
          </button>
        </>
      );
    }
    const status = query.data;
    switch (status.state) {
      case "notAdded":
        return (
          <>
            <p className="domain-setup-note">
              Sending from {name} isn&apos;t set up yet. Setting it up lists the records to
              add for it.
            </p>
            <button
              className="text-button"
              disabled={disabled}
              title={offlineTitle}
              onClick={() => add.mutate()}
            >
              Set up sending
            </button>
          </>
        );
      case "disabled":
        return (
          <p className="domain-setup-note">
            Mailgun has stopped sending for {name}. Whoever runs this server can see why in
            Mailgun.
          </p>
        );
      case "active":
        return (
          <>
            <p className="domain-setup-note">
              Mail from {name} goes out. Keep these records in place:
            </p>
            {renderRecords(status)}
          </>
        );
      case "unverified":
        return (
          <>
            <p className="domain-setup-note">
              To send from {name}, add these records too. Mailgun looks for them on its
              own every so often; <b>Check now</b> asks it to look at once.
            </p>
            {renderRecords(status)}
            <button
              className="text-button"
              disabled={disabled}
              title={offlineTitle}
              onClick={() => check.mutate()}
            >
              {check.isLoading ? "Checking…" : "Check now"}
            </button>
          </>
        );
      default:
        return null;
    }
  };

  const renderChosen = () => {
    if (viaSmtp) {
      return (
        <DirectDelivery
          name={name}
          chosen
          spfIncludes={[]}
          isOnline={isOnline}
          offlineTitle={offlineTitle}
        />
      );
    }
    if (isZone) {
      return (
        <p className="domain-setup-note">
          Mail from {name} goes out through Mailgun, as whoever runs this server set it up.
        </p>
      );
    }
    return renderStatus();
  };

  // Open while something is left to set up.
  const open = viaSmtp
    ? !direct.data || !directRecordsInPlace(direct.data)
    : !isZone && query.data?.state !== "active";

  return (
    <details className="domain-sending" open={open}>
      <summary>Sending</summary>
      <SendsVia
        name={name}
        isZone={isZone}
        sendsVia={sendsVia ?? "mailgun"}
        smtpDelivery={smtpDelivery}
        isOnline={isOnline}
        offlineTitle={offlineTitle}
      />
      {renderChosen()}
      {asksMailgun && error ? (
        <div className="allowlist-error" role="alert">
          {error}
        </div>
      ) : null}
      {/* Only once Mailgun has said it doesn't send for the domain, or can't be asked. */}
      {asksMailgun && ((query.data && query.data.state !== "active") || query.error) ? (
        <DirectDelivery
          name={name}
          spfIncludes={
            query.data?.records.map(spfIncludesOf).find((includes) => includes.length > 0) ?? []
          }
          isOnline={isOnline}
          offlineTitle={offlineTitle}
        />
      ) : null}
    </details>
  );
};

export default Sending;
