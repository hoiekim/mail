import path from "path";

/** The account script's own sources, tests aside: what `bun run build-cli` bundles. */
export const accountScriptSources = (): string[] =>
  [
    path.join(import.meta.dir, "user.ts"),
    ...new Bun.Glob("lib/*.ts").scanSync({ cwd: import.meta.dir, absolute: true }),
  ].filter((file) => !/\.test\.ts$/.test(file));
