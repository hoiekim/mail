/** What the landing page says in place of a domain it can't name. */
export const UNKNOWN_DOMAIN = "your domain";

// A host name: letters, digits, dots, hyphens and (in an account name)
// underscores. Nothing here can open markup or a Markdown span, so the name
// goes into the text as it is.
const HOST_NAME = /^[a-z0-9._-]+$/;

/**
 * The landing page's text (`public/text/getting_started.md`) with every
 * `{{domain}}` filled in with the reader's own domain, so its examples are
 * addresses they can hand out. The text is rendered as HTML, so a value that
 * is not a plain host name — or none yet, before the domain has loaded — is
 * never written in: the page says "your domain" instead.
 */
export const fillLandingText = (markdown: string, domain: string): string => {
  const name = domain.trim().toLowerCase();
  const value = HOST_NAME.test(name) ? name : UNKNOWN_DOMAIN;
  return markdown.split("{{domain}}").join(value);
};
