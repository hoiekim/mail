import { describe, it, expect } from "bun:test";
import { readFileSync } from "fs";
import path from "path";
import { marked } from "marked";
import {
  fillLandingText,
  UNKNOWN_DOMAIN,
  UNKNOWN_DOMAIN_IN_CODE
} from "./gettingStarted";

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

  it("keeps an example address one word before the domain has loaded", () => {
    expect(fillLandingText("at **{{domain}}**: `shop@{{domain}}`", "")).toBe(
      `at **${UNKNOWN_DOMAIN}**: \`shop@${UNKNOWN_DOMAIN_IN_CODE}\``
    );
  });

  it("shows the landing page's examples as placeholders, not markup, before the domain has loaded", () => {
    const html = marked(fillLandingText(landingText, ""));
    expect(html).toContain("<strong>your domain</strong>");
    expect(html).toContain("<code>shop@&lt;your-domain&gt;</code>");
    expect(html).toContain("<code>news@&lt;your-domain&gt;</code>");
    expect(html).not.toContain("@your domain");
    expect(html).not.toContain("<your");
    expect(html).not.toContain("{{");
  });

  it("takes no underscore, which could open emphasis", () => {
    expect(fillLandingText("{{domain}}", "a_b.example.com")).toBe(UNKNOWN_DOMAIN);
    const html = marked(fillLandingText("**{{domain}}**", "_alice_.example.com"));
    expect(html).not.toContain("<em>");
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
