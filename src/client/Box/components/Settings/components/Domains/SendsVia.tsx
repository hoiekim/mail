import { useState } from "react";
import { useMutation, useQueryClient } from "react-query";

import type {
  DomainsGetResponse,
  SendsVia as SendsViaChoice,
  SendsViaPostBody,
  SendsViaPostResponse
} from "client/common";
import { call } from "client";

const domainsUrl = "/api/domains";
const sendsViaUrl = "/api/domains/sends-via";

const options: { value: SendsViaChoice; label: string }[] = [
  { value: "mailgun", label: "Mailgun" },
  { value: "smtp", label: "SMTP, from this server" }
];

interface Props {
  /** A domain the user owns that chooses how it sends: outside the server's own zone, or the zone. */
  name: string;
  /** It is the served zone, whose choice every account's name under it sends by. */
  isZone: boolean;
  sendsVia: SendsViaChoice;
  /** This server delivers mail itself, so SMTP can be chosen. */
  smtpDelivery: boolean;
  isOnline: boolean;
  offlineTitle?: string;
}

/** The choice of how a domain's mail goes out: through Mailgun, or delivered by this server over SMTP. */
const SendsVia = ({ name, isZone, sendsVia, smtpDelivery, isOnline, offlineTitle }: Props) => {
  const queryClient = useQueryClient();
  const [error, setError] = useState<string | null>(null);

  const choose = useMutation(
    (via: SendsViaChoice) =>
      call.post<SendsViaPostResponse, SendsViaPostBody>(sendsViaUrl, { name, via }),
    {
      onSuccess: (res) => {
        const entry = res.body;
        if (res.status !== "success" || !entry) {
          setError(res.message || "Something went wrong. Try again.");
          return;
        }
        setError(null);
        // Show the choice at once, then read the list back.
        queryClient.setQueryData<DomainsGetResponse | undefined>(domainsUrl, (data) =>
          data && {
            ...data,
            domains: data.domains.map((domain) => (domain.name === entry.name ? entry : domain))
          }
        );
        queryClient.invalidateQueries(domainsUrl);
      }
    }
  );

  const note = () => {
    if (!smtpDelivery) {
      return sendsVia === "smtp"
        ? "SMTP is chosen, but this server doesn't deliver mail itself any more, so mail goes out through Mailgun. Whoever runs this server can turn it back on."
        : "This server doesn't deliver mail itself, so SMTP can't be chosen. Whoever runs this server can turn it on.";
    }
    if (isZone) return `This choice covers mail from every account on ${name}.`;
    return null;
  };
  const hint = note();

  return (
    <div className="domain-sends-via">
      <div className="domain-sends-via-row">
        <span className="domain-sends-via-label">Send through</span>
        <div className="segmented" role="group" aria-label={`How mail from ${name} goes out`}>
          {options.map(({ value, label }) => {
            const blocked = value === "smtp" && !smtpDelivery && sendsVia !== "smtp";
            return (
              <button
                key={value}
                type="button"
                className={"small-button" + (sendsVia === value ? " active" : "")}
                aria-pressed={sendsVia === value}
                disabled={choose.isLoading || !isOnline || blocked}
                title={offlineTitle}
                onClick={() => {
                  if (value !== sendsVia) choose.mutate(value);
                }}
              >
                {label}
              </button>
            );
          })}
        </div>
      </div>
      {hint ? <p className="domain-setup-note">{hint}</p> : null}
      {error ? (
        <div className="allowlist-error" role="alert">
          {error}
        </div>
      ) : null}
    </div>
  );
};

export default SendsVia;
