import { useContext, useEffect, useState, KeyboardEventHandler } from "react";
import { useMutation, useQuery } from "react-query";

import {
  DomainEntry,
  DomainClaimEntry,
  DomainsGetResponse,
  MailServersGetResponse
} from "client/common";
import { Context, call, queryClient, useIsOnline } from "client";

import { DnsRecord, mailRecordsOf, verificationRecordOf } from "./records";

import "../Allowlist/index.scss";
import "./index.scss";

const queryUrl = "/api/domains";
const mailServersUrl = "/api/domains/mail-servers";

type Result = { status: string; message?: string };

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

/** A record's fields, labelled the way DNS hosts' forms label them. */
const RecordFields = ({ record }: { record: DnsRecord }) => (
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
  </dl>
);

/**
 * The user's domains: the ones they own (and who views each), the ones they
 * view, and the ones they added and still have to prove with a DNS record.
 */
const Domains = () => {
  const { refreshDomains } = useContext(Context);
  const [input, setInput] = useState("");
  const [viewerInputs, setViewerInputs] = useState<Record<string, string>>({});
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);

  const { isOnline } = useIsOnline();
  const offlineTitle = isOnline ? undefined : "You're offline — reconnect to change your domains";

  const query = useQuery<DomainsGetResponse>(
    queryUrl,
    async () => {
      const { status, body, message } = await call.get<DomainsGetResponse>(queryUrl);
      if (status === "success") return body as DomainsGetResponse;
      throw new Error(message);
    },
    { retry: false, refetchOnWindowFocus: false, refetchInterval: false }
  );

  // Only a domain of the user's own, pending or verified, has an MX record to
  // show, and the lookup behind it asks DNS.
  const needsMailServers =
    (query.data?.claims ?? []).length > 0 ||
    (query.data?.domains ?? []).some(
      (domain) => domain.role === "owner" && !domain.managedByServer
    );
  const mailServersQuery = useQuery<MailServersGetResponse>(
    mailServersUrl,
    async () => {
      const { status, body, message } = await call.get<MailServersGetResponse>(mailServersUrl);
      if (status === "success") return body as MailServersGetResponse;
      throw new Error(message);
    },
    {
      enabled: needsMailServers,
      retry: false,
      refetchOnWindowFocus: false,
      refetchInterval: false
    }
  );

  // Every change re-reads the list (it is small) and the domains the rest of
  // the app sends from.
  const after = (res: Result, success?: string) => {
    if (res.status !== "success") {
      setError(res.message || "Something went wrong. Try again.");
      setNotice(null);
      return false;
    }
    setError(null);
    setNotice(success ?? null);
    queryClient.invalidateQueries(queryUrl);
    refreshDomains?.();
    return true;
  };

  const add = useMutation(
    (name: string) => call.post<DomainClaimEntry, { name: string }>(queryUrl, { name }),
    {
      onSuccess: (res) => {
        if (after(res, "Add the two DNS records below, then press Verify.")) setInput("");
      }
    }
  );

  const verify = useMutation(
    (name: string) => call.post<DomainEntry, { name: string }>(`${queryUrl}/verify`, { name }),
    {
      onSuccess: (res) => {
        after(res, `${res.body?.name ?? "The domain"} is verified.`);
      }
    }
  );

  const remove = useMutation(
    (name: string) => call.delete<undefined>(`${queryUrl}/${encodeURIComponent(name)}`),
    {
      onSuccess: (res) => {
        after(res);
      }
    }
  );

  const addViewer = useMutation(
    ({ name, username }: { name: string; username: string }) =>
      call.post<DomainEntry, { name: string; username: string }>(`${queryUrl}/viewers`, {
        name,
        username
      }),
    {
      onSuccess: (res, { name }) => {
        if (after(res)) setViewerInputs((inputs) => ({ ...inputs, [name]: "" }));
      }
    }
  );

  const removeViewer = useMutation(
    ({ name, username }: { name: string; username: string }) =>
      call.delete<DomainEntry>(
        `${queryUrl}/viewers/${encodeURIComponent(name)}/${encodeURIComponent(username)}`
      ),
    {
      onSuccess: (res) => {
        after(res);
      }
    }
  );

  const handleAdd = () => {
    if (!isOnline) return;
    const name = input.trim();
    if (name) add.mutate(name);
  };

  const onInputKeyDown: KeyboardEventHandler<HTMLInputElement> = (e) => {
    if (e.key === "Enter") handleAdd();
  };

  const busy =
    add.isLoading ||
    verify.isLoading ||
    remove.isLoading ||
    addViewer.isLoading ||
    removeViewer.isLoading;

  /** The MX record(s) that bring `domain`'s mail here, or how to find them out. */
  const renderMailRecords = (domain: string) => {
    if (mailServersQuery.isLoading || mailServersQuery.isIdle) {
      return <p className="domain-setup-note">Looking up this server&apos;s mail server…</p>;
    }
    const mailServers = mailServersQuery.data?.mailServers ?? [];
    if (mailServers.length === 0) {
      const zone = query.data?.zone;
      return (
        <p className="domain-setup-note">
          Add an MX record named <code>@</code> that points to the same mail server as{" "}
          {zone ? <code>{zone}</code> : "this server's own domain"}. Whoever runs this
          server can tell you its name.
        </p>
      );
    }
    return mailRecordsOf(domain, mailServers).map((record) => (
      <RecordFields key={`${record.priority} ${record.value}`} record={record} />
    ));
  };

  const renderOwned = (domain: DomainEntry) => {
    const viewerInput = viewerInputs[domain.name] ?? "";
    return (
      <li key={domain.name} className="domain-entry">
        <div className="domain-row">
          <span className="pattern">{domain.name}</span>
          <span className="domain-role">Owner</span>
          {domain.managedByServer ? null : (
            <button
              className="text-button danger"
              disabled={busy || !isOnline}
              title={offlineTitle}
              onClick={() => remove.mutate(domain.name)}
            >
              Remove
            </button>
          )}
        </div>
        {domain.managedByServer ? null : (
          <details className="domain-dns">
            <summary>DNS record</summary>
            <p className="domain-setup-note">
              Mail for {domain.name} comes here as long as this record is in place:
            </p>
            {renderMailRecords(domain.name)}
          </details>
        )}
        <div className="domain-viewers">
          {(domain.viewers ?? []).map((username) => (
            <span key={username} className="domain-viewer">
              {username}
              <button
                className="icon-button"
                aria-label={`Stop sharing ${domain.name} with ${username}`}
                title={offlineTitle || "Stop sharing"}
                disabled={busy || !isOnline}
                onClick={() => removeViewer.mutate({ name: domain.name, username })}
              >
                ×
              </button>
            </span>
          ))}
          <span className="allowlist-add domain-viewer-add">
            <input
              type="text"
              value={viewerInput}
              placeholder="Username"
              aria-label={`Share ${domain.name} read-only with`}
              onChange={(e) =>
                setViewerInputs((inputs) => ({ ...inputs, [domain.name]: e.target.value }))
              }
            />
            <button
              className="text-button"
              disabled={busy || !viewerInput.trim() || !isOnline}
              title={offlineTitle}
              onClick={() =>
                addViewer.mutate({ name: domain.name, username: viewerInput.trim() })
              }
            >
              Share
            </button>
          </span>
        </div>
      </li>
    );
  };

  const renderViewed = (domain: DomainEntry) => (
    <li key={domain.name} className="domain-entry">
      <div className="domain-row">
        <span className="pattern">{domain.name}</span>
        <span className="domain-role">Read-only, from {domain.owner}</span>
      </div>
    </li>
  );

  const renderClaim = (claim: DomainClaimEntry) => {
    const txt = verificationRecordOf(claim);
    return (
      <li key={claim.name} className="domain-entry">
        <div className="domain-row">
          <span className="pattern">{claim.name}</span>
          <span className="domain-role">Not verified</span>
          <button
            className="text-button danger"
            disabled={busy || !isOnline}
            title={offlineTitle}
            onClick={() => remove.mutate(claim.name)}
          >
            Remove
          </button>
        </div>
        <div className="domain-setup">
          <p>
            Add these two records where you manage {claim.name}&apos;s DNS: usually the
            site you bought the domain from.
          </p>
          <ol className="domain-steps">
            <li>
              <div className="domain-step-title">Prove the domain is yours</div>
              <RecordFields record={txt} />
            </li>
            <li>
              <div className="domain-step-title">Send its mail to this server</div>
              {renderMailRecords(claim.name)}
            </li>
          </ol>
          <ul className="domain-tips">
            <li>
              Names are shown without <code>.{claim.name}</code> at the end, which most
              DNS hosts add for you. If yours asks for the whole name, use{" "}
              <code>{txt.fullName}</code>, and <code>{claim.name}</code> for{" "}
              <code>@</code>. Some hosts want <code>@</code> left blank.
            </li>
            <li>
              Delete any other MX records {claim.name} has, or some of its mail keeps
              going there.
            </li>
            <li>
              New records can take a few minutes, sometimes hours, to show up.{" "}
              <b>Verify</b> checks the TXT record; mail arrives once the MX record is
              in place too.
            </li>
          </ul>
          <button
            className="text-button"
            disabled={busy || !isOnline}
            title={offlineTitle}
            onClick={() => verify.mutate(claim.name)}
          >
            Verify
          </button>
        </div>
      </li>
    );
  };

  const renderBody = () => {
    if (query.isLoading) return <div className="allowlist-status">Loading…</div>;
    if (query.error || !query.data) {
      return <div className="allowlist-status">Failed to load your domains.</div>;
    }
    // Tolerate a partial payload (an older server) rather than failing the page.
    const domains = query.data.domains ?? [];
    const claims = query.data.claims ?? [];
    const owned = domains.filter((domain) => domain.role === "owner");
    const viewed = domains.filter((domain) => domain.role === "viewer");
    return (
      <ul className="allowlist-entries">
        {owned.map(renderOwned)}
        {claims.map(renderClaim)}
        {viewed.map(renderViewed)}
      </ul>
    );
  };

  return (
    <div className="allowlist domains">
      <p className="allowlist-hint">
        Get mail at a domain you own, such as <code>example.com</code>. Add it
        below, and this page shows the two DNS records to set up for it.
      </p>
      <p className="allowlist-hint">
        Sharing a domain lets someone read its mail, including password-reset
        mail sent to it, but not send from it.
      </p>

      <div className="allowlist-add">
        <input
          type="text"
          value={input}
          placeholder="example.com"
          aria-label="Domain to add"
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={onInputKeyDown}
        />
        <button
          className="text-button"
          onClick={handleAdd}
          disabled={busy || !input.trim() || !isOnline}
          title={offlineTitle}
        >
          Add
        </button>
      </div>

      {error ? (
        <div className="allowlist-error" role="alert">
          {error}
        </div>
      ) : null}
      {notice ? (
        <div className="allowlist-status" role="status">
          {notice}
        </div>
      ) : null}

      {renderBody()}
    </div>
  );
};

export default Domains;
