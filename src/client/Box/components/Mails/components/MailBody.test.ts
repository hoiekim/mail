import { describe, it, expect, beforeAll, afterAll } from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";

beforeAll(() => {
  GlobalRegistrator.register();
});
afterAll(() => GlobalRegistrator.unregister());

const buildContent = (html: string) => {
  const root = document.createElement("div");
  root.innerHTML = html;
  return root;
};

describe("normalizeViewerLinks", () => {
  it("preserves nested img elements inside links and sets target=_blank", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const content = buildContent(
      '<a id="logo" href="https://example.com"><img src="https://example.com/logo.png" alt="Logo"></a>'
    );

    normalizeViewerLinks(content);

    const anchor = content.querySelector("a") as HTMLAnchorElement;
    expect(anchor.getAttribute("target")).toBe("_blank");
    expect(content.querySelectorAll("a img").length).toBe(1);
    expect(anchor.querySelector("img")?.getAttribute("src")).toBe(
      "https://example.com/logo.png"
    );
  });

  it("preserves mixed text and img children even when text exceeds 50 chars", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const longLabel = "Promotional label that stretches well past fifty characters";
    const content = buildContent(
      `<a href="https://example.com">${longLabel}<img src="https://example.com/badge.png" alt="Badge"></a>`
    );

    normalizeViewerLinks(content);

    const anchor = content.querySelector("a") as HTMLAnchorElement;
    expect(anchor.getAttribute("target")).toBe("_blank");
    expect(anchor.querySelectorAll("img").length).toBe(1);
    expect(anchor.textContent).toBe(longLabel);
  });

  it("preserves nested formatting elements such as span and b", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const content = buildContent(
      '<a href="https://example.com"><span>View</span> <b>the complete quarterly summary report for this year</b></a>'
    );

    normalizeViewerLinks(content);

    const anchor = content.querySelector("a") as HTMLAnchorElement;
    expect(anchor.querySelector("span")?.textContent).toBe("View");
    expect(anchor.querySelector("b")?.textContent).toBe(
      "the complete quarterly summary report for this year"
    );
  });

  it("shortens plain text links longer than 50 characters", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const url = "https://example.com/a/very/long/path/that/exceeds/fifty/characters";
    const content = buildContent(`<a href="${url}">${url}</a>`);

    normalizeViewerLinks(content);

    const anchor = content.querySelector("a") as HTMLAnchorElement;
    expect(anchor.getAttribute("target")).toBe("_blank");
    expect(anchor.textContent).toBe(url.substring(0, 47) + "...");
    expect(anchor.textContent?.length).toBe(50);
  });

  it("collapses real newlines and whitespace when shortening long plain links", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const content = buildContent(
      '<a href="https://example.com">\n  https://example.com/path/with/\n  newlines/that/exceed/fifty/chars\n</a>'
    );
    const collapsed = "https://example.com/path/with/ newlines/that/exceed/fifty/chars";

    normalizeViewerLinks(content);

    const anchor = content.querySelector("a") as HTMLAnchorElement;
    expect(anchor.textContent).toBe(collapsed.substring(0, 47) + "...");
  });

  it("leaves short, exact-50, and whitespace-padded short plain links untouched", async () => {
    const { normalizeViewerLinks } = await import("./MailBody");
    const exact50 = "a".repeat(50);
    const padded = "          short link          \n          padded          ";
    const content = buildContent(
      `<a id="short" href="https://example.com" target="named">Read more</a>` +
        `<a id="exact" href="https://example.com" target="_self">${exact50}</a>` +
        `<a id="padded" href="https://example.com">${padded}</a>`
    );

    normalizeViewerLinks(content);

    const short = content.querySelector("#short") as HTMLAnchorElement;
    const exact = content.querySelector("#exact") as HTMLAnchorElement;
    const paddedLink = content.querySelector("#padded") as HTMLAnchorElement;
    expect(short.getAttribute("target")).toBe("named");
    expect(short.textContent).toBe("Read more");
    expect(exact.getAttribute("target")).toBe("_blank");
    expect(exact.textContent).toBe(exact50);
    expect(paddedLink.textContent).toBe(padded);
  });
});
