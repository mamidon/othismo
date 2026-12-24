//! Runtime behaviour, exercised with generated WAT modules so these tests
//! don't need the AssemblyScript toolchain.

mod common;

use common::{Fixture, module, run_image};
use othismo::{status::Status, verb::Verb};
use othismo::payload::Payload;
use othismo::runtime::Options;

/// What every fixture image imports from env.
const ENV: &str = "import { Console, Listener, Files, PackedFiles, MemoryConsole, MemoryListener } from env";

/// The image's needs that fixtures bind, and the trait each one is.
const NEEDS: &[(&str, &str)] = &[("/cons", "Console"), ("/files", "Files")];

/// `members` with each mount of `cons`, which is the root's need, written
/// as a bind of it.
fn bound(members: &str) -> String {
    let words: Vec<&str> = members.split_whitespace().collect();
    let mut out: Vec<String> = vec![];
    let mut i = 0;
    while i < words.len() {
        if words[i] == "mount" && i + 3 < words.len() && words[i + 2] == "from" && words[i + 3] == "cons" {
            out.push(format!("bind /{} into {}", words[i + 3], words[i + 1]));
            i += 4;
        } else {
            out.push(words[i].to_string());
            i += 1;
        }
    }
    out.join(" ")
}

/// One thing a scripted module does.
enum Act {
    /// Makes a request; with `expect`, the ticket is kept for `Cancel`.
    Call { verb: Verb, path: &'static str, body: Option<Payload>, expect: bool },
    /// Replies to the request being served: with `status` Ok, `body` and
    /// `done`; otherwise fails it.
    Reply { status: Status, body: Option<Payload>, done: bool },
    /// Fails the request being served, saying why.
    Fail(Status, &'static str),
    /// Replies to a made-up request id.
    ReplyTo(u32),
    /// Forwards the request being served.
    Forward(&'static str),
    /// Cancels the last call made with `expect`.
    Cancel,
    Bind { src: &'static str, at: &'static str, read_only: bool },
    Expose { at: &'static str, src: &'static str, read_only: bool },
    Unmount(&'static str),
    /// Writes the last status (an answer's or a bind's) to `path` as text,
    /// e.g. "not_found", or "ok (more)" for a reply that isn't the last.
    Report(&'static str),
    /// Writes the payload being handled to `path`.
    Echo(&'static str),
    /// Writes the bytes of the payload being handled to `path`, as text.
    EchoText(&'static str),
    /// `Echo` if there is a payload, otherwise `Report`.
    Show(&'static str),
    /// `EchoText` if there is a payload, otherwise `Report`.
    ShowText(&'static str),
}

/// What a module does in each entry point.
enum Steps {
    /// The same acts on every call.
    Each(Vec<Act>),
    /// `.0[n]` on the n-th call, then nothing.
    Nth(Vec<Vec<Act>>),
}

#[derive(Default)]
struct Script {
    start: Vec<Act>,
    serve: Option<Steps>,
    answer: Option<Steps>,
}

fn text(s: &str) -> Payload {
    Payload::text(s)
}

fn call(verb: Verb, path: &'static str) -> Act {
    Act::Call { verb, path, body: None, expect: true }
}

fn write(path: &'static str, body: Payload) -> Act {
    Act::Call { verb: Verb::Write, path, body: Some(body), expect: false }
}

fn reply(body: Payload) -> Act {
    Act::Reply { status: Status::OK, body: Some(body), done: true }
}

const INBOX: usize = 65536;
/// The statuses `Report` can tell apart.
const STATUSES: [Status; 11] = [
    Status::OK,
    Status::NOT_FOUND,
    Status::READ_ONLY,
    Status::NOT_SUPPORTED,
    Status::IS_DIRECTORY,
    Status::NOT_DIRECTORY,
    Status::EXISTS,
    Status::INVALID,
    Status::IO,
    Status::FORBIDDEN,
    Status::UNSUPPORTED_TYPE,
];

/// Builds the data segment and code for a script.
struct Wat {
    data: Vec<u8>,
}

impl Wat {
    /// Places `bytes` in the data segment; returns `(offset, len)`.
    fn put(&mut self, bytes: &[u8]) -> (usize, usize) {
        let at = 1024 + self.data.len();
        self.data.extend_from_slice(bytes);
        (at, bytes.len())
    }

    /// A payload's type and bytes in the data segment, as the four
    /// arguments that pass one: all 0 for none.
    fn body(&mut self, body: &Option<Payload>) -> [String; 4] {
        let Some(p) = body else { return [k(0), k(0), k(0), k(0)] };
        let (t, tl) = self.put(p.content_type.as_str().as_bytes());
        let (b, bl) = self.put(&p.bytes);
        [k(t), k(tl), k(b), k(bl)]
    }

    fn acts(&mut self, acts: &[Act]) -> String {
        acts.iter().map(|a| self.act(a)).collect::<Vec<_>>().join("\n")
    }

    fn act(&mut self, act: &Act) -> String {
        match act {
            Act::Call { verb, path, body, expect } => {
                let (p, pl) = self.put(path.as_bytes());
                let [t, tl, b, bl] = self.body(body);
                let call = wcall("call", &[k(*verb as usize), k(p), k(pl), t, tl, b, bl, k(*expect as usize)]);
                if *expect { format!("(global.set $ticket {call})") } else { format!("(drop {call})") }
            }
            Act::Reply { status, body, done } if status.is_ok() => {
                let [t, tl, b, bl] = self.body(body);
                wcall("reply", &[g("req"), t, tl, b, bl, k(*done as usize)])
            }
            Act::Reply { status, .. } => self.act(&Act::Fail(status.clone(), "")),
            Act::Fail(status, why) => {
                let (c, cl) = self.put(status.code.as_bytes());
                let (d, dl) = self.put(why.as_bytes());
                wcall("fail", &[g("req"), k(status.errno as usize), k(c), k(cl), k(d), k(dl)])
            }
            Act::ReplyTo(req) => wcall("reply", &[k(*req as usize), k(0), k(0), k(0), k(0), k(1)]),
            Act::Forward(path) => {
                let (p, pl) = self.put(path.as_bytes());
                wcall("forward", &[g("req"), k(p), k(pl)])
            }
            Act::Cancel => wcall("cancel", &[g("ticket")]),
            Act::Bind { src, at, read_only } | Act::Expose { at, src, read_only } => {
                let (s, sl) = self.put(src.as_bytes());
                let (a, al) = self.put(at.as_bytes());
                let call = match act {
                    Act::Bind { .. } => wcall("bind", &[k(s), k(sl), k(a), k(al), k(*read_only as usize)]),
                    _ => wcall("expose", &[k(a), k(al), k(s), k(sl), k(*read_only as usize)]),
                };
                format!("(global.set $status {call}) (global.set $done (i32.const 1))")
            }
            Act::Unmount(at) => {
                let (a, al) = self.put(at.as_bytes());
                let call = wcall("unmount", &[k(a), k(al)]);
                format!("(global.set $status {call}) (global.set $done (i32.const 1))")
            }
            Act::Report(path) => {
                let mut code = String::new();
                for status in STATUSES {
                    for done in [true, false] {
                        let msg = if done { format!("{status}") } else { format!("{status} (more)") };
                        let write = self.act(&write(path, text(&msg)));
                        let is = |var: &str, v: usize| format!("(i32.eq {} {})", g(var), k(v));
                        let cond = format!("(i32.and {} {})", is("status", status.errno as usize), is("done", done as usize));
                        code.push_str(&format!("(if {cond} (then {write}))\n"));
                    }
                }
                code
            }
            Act::Echo(path) => {
                let (p, pl) = self.put(path.as_bytes());
                let call = wcall("call", &[k(Verb::Write as usize), k(p), k(pl), g("tptr"), g("tlen"), g("bptr"), g("blen"), k(0)]);
                format!("(drop {call})")
            }
            Act::EchoText(path) => {
                let (p, pl) = self.put(path.as_bytes());
                let (t, tl) = self.put(b"text/plain");
                let call = wcall("call", &[k(Verb::Write as usize), k(p), k(pl), k(t), k(tl), g("bptr"), g("blen"), k(0)]);
                format!("(drop {call})")
            }
            Act::Show(path) | Act::ShowText(path) => {
                let echo = if matches!(act, Act::Show(_)) { Act::Echo(path) } else { Act::EchoText(path) };
                let (echo, report) = (self.act(&echo), self.act(&Act::Report(path)));
                // An error's code takes the place of a payload's type, so only an ok answer has one.
                let payload = "(i32.and (i32.eqz (global.get $status)) (i32.gt_u (global.get $tlen) (i32.const 0)))";
                format!("(if {payload} (then {echo}) (else {report}))")
            }
        }
    }

    fn steps(&mut self, steps: &Option<Steps>, counter: &str) -> String {
        match steps {
            None => String::new(),
            Some(Steps::Each(acts)) => self.acts(acts),
            Some(Steps::Nth(nth)) => nth
                .iter()
                .enumerate()
                .map(|(n, acts)| format!("(if (i32.eq (global.get {counter}) (i32.const {n})) (then {}))", self.acts(acts)))
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

/// `(call $name args...)`
fn wcall(name: &str, args: &[String]) -> String {
    format!("(call ${name} {})", args.join(" "))
}

fn k(v: usize) -> String {
    format!("(i32.const {v})")
}

fn g(name: &str) -> String {
    format!("(global.get ${name})")
}

fn script_wat(s: &Script) -> String {
    let mut w = Wat { data: vec![] };
    let start = w.acts(&s.start);
    let serve = w.steps(&s.serve, "$sn");
    let answer = w.steps(&s.answer, "$an");
    let data: String = w.data.iter().map(|b| format!("\\{b:02x}")).collect();
    format!(
        r#"(module
          (import "othismo" "call" (func $call (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32)))
          (import "othismo" "reply" (func $reply (param i32 i32 i32 i32 i32 i32)))
          (import "othismo" "fail" (func $fail (param i32 i32 i32 i32 i32 i32)))
          (import "othismo" "forward" (func $forward (param i32 i32 i32)))
          (import "othismo" "cancel" (func $cancel (param i32)))
          (import "othismo" "bind" (func $bind (param i32 i32 i32 i32 i32) (result i32)))
          (import "othismo" "unmount" (func $unmount (param i32 i32) (result i32)))
          (import "othismo" "expose" (func $expose (param i32 i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 3)
          (data (i32.const 1024) "{data}")
          (global $req (mut i32) (i32.const 0))
          (global $ticket (mut i32) (i32.const 0))
          (global $status (mut i32) (i32.const 0))
          (global $done (mut i32) (i32.const 0))
          (global $tptr (mut i32) (i32.const 0))
          (global $tlen (mut i32) (i32.const 0))
          (global $bptr (mut i32) (i32.const 0))
          (global $blen (mut i32) (i32.const 0))
          (global $sn (mut i32) (i32.const 0))
          (global $an (mut i32) (i32.const 0))
          (func (export "rt_inbox") (param i32) (result i32) (i32.const {INBOX}))
          (func (export "rt_start") {start})
          (func (export "rt_serve") (param i32 i32 i32 i32 i32 i32)
            (global.set $req (local.get 0))
            (global.set $tptr (i32.add (i32.const {INBOX}) (local.get 3)))
            (global.set $tlen (local.get 4))
            (global.set $bptr (i32.add (global.get $tptr) (local.get 4)))
            (global.set $blen (local.get 5))
            {serve}
            (global.set $sn (i32.add (global.get $sn) (i32.const 1))))
          (func (export "rt_answer") (param i32 i32 i32 i32 i32)
            (global.set $status (local.get 1))
            (global.set $done (local.get 4))
            (global.set $tptr (i32.const {INBOX}))
            (global.set $tlen (local.get 2))
            (global.set $bptr (i32.add (i32.const {INBOX}) (local.get 2)))
            (global.set $blen (local.get 3))
            {answer}
            (global.set $an (i32.add (global.get $an) (i32.const 1)))))"#
    )
}

/// Requests of every verb, with a payload of any type or none, answered
/// with anything: what a scripted module serves, and what it needs of
/// another.
fn anything(safe_only: bool) -> String {
    let verbs = othismo::verb::VERBS.iter().filter(|v| !safe_only || v.is_safe());
    let reqs: Vec<String> = verbs
        .flat_map(|v| match v {
            Verb::Stat | Verb::List => vec![v.to_string()],
            _ => vec![format!("{v} -> */**"), format!("{v} */* -> */**")],
        })
        .collect();
    format!("/** {}", reqs.join(", "))
}

/// A scripted module's header: it serves anything, and needs at each of
/// its mounts whatever is mounted there serves, as far as the mount allows,
/// and anything at the mount points it binds.
fn header(ty: &str, script: &Script, members: &str, types: &std::collections::HashMap<String, String>) -> String {
    let env = othismo::iface::env();
    let mut out = format!("object {ty} {{\n");
    let words: Vec<&str> = members.split_whitespace().collect();
    for (i, w) in words.iter().enumerate() {
        if *w != "mount" && *w != "bind" {
            continue;
        }
        // `mount <at> from <target>` or `bind <target> into <at>`.
        let (at, target) = if *w == "mount" { (words[i + 1], words[i + 3]) } else { (words[i + 3], words[i + 1]) };
        let ro = words.get(i + 4) == Some(&"readonly");
        let ty = match NEEDS.iter().find(|(path, _)| *path == target) {
            Some((_, trait_name)) => trait_name.to_string(),
            None => types[target].clone(),
        };
        let built_in = env.object(&ty).cloned().or_else(|| env.traits.get(&ty).map(|t| t.as_object()));
        let entries: Vec<String> = match built_in {
            None => vec![anything(ro)],
            Some(built_in) => built_in
                .serves
                .iter()
                .filter_map(|e| {
                    let reqs: Vec<String> = e
                        .requests
                        .iter()
                        .filter(|r| !r.operator && (!ro || r.verb.is_safe()))
                        .map(|r| r.to_string())
                        .collect();
                    (!reqs.is_empty()).then(|| format!("{} {}", e.path, reqs.join(", ")))
                })
                .collect(),
        };
        out.push_str(&format!("  needs {{ {} }} at {at}\n", entries.join("\n")));
    }
    // Not `needs ... at {at}`, which would need something mounted there by the image.
    for act in &script.start {
        if let Act::Bind { at, .. } = act {
            out.push_str(&format!("  needs {{ {} }} at {at}/**\n", anything(false)));
        }
    }
    out.push_str(&format!("  serves {{ {} }}\n}}\n", anything(false)));
    out
}

/// An image that needs a Console at `/cons`, with the given Wasm instances
/// (`name`, script, members) and any extra declarations and requests. A
/// member that mounts `cons` binds the image's `/cons`. Each scripted
/// module gets a header from [`header`].
fn fixture(name: &str, objects: &[(&str, &Script, &str)], extra: &str) -> Fixture {
    fixture_with(name, objects, extra, &[])
}

/// [`fixture`], with the headers in `headers` for the module types they name.
fn fixture_with(name: &str, objects: &[(&str, &Script, &str)], extra: &str, headers: &[(&str, &str)]) -> Fixture {
    let f = Fixture::new(name);
    let mut img = format!("{ENV}\nneeds Console at /cons\n{extra}\n");
    for (obj, _, members) in objects {
        let ty = format!("{}{}", obj[..1].to_uppercase(), &obj[1..]);
        img.push_str(&format!("import {{ {ty} }} from \"./scripts/{ty}.wasm\"\ninstance {obj} of {ty} {{ {} }}\n", bound(members)));
    }
    let parsed = othismo::image_definition::parse(&img).unwrap();
    let types = parsed.instances.iter().map(|i| (i.name.name.clone(), i.type_name.name.clone())).collect();
    for (obj, script, members) in objects {
        let ty = format!("{}{}", obj[..1].to_uppercase(), &obj[1..]);
        let iface = match headers.iter().find(|(t, _)| *t == ty) {
            Some((_, src)) => src.to_string(),
            None => header(&ty, script, &bound(members), &types),
        };
        f.file(&format!("scripts/{ty}.wasm"), module(&script_wat(script), &iface));
    }
    f.file("test.oth", img);
    f
}

fn run(f: &Fixture) -> anyhow::Result<String> {
    run_image(&f.image(), "", Options::default())
}

fn run_err(f: &Fixture) -> String {
    format!("{:#}", run(f).unwrap_err())
}

#[test]
fn startup_requests_reach_the_instance_which_uses_its_view() {
    let a = Script { serve: Some(Steps::Each(vec![write("/out", text("hi"))])), ..Default::default() };
    let f = fixture("startup", &[("a", &a, "mount /out from cons")], "mount /a from a  write /a \"ping\"  write /a/again \"ping\"");
    assert_eq!(run(&f).unwrap(), "hi\nhi\n");
}

#[test]
fn paths_outside_the_view_are_not_found() {
    let a = Script {
        start: vec![call(Verb::Read, "/secret"), call(Verb::Read, "/out/../x"), call(Verb::Read, "/out")],
        answer: Some(Steps::Each(vec![Act::Report("/out")])),
        ..Default::default()
    };
    let b = Script { start: vec![write("/out", text("b has no view"))], ..Default::default() };
    let f = fixture("unseen", &[("a", &a, "mount /out from cons"), ("b", &b, "")], "");
    assert_eq!(run(&f).unwrap(), "not_found\ninvalid\nnot_supported\n");
}

#[test]
fn read_only_mounts_refuse_unsafe_verbs() {
    let a = Script {
        start: vec![Act::Call { verb: Verb::Write, path: "/b/x", body: Some(text("x")), expect: true }, call(Verb::Read, "/b/x")],
        answer: Some(Steps::Each(vec![Act::Report("/out")])),
        ..Default::default()
    };
    let b = Script {
        serve: Some(Steps::Each(vec![write("/out", text("b served")), Act::Reply { status: Status::OK, body: None, done: true }])),
        ..Default::default()
    };
    let f = fixture("readonly", &[("a", &a, "mount /b from b readonly  mount /out from cons"), ("b", &b, "mount /out from cons")], "");
    assert_eq!(run(&f).unwrap(), "read_only\nb served\nok\n", "b never sees the write");
}

#[test]
fn only_the_image_makes_operator_requests() {
    // b serves /y to the operator alone. a can see b, and binds it where its
    // needs let it write anything, but that doesn't make it the operator.
    let a = Script {
        start: vec![
            Act::Bind { src: "/b", at: "/raw", read_only: false },
            Act::Call { verb: Verb::Write, path: "/raw/y", body: Some(text("x")), expect: true },
        ],
        answer: Some(Steps::Each(vec![Act::Report("/out")])),
        ..Default::default()
    };
    let b = Script {
        serve: Some(Steps::Each(vec![write("/out", text("b served")), Act::Reply { status: Status::OK, body: None, done: true }])),
        ..Default::default()
    };
    let a_header = "object A { needs { / write */* } at /out  needs { /** write */* } at /raw/** }";
    let b_header = "object B { needs { / write */* } at /out  serves { /y operator write */* } }";
    let objects = [("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "mount /out from cons")];
    let f = fixture_with("operator", &objects, "mount /b from b  write /b/y \"ping\"", &[("A", a_header), ("B", b_header)]);
    assert_eq!(run(&f).unwrap(), "b served\nforbidden\n", "b serves the image's write, never a's");
    let off = run_image(&f.image(), "", Options { no_checks: true, ..Default::default() }).unwrap();
    assert_eq!(off, "b served\nforbidden\n", "the rule holds with checks off, as read-only mounts do");
}

#[test]
fn replies_stream_until_done() {
    let a = Script {
        start: vec![call(Verb::List, "/b")],
        answer: Some(Steps::Each(vec![Act::Report("/out")])),
        ..Default::default()
    };
    let more = |s| Act::Reply { status: Status::OK, body: Some(text(s)), done: false };
    let b = Script {
        serve: Some(Steps::Each(vec![more("1"), more("2"), Act::Reply { status: Status::OK, body: None, done: true }])),
        ..Default::default()
    };
    let f = fixture("stream", &[("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "")], "");
    assert_eq!(run(&f).unwrap(), "ok (more)\nok (more)\nok\n");
}

#[test]
fn forward_hands_the_request_on_in_the_servers_view() {
    let a = Script {
        start: vec![call(Verb::Read, "/b/one"), call(Verb::Read, "/b/two")],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let b = Script {
        serve: Some(Steps::Nth(vec![vec![Act::Forward("/c/deep")], vec![Act::Forward("/nowhere")]])),
        ..Default::default()
    };
    let c = Script { serve: Some(Steps::Each(vec![reply(text("from c"))])), ..Default::default() };
    let f = fixture("forward", &[("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "mount /c from c"), ("c", &c, "")], "");
    // The failed forward is answered at once; c's answer takes a round trip.
    assert_eq!(run(&f).unwrap(), "not_found\nfrom c\n");
}

#[test]
fn exposures_route_past_the_server() {
    // b exposes c at /pub; a only sees b. b's start runs before a's (image order).
    let b = Script {
        start: vec![Act::Expose { at: "/pub", src: "/c", read_only: true }, Act::Report("/out")],
        serve: Some(Steps::Each(vec![reply(text("from b"))])),
        ..Default::default()
    };
    let c = Script { serve: Some(Steps::Each(vec![reply(text("from c"))])), ..Default::default() };
    let a = Script {
        start: vec![
            call(Verb::Read, "/b/pub/x"),
            call(Verb::Read, "/b/public"),
            Act::Call { verb: Verb::Write, path: "/b/pub/x", body: Some(text("x")), expect: true },
        ],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let f = fixture(
        "expose",
        &[("b", &b, "mount /c from c  mount /out from cons"), ("c", &c, ""), ("a", &a, "mount /b from b  mount /out from cons")],
        "",
    );
    // b's expose reports Ok; the refused write is answered before the reads come back.
    assert_eq!(run(&f).unwrap(), "ok\nread_only\nfrom c\nfrom b\n");
}

#[test]
fn bind_and_unmount_rearrange_only_the_own_view() {
    let a = Script {
        start: vec![
            Act::Bind { src: "/b/sub", at: "/alias", read_only: false },
            Act::Report("/out"),
            Act::Bind { src: "/nothing", at: "/x", read_only: false },
            Act::Report("/out"),
            Act::Unmount("/b"),
            Act::Report("/out"),
            Act::Unmount("/b"),
            Act::Report("/out"),
            call(Verb::Read, "/alias/y"),
            call(Verb::Read, "/b/y"),
        ],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let b = Script { serve: Some(Steps::Each(vec![reply(text("from b"))])), ..Default::default() };
    let f = fixture("bind", &[("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "")], "");
    assert_eq!(run(&f).unwrap(), "ok\nnot_found\nok\nnot_found\nnot_found\nfrom b\n");
}

#[test]
fn console_lines_stream_to_watchers() {
    let a = Script {
        start: vec![call(Verb::Watch, "/cons")],
        answer: Some(Steps::Each(vec![Act::Echo("/cons")])),
        ..Default::default()
    };
    let f = fixture("cat", &[("a", &a, "mount /cons from cons")], "");
    // The end of the stream has no body; echoing it is a Write without one, which Console refuses.
    assert_eq!(run_image(&f.image(), "a\r\nb\n\nc", Options::default()).unwrap(), "a\nb\n\nc\n");
}

#[test]
fn cancel_stops_a_stream() {
    let a = Script {
        start: vec![call(Verb::Watch, "/cons")],
        answer: Some(Steps::Nth(vec![vec![Act::Echo("/cons"), Act::Cancel]])),
        ..Default::default()
    };
    let f = fixture("cancel", &[("a", &a, "mount /cons from cons")], "");
    assert_eq!(run_image(&f.image(), "a\nb\nc\n", Options::default()).unwrap(), "a\n");
}

/// Reads, stats, lists and tries to remove through `/f`, which isn't among
/// the things Files serves.
fn files_script() -> Script {
    Script {
        start: vec![
            call(Verb::Read, "/f/hello.txt"),
            call(Verb::Read, "/f/missing"),
            call(Verb::Read, "/f/sub"),
            call(Verb::Stat, "/f/hello.txt"),
            call(Verb::List, "/f/"),
            Act::Call { verb: Verb::Remove, path: "/f/hello.txt", body: None, expect: true },
        ],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    }
}

/// The refused remove is answered at once, the rest after a round trip.
/// Stat records print as their fields; their versions are left off, since
/// only packed files have them.
const FILES_OUTPUT: &str = "not_supported\n\
    hi\n\
    not_found\n\
    is_directory\n\
    stat \"hello.txt\" file 2 \"text/plain; charset=utf-8\"\n\
    stat \"hello.txt\" file 2 \"text/plain; charset=utf-8\"\n\
    stat \"sub\" dir 0 \"\"\n\
    ok\n";

/// `out` with each stat record's version taken off.
fn unversioned(out: &str) -> String {
    let lines: Vec<&str> = out.lines().map(|l| if l.starts_with("stat ") { l.rsplit_once(' ').unwrap().0 } else { l }).collect();
    lines.join("\n") + "\n"
}

#[test]
fn files_read_stat_and_list() {
    let files = "needs Files at /files  write /files \"public\"";
    let f = fixture("files", &[("a", &files_script(), "bind /files into /f  mount /out from cons")], files);
    std::fs::create_dir_all(f.dir.join("public/sub")).unwrap();
    f.file("public/hello.txt", "hi");
    assert_eq!(unversioned(&run(&f).unwrap()), FILES_OUTPUT);
}

#[test]
fn packed_files_answer_like_files() {
    let files = "instance files of PackedFiles { include \"public/\" }";
    let f = fixture("packed", &[("a", &files_script(), "mount /f from files  mount /out from cons")], files);
    std::fs::create_dir_all(f.dir.join("public/sub")).unwrap();
    f.file("public/hello.txt", "hi");
    let pack = othismo::pack::load(&f.image()).unwrap();
    // Nothing on disk is read once the image is built.
    std::fs::remove_dir_all(f.dir.join("public")).unwrap();
    let out = common::Captured::default();
    let io = othismo::runtime::Io { input: Box::new(std::io::empty()), output: Box::new(out.clone()) };
    othismo::runtime::run(&pack, io, Options::default()).unwrap();
    assert_eq!(unversioned(&out.text()), FILES_OUTPUT);
    assert!(!out.text().contains("text/plain; charset=utf-8\" 0\n"), "packed files have versions: {}", out.text());
}

#[test]
fn unknown_request_ids_stop_the_run() {
    let a = Script { serve: Some(Steps::Each(vec![Act::ReplyTo(7)])), ..Default::default() };
    let f = fixture("badreq", &[("a", &a, "")], "mount /a from a  write /a \"ping\"");
    let e = run_err(&f);
    assert!(e.contains("instance `a` replied to unknown request 7"), "{e}");
}

#[test]
fn errors_say_why() {
    let over_quota = Status::error(42, "over_quota").unwrap();
    let not_snake_case = Status { errno: 43, code: "Over Quota".into() };
    let fails = vec![
        vec![Act::Fail(Status::NOT_FOUND, "no such greeting")],
        vec![Act::Fail(over_quota.clone(), "")],
        vec![Act::Fail(not_snake_case, "")],
    ];
    let a = Script { serve: Some(Steps::Nth(fails)), ..Default::default() };
    let f = fixture("why", &[("a", &a, "")], "");
    let pack = othismo::pack::load(&f.image()).unwrap();
    let io = othismo::runtime::Io { input: Box::new(std::io::empty()), output: Box::new(std::io::sink()) };
    let mut rt = othismo::runtime::Runtime::new(&pack, io, Options::default()).unwrap();
    rt.start().unwrap();
    let a = pack.program.instances.iter().position(|i| i.name == "a").unwrap();
    let answers = rt.ask(a, Verb::Read, "/x", None).unwrap();
    assert_eq!(answers.len(), 1);
    assert_eq!((&answers[0].status, answers[0].detail.as_str(), answers[0].done), (&Status::NOT_FOUND, "no such greeting", true));
    let answers = rt.ask(a, Verb::Read, "/x", None).unwrap();
    assert_eq!(answers[0].status, over_quota, "a server's own errno and code reach the caller");
    let e = format!("{:#}", rt.ask(a, Verb::Read, "/x", None).unwrap_err());
    assert!(e.contains("fail with errno 43's code `Over Quota` isn't snake_case"), "{e}");

    let a = Script { serve: Some(Steps::Each(vec![Act::Fail(Status { errno: 0, code: "ok".into() }, "")])), ..Default::default() };
    let f = fixture("why_ok", &[("a", &a, "")], "");
    let pack = othismo::pack::load(&f.image()).unwrap();
    let io = othismo::runtime::Io { input: Box::new(std::io::empty()), output: Box::new(std::io::sink()) };
    let mut rt = othismo::runtime::Runtime::new(&pack, io, Options::default()).unwrap();
    rt.start().unwrap();
    let a = pack.program.instances.iter().position(|i| i.name == "a").unwrap();
    let e = format!("{:#}", rt.ask(a, Verb::Read, "/x", None).unwrap_err());
    assert!(e.contains("fail with errno 0 is ok, not an error"), "{e}");
}

#[test]
fn payloads_are_carried_unread() {
    let a = Script { start: vec![write("/out", Payload::new("application/bson", "not bson"))], ..Default::default() };
    let f = fixture("unread", &[("a", &a, "mount /out from cons")], "");
    assert_eq!(run(&f).unwrap(), "application/bson (8 bytes)\n", "nothing looks inside it on the way");

    let a = Script { start: vec![write("/out", Payload::new("", "x"))], ..Default::default() };
    let f = fixture("untyped", &[("a", &a, "mount /out from cons")], "");
    assert!(run_err(&f).contains("instance `a` sent a payload without a content type"), "{}", run_err(&f));
}

/// `a` asks `b` for things, and reports each answer.
const NARROW_A: &str = "object A {
      needs { / write */* } at /out
      needs { /greeting write text/plain -> */**  /x read -> */** } at /b
    }";

#[test]
fn requests_must_be_among_the_senders_needs() {
    let a = Script {
        start: vec![
            call(Verb::Read, "/b/x"),
            call(Verb::Read, "/b/elsewhere"),
            call(Verb::Stat, "/b/x"),
            Act::Call { verb: Verb::Write, path: "/b/greeting", body: Some(Payload::new("application/bson", "?")), expect: true },
            Act::Call { verb: Verb::Write, path: "/b/greeting", body: Some(text("hi")), expect: true },
        ],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let b = Script { serve: Some(Steps::Each(vec![reply(text("b served"))])), ..Default::default() };
    let objects = [("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "")];
    let f = fixture_with("needs", &objects, "", &[("A", NARROW_A)]);
    // The refusals are answered at once; b's answers take a round trip. The
    // runtime doesn't look at payloads, so the BSON one reaches b too.
    assert_eq!(run(&f).unwrap(), "not_found\nnot_supported\nb served\nb served\nb served\n");
    let off = run_image(&f.image(), "", Options { no_checks: true, ..Default::default() }).unwrap();
    assert_eq!(off, "b served\nb served\nb served\nb served\nb served\n", "with checks off, everything reaches b");
}

#[test]
fn requests_must_be_among_what_the_server_serves() {
    // a can only ask b for more than b serves by binding b somewhere that isn't checked against it.
    let a_header = "object A {
          needs { / write */* } at /out
          needs { /x read -> text/plain } at /b
          needs { /** read -> */*, stat } at /raw/**
        }";
    let b_header = "object B { serves { /x read -> text/plain } }";
    let a = Script {
        start: vec![
            Act::Bind { src: "/b", at: "/raw", read_only: false },
            call(Verb::Read, "/raw/x"),
            call(Verb::Read, "/raw/y"),
            call(Verb::Stat, "/raw/x"),
        ],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let b = Script { serve: Some(Steps::Each(vec![reply(text("b served"))])), ..Default::default() };
    let objects = [("a", &a, "mount /b from b  mount /out from cons"), ("b", &b, "")];
    let f = fixture_with("serves", &objects, "", &[("A", a_header), ("B", b_header)]);
    assert_eq!(run(&f).unwrap(), "not_found\nnot_supported\nb served\n", "b only sees what it serves");
}

#[test]
fn only_a_stream_is_answered_more_than_once() {
    // b promises `read` at /x answered with `answer`, and a needs just that.
    fn fix(name: &str, b: &Script, answer: &str) -> Fixture {
        let a = Script { start: vec![call(Verb::Read, "/b/x")], ..Default::default() };
        let star = if answer.ends_with('*') { "*" } else { "" };
        let a_header = format!("object A {{ needs {{ / write */* }} at /out  needs {{ /x read -> */*{star} }} at /b }}");
        let b_header = format!("object B {{ serves {{ /x read{answer} }} }}");
        let objects = [("a", &a, "mount /b from b  mount /out from cons"), ("b", b, "")];
        fixture_with(name, &objects, "", &[("A", &a_header), ("B", &b_header)])
    }

    // The payload's type is the server's business: nothing holds it to its header.
    let b = Script { serve: Some(Steps::Each(vec![reply(text("x"))])), ..Default::default() };
    assert!(run(&fix("answer_type", &b, " -> application/bson")).is_ok());
    assert!(run(&fix("answer_none", &b, "")).is_ok());

    let more = Act::Reply { status: Status::OK, body: Some(text("1")), done: false };
    let b = Script { serve: Some(Steps::Each(vec![more, reply(text("2"))])), ..Default::default() };
    let e = run_err(&fix("answer_twice", &b, " -> text/plain"));
    assert!(e.contains("answered `read /x` more than once, but its interface promises one answer"), "{e}");
    assert!(run(&fix("answer_stream", &b, " -> text/plain*")).is_ok());

    // A failure needs no payload, whatever was promised.
    let fail = Act::Reply { status: Status::NOT_FOUND, body: None, done: true };
    let b = Script { serve: Some(Steps::Each(vec![fail])), ..Default::default() };
    assert!(run(&fix("answer_fail", &b, " -> text/plain")).is_ok());
}

#[test]
fn modules_cannot_import_anything_else() {
    let wat = r#"(module
      (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1))"#;
    let f = fixture("wasi", &[], "import { S } from \"./scripts/S.wasm\" instance s of S");
    f.file("scripts/S.wasm", module(wat, "object S {}"));
    assert!(run_err(&f).contains("module S imports `wasi_snapshot_preview1.fd_write`, which the runtime does not provide"));
}

#[test]
fn modules_must_export_the_entry_points() {
    let f = fixture("exports", &[], "import { S } from \"./scripts/S.wasm\" instance s of S");
    f.file(
        "scripts/S.wasm",
        module(r#"(module (memory (export "memory") 1) (func (export "rt_inbox") (param i32) (result i32) (i32.const 0)))"#, "object S {}"),
    );
    assert!(run_err(&f).contains("module must export rt_serve(i32, i32, i32, i32, i32, i32)"));
}

#[test]
fn abort_fails_the_run_naming_the_instance() {
    // An AssemblyScript string: u32 byte length at ptr-4, then UTF-16LE.
    let wat = r#"(module
      (import "env" "abort" (func $abort (param i32 i32 i32 i32)))
      (memory (export "memory") 1)
      (data (i32.const 12) "\08\00\00\00b\00o\00o\00m\00")
      (func (export "rt_inbox") (param i32) (result i32) (i32.const 4096))
      (func (export "rt_serve") (param i32 i32 i32 i32 i32 i32))
      (func (export "rt_answer") (param i32 i32 i32 i32 i32))
      (func (export "rt_start") (call $abort (i32.const 16) (i32.const 0) (i32.const 7) (i32.const 9))))"#;
    let f = fixture("abort", &[], "import { S } from \"./scripts/S.wasm\" instance s of S");
    f.file("scripts/S.wasm", module(wat, "object S {}"));
    let err = run_err(&f);
    assert!(err.contains("instance `s` failed starting"), "{err}");
    assert!(err.contains("abort: boom"), "{err}");
}

#[test]
fn missing_module_is_reported() {
    let f = fixture("missing", &[], "import { Ghost } from \"./scripts/Ghost.wasm\" instance g of Ghost");
    assert!(run_err(&f).contains("did you compile Ghost.ts?"));
}

#[test]
fn an_image_given_a_listener_in_memory_can_be_dialed() {
    let site = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/static/site.oth");
    let request = "GET /index.html HTTP/1.1\r\nHost: anything\r\n\r\n";
    let probe = Script {
        start: vec![Act::Call {
            verb: Verb::Create,
            path: "/net/dial",
            body: Some(Payload::new("application/octet-stream", request)),
            expect: true,
        }],
        answer: Some(Steps::Each(vec![Act::ShowText("/out")])),
        ..Default::default()
    };
    let f = Fixture::new("instantiate");
    f.file("scripts/Probe.wasm", module(&script_wat(&probe), "import { Console, Dialer } from env object Probe { needs Dialer at /net needs Console at /out }"));
    f.file(
        "test.oth",
        format!(
            "import Site from \"{}\"\nimport {{ Probe }} from \"./scripts/Probe.wasm\"\n{ENV}\n\
             needs Console at /out\n\
             instance net of MemoryListener\ninstance cons of MemoryConsole\n\
             instance web of Site {{\n  mount /net/tcp from net\n  mount /dev/cons from cons\n}}\n\
             instance probe of Probe {{\n  mount /net from net\n  bind /out\n}}\n",
            site.display()
        ),
    );
    let out = run(&f).unwrap();
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
    assert!(out.contains("<!doctype html>") || out.contains("<!DOCTYPE html>"), "the page itself: {out}");
    assert!(out.ends_with("ok\n"), "the server hung up once it had answered: {out}");
}

#[test]
fn an_instantiated_image_is_relative_to_its_own_file() {
    let probe = Script {
        start: vec![call(Verb::Read, "/f/files/hello.txt"), call(Verb::Read, "/f/files/missing")],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let f = Fixture::new("instantiate_files");
    // The image is in a directory of its own, with its files there.
    std::fs::create_dir_all(f.dir.join("site/public")).unwrap();
    f.file("site/site.oth", &format!("{ENV}\ninstance files of PackedFiles {{ include \"public/\" }}\nmount /files from files\nexport /files\n"));
    f.file("site/public/hello.txt", "hi");
    let header = "import { Console } from env object Probe { needs { /files/** read -> */* } at /f needs Console at /out }";
    f.file("scripts/Probe.wasm", module(&script_wat(&probe), header));
    f.file(
        "test.oth",
        format!("import Site from \"./site/site.oth\"\nimport {{ Probe }} from \"./scripts/Probe.wasm\"\n{ENV}\nneeds Console at /out\ninstance site of Site\ninstance probe of Probe {{\n  mount /f from site\n  bind /out\n}}\n"),
    );
    assert_eq!(run(&f).unwrap(), "hi\nnot_found\n");
    let described = othismo::pack::describe(&othismo::pack::load(&f.image()).unwrap(), &othismo::formats());
    assert!(described.contains("site.files  serves 1 built-in file, 2 bytes"), "{described}");
}

#[test]
fn an_images_names_are_its_own() {
    let f = Fixture::new("instantiate_names");
    f.file("site.oth", &format!("{ENV}\ninstance cons of MemoryConsole\nmount /cons from cons\n"));
    f.file("test.oth", &format!("import Site from \"./site.oth\"\n{ENV}\ninstance cons of MemoryConsole\ninstance site of Site\nmount /cons from cons\n"));
    let p = othismo::pack::load(&f.image()).unwrap();
    let names: Vec<&str> = p.program.instances.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["cons", "site", "site.cons"]);
    f.file("test.oth", "import \"./site.oth\"\n");
    assert!(run_err(&f).contains("an image is no longer imported whole"), "{}", run_err(&f));
    f.file("test.oth", "import Nope from \"./nope.oth\"\ninstance n of Nope\n");
    assert!(run_err(&f).contains("nope.oth"), "{}", run_err(&f));
}

#[test]
fn an_image_serves_only_what_it_exports() {
    // web exports a's /x alone. The probe binds web where its needs let it
    // read anything, but nothing else of web is there to read.
    let a = Script { serve: Some(Steps::Each(vec![reply(text("from a"))])), ..Default::default() };
    let probe = Script {
        start: vec![Act::Bind { src: "/web", at: "/raw", read_only: false }, call(Verb::Read, "/raw/x"), call(Verb::Read, "/raw/y")],
        answer: Some(Steps::Each(vec![Act::Show("/out")])),
        ..Default::default()
    };
    let f = Fixture::new("exports");
    f.file("scripts/A.wasm", module(&script_wat(&a), &format!("object A {{ serves {{ {} }} }}", anything(false))));
    let probe_header = "import { Console } from env object Probe { needs Console at /out  needs { /x read -> */** } at /web  needs { /** read -> */* } at /raw/** }";
    f.file("scripts/Probe.wasm", module(&script_wat(&probe), probe_header));
    f.file("site.oth", "import { A } from \"./scripts/A.wasm\"\ninstance a of A\nmount /a from a\nexport /a/x at /x\n");
    f.file(
        "test.oth",
        format!("import Site from \"./site.oth\"\nimport {{ Probe }} from \"./scripts/Probe.wasm\"\n{ENV}\nneeds Console at /out\ninstance web of Site\ninstance probe of Probe {{ mount /web from web  bind /out }}\n"),
    );
    assert_eq!(run(&f).unwrap(), "not_found\nfrom a\n", "the unexported path is refused at once");
}
