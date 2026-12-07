# Directory structure

- `src`: Source code
  - `src/client`: React components. Subdirectories follow mounting order.
    - `src/client/common`: The client's models and the API's request and response types.
  - `src/server`: The backend server, in Rust (see `src/server/README.md`)
    - `src/server/src/http`: HTTP server, request pipeline and API route handlers (`src/server/src/http/routes`).
    - `src/server/src/imap`: IMAP server implementation.
    - `src/server/src/smtp`: SMTP server.
    - `src/server/src/mails`: Mail processing and Mailgun integration.
    - `src/server/src/postgres`: Database layer (pool, schema, repositories).
    - `src/server/src/spam`: Spam classification.
- `scripts`: The black-box suite's runner, the coverage gate and the `.env.example` check.
- `e2e`: The black-box suite, which drives a running server.
- `public`: Static assets served by the client build.

# CLI scripts

- `bun start`: Builds everything and runs the release server
- `bun run build`: Builds server & client
- `bun run dev`: Runs a debug build of the server and Vite's dev server for the client (`bun --env-file=.env.local run dev` to load `.env.local`)
- `bun run dev-server`: Runs a debug build of the server only
- `bun run dev-client`: Runs Vite's dev server for the client only
- `bun run user <command>`: Runs `mail-server user <command>` from source with `cargo run` (`bun --env-file=.env.local run user …` to load `.env.local`); see "5. Enjoy!" in `docs/how_to_setup.md`
- `bun run typecheck`: Type-check the codebase without emitting
- `bun test`: Run the client and script tests
- `cd src/server && cargo test`: Run the server tests
- `bun run test:e2e`: Run the black-box suite
