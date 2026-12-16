import { randomUUID } from "node:crypto";
import { Wire } from "./core";

export function serverOrigin(value: string) {
  const input = value.trim();
  const invalid = Error(
    "Enter an HTTPS server URL without a path, credentials or query.",
  );
  if (!/^https?:\/\/[^/?#@\\\s]+\/?$/.test(input)) throw invalid;
  let url: URL;
  try {
    url = new URL(input);
  } catch {
    throw invalid;
  }
  if (url.port === "0") throw invalid;
  if (
    url.protocol === "http:" &&
    !["127.0.0.1", "[::1]"].includes(url.hostname)
  )
    throw Error("Use HTTPS or local HTTP at 127.0.0.1 or [::1].");
  return url.origin;
}

export function hostCommand(clientId: string, port: string) {
  if (
    !/^[a-zA-Z0-9._-]{1,128}$/.test(clientId) ||
    /^(gh[opusr]_|github_pat_|[a-f0-9]{40,}$|[0-9]+$)/i.test(clientId)
  )
    throw Error("Enter the app’s public Client ID only.");
  if (!/^[1-9]\d{0,4}$/.test(port) || Number(port) > 65535)
    throw Error("Use a port from 1 to 65535.");
  return "TEAMMATES_GITHUB_CLIENT_ID=" + clientId + " just serve " + port;
}

type Session = { server: string; github: boolean; wire: Wire; user: string };
type Attempt = {
  server: string;
  github: boolean;
  wire: Wire;
  code?: string;
  user?: string;
  pending: Promise<Session | undefined>;
};

export class Remote {
  private current?: Attempt;

  constructor(
    private changed: () => void,
    private Transport = Wire,
  ) {}

  get state() {
    if (!this.current) return undefined;
    const { server, github, code, user } = this.current;
    return { server, github, code, user };
  }

  disconnect(wire?: Wire) {
    if (!this.current || (wire && this.current.wire !== wire)) return;
    const previous = this.current;
    this.current = undefined;
    previous.wire.close();
    this.changed();
  }

  connect(
    input: string,
    github: boolean,
    prompt?: (code: string, wire: Wire) => void,
  ) {
    const server = serverOrigin(input);
    if (this.current?.server === server && this.current.github === github)
      return this.current.pending;
    this.disconnect();
    const wire = new this.Transport(
      { server, github },
      () => {},
      () => {
        // Let a pending hello report its own error, including a missing CLI.
        if (this.current?.wire === wire && this.current.user)
          this.disconnect(wire);
      },
      (event, data) => {
        const active = this.current;
        if (
          !github ||
          active?.wire !== wire ||
          active.user ||
          active.code ||
          event !== "auth.github" ||
          typeof data?.user_code !== "string" ||
          !/^[A-Z0-9]{4}-[A-Z0-9]{4}$/.test(data.user_code)
        )
          return;
        active.code = data.user_code;
        this.changed();
        prompt?.(data.user_code, wire);
      },
    );
    const pending = wire
      .request("hello", { client_instance_id: randomUUID() })
      .then((hello) => {
        if (this.current?.wire !== wire) return undefined;
        const user = hello.username || hello.principal_id;
        if (
          typeof user !== "string" ||
          !user ||
          !hello.capabilities?.includes("shared_discussions")
        )
          throw Error("Incompatible server");
        this.current.user = user;
        this.current.code = undefined;
        this.changed();
        return { server, github, wire, user };
      })
      .catch((error) => {
        if (this.current?.wire !== wire) return undefined;
        this.disconnect(wire);
        throw error;
      });
    this.current = { server, github, wire, pending };
    this.changed();
    return pending;
  }
}
