/**
 * Runs the black-box suite in `e2e/` against the server.
 *
 *   bun scripts/e2e.ts                      # every file
 *   bun scripts/e2e.ts users                # only files whose path contains "users"
 *   bun scripts/e2e.ts --debug              # debug build (faster to compile)
 *
 * Needs a reachable hoie-database server, at `MAIL_E2E_DATABASE_URL` (see
 * `e2e/README.md`). Everything after the recognized flags that starts with
 * `-` is passed to `bun test`.
 */
import fs from "fs";
import path from "path";

const root = path.resolve(import.meta.dir, "..");
const e2eDir = path.join(root, "e2e");
const crateDir = path.join(root, "src", "server");

const args = process.argv.slice(2);
let debugBuild = false;
const filters: string[] = [];
const passthrough: string[] = [];

for (const arg of args) {
  if (arg === "--debug") debugBuild = true;
  else if (arg.startsWith("-")) passthrough.push(arg);
  else filters.push(arg);
}

const run = async (command: string[], cwd: string, env: Record<string, string | undefined> = {}) => {
  const child = Bun.spawn(command, {
    cwd,
    env: { ...process.env, ...env },
    stdout: "inherit",
    stderr: "inherit",
    stdin: "inherit",
  });
  return child.exited;
};

const files = [...new Bun.Glob("**/*.e2e.ts").scanSync({ cwd: e2eDir })]
  .sort()
  .filter((file) => !filters.length || filters.some((filter) => file.includes(filter)))
  .map((file) => `./${file}`);

if (!files.length) {
  console.error("No test file matches.");
  process.exit(2);
}

// The server serves the built web client, and the static-file tests read it.
if (!fs.existsSync(path.join(root, "build", "client", "index.html"))) {
  console.info("Building the web client for the static-file tests…");
  if ((await run(["bun", "run", "build-client"], root)) !== 0) process.exit(1);
}

const profile = debugBuild ? "debug" : "release";
const build = ["cargo", "build", "--locked", ...(debugBuild ? [] : ["--release"])];
console.info(`Building the server (${profile})…`);
if ((await run(build, crateDir)) !== 0) process.exit(1);

console.info(`\n━━━ ${files.length} file(s) ━━━`);
const exitCode = await run(["bun", "test", "--timeout", "30000", ...passthrough, ...files], e2eDir, {
  ...(!process.env.MAIL_E2E_SERVER_BIN
    ? { MAIL_E2E_SERVER_BIN: path.join(crateDir, "target", profile, "mail-server") }
    : {}),
});

process.exit(exitCode === 0 ? 0 : 1);
