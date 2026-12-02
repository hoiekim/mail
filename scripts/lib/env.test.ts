import { describe, it, expect, afterEach, afterAll } from "bun:test";
import path from "path";

import { isProduction, nodeEnv } from "./env";

const originalNodeEnv = process.env.NODE_ENV;

const restoreNodeEnv = () => {
  if (originalNodeEnv !== undefined) process.env.NODE_ENV = originalNodeEnv;
  else delete process.env.NODE_ENV;
};

describe("nodeEnv", () => {
  afterEach(restoreNodeEnv);

  it("reads NODE_ENV on every call, not once at import", () => {
    process.env.NODE_ENV = "production";
    expect(nodeEnv()).toBe("production");
    process.env.NODE_ENV = "development";
    expect(nodeEnv()).toBe("development");
  });

  it("returns undefined when NODE_ENV is unset", () => {
    delete process.env.NODE_ENV;
    expect(nodeEnv()).toBeUndefined();
  });
});

describe("isProduction", () => {
  afterEach(restoreNodeEnv);

  it("is true for exactly 'production'", () => {
    process.env.NODE_ENV = "production";
    expect(isProduction()).toBe(true);
  });

  it("is false for any other value", () => {
    for (const value of ["development", "test", "prod", "Production", ""]) {
      process.env.NODE_ENV = value;
      expect(isProduction()).toBe(false);
    }
  });

  it("is false when NODE_ENV is unset", () => {
    delete process.env.NODE_ENV;
    expect(isProduction()).toBe(false);
  });
});

describe("account script source", () => {
  // The bundling guard below only covers env.ts. A dot-access read written
  // anywhere else folds to a literal in the bundle while every test that
  // exercises the source still passes.
  it("reads NODE_ENV only through env.ts", async () => {
    const scriptsDir = path.resolve(import.meta.dir, "..");
    const envModule = path.resolve(import.meta.dir, "env.ts");
    const candidates = [
      path.join(scriptsDir, "user.ts"),
      ...new Bun.Glob("*.ts").scanSync({ cwd: import.meta.dir, absolute: true }),
    ].filter((file) => file !== envModule && !/\.test\.ts$/.test(file));

    const offenders: string[] = [];
    for (const file of candidates) {
      const source = await Bun.file(file).text();
      if (/process\.env\.NODE_ENV/.test(source)) offenders.push(path.relative(scriptsDir, file));
    }

    expect(offenders).toEqual([]);
  });
});

describe("bundled env module", () => {
  // Under the gitignored `build/`, not `os.tmpdir()`, so the throwaway bundle
  // is created and removed without an `fs` import (see the note above). The
  // pid suffix keeps the directory unique per process — a concurrent
  // `bun test` on the same checkout would otherwise `rm -rf` this directory
  // while the first is still writing into it.
  const outdir = path.resolve(import.meta.dir, `../../build/test-env-bundle-${process.pid}`);

  afterEach(restoreNodeEnv);
  afterAll(async () => {
    await Bun.$`rm -rf ${outdir}`.quiet();
  });

  // The account script ships as a Bun bundle, so the checks above passing
  // against the source proves nothing about the artifact: Bun constant-folds
  // `process.env.NODE_ENV` at build time. Build this module and assert the
  // result still answers to the environment it runs in.
  it("still reads NODE_ENV at runtime after bundling", async () => {
    const result = await Bun.build({
      entrypoints: [path.resolve(import.meta.dir, "env.ts")],
      target: "node",
      outdir
    });
    expect(result.success).toBe(true);

    const bundled = await import(result.outputs[0]!.path);

    process.env.NODE_ENV = "production";
    expect(bundled.nodeEnv()).toBe("production");
    expect(bundled.isProduction()).toBe(true);

    process.env.NODE_ENV = "development";
    expect(bundled.nodeEnv()).toBe("development");
    expect(bundled.isProduction()).toBe(false);
  });
});
