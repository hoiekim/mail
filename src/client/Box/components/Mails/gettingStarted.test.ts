import { describe, it, expect } from "bun:test";
import { readFileSync } from "fs";
import path from "path";
import { marked } from "marked";
import { fillLandingText, UNKNOWN_DOMAIN } from "./gettingStarted";

const landingText = readFileSync(
  path.resolve(import.meta.dir, "../../../../../public/text/getting_started.md"),
  "utf8"
);

describe("fillLandingText", () => {
  it("names the reader's domain everywhere the text has the placeholder", () => {
    const filled = fillLandingText(
      "Mail at **{{domain}}**: try `shop@{{domain}}`.",
      "alice.example.com"
    );
    expect(filled).toBe(
      "Mail at **alice.example.com**: try `shop@alice.example.com`."
    );
  });

  it("writes the domain in lower case, without surrounding space", () => {
    expect(fillLandingText("{{domain}}", "  Alice.Example.COM ")).toBe(
      "alice.example.com"
    );
  });

  it("says 'your domain' before the domain has loaded", () => {
    expect(fillLandingText("at {{domain}}", "")).toBe(`at ${UNKNOWN_DOMAIN}`);
  });

  it("never writes a value that is not a host name into the HTML", () => {
    const hostile = '<img src=x onerror="alert(1)">.example.com';
    const html = marked(fillLandingText("at **{{domain}}**", hostile));
    expect(html).not.toContain("<img");
    expect(html).toContain(UNKNOWN_DOMAIN);
  });

  it("fills every placeholder in the landing page's text", () => {
    expect(landingText).toContain("{{domain}}");
    const filled = fillLandingText(landingText, "alice.example.com");
    expect(filled).not.toContain("{{");
    expect(filled).toContain("shop@alice.example.com");
  });
});
