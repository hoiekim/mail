import js from "@eslint/js";
import tsParser from "@typescript-eslint/parser";
import tsPlugin from "@typescript-eslint/eslint-plugin";
import globals from "globals";

// tsconfig's bun-types declare Node's globals for every file, so TypeScript
// accepts them in browser code; this list is what refuses them.
const nodeOnlyGlobals = Object.keys(globals.node)
  .filter((name) => !(name in globals.browser))
  .map((name) => ({
    name,
    message: "The web client runs in the browser, which has no Node globals.",
  }));

export default [
  {
    files: ["src/**/*.ts", "src/**/*.tsx"],
    languageOptions: {
      parser: tsParser,
      parserOptions: {
        ecmaVersion: "latest",
        sourceType: "module",
      },
      globals: globals.browser,
    },
    plugins: {
      "@typescript-eslint": tsPlugin,
    },
    rules: {
      // TypeScript-specific rules
      "@typescript-eslint/no-unused-vars": [
        "warn",
        { argsIgnorePattern: "^_", varsIgnorePattern: "^_" },
      ],
      "@typescript-eslint/no-explicit-any": "error",

      // Disable base rules that conflict with TypeScript
      "no-unused-vars": "off",
      "no-undef": "off", // TypeScript handles this
      "no-restricted-globals": ["error", ...nodeOnlyGlobals],

      // From eslint:recommended but applicable
      "no-extra-boolean-cast": "error",
      "no-async-promise-executor": "error",
      "no-case-declarations": "error",
      "no-prototype-builtins": "error",

      // Helpful rules
      "no-console": "off", // Allow console
      "prefer-const": "error",
    },
  },
  {
    // Tests run under Bun.
    files: ["src/**/*.test.ts", "src/**/*.test.tsx"],
    languageOptions: {
      globals: globals.node,
    },
    rules: {
      "no-restricted-globals": "off",
    },
  },
  {
    ignores: ["build/**", "node_modules/**", "coverage/**", "*.config.js"],
  },
];
