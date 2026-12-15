import { useEffect, useState } from "react";

import type { SendingRecordCheck } from "client/common";

import { DnsRecord } from "./records";

const canCopy = () => typeof navigator !== "undefined" && !!navigator.clipboard;

/** Copies `text`, and says so for a moment. */
const CopyButton = ({ text, label }: { text: string; label: string }) => {
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    if (!copied) return;
    const timer = setTimeout(() => setCopied(false), 1500);
    return () => clearTimeout(timer);
  }, [copied]);

  if (!canCopy()) return null;
  return (
    <button
      type="button"
      className="text-button copy-button"
      aria-label={copied ? `Copied ${label}` : `Copy ${label}`}
      onClick={() => navigator.clipboard.writeText(text).then(() => setCopied(true), () => {})}
    >
      {copied ? "Copied" : "Copy"}
    </button>
  );
};

/** What a record's last check found, in words. */
export const CHECK_LABELS: Record<SendingRecordCheck, string> = {
  valid: "Found",
  invalid: "Not found yet",
  unknown: "Not checked yet"
};

/**
 * A record's fields, labelled the way DNS hosts' forms label them, and what
 * the last check found when there was one, in `checkLabel`'s words when
 * given.
 */
const RecordFields = ({
  record,
  check,
  checkLabel
}: {
  record: DnsRecord;
  check?: SendingRecordCheck;
  checkLabel?: string;
}) => (
  <dl className="dns-record">
    <div>
      <dt>Type</dt>
      <dd>
        <code>{record.type}</code>
      </dd>
    </div>
    <div>
      <dt>Name</dt>
      <dd>
        <code className="dns-value">{record.name}</code>
        {record.name === "@" ? null : (
          <CopyButton text={record.name} label={`${record.type} name`} />
        )}
      </dd>
    </div>
    <div>
      <dt>Value</dt>
      <dd>
        <code className="dns-value">{record.value}</code>
        <CopyButton text={record.value} label={`${record.type} value`} />
      </dd>
    </div>
    {record.priority === undefined ? null : (
      <div>
        <dt>Priority</dt>
        <dd>
          <code>{record.priority}</code>
        </dd>
      </div>
    )}
    {check === undefined ? null : (
      <div>
        <dt>Status</dt>
        <dd className={`record-check ${check}`}>{checkLabel ?? CHECK_LABELS[check]}</dd>
      </div>
    )}
  </dl>
);

export default RecordFields;
