import net from "net";
import { reportViolation } from "./contract";

/** A message the sink took: its envelope, and its data with the dot-stuffing undone. */
export interface SunkMessage {
  from: string;
  to: string[];
  data: string;
}

/**
 * A mail server that takes every message and keeps it, standing in for the
 * recipients' servers when the server under test delivers mail itself.
 *
 * It holds each session to SMTP (RFC 5321) as a receiving server does: a
 * command out of order, one it doesn't know, a line too long, a bare CR or LF,
 * or 8-bit data never declared is a contract violation (`contract.ts`), and
 * is answered with the error such a server gives.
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

const SERVICE = "SMTP server";
/** The longest command line, and the longest line of a message, with its CRLF (RFC 5321 4.5.3.1). */
const COMMAND_LINE_MAX = 512;
const TEXT_LINE_MAX = 1000;
/** A domain, or an address literal such as `[127.0.0.1]`. */
const HELO_ARGUMENT = /^(?:[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*|\[[^\]\s]+\])$/;
/** `MAIL FROM:<path>` or `RCPT TO:<path>`, then any parameters. */
const PATH_COMMAND = /^(MAIL FROM|RCPT TO):<([^<>\s]*)>((?: [A-Za-z0-9-]+(?:=\S+)?)*)$/i;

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
    let greeted = false;
    /** The open transaction: `MAIL FROM` taken, recipients accepted so far. */
    let transaction: { from: string; eightBit: boolean; to: string[] } | null = null;
    let data: string[] | null = null;
    const answer = (line: string) => socket.write(`${line}\r\n`);
    /** Records what the client did wrong and answers it as a server would. */
    const refuse = (request: string, problem: string, reply: string) => {
      reportViolation({ service: SERVICE, request: request.slice(0, 80), problems: [problem] });
      answer(reply);
    };

    const takeDataLine = (line: string) => {
      if (line !== ".") {
        if (line.length + 2 > TEXT_LINE_MAX) {
          reportViolation({ service: SERVICE, request: "DATA", problems: [`a message line of ${line.length + 2} octets`] });
        }
        data!.push(line.startsWith(".") ? line.slice(1) : line);
        return;
      }
      const text = `${data!.join("\r\n")}\r\n`;
      data = null;
      const { from, to, eightBit } = transaction!;
      transaction = null;
      if (!eightBit && /[^\x00-\x7f]/.test(text)) {
        return refuse("DATA", "8-bit message data without BODY=8BITMIME", "554 5.6.0 Message contains 8-bit data");
      }
      sink.messages.push({ from, to, data: text });
      answer("250 2.0.0 Queued");
    };

    const takeCommand = (line: string) => {
      if (line.length + 2 > COMMAND_LINE_MAX) {
        return refuse(line, `a command line of ${line.length + 2} octets`, "500 5.5.2 Line too long");
      }
      const verb = line.split(/[ :]/)[0]!.toUpperCase();
      const argument = line.slice(verb.length).trim();
      if (verb === "EHLO" || verb === "HELO") {
        if (!HELO_ARGUMENT.test(argument)) {
          return refuse(line, `${verb} without a domain or address literal`, "501 5.5.4 Syntax: EHLO hostname");
        }
        [greeted, transaction] = [true, null];
        return answer(verb === "EHLO" ? "250-sink.test\r\n250-8BITMIME\r\n250 SIZE 36700160" : "250 sink.test");
      }
      if (verb === "QUIT") {
        answer("221 Bye");
        return void socket.end();
      }
      if (verb === "NOOP") return answer("250 OK");
      if (verb === "RSET") {
        transaction = null;
        return answer("250 OK");
      }
      if (!["MAIL", "RCPT", "DATA"].includes(verb)) {
        return refuse(line, `a command the server doesn't know: ${verb}`, "502 5.5.2 Command not implemented");
      }
      if (!greeted) return refuse(line, `${verb} before EHLO or HELO`, "503 5.5.1 Send EHLO first");
      if (verb === "DATA") {
        if (argument) return refuse(line, "DATA with an argument", "501 5.5.4 Syntax: DATA");
        if (!transaction?.to.length) {
          return refuse(line, "DATA without an accepted recipient", "503 5.5.1 Need RCPT command");
        }
        data = [];
        return answer("354 End with <CRLF>.<CRLF>");
      }
      const path = PATH_COMMAND.exec(line);
      if (verb === "MAIL") {
        if (transaction) return refuse(line, "MAIL during a transaction", "503 5.5.1 Nested MAIL command");
        if (!path || path[1]!.toUpperCase() !== "MAIL FROM") {
          return refuse(line, "MAIL not as MAIL FROM:<address>", "501 5.5.4 Syntax: MAIL FROM:<address>");
        }
        const eightBit = /(^| )BODY=8BITMIME( |$)/i.test(path[3]!);
        transaction = { from: path[2]!, eightBit, to: [] };
        return answer("250 OK");
      }
      if (!transaction) return refuse(line, "RCPT before MAIL", "503 5.5.1 Need MAIL command");
      if (!path || path[1]!.toUpperCase() !== "RCPT TO" || !path[2]) {
        return refuse(line, "RCPT not as RCPT TO:<address>", "501 5.5.4 Syntax: RCPT TO:<address>");
      }
      const reply = sink.rcpt(path[2]!);
      if (reply.startsWith("25")) transaction.to.push(path[2]!);
      answer(reply);
    };

    socket.on("error", () => {});
    socket.on("data", (chunk) => {
      buffer += chunk.toString("latin1");
      // Lines are read from an offset and the rest kept once per chunk, so
      // a message of many lines is read in one pass.
      let start = 0;
      let end: number;
      while ((end = buffer.indexOf("\r\n", start)) >= 0) {
        const line = buffer.slice(start, end);
        start = end + 2;
        if (/[\r\n]/.test(line)) {
          // A bare CR or LF ends a line for some servers and not others: the
          // way a message smuggles in another (RFC 5321 2.3.8).
          reportViolation({ service: SERVICE, request: JSON.stringify(line.slice(0, 80)), problems: ["a bare CR or LF"] });
          answer("500 5.5.2 Bare CR or LF not allowed");
          return void socket.end();
        }
        if (data) takeDataLine(line);
        else takeCommand(line);
      }
      buffer = buffer.slice(start);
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
