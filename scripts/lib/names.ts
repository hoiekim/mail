/** The checks an account's names go through, as the server makes them. */

export const getDomain = () => process.env.EMAIL_DOMAIN || "mydomain";

/**
 * Whether `username` can name a mailbox: the account's own domain is
 * `<username>.<EMAIL_DOMAIN>`, so only a lower-case DNS label routes mail to
 * the account.
 */
export const isRoutableUsername = (username: string) =>
  /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(username);

/** The zone `EMAIL_DOMAIN` names, lower-cased: every account's own name sits under it. */
export const servedZone = (): string => getDomain().toLowerCase();

/** The account's own name under the served zone, e.g. `bob.example.com`. */
export const accountDomain = (username: string): string =>
  `${username.toLowerCase()}.${servedZone()}`;

/** The longest DNS name, RFC 1035 §2.3.4. */
export const DOMAIN_NAME_MAX_LENGTH = 253;

const LABEL = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

/**
 * The canonical spelling of a domain name someone typed, or null when it is
 * not one: lower-case ASCII labels (an internationalized name goes in its
 * `xn--` form), at least two of them, no trailing dot, at most 253 characters.
 */
export const normalizeDomainName = (input: unknown): string | null => {
  if (typeof input !== "string") return null;
  const name = input.trim().toLowerCase().replace(/\.$/, "");
  if (!name || name.length > DOMAIN_NAME_MAX_LENGTH) return null;
  const labels = name.split(".");
  if (labels.length < 2 || !labels.every((label) => LABEL.test(label))) return null;
  // A top-level label is never all digits, which also keeps out IPv4 literals.
  if (/^\d+$/.test(labels[labels.length - 1])) return null;
  return name;
};

export const isValidEmail = (email: string) => {
  const values = email.split("@");
  if (values.length !== 2) return false;
  const [local, domain] = values;
  // Local part: allow letters, digits, dots, underscores, hyphens, plus (case insensitive)
  const localValid = /^[a-zA-Z0-9._%+-]+$/.test(local);
  // Domain: allow letters, digits, dots, hyphens (case insensitive), must have at least one dot
  const domainValid = /^[a-zA-Z0-9.-]+$/.test(domain) && domain.includes(".");
  return localValid && domainValid;
};
