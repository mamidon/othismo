import cons from "/dev/cons";
import shouter from "/shouter";

let prefix: string = "Hi, ";

export function start(): void {
  cons.watch((msg: { done: boolean; text?: string }) => {
    if (!msg.done && msg.text) {
      const greeting = prefix + msg.text + ".";
      cons.write(greeting);
      shouter.write(greeting);
    }
  });
}

export function serve(req: { path: string; verb: string; text?: string; reply: (body: string) => void; fail: (errno: number, code: string) => void }): void {
  if (req.verb === "write" && req.path === "/greeting" && req.text) {
    prefix = req.text;
    req.reply("");
    return;
  }
  req.fail(1, "not_found");
}
