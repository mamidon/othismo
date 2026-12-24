# JavaScript and TypeScript guests

This is the implementation plan for running guest objects as JavaScript or
TypeScript, with the Othismo host remaining in Rust. It records the
architectural choice against the current AssemblyScript/Wasm path, then the
pieces this change builds.

## Decision: add a script guest path, keep Wasm

Othismo today treats an object as a WebAssembly module. The compiler looks
for `<Type>.wasm` beside `<Type>.oth`, the pack stores those bytes, and the
runtime instantiates each instance in its own wasmtime `Store`. Guests talk
to the host through the `othismo` ABI (`call`, `reply`, `fail`, `forward`,
`cancel`, `bind`, `unmount`, `expose`). AssemblyScript sources in this repo
are `.ts` files compiled with `asc`; they are not TypeScript for a JS engine.

Replacing Wasm in one step would mean rewriting every existing object
(`HttpServer`, `StaticSite`, the examples, the WAT fixtures in
`crates/cli/tests/sandbox.rs`) and the image format those tests already
seal. Issues #12, #13 and #14 are still proposals about namespace layout,
host objects, and the AssemblyScript SDK; they do not require dropping Wasm.

The cleanest change is therefore:

- **Keep the host in Rust**, and keep the protocol, namespace, headers,
  `--check` reach analysis, and environment objects as they are.
- **Keep the Wasm path** so existing images, examples, and tests still run.
- **Add JS/TS as a first-class guest kind.** A module is a script when
  `<Type>.wasm` is absent and `<Type>.js` or `<Type>.ts` sits beside the
  header. Wasm wins if both are present, so an AssemblyScript object is
  never mistaken for a QuickJS module (`Echo.ts` in the examples is
  AssemblyScript).

Guest code does not change if the engine later moves from QuickJS to V8:
scripts import mounted paths and export `start` / `serve`; the engine is
behind a Rust trait.

## What a script object is

A script object is an ES module evaluated in its own heap. It has:

- a `.oth` header, same language as today (`serves`, `needs`);
- a `.js` or `.ts` entry with the same stem as the header;
- optional relative imports of other files that belong to that object.

It exports:

```js
export function start() { /* optional */ }
export function serve(req) { /* required to answer requests */ }
export function onCancel(req) { /* optional */ }
```

A default export that is a class or object with those methods is also
accepted.

The only modules it can import are:

| Specifier | Resolves to |
|---|---|
| `./…` or `../…` | another file of the same object, still inside that object's directory |
| `/dev/cons`, `/www`, … | a virtual module for a path in this instance's view |

Anything else fails to resolve: `fs`, `node:fs`, `othismo`, `http`, and any
path the image did not mount. There is no Node or Web I/O. The guest gets
pure ECMAScript built-ins, plus the proxies created for mounted paths.

## Namespace = module loader

Each instance's ES module loader is backed by that instance's mount table.

`import cons from "/dev/cons"` succeeds only if `/dev/cons` is in the
instance's view. The default export is a proxy wired to Rust dispatch:

```js
import cons from "/dev/cons";
import shouter from "/shouter";

export function start() {
  cons.watch((msg) => {
    if (!msg.done) {
      cons.write(msg.text);
      shouter.write(msg.text);
    }
  });
}

export function serve(req) {
  req.fail(1, "not_found");
}
```

The proxy's methods are the protocol verbs (`read`, `write`, `watch`,
`stat`, `list`, `create`, `remove`) and `call`. A relative path on the
proxy is joined to the imported mount. Answers are promises, except
`watch`, which takes a callback and delivers each stream payload.

`req` is the request being served: `verb`, `path`, `type`, `bytes`, `text`,
`reply`, `fail`, `forward`.

`--check` parses every script with oxc, collects static `import` /
`export … from` / literal `import()` specifiers, and refuses an image whose
script imports a path that is not in that instance's view. Runtime loading
enforces the same rule, including for dynamic imports.

## Engine boundary

The runtime talks to guests through a trait:

- load a prepared module (stripped JS files + entry name);
- resolve imports against the instance view;
- dispatch `start`, `serve`, answers, and cancels;
- enforce a memory limit and an interrupt/timeout on each turn.

QuickJS (`rquickjs`, QuickJS-NG) is the first implementation. Each guest
object gets its own `Runtime` and `Context`, so heaps are not shared.
Memory limits use QuickJS's allocator cap. Interrupts use the engine's
interrupt handler and a per-turn deadline.

A later V8 (or other) engine implements the same trait. Image definitions
and guest sources stay the same.

## TypeScript

At image build (and when a `.oth` is built in memory to run), oxc parses
`.ts` files, strips types, and emits JavaScript. The pack stores the
stripped JS, not the TypeScript. Import extraction runs on the original
source so type-only imports are ignored and value imports are checked.

`.js` files are parsed as modules and packed as written, after the same
import walk.

## Image format

`Kind::Script { type_name, module }` sits beside `Kind::Wasm`. The pack's
`modules` map holds a BSON `ScriptModule` (entry name + stripped files)
instead of `.wasm` bytes. The sealed format version is bumped because the
manifest can now name script modules. `--check` prints each script
instance's imports and whether they are mounted.

## Limits

Runtime options carry:

- `memory_limit` — bytes per guest heap (default 16 MiB);
- `turn_timeout` — wall time allowed for one `start` / `serve` / answer /
  cancel turn (default 5 s).

Exceeding either stops that instance and fails the run, the same way a
Wasm trap does today.

## Tests and examples

Automated tests cover:

- isolated heaps (two instances of one module do not share globals);
- mounted host-object imports (`/dev/cons`);
- mounted peer-object imports;
- denied unmounted imports, at `--check` and at load;
- TypeScript guests (types stripped, object runs);
- memory and interrupt limits.

A small example image under `examples/js-hello` echoes console lines with a
JS object; `examples/js-greeter` uses a TypeScript greeter and a JS peer.

## Out of scope for this change

- Rewriting the existing AssemblyScript SDK or examples (#14).
- New host objects or the FHS-style layout (#12, #13).
- A V8 backend (the trait is the seam).
- Ambient `othismo` SDK module: mounts are the capability, imported by path.
