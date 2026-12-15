import { useEffect, useState } from "react";

import type { DomainVerification } from "client/common";

import RecordFields from "./RecordFields";
import { verificationRecordOf } from "./records";

/** What the last look at a domain's verification record found. */
export type RecordAnswer = { name: string; found: boolean; message: string };

/** A day as the page writes it: "March 15, 2026". */
const longDate = (iso: string) =>
  new Date(iso).toLocaleDateString("en-US", { year: "numeric", month: "long", day: "numeric" });

interface Props {
  /** A verified domain the user owns. */
  name: string;
  verification: DomainVerification;
  /** What the last **Check now** of this domain found, if it was this one. */
  answer: RecordAnswer | null;
  checking: boolean;
  disabled: boolean;
  title?: string;
  onCheck: () => void;
}

/**
 * The record that proved `name` is the owner's, which it keeps: this server
 * looks for it every few hours, and releases a domain whose record stays
 * missing.
 *
 * The section opens by itself when the record goes missing, and never closes
 * by itself: a record found back keeps what the check said in view.
 */
const Verification = ({ name, verification, answer, checking, disabled, title, onCheck }: Props) => {
  const { checkedAt, missingSince, releaseAt } = verification;
  const [open, setOpen] = useState(!!missingSince);
  useEffect(() => {
    if (missingSince) setOpen(true);
  }, [missingSince]);

  return (
    <details
      className="domain-dns domain-verification"
      open={open}
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary>Verification</summary>
      {missingSince ? (
        <p className="domain-setup-note domain-warning">
          This record has been missing since {longDate(missingSince)}. Put it back
          {releaseAt ? ` by ${longDate(releaseAt)}` : ""}, or {name} is removed from your
          domains: new mail to it is refused, as if you had removed it.
        </p>
      ) : (
        <p className="domain-setup-note">
          Keep this record in place: it shows {name} is still yours. This server looks for
          it every few hours.
        </p>
      )}
      <RecordFields
        record={verificationRecordOf({ name, record: verification.record })}
        check={missingSince ? "invalid" : checkedAt ? "valid" : "unknown"}
        checkLabel={missingSince ? "Missing" : undefined}
      />
      <button className="text-button" disabled={disabled} title={title} onClick={onCheck}>
        {checking ? "Checking…" : "Check now"}
      </button>
      {answer ? (
        <div
          className={answer.found ? "allowlist-status" : "allowlist-error"}
          role={answer.found ? "status" : "alert"}
        >
          {answer.message}
        </div>
      ) : null}
    </details>
  );
};

export default Verification;
