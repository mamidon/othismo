// Generated from Greeter.oth by `othismo bindings`. Edit the header, not this file.

import { Call, Payload, Request, Server, Status, Then, Verb, ns, payloadOf, route, textOf, under } from "othismo"

/** Greets every name typed on the console, and has /shouter shout it. */
export class GreeterServer extends Server {
  /** `/greeting write text/plain` */
  writeGreeting(req: Request, body: string): void { req.fail(Status.NotSupported) }

  serve(req: Request): void {
    const m0 = route("/greeting", req.path)
    if (m0 !== null) {
      if (req.verb == Verb.Write) { const body = textOf(req, "text/plain"); if (body !== null) this.writeGreeting(req, body!); return }
      req.fail(Status.NotSupported)
      return
    }
    req.fail(Status.NotFound)
  }
}

export class ConsClient {
  constructor(public at: string) {}

  /** `/ watch -> text/plain*` */
  watch(then: Then): Call {
    return ns.call(Verb.Watch, under(this.at, ""), null, then)
  }

  /** `/ write text/plain` */
  write(body: string, then: Then | null = null): Call {
    return ns.call(Verb.Write, under(this.at, ""), Payload.text(body, "text/plain"), then)
  }
}

export const cons = new ConsClient("/dev/cons")

export class ShouterClient {
  constructor(public at: string) {}

  /** `/ write text/plain` */
  write(body: string, then: Then | null = null): Call {
    return ns.call(Verb.Write, under(this.at, ""), Payload.text(body, "text/plain"), then)
  }
}

export const shouter = new ShouterClient("/shouter")
