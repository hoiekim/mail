import { describe, it, expect } from "bun:test";
import { existsSync, readdirSync, readFileSync, statSync } from "fs";
import path from "path";
import ts from "typescript";

import { accountScriptSources } from "./sources";

const REPO_ROOT = path.resolve(import.meta.dir, "..");

/**
 * The two directions ask different questions, so they scan different trees.
 *
 * "Is every read documented?" is about the knobs an operator supplies to what
 * the image runs: the server, the web client it serves, and the account script,
 * which runs in the same container on the same environment. Any other script's
 * env surface has no business in a deployment's env file.
 *
 * "Is this entry dead?" is about whether anything at all reads the name, so it
 * spans every tree that ships or runs — including files at the repo root, which
 * is where the container healthcheck lives.
 *
 * Test code is left out of both: it sets the server's variables rather than
 * supplying them, and reads knobs of its own.
 */
const RUST_SERVER = "src/server/src";
const DEPLOYED_TS_ROOTS = ["src"];
const ALL_TS_ROOTS = ["src", "scripts", "."];

const SOURCE_FILE = /\.(?:[mc]?[jt]sx?)$/;
const TEST_FILE = /\.test\.[mc]?[jt]sx?$/;
const SKIP_DIR = /^(?:node_modules|build|dist|coverage|target|\.git)$/;
const VARIABLE_NAME = /^[A-Z_][A-Z0-9_]*$/;

/**
 * Files that hand the env object itself to a reader static extraction cannot
 * follow, each with the names that reader supplies.
 */
const ENV_HANDOFFS: Record<string, string[]> = {
  // Passes its environment on to the server under test, whose own reads are
  // scanned where it lives.
  "scripts/e2e.ts": [],
};

/**
 * Rust functions that read the variable their caller names, by file: a call
 * with a literal name reads that name, and the read inside them takes it from
 * a parameter. The `env` module's are called as `env::<name>` across the
 * crate, the others only in their own file.
 */
const NAME_TAKING_READERS: Record<string, string[]> = {
  "src/server/src/env/mod.rs": ["var", "non_empty", "port"],
  "src/server/src/http/routes/health.rs": ["port_setting"],
  "src/server/src/smtp/listeners.rs": ["port_setting"],
};

/** `std::env`'s readers, and the `env` module's. */
const QUALIFIED_READERS = new Set(["var", "var_os", ...NAME_TAKING_READERS["src/server/src/env/mod.rs"]]);
const WHOLE_ENVIRONMENT = new Set(["vars", "vars_os"]);

/** Vite's own `import.meta.env` keys: set by the build, not read from the environment. */
const VITE_BUILT_INS = new Set(["BASE_URL", "MODE", "DEV", "PROD", "SSR"]);

const listFiles = (dir: string, recurse: boolean, wanted: RegExp): string[] =>
  readdirSync(dir).flatMap((entry) => {
    const full = path.join(dir, entry);
    if (statSync(full).isDirectory()) return recurse && !SKIP_DIR.test(entry) ? listFiles(full, true, wanted) : [];
    return wanted.test(entry) ? [full] : [];
  });

const typeScriptFilesUnder = (roots: string[]): string[] =>
  roots.flatMap((root) => {
    const dir = path.join(REPO_ROOT, root);
    if (!existsSync(dir)) return [];
    return listFiles(dir, root !== ".", SOURCE_FILE).filter((file) => !TEST_FILE.test(file));
  });

/** JSX is legal in `.js` here, and a `.ts` cast (`<T>value`) is not JSX, so no
 *  single kind parses every extension. */
const SCRIPT_KINDS: Record<string, ts.ScriptKind> = {
  ".ts": ts.ScriptKind.TS,
  ".mts": ts.ScriptKind.TS,
  ".cts": ts.ScriptKind.TS,
  ".tsx": ts.ScriptKind.TSX,
  ".js": ts.ScriptKind.JS,
  ".mjs": ts.ScriptKind.JS,
  ".cjs": ts.ScriptKind.JS,
  ".jsx": ts.ScriptKind.JSX,
};

const isImportMetaEnv = (node: ts.PropertyAccessExpression): boolean =>
  ts.isMetaProperty(node.expression) && node.expression.keywordToken === ts.SyntaxKind.ImportKeyword;

const isEnvObject = (node: ts.Node): node is ts.PropertyAccessExpression =>
  ts.isPropertyAccessExpression(node) &&
  node.name.text === "env" &&
  ((ts.isIdentifier(node.expression) && (node.expression.text === "process" || node.expression.text === "Bun")) ||
    isImportMetaEnv(node));

/** A variable the code assigns to itself is not a surface an operator
 *  supplies, whatever the operator. */
const isWrite = (access: ts.Node): boolean => {
  const { parent } = access;
  if (ts.isDeleteExpression(parent)) return true;
  return (
    ts.isBinaryExpression(parent) &&
    parent.left === access &&
    parent.operatorToken.kind >= ts.SyntaxKind.FirstAssignment &&
    parent.operatorToken.kind <= ts.SyntaxKind.LastAssignment
  );
};

/**
 * Names a destructuring key supplies, or `undefined` when it supplies a name no
 * static walk can see. An identifier and a string literal are both resolvable; a
 * computed key is not, and neither is a rest element, which takes the whole
 * object rather than a name.
 */
const destructuredName = (key: ts.Node): string | undefined =>
  ts.isIdentifier(key) || ts.isStringLiteralLike(key) ? key.text : undefined;

const bindingNames = (pattern: ts.ObjectBindingPattern): string[] | undefined => {
  const names: string[] = [];
  for (const element of pattern.elements) {
    if (element.dotDotDotToken) return undefined;
    const name = destructuredName(element.propertyName ?? element.name);
    if (name === undefined) return undefined;
    names.push(name);
  }
  return names;
};

const literalNames = (pattern: ts.ObjectLiteralExpression): string[] | undefined => {
  const names: string[] = [];
  for (const property of pattern.properties) {
    if (!ts.isPropertyAssignment(property) && !ts.isShorthandPropertyAssignment(property)) {
      return undefined;
    }
    const name = destructuredName(property.name);
    if (name === undefined) return undefined;
    names.push(name);
  }
  return names;
};

/** A cast, parenthesis or non-null assertion sits between the env object and
 *  the expression that reads it without changing what is read. */
const throughWrappers = (node: ts.Node): ts.Node => {
  let outer = node;
  while (
    ts.isParenthesizedExpression(outer.parent) ||
    ts.isAsExpression(outer.parent) ||
    ts.isTypeAssertionExpression(outer.parent) ||
    ts.isNonNullExpression(outer.parent) ||
    ts.isSatisfiesExpression(outer.parent)
  ) {
    outer = outer.parent;
  }
  return outer;
};

/**
 * Names the parent expression takes off the env object, or `undefined` when the
 * object itself is handed on to a reader this file cannot follow. A computed
 * key and a rest element are both such handoffs: one supplies a name no static
 * walk can see, the other hands over every name at once.
 */
const namesTakenFrom = (env: ts.PropertyAccessExpression): string[] | undefined => {
  const read = throughWrappers(env);
  const { parent } = read;
  if (ts.isPropertyAccessExpression(parent) && parent.expression === read) {
    return isWrite(parent) ? [] : [parent.name.text];
  }
  if (ts.isElementAccessExpression(parent) && parent.expression === read) {
    if (isWrite(parent)) return [];
    const key = parent.argumentExpression;
    return ts.isStringLiteralLike(key) ? [key.text] : undefined;
  }
  if (ts.isVariableDeclaration(parent) && parent.initializer === read) {
    return ts.isObjectBindingPattern(parent.name) ? bindingNames(parent.name) : undefined;
  }
  if (
    ts.isBinaryExpression(parent) &&
    parent.right === read &&
    parent.operatorToken.kind === ts.SyntaxKind.EqualsToken &&
    ts.isObjectLiteralExpression(parent.left)
  ) {
    return literalNames(parent.left);
  }
  return undefined;
};

interface Extracted {
  names: string[];
  /** 1-based lines of the handoffs this file cannot follow. */
  escapes: number[];
  /**
   * Identifiers, plus string literals whose whole text is the literal — the two
   * ways a reader can name a key. A name embedded in a sentence is neither, so
   * a hint string cannot keep a declared handoff name alive on its own.
   */
  spellings: Set<string>;
}

const extract = (file: string, source: string): Extracted => {
  const kind = SCRIPT_KINDS[path.extname(file)] ?? ts.ScriptKind.TS;
  const parsed = ts.createSourceFile(file, source, ts.ScriptTarget.Latest, true, kind);
  const names: string[] = [];
  const escapes: number[] = [];
  const spellings = new Set<string>();
  const visit = (node: ts.Node) => {
    if (ts.isIdentifier(node) || ts.isStringLiteralLike(node)) spellings.add(node.text);
    if (isEnvObject(node)) {
      const taken = namesTakenFrom(node);
      if (!taken) escapes.push(parsed.getLineAndCharacterOfPosition(node.getStart(parsed)).line + 1);
      else if (isImportMetaEnv(node)) names.push(...taken.filter((name) => !VITE_BUILT_INS.has(name)));
      else names.push(...taken);
    }
    node.forEachChild(visit);
  };
  visit(parsed);
  return { names, escapes, spellings };
};

const scanTypeScript = (files: string[]) => {
  const read = new Set<string>();
  const undeclaredEscapes: string[] = [];
  const declaredHandoffs = new Set<string>();
  const staleHandoffNames: string[] = [];
  for (const file of new Set(files)) {
    const relative = path.relative(REPO_ROOT, file);
    const { names, escapes, spellings } = extract(relative, readFileSync(file, "utf8"));
    for (const name of names) read.add(name);
    if (!escapes.length) continue;
    const declared = ENV_HANDOFFS[relative];
    if (!declared) {
      for (const line of escapes) undeclaredEscapes.push(`${relative}:${line}`);
      continue;
    }
    declaredHandoffs.add(relative);
    for (const name of declared) {
      if (spellings.has(name)) read.add(name);
      else staleHandoffNames.push(`${relative}:${name}`);
    }
  }
  const staleHandoffs = Object.keys(ENV_HANDOFFS)
    .filter((file) => !declaredHandoffs.has(file))
    .concat(staleHandoffNames);
  return { read, undeclaredEscapes, staleHandoffs };
};

interface RustToken {
  kind: "ident" | "string" | "punct";
  /** A string literal's contents; an identifier without its `r#`. */
  text: string;
  line: number;
}

/** Comments, characters and numbers are matched only to be skipped. A `'`
 *  that starts no character literal opens a lifetime and stays punctuation. */
const RUST_LEXEME = new RegExp(
  [
    String.raw`(?<space>\s+)`,
    String.raw`(?<lineComment>//[^\n]*)`,
    String.raw`(?<blockComment>/\*)`,
    String.raw`(?<rawString>(?:br|cr|r)(?<hashes>#*)")`,
    String.raw`(?<string>[bc]?"(?<body>(?:[^"\\]|\\[^])*)")`,
    String.raw`(?<char>b?'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])')`,
    String.raw`(?<ident>(?:r#)?[A-Za-z_][A-Za-z0-9_]*)`,
    String.raw`(?<number>[0-9][0-9A-Za-z_]*)`,
    String.raw`(?<punct>::|[^])`,
  ].join("|"),
  "uy",
);

const lexRust = (source: string): RustToken[] => {
  const tokens: RustToken[] = [];
  let line = 1;
  let offset = 0;
  const advance = (to: number) => {
    for (let k = offset; k < to; k++) if (source.charCodeAt(k) === 10) line++;
    offset = to;
  };
  while (offset < source.length) {
    RUST_LEXEME.lastIndex = offset;
    const groups = RUST_LEXEME.exec(source)!.groups!;
    const end = RUST_LEXEME.lastIndex;
    if (groups.blockComment) {
      let depth = 0;
      let k = offset;
      do {
        if (source.startsWith("/*", k)) depth++;
        else if (source.startsWith("*/", k)) depth--;
        else {
          k++;
          continue;
        }
        k += 2;
      } while (depth > 0 && k < source.length);
      advance(k);
      continue;
    }
    if (groups.rawString) {
      const close = source.indexOf(`"${groups.hashes}`, end);
      const stop = close === -1 ? source.length : close;
      tokens.push({ kind: "string", text: source.slice(end, stop), line });
      advance(close === -1 ? stop : stop + 1 + groups.hashes.length);
      continue;
    }
    if (groups.string) tokens.push({ kind: "string", text: groups.body, line });
    else if (groups.ident) tokens.push({ kind: "ident", text: groups.ident.replace(/^r#/, ""), line });
    else if (groups.punct) tokens.push({ kind: "punct", text: groups.punct, line });
    advance(end);
  }
  return tokens;
};

/** Whether the tokens from `index` on spell `texts`, string literals aside. */
const spells = (tokens: RustToken[], index: number, texts: string[]): boolean =>
  texts.every((text, k) => tokens[index + k]?.kind !== "string" && tokens[index + k]?.text === text);

const OPENERS = "([{";
const CLOSERS = ")]}";

const closing = (tokens: RustToken[], open: number): number => {
  let depth = 0;
  for (let k = open; k < tokens.length; k++) {
    if (tokens[k].kind !== "punct") continue;
    if (OPENERS.includes(tokens[k].text)) depth++;
    else if (CLOSERS.includes(tokens[k].text) && --depth === 0) return k;
  }
  return tokens.length - 1;
};

/** Items whose own syntax can hold a top-level comma (generics), so only a `;`
 *  or their block ends them. Anything else under an attribute — a field, a
 *  match arm, an argument — also ends at a comma. */
const ITEM_KEYWORDS = new Set([
  "fn", "mod", "struct", "enum", "union", "impl", "trait", "const", "static",
  "type", "use", "extern", "unsafe", "async", "let", "macro_rules",
]);

/** The index just past the item that starts at `start`; `head` is its first
 *  token after any visibility. Never runs past the enclosing block. */
const itemEnd = (tokens: RustToken[], start: number, head: number): number => {
  const commaEnds = !ITEM_KEYWORDS.has(tokens[head]?.text);
  for (let k = start; k < tokens.length; k++) {
    const { kind, text } = tokens[k];
    if (kind !== "punct") continue;
    if (OPENERS.includes(text)) {
      const end = closing(tokens, k);
      if (text === "{") return end + 1;
      k = end;
    } else if (CLOSERS.includes(text)) return k;
    else if (text === ";" || (commaEnds && text === ",")) return k + 1;
  }
  return tokens.length;
};

/** Where an out-of-line `mod name;` declared in `file` lives. */
const moduleFiles = (file: string, name: string, pathAttribute: string | undefined): string[] => {
  const dir = path.dirname(file);
  if (pathAttribute) return [path.join(dir, pathAttribute)];
  const parent = ["mod.rs", "lib.rs", "main.rs"].includes(path.basename(file))
    ? dir
    : path.join(dir, path.basename(file, ".rs"));
  return [path.join(parent, `${name}.rs`), path.join(parent, name, "mod.rs")];
};

const CFG_TEST = ["#", "[", "cfg", "(", "test", ")", "]"];

/** The file's tokens without its `#[cfg(test)]` items, and the files of the
 *  test modules it declares out of line. */
const withoutTests = (file: string, tokens: RustToken[]) => {
  const kept: RustToken[] = [];
  const testModules: string[] = [];
  for (let i = 0; i < tokens.length; ) {
    if (!spells(tokens, i, CFG_TEST)) {
      kept.push(tokens[i++]);
      continue;
    }
    let start = i + CFG_TEST.length;
    let pathAttribute: string | undefined;
    while (spells(tokens, start, ["#", "["])) {
      if (spells(tokens, start + 2, ["path", "="]) && tokens[start + 4]?.kind === "string") {
        pathAttribute = tokens[start + 4].text;
      }
      start = closing(tokens, start + 1) + 1;
    }
    let head = start;
    if (spells(tokens, head, ["pub"])) head = spells(tokens, head + 1, ["("]) ? closing(tokens, head + 1) + 1 : head + 1;
    if (spells(tokens, head, ["mod"]) && tokens[head + 1]?.kind === "ident" && spells(tokens, head + 2, [";"])) {
      testModules.push(...moduleFiles(file, tokens[head + 1].text, pathAttribute));
    }
    i = itemEnd(tokens, start, head);
  }
  return { tokens: kept, testModules };
};

const functionBodies = (tokens: RustToken[], names: string[]): Map<string, [number, number]> => {
  const bodies = new Map<string, [number, number]>();
  tokens.forEach((token, k) => {
    const name = tokens[k + 1];
    if (!spells(tokens, k, ["fn"]) || name?.kind !== "ident" || !names.includes(name.text)) return;
    let open = k + 2;
    while (open < tokens.length && !spells(tokens, open, ["{"])) {
      open = spells(tokens, open, ["("]) ? closing(tokens, open) + 1 : open + 1;
    }
    bodies.set(name.text, [open, closing(tokens, open)]);
  });
  return bodies;
};

/** A `use` that brings a reader in by its own name, globs it in, or renames
 *  the `env` module leaves later reads spelled in a way this scan cannot see. */
const importsReader = (tree: RustToken[]): boolean =>
  tree.some(
    (token, k) =>
      token.kind === "ident" &&
      token.text === "env" &&
      (spells(tree, k + 1, ["as"]) ||
        (spells(tree, k + 1, ["::"]) &&
          tree
            .slice(k + 2)
            .some(
              (rest) =>
                rest.text === "*" ||
                (rest.kind === "ident" && (QUALIFIED_READERS.has(rest.text) || WHOLE_ENVIRONMENT.has(rest.text))),
            ))),
  );

const scanRustFile = (relative: string, tokens: RustToken[]) => {
  const ownReaders = NAME_TAKING_READERS[relative] ?? [];
  const bodies = functionBodies(tokens, ownReaders);
  const names: string[] = [];
  const escapes: number[] = [];
  const passingThrough = new Set<string>();
  for (let i = 0; i < tokens.length; i++) {
    const token = tokens[i];
    if (token.kind !== "ident") continue;
    if (token.text === "use") {
      let end = i;
      while (end < tokens.length && !spells(tokens, end, [";"])) end++;
      if (importsReader(tokens.slice(i + 1, end))) escapes.push(token.line);
      i = end;
      continue;
    }
    const viaEnv = spells(tokens, i - 2, ["env", "::"]);
    const bare = !["::", ".", "fn"].some((before) => spells(tokens, i - 1, [before]));
    if (viaEnv && WHOLE_ENVIRONMENT.has(token.text)) {
      escapes.push(token.line);
      continue;
    }
    if (!(viaEnv && QUALIFIED_READERS.has(token.text)) && !(bare && ownReaders.includes(token.text))) continue;
    if (!spells(tokens, i + 1, ["("])) {
      escapes.push(token.line);
      continue;
    }
    const argument = tokens[i + 2];
    if (argument?.kind === "string" && (spells(tokens, i + 3, [","]) || spells(tokens, i + 3, [")"]))) {
      names.push(argument.text);
      continue;
    }
    const enclosing = [...bodies].find(([, [open, close]]) => open < i && i < close);
    if (enclosing) passingThrough.add(enclosing[0]);
    else escapes.push(token.line);
  }
  return { names, escapes, passingThrough };
};

const scanRustServer = () => {
  const files = listFiles(path.join(REPO_ROOT, RUST_SERVER), true, /\.rs$/);
  const stripped = new Map(files.map((file) => [file, withoutTests(file, lexRust(readFileSync(file, "utf8")))]));
  const testModules = new Set([...stripped.values()].flatMap(({ testModules }) => testModules));
  const read = new Set<string>();
  const undeclaredEscapes: string[] = [];
  const passingThrough = new Map<string, Set<string>>();
  for (const [file, { tokens }] of stripped) {
    if (testModules.has(file)) continue;
    const relative = path.relative(REPO_ROOT, file);
    const scan = scanRustFile(relative, tokens);
    for (const name of scan.names) read.add(name);
    for (const line of scan.escapes) undeclaredEscapes.push(`${relative}:${line}`);
    passingThrough.set(relative, scan.passingThrough);
  }
  const staleReaders = Object.entries(NAME_TAKING_READERS).flatMap(([file, names]) =>
    names.filter((name) => !passingThrough.get(file)?.has(name)).map((name) => `${file}:${name}`),
  );
  return { read, undeclaredEscapes, staleReaders };
};

const shellReads = (): string[] =>
  listFiles(REPO_ROOT, false, /\.sh$/).flatMap((file) =>
    [...readFileSync(file, "utf8").matchAll(/\$\{?([A-Z_][A-Z0-9_]*)/g)].map((match) => match[1]),
  );

const once = <T>(compute: () => T): (() => T) => {
  let value: T | undefined;
  return () => (value ??= compute());
};

const rustServer = once(scanRustServer);
const deployedTypeScript = once(() =>
  scanTypeScript([...typeScriptFilesUnder(DEPLOYED_TS_ROOTS), ...accountScriptSources()]),
);
const allTypeScript = once(() => scanTypeScript(typeScriptFilesUnder(ALL_TS_ROOTS)));

const variables = (...sources: Iterable<string>[]): Set<string> =>
  new Set(sources.flatMap((names) => [...names]).filter((name) => VARIABLE_NAME.test(name)));

const documentedVariables = (): Set<string> => {
  const source = readFileSync(path.join(REPO_ROOT, ".env.example"), "utf8");
  return new Set([...source.matchAll(/^#?\s*([A-Z_][A-Z0-9_]*)=/gm)].map((match) => match[1]));
};

describe(".env.example", () => {
  it("documents every variable the server, the web client and the account script read", () => {
    const documented = documentedVariables();
    const read = variables(rustServer().read, deployedTypeScript().read);
    const undocumented = [...read].filter((name) => !documented.has(name)).sort();
    expect(undocumented).toEqual([]);
  });

  it("documents no variable that is never read", () => {
    const read = variables(rustServer().read, allTypeScript().read, shellReads());
    const dead = [...documentedVariables()].filter((name) => !read.has(name)).sort();
    expect(dead).toEqual([]);
  });

  it("has no env read it cannot resolve to a name", () => {
    const unresolved = [...rustServer().undeclaredEscapes, ...allTypeScript().undeclaredEscapes].sort();
    expect(unresolved).toEqual([]);
  });

  it("declares no env handoff or name-taking reader that has gone away", () => {
    const stale = [...rustServer().staleReaders, ...allTypeScript().staleHandoffs].sort();
    expect(stale).toEqual([]);
  });
});
