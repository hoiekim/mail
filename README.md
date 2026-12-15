# What is this app for?

Mail is an email client. With Mail, you can have `infinite` number of email accounts without having to sign up for each account. It's useful when you want to make sure your emails never get mixed up. Labeling emails is not necessary because they already come into different accounts.

Here's how Mail works, assuming domain name is `domain.com`.

* Users will receive emails through `*@username.domain.com`
* Users can add domains of their own, proved by a DNS record, and receive and send mail for them
* An owner can share a domain read-only with other users
* All users can send emails using Mailgun (requires `MAILGUN_KEY` env var).
* AI agents (Claude, ChatGPT, Cursor and any other MCP client) can read and search a user's mail, and send mail when the user allows it, at `https://<APP_HOSTNAME>/mcp`.

Following is an example of running Mail as a web service.
* https://mail.hoie.kim

# Instruction

- [How To Setup](docs/how_to_setup.md)
- [Single sign-on (optional)](docs/how_to_setup.md#single-sign-on-optional)
- [Connect an AI agent (optional)](docs/how_to_setup.md#connect-an-ai-agent-optional)
