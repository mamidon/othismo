import cons from "/dev/cons";

export function start() {
  cons.watch((msg) => {
    if (!msg.done && msg.text) cons.write(msg.text);
  });
}

export function serve(req) {
  req.fail(1, "not_found");
}
