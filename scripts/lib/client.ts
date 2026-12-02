import { Pool, PoolOptions } from "./pool";

const {
  POSTGRES_HOST: host = "localhost",
  POSTGRES_PORT: port = "5432",
  POSTGRES_USER: user = "postgres",
  POSTGRES_PASSWORD: password,
  POSTGRES_DATABASE: database = "mail",
} = process.env;

const config: PoolOptions = {
  host,
  port: parseInt(port, 10),
  user,
  password,
  database,
  // The driver opens every connection on the first query rather than on
  // demand, so this is a standing connection count, not a ceiling.
  max: 10,
  idleTimeoutMillis: 30000,
  connectionTimeoutMillis: 2000,
  statementTimeoutMillis: 30_000,
  // Client-side backstop: fires if statement_timeout can't — e.g. the TCP
  // connection is silently wedged and the server never delivers the abort.
  queryTimeoutMillis: 30_000,
};

/** Opens no connection until the first statement; `scripts/user.ts` ends it. */
export const pool = new Pool(config);
