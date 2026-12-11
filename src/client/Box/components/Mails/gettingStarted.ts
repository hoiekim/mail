/** What the landing page's prose says in place of a domain it can't name. */
export const UNKNOWN_DOMAIN = "your domain";

/**
 * What an example address (a code span) shows in place of a domain it can't
 * name: `shop@<your-domain>`, one word like an address. A code span shows it
 * as written, never as markup.
 */
export const UNKNOWN_DOMAIN_IN_CODE = "<your-domain>";

// A host name as the server allows one: letters, digits, dots and hyphens,
// as in a DNS label and an account name. None of these can open markup or a
// Markdown span (an underscore could open emphasis), so the name goes into
// the text as it is.
const HOST_NAME = /^[a-z0-9.-]+$/;

// A one-line code span. Splitting on it with the capturing group keeps the
// spans, at the odd indices.
const CODE_SPAN = /(`[^`\n]*`)/;

/**
 * The landing page's text (`public/text/getting_started.md`) with every
 * `{{domain}}` filled in with the reader's own domain, so its examples are
 * addresses they can hand out. The text is rendered as HTML, so a value that
 * is not a plain host name — or none yet, before the domain has loaded — is
 * never written in. The prose then says "your domain", and an example
 * address `shop@<your-domain>`.
 */
export const fillLandingText = (markdown: string, domain: string): string => {
  const name = domain.trim().toLowerCase();
  const known = HOST_NAME.test(name);
  return markdown
    .split(CODE_SPAN)
    .map((part, index) => {
      const inCode = index % 2 === 1;
      const value = known ? name : inCode ? UNKNOWN_DOMAIN_IN_CODE : UNKNOWN_DOMAIN;
      return part.split("{{domain}}").join(value);
    })
    .join("");
};
