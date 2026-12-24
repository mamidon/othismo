import cons from "/dev/cons";

export function serve(req) {
  if (req.verb === "write" && req.path === "/") {
    cons.write((req.text || "").toUpperCase());
    req.reply("");
    return;
  }
  req.fail(1, "not_found");
}
