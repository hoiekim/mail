import net from "net";

/** A message the sink took: its envelope, and its data with the dot-stuffing undone. */
export interface SunkMessage {
  from: string;
  to: string[];
  data: string;
}

/**
 * A mail server that takes every message and keeps it, standing in for the
 * recipients' servers when the server under test delivers mail itself.
 */
export interface SmtpSink {
  port: number;
  messages: SunkMessage[];
  /** The answer to each `RCPT TO`; `250 OK` unless a test sets another. */
  rcpt: (address: string) => string;
  /** Forgets what it took and answers every recipient again. */
  reset(): void;
  stop(): Promise<void>;
}

const addressIn = (line: string) => /<([^>]*)>/.exec(line)?.[1] ?? "";

export const startSmtpSink = async (): Promise<SmtpSink> => {
  const accepting = () => "250 OK";
  const sink: Omit<SmtpSink, "port" | "stop"> = {
    messages: [],
    rcpt: accepting,
    reset() {
      sink.messages.length = 0;
      sink.rcpt = accepting;
    },
  };
  const server = net.createServer((socket) => {
    let buffer = "";
    let inData = false;
    let from = "";
    let to: string[] = [];
    let data: string[] = [];
    const answer = (line: string) => socket.write(`${line}\r\n`);
    socket.on("error", () => {});
    socket.on("data", (chunk) => {
      buffer += chunk.toString("latin1");
      let end: number;
      while ((end = buffer.indexOf("\r\n")) >= 0) {
        const line = buffer.slice(0, end);
        buffer = buffer.slice(end + 2);
        if (inData) {
          if (line !== ".") {
            data.push(line.startsWith(".") ? line.slice(1) : line);
            continue;
          }
          sink.messages.push({ from, to, data: `${data.join("\r\n")}\r\n` });
          [inData, from, to, data] = [false, "", [], []];
          answer("250 2.0.0 Queued");
          continue;
        }
        const verb = line.split(/[ :]/)[0]!.toUpperCase();
        if (verb === "EHLO") answer("250-sink.test\r\n250 8BITMIME");
        else if (verb === "HELO") answer("250 sink.test");
        else if (verb === "MAIL") {
          from = addressIn(line);
          answer("250 OK");
        } else if (verb === "RCPT") {
          const address = addressIn(line);
          const reply = sink.rcpt(address);
          if (reply.startsWith("25")) to.push(address);
          answer(reply);
        } else if (verb === "DATA") {
          inData = true;
          answer("354 End with <CRLF>.<CRLF>");
        } else if (verb === "QUIT") {
          answer("221 Bye");
          socket.end();
        } else answer("502 Command not implemented");
      }
    });
    answer("220 sink.test ESMTP");
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = (server.address() as net.AddressInfo).port;
  return Object.assign(sink, {
    port,
    stop: () => new Promise<void>((resolve) => server.close(() => resolve())),
  });
};
