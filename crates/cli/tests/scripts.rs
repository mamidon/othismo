//! JS/TS guest objects: isolated heaps, mounted imports, denied imports,
//! TypeScript, and resource limits.

mod common;

use common::{run_image, Fixture};
use othismo::runtime::Options;
use std::time::Duration;

const CONS: &str = "import { Console, MemoryConsole } from env";

fn echo_header() -> &'static str {
    "export object Echo { needs { / watch -> text/plain*, write text/plain } at /dev/cons }"
}

#[test]
fn typescript_guest_echoes_console_lines() {
    let f = Fixture::new("js_ts_echo");
    f.file("scripts/Echo.oth", echo_header());
    f.file(
        "scripts/Echo.ts",
        r#"
        import cons from "/dev/cons";
        export function start(): void {
          cons.watch((msg: { done: boolean; text?: string }) => {
            if (!msg.done && msg.text) cons.write(msg.text);
          });
        }
        export function serve(req: { fail: (n: number, c: string) => void }): void {
          req.fail(1, "not_found");
        }
        "#,
    );
    f.file(
        "test.oth",
        format!(
            "import {{ Echo }} from \"./scripts/Echo.oth\"\n{CONS}\nneeds Console at /dev/cons\ninstance echo of Echo {{ bind /dev/cons }}\n"
        ),
    );
    let out = run_image(&f.image(), "hello\n", Options::default()).unwrap();
    assert_eq!(out, "hello\n");
}

#[test]
fn mounted_host_and_peer_imports_work() {
    let f = Fixture::new("js_peer");
    f.file(
        "scripts/Greeter.oth",
        "export object Greeter { needs { / watch -> text/plain*, write text/plain } at /dev/cons  needs { / write text/plain } at /shouter }",
    );
    f.file(
        "scripts/Greeter.js",
        r#"
        import cons from "/dev/cons";
        import shouter from "/shouter";
        export function start() {
          cons.watch((msg) => {
            if (!msg.done && msg.text) {
              cons.write("hi " + msg.text);
              shouter.write(msg.text);
            }
          });
        }
        export function serve(req) { req.fail(1, "not_found"); }
        "#,
    );
    f.file(
        "scripts/Shouter.oth",
        "export object Shouter { needs { / write text/plain } at /dev/cons  serves { / write text/plain } }",
    );
    f.file(
        "scripts/Shouter.js",
        r#"
        import cons from "/dev/cons";
        export function serve(req) {
          cons.write((req.text || "").toUpperCase());
          req.reply("");
        }
        "#,
    );
    f.file(
        "test.oth",
        format!(
            "import {{ Greeter }} from \"./scripts/Greeter.oth\"\n\
             import {{ Shouter }} from \"./scripts/Shouter.oth\"\n\
             {CONS}\nneeds Console at /dev/cons\n\
             instance shouter of Shouter {{ bind /dev/cons }}\n\
             instance greeter of Greeter {{ bind /dev/cons  mount /shouter from shouter }}\n"
        ),
    );
    let out = run_image(&f.image(), "ada\n", Options::default()).unwrap();
    assert_eq!(out, "hi ada\nADA\n");
}

#[test]
fn unmounted_and_bare_imports_are_refused_at_check() {
    let f = Fixture::new("js_denied");
    f.file("scripts/Echo.oth", echo_header());
    f.file(
        "scripts/Echo.js",
        "import nope from \"/secret\";\nexport function serve() {}\n",
    );
    f.file(
        "test.oth",
        format!(
            "import {{ Echo }} from \"./scripts/Echo.oth\"\n{CONS}\nneeds Console at /dev/cons\ninstance echo of Echo {{ bind /dev/cons }}\n"
        ),
    );
    let err = format!("{:#}", othismo::pack::load(&f.image()).unwrap_err());
    assert!(err.contains("imports `/secret`") && err.contains("not mounted"), "{err}");

    f.file("scripts/Echo.js", "import fs from \"fs\";\nexport function serve() {}\n");
    let err = format!("{:#}", othismo::pack::load(&f.image()).unwrap_err());
    assert!(err.contains("imports `fs`") && err.contains("not a mounted path"), "{err}");
}

#[test]
fn two_instances_do_not_share_a_heap() {
    let f = Fixture::new("js_heaps");
    f.file(
        "scripts/Counter.oth",
        "export object Counter { needs { / write text/plain } at /dev/cons  serves { / read -> text/plain } }",
    );
    f.file(
        "scripts/Counter.js",
        r#"
        globalThis.n = (globalThis.n || 0) + 1;
        export function serve(req) { req.reply(String(globalThis.n)); }
        "#,
    );
    f.file(
        "test.oth",
        format!(
            "import {{ Counter }} from \"./scripts/Counter.oth\"\n\
             {CONS}\nneeds Console at /dev/cons\n\
             instance a of Counter {{ bind /dev/cons }}\n\
             instance b of Counter {{ bind /dev/cons }}\n\
             mount /a from a\nmount /b from b\n"
        ),
    );
    let mut pack = othismo::pack::load(&f.image()).unwrap();
    othismo::slots::bind(&mut pack.program, &othismo::formats(), &[]).unwrap();
    let mut rt = othismo::runtime::Runtime::new(
        &pack,
        othismo::runtime::Io { input: Box::new(std::io::Cursor::new(Vec::new())), output: Box::new(std::io::sink()) },
        Options::default(),
    )
    .unwrap();
    rt.start().unwrap();
    let a = rt.ask(1, othismo::verb::Verb::Read, "/", None).unwrap();
    let b = rt.ask(2, othismo::verb::Verb::Read, "/", None).unwrap();
    let text = |answers: Vec<othismo::runtime::Answered>| {
        String::from_utf8(answers[0].body.as_ref().unwrap().bytes.clone()).unwrap()
    };
    assert_eq!(text(a), "1");
    assert_eq!(text(b), "1");
}

#[test]
fn interrupt_and_memory_limits_stop_a_guest() {
    let f = Fixture::new("js_limits");
    f.file("scripts/Loop.oth", "export object Loop { serves { / read -> text/plain } }");
    f.file(
        "scripts/Loop.js",
        "export function serve(req) { while (true) {} }\n",
    );
    f.file("test.oth", "import { Loop } from \"./scripts/Loop.oth\"\ninstance loop of Loop\nmount /loop from loop\n");
    let mut pack = othismo::pack::load(&f.image()).unwrap();
    othismo::slots::bind(&mut pack.program, &othismo::formats(), &[]).unwrap();
    let mut rt = othismo::runtime::Runtime::new(
        &pack,
        othismo::runtime::Io { input: Box::new(std::io::Cursor::new(Vec::new())), output: Box::new(std::io::sink()) },
        Options { turn_timeout: Duration::from_millis(50), ..Default::default() },
    )
    .unwrap();
    rt.start().unwrap();
    let err = format!("{:#}", rt.ask(0, othismo::verb::Verb::Read, "/", None).unwrap_err());
    assert!(err.contains("failed") || err.contains("interrupt") || err.contains("Loop"), "{err}");

    f.file(
        "scripts/Loop.js",
        "export function serve(req) { const a = []; while (true) a.push(new Array(10000).fill(1)); }\n",
    );
    let mut pack = othismo::pack::load(&f.image()).unwrap();
    othismo::slots::bind(&mut pack.program, &othismo::formats(), &[]).unwrap();
    let mut rt = othismo::runtime::Runtime::new(
        &pack,
        othismo::runtime::Io { input: Box::new(std::io::Cursor::new(Vec::new())), output: Box::new(std::io::sink()) },
        Options { memory_limit: 512 * 1024, turn_timeout: Duration::from_secs(2), ..Default::default() },
    )
    .unwrap();
    rt.start().unwrap();
    let err = format!("{:#}", rt.ask(0, othismo::verb::Verb::Read, "/", None).unwrap_err());
    assert!(err.contains("failed") || err.contains("memory") || err.contains("Loop"), "{err}");
}

#[test]
fn js_hello_example_echoes() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/js-hello/js-hello.oth");
    let out = run_image(&path, "hello\n", Options::default()).unwrap();
    assert_eq!(out, "hello\n");
}

#[test]
fn js_greeter_example_uses_typescript_and_a_peer() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/js-greeter/js-greeter.oth");
    let out = run_image(&path, "ada\n", Options::default()).unwrap();
    assert_eq!(out, "Hello, ada.\nHELLO, ADA.\n");
}
