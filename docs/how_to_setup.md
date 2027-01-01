If these instructions are outdated, please raise an issue or send us a Pull Request.

# How to Setup

You need these to use Mail:

- A domain name
- A server to run Mail

If you want to send emails using Mail. You need a 3rd party email sending service.(Currently we're using [Mailgun](https://mailgun.com))

For detailed instruction, please keep reading this document.

## 1. Install Mail

1. Clone this git repository
   ```
   git clone https://github.com/hoiekim/mail.git
   ```
2. Copy `.env.example` file and name it `.env.local` then determine environment variables in `.env.local` file as following.

   ```
   EMAIL_DOMAIN             // The served zone: every account receives mail at
                            // <username>.<EMAIL_DOMAIN>. Accounts can add domains of
                            // their own; see "Domains" below.
   APP_HOSTNAME             // Domain name that hosts the web app.

   SECRET                   // Required. Private value that signs session cookies: the
                            // server refuses to boot when it is unset or set to a value
                            // this repository publishes, because either one lets anyone
                            // forge a signed cookie. Generate one with
                            // `openssl rand -base64 32`.
   MAILGUN_KEY              // (optional) API key issued by Mailgun. Used to send emails,
                            // and to add the domains users verify to the Mailgun account.
                            // Use the account's primary API key: a domain sending key
                            // sends for its own domain only and can't add domains.

   SMTP_FALLBACK            // (optional) `true` delivers mail Mailgun refuses straight to
                            // the recipients' mail servers, and lets each domain's owner
                            // choose to send all its mail that way. See "Delivering mail
                            // itself" below, with SMTP_HELO_NAME, SMTP_RELAY, DKIM_SELECTOR
                            // and DKIM_PRIVATE_KEY.

   OPENAI_KEY               // (optional) API key issued by OpenAI. Used to get insight of emails.

   PUSH_VAPID_PUBLIC_KEY    // (optional) API key issued by Push. Used to send push notifications.
   PUSH_VAPID_PRIVATE_KEY   // (optional) API key issued by Push. Used to send push notifications.

   SSL_CERTIFICATE=         // (optional) SSL certificate file path. Used for TLS in IMAP server.
   SSL_CERTIFICATE_KEY=     // (optional) SSL certificate key file path. Used for TLS in IMAP server.

   AUTH_ISSUER              // (optional) Turns on single sign-on with the AUTH_* settings
                            // in .env.example. See "Single sign-on (optional)" below.
   ```

## 2. Setup DNS Records

Point your domain's mail at the server you're running Mail on, in the DNS
settings at your domain's provider. Every account receives mail at its own
name under the domain, `<username>.<EMAIL_DOMAIN>`, so the domain needs a
wildcard MX record beside its own.

- Example (assuming `EMAIL_DOMAIN` is `domain.com` and your server's IP is `0.0.0.0`):
  |Type|Name|Value|Meaning|
  |----|----|-----|-------|
  |A|mail|0.0.0.0|It points requests for `mail.domain.com` to `0.0.0.0`|
  |MX|@|mail.domain.com|It points mail sent to `*@domain.com` to `mail.domain.com`|
  |MX|*|mail.domain.com|It points mail sent to `*@<name>.domain.com`, such as alice's `*@alice.domain.com`, to `mail.domain.com`|

  Give both MX records the same priority, such as `10`.

When some mail is sent to `something@domain.com`, the sending server looks up
`domain.com`'s `MX` record and delivers to the host it names,
`mail.domain.com`, which the `A` record resolves to `0.0.0.0`. An MX record
answers for its own name only: for `something@alice.domain.com` the sender
looks up `alice.domain.com`, which only the wildcard `*` record answers.
Without it, mail to the accounts' own addresses bounces.

A wildcard doesn't answer for a name that has records of its own, such as
`mail` above: an account with a name like that needs an MX record of its own.
Where a DNS provider offers no wildcard records, add one MX record per account
(`alice`, `bob`, …) instead.

## 3. Setup Mailgun

1. Go to [Mailgun](https://mailgun.com) and follow instructions to get started.
2. Get the API key and paste it in `.env.local` file.

If you want to use this app only for receiving mails, skip this step.

## 4. Run app

1. With Docker

   Make sure you have docker and docker-compose installed in your machine.

   ```
   docker-compose up
   ```

2. From source, for development

   The server keeps its data in one database on a hoie-database server. Run
   one with Docker, and make the database once with the image's `database`
   command (the password is the database's own):

   ```
   docker run -d --name mail-database -p 127.0.0.1:5454:5454 -e DATABASE_ADMIN_PASSWORD=inbox_admin hoie/database:0.3.0
   docker exec -e DATABASE_PASSWORD=inbox mail-database database create --if-not-exists mail
   ```

   Then set the following value in `.env.local` file. The server creates its
   tables itself.

   ```
   DATABASE_URL=database://mail:inbox@localhost:5454  // database://<database>:<password>@<host>:<port>
   ```

   Then run app using this command. It builds the server with Rust's `cargo`;
   `src/server/README.md` lists what that build needs.

   ```
   bun install
   bun --env-file=.env.local run dev
   ```

### Running behind a reverse proxy

The app resolves each request's client address from `X-Forwarded-For`, which
it believes only from the loopback and private ranges. A forwarding header is
honoured only when the connection itself arrives from one of those addresses —
in other words, from the proxy. A request that reaches the app port from
anywhere else is attributed to its own socket address and its forwarding
headers are ignored.

Rate limits are keyed on that address, so the proxy has to pass the real client
address along or every client ends up sharing one bucket. With nginx:

```
proxy_set_header X-Forwarded-For $remote_addr;
proxy_set_header X-Forwarded-Proto $scheme;
```

The session cookie is always `Secure`, and the app sends it only on a request
that the proxy, through `X-Forwarded-Proto`, says arrived over HTTPS. Without
that header the app sees a plaintext request and declines to set the cookie,
so nobody stays signed in. Every response also carries
`Strict-Transport-Security`. `X-Real-IP` is not read — set `X-Forwarded-For`
even if you already set it.

Nothing other than the proxy needs to reach the app's HTTP port, so there is no
reason to publish it on a public interface.

### Mail ports behind a TCP proxy

The SMTP and IMAP ports can sit behind a TCP proxy too, such as nginx's
`stream` module, so that two copies of the server can run side by side while
one replaces the other. Set `PROXY_PROTOCOL=true`, and have the proxy open
every connection with a PROXY protocol v1 header:

```
stream {
  server {
    listen 25;
    proxy_pass mail:25;
    proxy_protocol on;
  }
  # ...one server per mail port. Set proxy_timeout above 35 minutes, or the
  # proxy cuts IMAP IDLE connections (nginx's default is 10 minutes).
}
```

The header is accepted only from the same loopback and private ranges as the
HTTP forwarding headers. That doesn't stop anything else on those ranges from
sending one: another container on the network, or a client reaching a port
that is still published through Docker's port forwarding, can then name any
client address. With the setting on, only the proxy should reach the mail
ports. TLS is unaffected: the proxy passes it through, and the server
terminates it as before.

### Environment Variables

The server reads only its process environment and loads no `.env` file itself. In development, `bun --env-file=.env.local run dev` loads `.env.local` into the environment of the processes `bun run dev` starts, the server among them; without `--env-file`, `bun run` (Bun 1.4.4) passes a package script only the shell's environment, so the server would see none of `.env.local`. Keep variables that differ by host, such as external API credentials, in `.env.local`, which is not committed; `.env.example` lists them.

In the Docker image, `docker-compose.yml` passes `.env.local` to the server with `env_file`; a container started another way needs its variables passed explicitly, for example with `docker run --env-file`.

The server has one configuration for security and logging, with nothing to switch between development and production: the session cookie is always `Secure`, every response carries `Strict-Transport-Security`, forwarding headers are believed from loopback and private addresses, logs are JSON lines, and it refuses to boot without a private `SECRET`.

### Upgrading from a version that read `NODE_ENV`

Earlier versions behaved as described in "Running behind a reverse proxy" only
when `NODE_ENV=production` was set, and otherwise ran in a development mode.
Nothing reads `NODE_ENV` any more: a deployment that still sets
`NODE_ENV=production` keeps running as it did, and the setting is ignored.
A deployment that ran without it changes in these ways:

- It refuses to boot while `SECRET`, with surrounding whitespace trimmed, is
  empty or exactly `secret` or `inbox`, the values this repository published.
  Set a private one before deploying. Without one, the development mode
  signed cookies with `secret`; changing the key signs everyone out.
- The session cookie is `Secure` and is sent only on requests the reverse
  proxy marks with `X-Forwarded-Proto: https`; `Strict-Transport-Security` is
  on every response.
- `X-Forwarded-For` from loopback and private addresses is believed, so the
  login and other rate limits count each client on its own instead of every
  request under the proxy's address.
- Logs are JSON lines instead of coloured text.

A session started before the upgrade keeps the cookie attributes it was issued
with until it ends; `DELETE FROM sessions` ends them all now, which signs
everyone out.

### Upgrading from an image with `bun ./build/cli/user.js`

Earlier images carried Bun and a separate account script, run as
`bun ./build/cli/user.js …`. The image no longer has either: the account
commands are part of the server binary, `mail-server user …`, with the same
arguments, and a password is read the same way (see "5. Enjoy!"). Change any
script or runbook that runs the old command:

```
docker-compose exec mail bun ./build/cli/user.js create alice   # before
docker-compose exec mail mail-server user create alice          # now
```

The image's command is unchanged: run bare, `mail-server` starts the server.
From source, `bun run user …` still runs the commands, now through `cargo run`,
and no longer loads `.env.local` by itself: run it as
`bun --env-file=.env.local run user …`, like `bun run dev`.

### Moving from PostgreSQL

The server ran on PostgreSQL up to the release that moved it to
hoie-database (commit 3ac109e, pull request #1235). A deployment still on
Postgres moves its data with that release: it upgrades to it, and copies its
data with that release's `scripts/migrate-from-postgres.ts`, following this
guide as of that commit. Upgrade further only once the move is done.

### Upgrading to a version that shows mail sent to oneself in INBOX

Mail a user sends to one of their own addresses now shows in mail apps in
INBOX and in that address's box, as well as in Sent, as the web app shows it.
Mail sent to oneself before the upgrade stays in Sent alone in mail apps,
until it is filed once, by hand (below).

The upgrade adds a column and two indexes to `mails`. The server adds them
as it starts, before it opens its ports, so on a large database its first
start takes longer. To add them ahead, stop the server and run, with the new
image:

```
docker-compose run --rm mail mail-server migrate
```

Don't run it beside a running server: writes to `mails` wait while the
indexes are built.

To file the mail sent to oneself before the upgrade, run the one-off repair
once, from a checkout of this repository at the release the server runs,
against the server's database. It may run beside the server. It builds with
Rust's `cargo`, as the server does from source (`src/server/README.md` lists
what that needs):

```
cd src/server
DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self -- --dry-run
DATABASE_URL=database://mail:<password>@<host>:5454 cargo run --release --locked --example file_sent_to_self
```

The first counts what it would file and writes nothing; the second files
it. It files the copy the server kept of each mail it sent; a mail app's
own copy in Sent, appended or moved there, stays where the app put it, as
the server leaves it. A mail that came back as a mail of its own, which
INBOX shows already, is passed over: one that went out through Mailgun when
its copy is still stored, and every one that went out through the provider
the server used before Mailgun, as its copy can't be found. Each mail
gets an INBOX UID above those already there, as a new delivery gets, and is
filed with its account box entry in one write, or not at all. The repair
prints how many it filed and passed over. Run again, it files nothing.
It exits 1 when it can't reach the database or can't file an account's
mail, naming the accounts by user id; run it again.

### Upgrading to a version that keeps one UID counter per account box

From commit 51481c5 (pull request #1261), each account box takes its UIDs
from a counter named by the box, not by an address: `INBOX/accounts/me` from
one counter, whether the mail is to `me@a.example` or to `me@b.example`, and
`Sent Messages/accounts/me` from another. A folder the owner made moves to a
counter named by the folder. This holds with one domain or several. Each new
counter is made with its first UID, above the UIDs the old one handed out,
so nothing needs running. But:

- Replace the server. Don't run an older one beside it on the same
  database, and run the one-off repair above from a checkout at the
  server's release. An older server or repair takes UIDs from the old
  counters, which hand out UIDs the new ones have given already.
- Don't roll back past that commit once the new server has filed mail into
  an account box or a folder: a delivery, a send, or a mail app copying,
  moving or appending a mail. The older server takes up the old counters
  where they stopped, so it hands out UIDs the box or folder has given
  already. Where a mail still holds the UID, filing fails: a delivery is
  refused, a mail app's copy fails, and the copy of a mail sent from that
  address is left out of its Sent box. Where the mail that held it was
  deleted for good, the new mail is filed under its UID, below the UIDNEXT
  mail apps have seen, and they may never show it. That UIDNEXT goes down
  too. Upgrading again doesn't undo it: the new counters are made already,
  and don't read the old ones, which moved on meanwhile.

## 5. Enjoy!

The server listens on port 3004. Serve it to browsers over HTTPS through a
reverse proxy (see "Running behind a reverse proxy" above): the session cookie
is `Secure`, and the server sends it only on a request the proxy marks as
HTTPS, so opening `http://(your-server-ip):3004` directly shows the app but
does not keep you signed in.

In development, open `http://localhost:3000`. Vite's dev server there forwards
`/api` to the server and marks those requests as HTTPS, so the server sends
its `Secure` session cookie, and Chrome keeps a `Secure` cookie that
`http://localhost` sets: signing in there works. That was checked with Chrome
only.

No account exists until you create one. Without single sign-on, create accounts
with the server binary's `user` commands. Run bare, `mail-server` is the
server; `mail-server user …` runs one command and exits. The commands read the
same environment as the server (the database settings and `EMAIL_DOMAIN`) and
read the password from standard input, never from the command line:

```
mail-server user create alice                       # alice receives *@alice.<EMAIL_DOMAIN>
mail-server user create alice --domain example.com  # ...and *@example.com too
mail-server user create bob --email bob@example.org # where bob's password resets go
mail-server user set-password alice                 # a new password, for a lost one
mail-server user add-domain alice example.org       # give an existing account a domain
mail-server user disable bob                        # end bob's password sign-in and sessions
```

In the Docker image the binary is `/usr/local/bin/mail-server`, on the `PATH`.
With the `docker-compose.yml` setup, run it in the `mail` service, which has
the server's environment and reaches its database; `exec` gives it a
terminal, so a password is prompted for without echo:

```
docker-compose exec mail mail-server user create alice
docker-compose exec mail mail-server user add-domain alice example.org
printf '%s\n' "$PASSWORD" | docker-compose exec -T mail mail-server user set-password alice
```

`-T` (no terminal) is for a piped password, as in the last line. With plain
`docker`, use `docker exec -it <container> …` to type a password and
`docker exec -i <container> …` to pipe one.

From source, for development, `bun run user …` builds the server with
`cargo run` and runs the same commands. Like `bun run dev`, it sees
`.env.local` only when Bun is told to load it:

```
bun --env-file=.env.local run user create alice
```

`--domain` and `add-domain` assign a domain without the DNS check described
below: run by the operator, the command vouches for it. That is how the account
that should receive the bare `*@<EMAIL_DOMAIN>` gets it. A domain someone else
already owns is refused. `set-password` ends the account's web sessions, and
its mail apps lose their connection at their next command.

With single sign-on, accounts are created at their first sign-in instead.

## Domains

Each domain this server receives mail for is a resource with exactly one
owner. Every account owns its own name under the served zone,
`<username>.<EMAIL_DOMAIN>`, which the server assigns, and it can own as many
other domains as it adds.

### Adding a domain

In **Settings > Domains**, add the domain (for example `example.org`). Mail
answers with the two DNS records to publish:

| Type | Name | Value |
|---|---|---|
| TXT | `_mail-verification.example.org` | `mail-verification=<token>` |
| MX | `example.org` | the host `<EMAIL_DOMAIN>`'s most preferred MX record names (its lowest priority number), with the same priority |

The page looks up `<EMAIL_DOMAIN>`'s MX records to fill in the second one
(`GET /api/domains/mail-servers`), so the served zone's MX records have to be
in place first. It shows only the ones at the lowest priority number, this
server, and leaves out a backup such as a mail provider's inbound host: mail
that lands there never reaches this server. A backup isn't needed: a sending
server keeps mail it couldn't deliver and retries for days. When the lookup
finds none, or DNS can't be reached, the page says to point the MX record at
the same host as `<EMAIL_DOMAIN>`'s instead.

Publish both and press **Verify**. Verify checks the TXT record only; mail
arrives once the MX record is in place too. Until the record is verified
nothing changes: mail for the domain
is not received, and you cannot send from it. Adding a domain someone else
has added but not verified blocks no one; the first to publish their record
gets it. A name under the served zone cannot be added this way: the server
assigns those itself.

Whoever controls a domain's DNS decides who receives its mail, so verifying a
domain that another account owns moves it to you. Its viewers are dropped with
the move, and the mail already stored stays with the previous owner.

Removing a domain stops new mail to it. The mail already received stays with
you, and its addresses stay in your accounts list. The same holds when someone
else verifies a domain you owned: new mail goes to them, and the mail you have
stays yours.

### Keeping the verification record

A verified domain keeps its TXT record: it shows the domain is still yours.
The server looks for every verified domain's record every 6 hours, starting 5
minutes after it starts, and the domain's **Verification** section shows the
record and what the last look found. **Check now** looks at once
(`POST /api/domains/record/check`).

When the record is gone, the section opens and says since when, and by when to
put it back. A record missing for 14 days releases the domain, as removing it
would: new mail to it is refused, its viewers are dropped, it is removed from
Mailgun, and the mail already received stays yours. A record that is back
before then is forgiven. DNS that can't be reached changes nothing. The
operator gets a `domain.record_missing` alarm when a record first goes missing
and a `domain.released` alarm when its domain is released.

Domains verified before the server kept their records take the token in their
record at the first look. A domain whose record is gone by then gets a new
token: the section shows the record to add, and the 14 days start. Names under
the served zone, and domains an operator gave an account with
`mail-server user add-domain`, were never proved by a record and are never
looked at.

### Sending from an added domain

Mail sends from a domain outside the served zone through a Mailgun domain of
the same name, so the Mailgun account needs that domain too, verified there.
Mail adds it: when a domain passes **Verify**, the server creates it in
Mailgun (`POST /v4/domains`). That needs `MAILGUN_KEY` to be the account's
primary API key. Under the domain, Settings › Domains then shows a **Sending**
section with the records Mailgun asks for, read from Mailgun
(`GET /api/domains/:name/sending`):

| Type | Name | Value |
|---|---|---|
| TXT | `example.org` | SPF: `v=spf1 include:mailgun.org ~all` |
| TXT | `<selector>._domainkey.example.org` | the DKIM key Mailgun made for the domain |

Mailgun may list more, such as a CNAME for its click tracking; the page shows
whatever Mailgun lists, never its MX records, which would take the domain's
mail away from this server. A domain may have only one SPF record, so one
that has an SPF record already adds `include:mailgun.org` to it instead; the
page says so. Mailgun checks the records on its own every so often, and
**Check now** asks it at once (`POST /api/domains/sending/verify`). Once it
has found them, the section says the domain sends.

A domain verified before Mail added domains to Mailgun, or one whose add
failed, shows **Set up sending**, which adds it (`POST /api/domains/sending`).
When Mailgun refuses the key, as it does a domain sending key, the page tells
the owner to ask the operator for the account's primary API key. Any other
refusal shows Mailgun's own reason, such as the account's limit on domains
(some Mailgun plans allow one). Removing a
domain here removes it from the Mailgun account too (`DELETE /v3/domains/:name`)
once it is gone here; a failure is logged at warn, and the domain stays in
Mailgun until the operator removes it there. Names under the served zone are
never added nor removed.

Until Mailgun sends for the domain, a send from it is refused with a message
pointing the sender to its sending setup, unless the server delivers it itself
(see "Delivering mail itself" below). Neither case is an outage, so
neither alarms as one:

| Mailgun answers | Logged | Alarm |
| --------------- | ------ | ----- |
| 404: the account has no such domain | warn | none |
| 401 or 403: the domain isn't verified there, or the key can't send for it | warn | a warning, at most once a day per domain |

A refusal for the served zone or a name under it still alarms as "Mail Send
Failed": that is the operator's own setup. Every failed send is logged with its
domain and Mailgun's status and answer.

### Delivering mail itself

With `SMTP_FALLBACK=true`, mail that Mailgun refuses for good (401, 403 or 404:
the key can't send for the domain, or Mailgun doesn't have it) goes straight to
each recipient's mail server instead. The server looks up the recipient
domain's MX hosts, connects on port 25, uses STARTTLS when the server offers
it, and signs the mail with DKIM when a key is set. Any other Mailgun failure
(a timeout, a 5xx, a 429) may already have sent the mail, so it is reported as
before and not delivered again. Each message gets one attempt and there is no
queue. A host that can't be reached, or that defers the session (a 4xx answer
before any recipient is named), gives way to the domain's next MX host. Mail
fails for every recipient when the last host has failed or one refuses the
session outright (a 5xx), and for one recipient when the server defers or
refuses that recipient. The sender reads each server's answer.

A message can be at most 25 MB written out, its attachments in base64:
Mailgun's own limit. A larger one is refused before any connection, and the
sender is told to send smaller or fewer attachments. Each message is held
whole until its servers have answered, so the server holds at most 25 MB of
them at once: one of the largest size, or many smaller ones side by side.
Another waits up to 30 seconds for its turn, then fails as "Mail Send Failed".

#### Choosing SMTP for a domain

With `SMTP_FALLBACK=true`, each domain's owner can also choose, under
**Sending** in **Settings > Domains**, to send all of the domain's mail this
way: **Mailgun** or **SMTP, from this server**. Mail from a domain set to SMTP
never goes to Mailgun, so it needs no Mailgun setup, and nothing alarms "Mail
Sent Without Mailgun" for it. Mailgun stays the default for every domain.

The choice is kept on the domain's row (`domains.sends_via`: `smtp`, or empty
for Mailgun; `POST /api/domains/sends-via` with `{ name, via }`). Names under
the served zone send as the zone does, so the owner of the zone's own row
chooses for every account's mail, the server's own sign-up and password-reset
mail included. A domain that moves to a new owner goes back to Mailgun. When
`SMTP_FALLBACK` is turned off, SMTP can't be chosen and a domain set to it
sends through Mailgun again, logging a warning on each send; turning it back on
restores the choice.

| Setting | |
|---|---|
| `SMTP_FALLBACK` | `true` turns it on. |
| `SMTP_HELO_NAME` | The name the server greets with. Default: the served zone's most preferred MX host, such as `mail.example.com`. |
| `SMTP_RELAY` | `host[:port]` that takes every message instead of the recipients' servers. The server doesn't log in (no SMTP AUTH), so the relay must take mail from its address as it is, as a relay on the same network does. |
| `DKIM_SELECTOR`, `DKIM_PRIVATE_KEY` | The key that signs, and the label its public key is published under: `<selector>._domainkey.<domain>`. An RSA key of 2048 bits, as PEM (`\n` for each line break on one line) or base64 DER: `openssl genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048`. |

Receiving servers trust such mail only when:

- the host can reach port 25 out: many cloud providers block it until asked;
- the server's public address has a PTR record that names `SMTP_HELO_NAME`,
  and that name's A record points back at the address;
- each sending domain's SPF record names the server (`a:<SMTP_HELO_NAME>`, or
  the relay when `SMTP_RELAY` is set: `a:<host>`, `ip4:<address>`), and
  publishes the DKIM key. Mail under the served zone is signed for the zone, so
  the zone needs both too; for an added domain, its **Sending** section lists
  them (`GET /api/domains/:name/direct`) until Mailgun sends for it, or for as
  long as its owner chose SMTP, each with what DNS has of it now. The zone's
  owner sees the zone's once they choose SMTP for it.

Mail delivered this way because Mailgun refused it alarms "Mail Sent Without
Mailgun", at most once a day per domain (mail from a domain set to SMTP never
asked Mailgun, so it doesn't): what made Mailgun refuse
(a revoked key, a domain dropped from the account) is still to fix, and mail
the server sends itself is likelier to land in spam. It is a warning for an
added domain and an error for the served zone; a domain Mailgun doesn't have
yet doesn't alarm, as above.

Mail that no recipient's server took is logged at warn and alarms "Mail Not
Delivered" as a warning, at most once a day per domain: a server that turns
this one away may be the DNS above to fix, but an unknown address is the
sender's. When some recipients took it and others didn't, the send succeeds and
"Mail Send Partially Failed" names the others.

When `SMTP_FALLBACK` is on but another of these settings can't be used (a
`DKIM_PRIVATE_KEY`, `SMTP_RELAY` or `SMTP_HELO_NAME` it can't read), each send
that would use them alarms "SMTP Delivery Can't Be Used" with the reason.
Until it is fixed, domains set to SMTP send through Mailgun, and a send that
Mailgun refuses fails. A domain's **Sending** section says so in place of the
records.

### Roles: owner and viewer

| | viewer | owner |
|---|---|---|
| Web app | reads the domain's mail, read-only (opening a mail does not mark it read) | reads, sends from, marks, deletes, and shares the domain |
| IMAP | reads it, read-only: `SELECT` acts as `EXAMINE`, and every change is refused | everything |
| SMTP | cannot send as the domain | sends as any address on it |

An owner shares a domain read-only in **Settings > Domains**, by the other
person's username, and takes it back the same way. A role is checked on every
web request and every IMAP command, so taking it back stops the next read.

Anyone who reads a domain reads every token mailed to it: sign-up and
password-reset links, and any confirmation another service sends. So Mail
refuses the sign-up and reset flows for an address someone other than its own
account can read, and never links such an account by email at sign-in (see
"How existing accounts are linked" below). Share a domain only with someone you
would trust with the mail sent to its addresses, at Mail and elsewhere.

### Mail apps

A mail app signs in with one of two kinds of username:

- `alice`: every domain alice owns. This is the account's whole mailbox, as
  before.
- `alice@example.org`: only the domain `example.org`, which alice owns or
  views. INBOX, Sent Messages and the account folders show that domain's mail
  only, and folders alice created are not listed. A viewer's login is
  read-only.

Either way the password is alice's own (or, with single sign-on, alice's app
password). Per-account folders (`INBOX/accounts/<name>`) are named by local
part and read back on the login's main domain, so a plain `alice` login lists
the folders of her default domain only: her own name under `EMAIL_DOMAIN`, or
`EMAIL_DOMAIN` itself if she owns it. Every domain's mail is still in INBOX and
Sent Messages, and `alice@example.org` lists `example.org`'s folders.

Over SMTP, `alice` can send from any domain she owns: the `From` address picks
it. `alice@example.org` can send from `example.org` only, and only if she owns
it.

### Upgrading from a version with `admin` and `admin-ro`

Earlier versions created `admin` at boot from `ADMIN_PASSWORD`, gave it the
bare `*@<EMAIL_DOMAIN>`, and offered a read-only `admin-ro` login through
`ADMIN_RO_PASSWORD`. None of those variables is read any more.

1. Remove `ADMIN_RO_PASSWORD` from the environment first: a previous version
   that restarts re-seeds `admin-ro` while it is set.
2. Before the new version takes traffic, run with its image (the commands
   create the new tables and leave the previous version's working):

   ```
   mail-server user add-domain admin <EMAIL_DOMAIN>   # admin keeps receiving *@<EMAIL_DOMAIN>
   mail-server user disable admin-ro                  # retire the read-only login
   ```

   With the `docker-compose.yml` setup, build the new image and run the
   commands in a one-off `mail` container, which has the service's
   environment and network, before `docker-compose up -d` replaces the
   running one:

   ```
   docker-compose build mail
   docker-compose run --rm mail mail-server user add-domain admin <EMAIL_DOMAIN>
   docker-compose run --rm mail mail-server user disable admin-ro
   ```

   A container started another way needs the server's `DATABASE_URL` and a
   network on which its database host resolves.

   Until an account owns `<EMAIL_DOMAIN>`, mail to `*@<EMAIL_DOMAIN>` is
   refused, and each boot warns about it.
3. Roll out. Each boot gives every account that has none the domain row for
   the name it already receives mail at, `<username>.<EMAIL_DOMAIN>`. No mail
   moves.
4. Remove `ADMIN_PASSWORD` and `ADMIN_PASSWORD_RESET`.

`admin` is an ordinary account from then on: it keeps its password, and resets
it like any other account, or with `mail-server user set-password admin`. To
give someone the access `admin-ro` had, give their account the viewer role on
`<EMAIL_DOMAIN>`. A session `admin-ro` signed in before the upgrade ends at its
next request.

## Single sign-on (optional)

Mail can sign people in through an OpenID Connect identity provider instead of
its own passwords: the web app sends the browser to the provider, and mail apps
(IMAP and SMTP clients, which can only carry a username and a password) use
app passwords that people create at the provider. It talks to the provider only
through its documented interfaces: the OpenID Connect endpoints, the signed
events it posts, and app-password introspection, as the auth service offers
them.

It is off unless `AUTH_ISSUER` is set. Off, Mail behaves exactly as described
above and never contacts a provider. On, the server checks the settings at
start and refuses to start, listing every problem, when one is missing or
malformed. It still never contacts the provider at start: the first sign-in
does, so a provider that is down does not stop Mail from starting.

### Settings

| Variable | Required | Meaning |
|---|---|---|
| `AUTH_ISSUER` | — | Issuer URL of the provider, e.g. `https://auth.example.com`. Unset or empty turns single sign-on off. |
| `AUTH_CLIENT_ID` | with `AUTH_ISSUER` | The OAuth client id registered for Mail. |
| `AUTH_CLIENT_SECRET` | with `AUTH_ISSUER` | That client's secret. |
| `AUTH_REDIRECT_URI` | no | The callback registered for the client. Default: `https://<APP_HOSTNAME>/api/auth/callback`; required when `APP_HOSTNAME` is unset. |
| `AUTH_BACKCHANNEL_URL` | no | A private-network URL of the same provider for server-to-server calls. |
| `AUTH_AUDIENCE` | no | The service name in tokens' `aud`, when it differs from the client id. |
| `AUTH_LOCAL_LOGIN` | no, default `false` | `true` keeps Mail's own passwords working alongside single sign-on: password sign-in, sign-up and reset in the web app, and local passwords on IMAP and SMTP. Meant for a migration period. |
| `AUTH_LINK_USERS` | no | Comma-separated `<mail username>=<provider username>` pairs that link existing accounts on their first single sign-on, e.g. `alice=alice,bob=robert`. |

After signing out, the provider sends the browser back to the origin of the
redirect URI, `https://<APP_HOSTNAME>/`, so register that as a post-logout
redirect URI.

### Registering Mail with the provider

With the auth service, register Mail on its admin page (the **Services** tab),
or in its services file if the deployment keeps one. Once the client's secret
is made, the admin page lists the `AUTH_*` lines to paste into Mail's
environment. Mail has no roles of its own: any role on the service lets the
person use Mail, and removing it keeps them out. App passwords need the `imap`
and `smtp` scopes. The definition, as the services file takes it:

```json
{
  "name": "mail",
  "roles": ["user"],
  "mfa_roles": [],
  "signup": "invite",
  "app_password_scopes": ["imap", "smtp"],
  "clients": [{
    "id": "mail",
    "type": "confidential",
    "redirect_uris": ["https://mail.example.com/api/auth/callback"],
    "post_logout_redirect_uris": ["https://mail.example.com/"]
  }],
  "events_url": "https://mail.example.com/api/auth/events"
}
```

`events_url` can be a private-network address instead, such as
`http://mail.internal:3004/api/auth/events`: the provider posts signed events
there when someone is disabled, deleted, removed from the service or signs out,
or revokes an app password. The route takes no session, so it has to stay
reachable through your reverse proxy if the provider calls the public address.
Set `AUTH_AUDIENCE` if the service's `name` is not the client's `id`.

### Mail apps: app passwords

IMAP and SMTP clients cannot follow a browser sign-in, so with single sign-on
on they sign in with an app password: each person creates one in the
provider's account page, for the `mail` service with the `imap` and `smtp`
scopes, and enters it in their mail app as the password. The username stays
their Mail username (`bob`, not an email address). Mail checks the app password
with the provider, then that it belongs to the account linked to that person,
that the username names that account, and that its scopes cover the protocol.

- While single sign-on is on, IMAP and SMTP submission take no password before
  TLS: use port 993 or 465, or STARTTLS on 143 and 587. An app password is a
  full credential for the protocol. Without a TLS certificate configured, mail
  apps cannot sign in at all.
- When the provider cannot be reached, IMAP answers `NO [UNAVAILABLE]` and SMTP
  `454`, and the attempt is not counted against the client's failed-attempt
  limit. An app password checked in the last ten minutes keeps working through
  the outage.
- Local passwords keep working on IMAP and SMTP only while `AUTH_LOCAL_LOGIN=true`,
  so a migration can give people time to create app passwords before the
  setting is removed. Mail tries the local password first then, so a matching
  one is never sent to the provider and doesn't use up the provider's limits on
  failed checks.

### How existing accounts are linked

The first single sign-on of a person picks their Mail account in this order:

1. the account already linked to them;
2. the account `AUTH_LINK_USERS` names for their provider username, if it is
   not linked yet. This is the way to link an account whose address someone
   else can read (for example `AUTH_LINK_USERS=admin=alice`);
3. the one account, not linked yet, whose sign-up email is the email address
   the provider gives for them, ignoring case, whether or not the provider
   marks it verified. When two or more such accounts have that address, none
   is picked. A sign-up that was never finished, a deleted account, and an
   account whose address someone else can read (the owner or a viewer of the
   domain it is delivered into) are never picked: whoever reads that address
   could confirm it at the provider and take the account over;
4. otherwise a new account, named after their provider username. It is refused
   (`An account with your username already exists here`) when an account by
   that name exists but is not linked to them: link it with `AUTH_LINK_USERS`
   instead. A provider username that cannot be a mailbox name (one lower-case
   DNS label) is refused too.

The email match in step 3 is as trustworthy as `AUTH_LINK_USERS`: Mail's
sign-up proved the account's address, and the auth service sets an address a
person chose only after they confirm it (an address it has not verified was
entered by its administrator, when they created or imported the person). Don't
use Mail's single sign-on with a provider that lets people claim addresses
they haven't confirmed: anyone could then link themselves to the account that
signed up with an address they claimed.

A new account's address is the email address the provider gives for them,
verified or not, or, without one, its own mailbox address. Each sign-in copies
a changed address onto the account only when the provider marks it verified,
the same as for any other account.

### What changes while it is on

- The sign-in page shows **Sign in with SSO**. Unless `AUTH_LOCAL_LOGIN=true`,
  the password form, sign-up and password reset are hidden, the server refuses
  them with `403`, and sessions that were signed in with a password before
  single sign-on was turned on end at their next request.
- Every web session re-checks access with the provider every ten minutes. A
  session the provider no longer accepts ends; while the provider cannot be
  reached the session keeps working for up to an hour past its re-check.
- Signing out also ends the session at the provider.
- When the provider reports that someone was disabled, deleted or removed from
  the service, or revoked an app password, Mail signs that account out of the
  web and closes its IMAP and SMTP connections — the ones on other copies of
  the server at their next command. Revoking one app password closes the
  account's other mail connections too; mail apps reconnect on their own.
  Mail never deletes an account's mail: after `user.deleted`, remove the data
  yourself if you want it gone.
- While `AUTH_LOCAL_LOGIN=true`, an account's own password keeps signing it in
  even after the provider has removed the person; remove the setting once the
  migration is done to make the provider the only way in.
- Roles on domains are Mail's own and work the same as without single
  sign-on: the provider's role on the `mail` service decides whether someone
  may use Mail at all, and a role on a domain never grants that. Someone the
  provider removes keeps their roles, which do nothing until they are back.

### Turning it off

Unset `AUTH_ISSUER` and restart. Password sign-in works again for every account
that had a password, and sessions that came from single sign-on end. Accounts
that single sign-on created have no password anyone knows: they set one with
**Forgot your password?**, which mails a link to the account's address (for an
account created without an email address from the provider, that is its own
mailbox, which its owner cannot read until they can sign in again).

## Connect an AI agent (optional)

Mail is an MCP server, so any agent that speaks the Model Context Protocol
(Claude, ChatGPT, Cursor, VS Code, Claude Code, and others) can read and search
your mail, and send mail when you allow it. Nothing needs turning on: the
server answers at `/mcp`, and agents register themselves.

Give the agent `https://<APP_HOSTNAME>/mcp` (for example
`https://mail.example.com/mcp`) as a remote MCP server: in Claude, **Settings →
Connectors → Add custom connector**; in Claude Code,
`claude mcp add --transport http mail https://mail.example.com/mcp`; elsewhere,
wherever the agent adds an HTTP (Streamable HTTP) MCP server with OAuth. The
agent opens Mail's consent page, which names where the access will go: allow
only if you started connecting from there. With single sign-on on, leave any
username and password fields empty and press **Allow**: it asks you to sign in
at the provider, even if you are signed in there already, to confirm the
account the connection is for. Otherwise, enter your username and password and
press **Allow**, or leave them empty to connect the account this browser is
signed in to Mail as.

The connector reads, and sends only if you allow it. Its reading tools search
mail, list a folder's messages (all accounts, or one address), read a
message's text and the names of its attachments, follow its conversation, and
list the accounts with their counts. They see what you see in the web app,
domains shared with you included, and reading a message through them leaves
the message unread. The connector cannot delete, move or flag anything.

Sending is a choice on the consent page. An agent that asks to send (the
`mail.send` scope) gets a choice there between **Read only**, picked to
start, and **Read and send**; an agent that asks only to read
(`mail.read`) gets no choice. With **Read and send** the agent gets one more
tool, `send_mail`, which sends a plain-text mail as you, from an address on a
domain you own, to anyone, and keeps a copy in Sent, as the web app's
**Send** does. Mail does not ask you before each mail goes out. A reply names
the mail it answers, and goes out in that conversation. The name shown with
the From address may not hold `<`, `>`, `@`, `,` or the like. A connection allowed
to read only is never offered `send_mail`, and a call to it is refused. To
give an agent other access, remove the connector in the agent, add it again
and pick on the consent page. Removing it does not end the old connection's
access (see below): a connection allowed to send can still send until its
thirty days end, or until you change your password, which ends it at once.

How it signs in:

- Discovery is at `/.well-known/oauth-protected-resource` and
  `/.well-known/oauth-authorization-server`; clients register themselves at
  `/oauth/register`, and the consent page and tokens are at
  `/oauth/authorize` and `/oauth/token` (authorization code with PKCE, and
  refresh). A reverse proxy has to pass those paths and `/mcp` to the app,
  as it passes everything else.
- Any agent may register. It names where the consent page sends the browser
  back: an `https` web callback, a loopback address (an agent on your own
  machine), or an app's own link scheme such as `cursor://` (a desktop agent).
  Schemes that run script or read files (`javascript:`, `data:`, `file:` and
  the like) and plain `http` off this computer are refused. To serve known
  agents only, list their exact callbacks in `MCP_REDIRECT_URIS`: then only
  those, and loopback addresses, are allowed.
- The URLs those documents name start with `https://<APP_HOSTNAME>`. Set
  `APP_URL` when the web app is served at another origin.
- Client ids, codes and tokens are values the server signs with a key
  derived from `SECRET`. An access token lasts an hour. A connection lasts
  thirty days from the moment you press **Allow**, however often the client
  refreshes it; then connect again.
- A connection made through single sign-on gets a provider sign-in of its
  own, separate from your browser's: signing out of Mail in the browser
  leaves it connected. The server keeps that sign-in in the `sessions` table
  under an id starting `connector:`, and re-checks it with the provider every
  ten minutes, as it does a web session. A refused re-check ends the
  connection; while the provider cannot be reached, the connection keeps
  working for up to an hour past the due re-check. The provider ending that
  sign-in (`session.ended`) ends the connection too.
- A connection ends early, as a web session would, when you change your
  password, when the provider removes you under single sign-on, or when the
  way you signed in on the consent page is turned off: password sign-in (for
  a connection made with a password) or single sign-on (for one made through
  it). Changing `SECRET` ends every connection at once.
- Removing the connector in the agent stops the agent using it. The tokens it held
  are not revoked on their own: they stop working when the connection's
  thirty days run out, or at once when you change your password. A
  connection made through single sign-on also ends when you sign out at the
  provider.
