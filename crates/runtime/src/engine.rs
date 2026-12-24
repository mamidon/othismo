//! Guest engines: load a prepared JS/TS module, resolve imports against the
//! instance view, dispatch calls, and enforce limits.
//!
//! QuickJS is the first implementation. A later engine implements [`Engine`]
//! without changing guest sources or image definitions.

use crate::runtime::{Requester, Shared};
use anyhow::{Context as _, Result, anyhow, bail};
use guest::ScriptModule;
use protocol::payload::Payload;
use protocol::status::Status;
use protocol::verb::Verb;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::{
    CatchResultExt, Context, Ctx, Error, Function, Module, Object, Persistent, Runtime, Value,
    function::{IntoJsFunc, ParamRequirement, Params},
};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Limits applied to one guest heap.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub memory_limit: usize,
    pub turn_timeout: Duration,
}

/// A request delivered to a guest's `serve`.
pub struct Serve<'a> {
    pub req: u32,
    pub verb: Verb,
    pub operator: bool,
    pub path: &'a str,
    pub body: Option<&'a Payload>,
}

/// An answer delivered to a guest that made a call.
pub struct Answer<'a> {
    pub status: &'a Status,
    pub body: Option<&'a Payload>,
    pub detail: &'a str,
    pub done: bool,
}

/// Loads guest modules into isolated heaps.
pub trait Engine {
    fn instantiate(
        &self,
        name: &str,
        module: ScriptModule,
        mounts: BTreeSet<String>,
        host: Host,
        limits: Limits,
    ) -> Result<Box<dyn Guest>>;
}

/// One running guest object.
pub trait Guest {
    fn start(&mut self) -> Result<()>;
    fn serve(&mut self, req: Serve<'_>) -> Result<()>;
    fn answer(&mut self, ticket: u32, answer: Answer<'_>) -> Result<()>;
    fn cancel(&mut self, req: u32) -> Result<()>;
}

/// The runtime state a guest's host calls reach.
#[derive(Clone)]
pub struct Host {
    pub me: usize,
    pub(crate) shared: Rc<RefCell<Shared>>,
}

/// QuickJS (QuickJS-NG via rquickjs), one runtime per guest.
pub struct QuickJsEngine;

impl Engine for QuickJsEngine {
    fn instantiate(
        &self,
        name: &str,
        module: ScriptModule,
        mounts: BTreeSet<String>,
        host: Host,
        limits: Limits,
    ) -> Result<Box<dyn Guest>> {
        Ok(Box::new(QuickJsGuest::load(name, module, mounts, host, limits)?))
    }
}

struct PendingCall {
    resolve: Persistent<Function<'static>>,
    reject: Persistent<Function<'static>>,
    watch: Option<Persistent<Function<'static>>>,
}

struct Bridge {
    host: Host,
    pending: RefCell<HashMap<u32, PendingCall>>,
}

struct QuickJsGuest {
    name: String,
    start_fn: Option<Persistent<Function<'static>>>,
    serve_fn: Option<Persistent<Function<'static>>>,
    cancel_fn: Option<Persistent<Function<'static>>>,
    bridge: Rc<Bridge>,
    deadline: Arc<AtomicU64>,
    timeout: Duration,
    context: Context,
    #[allow(dead_code)]
    runtime: Runtime,
}

impl Drop for QuickJsGuest {
    fn drop(&mut self) {
        self.start_fn = None;
        self.serve_fn = None;
        self.cancel_fn = None;
        self.bridge.pending.borrow_mut().clear();
    }
}

impl QuickJsGuest {
    fn load(name: &str, module: ScriptModule, mounts: BTreeSet<String>, host: Host, limits: Limits) -> Result<QuickJsGuest> {
        let runtime = Runtime::new().context("creating a QuickJS runtime")?;
        runtime.set_memory_limit(limits.memory_limit);
        runtime.set_max_stack_size(256 * 1024);
        let deadline = Arc::new(AtomicU64::new(0));
        {
            let deadline = deadline.clone();
            runtime.set_interrupt_handler(Some(Box::new(move || {
                let until = deadline.load(Ordering::Relaxed);
                until != 0 && now_ms() > until
            })));
        }
        let files = module.files.clone();
        let entry = module.entry.clone();
        runtime.set_loader(NsResolver { mounts: mounts.clone() }, NsLoader { files, mounts });
        let context = Context::full(&runtime).context("creating a QuickJS context")?;
        let bridge = Rc::new(Bridge { host, pending: RefCell::new(HashMap::new()) });

        let mut guest = QuickJsGuest {
            name: name.to_string(),
            start_fn: None,
            serve_fn: None,
            cancel_fn: None,
            bridge: bridge.clone(),
            deadline,
            timeout: limits.turn_timeout,
            context,
            runtime,
        };
        guest.arm();
        guest.context.with(|ctx| {
            install_host(&ctx, bridge)?;
            let promise = Module::import(&ctx, entry.as_str()).catch(&ctx).map_err(|e| anyhow!("{e}"))?;
            let ns: Object = promise.finish().catch(&ctx).map_err(|e| anyhow!("loading {entry}: {e}"))?;
            guest.start_fn = export_fn(&ctx, &ns, "start")?;
            guest.serve_fn = export_fn(&ctx, &ns, "serve")?;
            guest.cancel_fn = export_fn(&ctx, &ns, "onCancel")?;
            if guest.serve_fn.is_none() {
                // A default export may be a class or object with the methods.
                if let Ok(def) = ns.get::<_, Object>("default") {
                    guest.start_fn = method_fn(&ctx, &def, "start")?;
                    guest.serve_fn = method_fn(&ctx, &def, "serve")?;
                    guest.cancel_fn = method_fn(&ctx, &def, "onCancel")?;
                    if guest.serve_fn.is_none() {
                        if let Ok(class) = ns.get::<_, Function>("default") {
                            let inst: Object = class.call(()).catch(&ctx).map_err(|e| anyhow!("constructing default export: {e}"))?;
                            guest.start_fn = method_fn(&ctx, &inst, "start")?;
                            guest.serve_fn = method_fn(&ctx, &inst, "serve")?;
                            guest.cancel_fn = method_fn(&ctx, &inst, "onCancel")?;
                        }
                    }
                }
            }
            if guest.serve_fn.is_none() {
                bail!("script must export serve(req)");
            }
            ctx.globals().remove("__othismo_host")?;
            Ok::<_, anyhow::Error>(())
        })?;
        guest.disarm();
        Ok(guest)
    }

    fn arm(&self) {
        let until = now_ms().saturating_add(self.timeout.as_millis() as u64);
        self.deadline.store(until, Ordering::Relaxed);
    }

    fn disarm(&self) {
        self.deadline.store(0, Ordering::Relaxed);
    }

    fn turn<T>(&mut self, doing: &str, f: impl FnOnce(&Ctx<'_>) -> Result<T>) -> Result<T> {
        self.arm();
        let result = self.context.with(|ctx| {
            let out = f(&ctx);
            pump(&ctx)?;
            out
        });
        self.disarm();
        result.with_context(|| format!("instance `{}` failed {doing}", self.name))
    }
}

impl Guest for QuickJsGuest {
    fn start(&mut self) -> Result<()> {
        let Some(start) = self.start_fn.clone() else { return Ok(()) };
        self.turn("starting", |ctx| {
            let f = start.clone().restore(ctx)?;
            let _: Value = f.call(()).catch(ctx).map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    fn serve(&mut self, req: Serve<'_>) -> Result<()> {
        let serve = self.serve_fn.clone().expect("serve is required");
        let bridge = self.bridge.clone();
        self.turn(&format!("serving `{} {}`", req.verb.keyword(), req.path), |ctx| {
            let f = serve.clone().restore(ctx)?;
            let obj = request_object(ctx, &bridge, req)?;
            let _: Value = f.call((obj,)).catch(ctx).map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }

    fn answer(&mut self, ticket: u32, answer: Answer<'_>) -> Result<()> {
        let bridge = self.bridge.clone();
        self.turn("handling an answer", |ctx| {
            let Some(pending) = bridge.pending.borrow_mut().remove(&ticket) else { return Ok(()) };
            let payload = answer_object(ctx, &answer)?;
            if let Some(watch) = pending.watch.clone() {
                let cb = watch.restore(ctx)?;
                let _: Value = cb.call((payload.clone(),)).catch(ctx).map_err(|e| anyhow!("{e}"))?;
                if !answer.done {
                    bridge.pending.borrow_mut().insert(ticket, pending);
                }
                return Ok(());
            }
            if answer.status.is_ok() {
                let resolve = pending.resolve.restore(ctx)?;
                let _: Value = resolve.call((payload,)).catch(ctx).map_err(|e| anyhow!("{e}"))?;
            } else {
                let reject = pending.reject.restore(ctx)?;
                let err = answer_object(ctx, &answer)?;
                let _: Value = reject.call((err,)).catch(ctx).map_err(|e| anyhow!("{e}"))?;
            }
            Ok(())
        })
    }

    fn cancel(&mut self, req: u32) -> Result<()> {
        let Some(cancel) = self.cancel_fn.clone() else { return Ok(()) };
        self.turn("cancelling", |ctx| {
            let f = cancel.clone().restore(ctx)?;
            let _: Value = f.call((req,)).catch(ctx).map_err(|e| anyhow!("{e}"))?;
            Ok(())
        })
    }
}

fn export_fn<'js>(ctx: &Ctx<'js>, ns: &Object<'js>, name: &str) -> Result<Option<Persistent<Function<'static>>>> {
    match ns.get::<_, Function>(name) {
        Ok(f) => Ok(Some(Persistent::save(ctx, f))),
        Err(_) => Ok(None),
    }
}

fn method_fn<'js>(ctx: &Ctx<'js>, obj: &Object<'js>, name: &str) -> Result<Option<Persistent<Function<'static>>>> {
    match obj.get::<_, Function>(name) {
        Ok(f) => Ok(Some(Persistent::save(ctx, f))),
        Err(_) => Ok(None),
    }
}

fn pump(ctx: &Ctx<'_>) -> Result<()> {
    // Drive microtasks (resolved host promises, async guest code) without
    // waiting on host answers that have not arrived yet.
    loop {
        let p = ctx.eval_promise("Promise.resolve()").map_err(|e| anyhow!("{e}"))?;
        match p.finish::<()>() {
            Ok(()) => {
                if !ctx.eval_promise("Promise.resolve()").ok().is_some_and(|q| q.result::<()>().is_some()) {
                    continue;
                }
                // One more pass in case a job scheduled another.
                let q = ctx.eval_promise("Promise.resolve()").map_err(|e| anyhow!("{e}"))?;
                let _ = q.finish::<()>();
                return Ok(());
            }
            Err(rquickjs::Error::WouldBlock) => return Ok(()),
            Err(e) => return Err(anyhow!("{e}")),
        }
    }
}

fn now_ms() -> u64 {
    Instant::now().duration_since(*START).as_millis() as u64
}

static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

struct HostFn {
    bridge: Rc<Bridge>,
    watch: bool,
}

impl<'js> IntoJsFunc<'js, (Value<'js>, Value<'js>, Value<'js>, Value<'js>, Value<'js>, Value<'js>)> for HostFn {
    fn param_requirements() -> ParamRequirement {
        ParamRequirement::single()
    }

    fn call<'a>(&self, params: Params<'a, 'js>) -> rquickjs::Result<Value<'js>> {
        let ctx = params.ctx().clone();
        let mut access = params.access();
        if self.watch {
            let path: String = access.arg().get()?;
            let cb: Function = access.arg().get()?;
            let resolve: Function = access.arg().get()?;
            let reject: Function = access.arg().get()?;
            host_call(&ctx, &self.bridge, "watch", &path, Value::new_undefined(ctx.clone()), Some(cb), resolve, reject)?;
        } else {
            let verb: String = access.arg().get()?;
            let path: String = access.arg().get()?;
            let payload = access.arg();
            let resolve: Function = access.arg().get()?;
            let reject: Function = access.arg().get()?;
            host_call(&ctx, &self.bridge, &verb, &path, payload, None, resolve, reject)?;
        }
        Ok(Value::new_undefined(ctx))
    }
}

fn install_host(ctx: &Ctx<'_>, bridge: Rc<Bridge>) -> Result<()> {
    let host = Object::new(ctx.clone())?;
    {
        let bridge = bridge.clone();
        host.set(
            "call",
            Function::new(ctx.clone(), HostFn { bridge, watch: false })?,
        )?;
    }
    {
        let bridge = bridge.clone();
        host.set(
            "watch",
            Function::new(ctx.clone(), HostFn { bridge, watch: true })?,
        )?;
    }
    {
        let bridge = bridge.clone();
        host.set(
            "reply",
            Function::new(ctx.clone(), move |req: u32, payload: Value<'_>| host_reply(&bridge, req, payload, true))?,
        )?;
    }
    {
        let bridge = bridge.clone();
        host.set(
            "fail",
            Function::new(
                ctx.clone(),
                move |req: u32, errno: i32, code: String, detail: Option<String>| host_fail(&bridge, req, errno, code, detail),
            )?,
        )?;
    }
    {
        let bridge = bridge.clone();
        host.set(
            "forward",
            Function::new(ctx.clone(), move |req: u32, path: String| {
                bridge.host.shared.borrow_mut().forward(bridge.host.me, req, &path).map_err(|e| Error::new_from_js_message("forward", "host", &e.to_string()))
            })?,
        )?;
    }
    ctx.globals().set("__othismo_host", host)?;
    Ok(())
}

fn host_call<'js>(
    ctx: &Ctx<'js>,
    bridge: &Bridge,
    verb: &str,
    path: &str,
    payload: Value<'js>,
    watch: Option<Function<'js>>,
    resolve: Function<'js>,
    reject: Function<'js>,
) -> rquickjs::Result<()> {
    let verb = Verb::from_keyword(verb).ok_or_else(|| Error::new_from_js_message("verb", "Verb", verb))?;
    let body = payload_from_js(payload)?;
    let ticket = {
        let mut shared = bridge.host.shared.borrow_mut();
        shared.next_ticket[bridge.host.me] += 1;
        let ticket = shared.next_ticket[bridge.host.me];
        let to = shared.resolve(bridge.host.me, path, verb);
        shared.request(Requester::Guest { inst: bridge.host.me, ticket }, to, verb, body);
        ticket
    };
    bridge.pending.borrow_mut().insert(
        ticket,
        PendingCall {
            resolve: Persistent::save(ctx, resolve.clone()),
            reject: Persistent::save(ctx, reject),
            watch: watch.map(|cb| Persistent::save(ctx, cb)),
        },
    );
    if verb == Verb::Watch {
        resolve.call::<_, ()>(())?;
    }
    Ok(())
}

fn host_reply(bridge: &Bridge, req: u32, payload: Value<'_>, done: bool) -> rquickjs::Result<()> {
    let body = payload_from_js(payload)?;
    bridge
        .host
        .shared
        .borrow_mut()
        .reply(bridge.host.me, req, Status::OK, body, String::new(), done)
        .map_err(|e| Error::new_from_js_message("reply", "host", &e.to_string()))
}

fn host_fail(bridge: &Bridge, req: u32, errno: i32, code: String, detail: Option<String>) -> rquickjs::Result<()> {
    let status = Status::error(errno, code).map_err(|e| Error::new_from_js_message("fail", "Status", &e.to_string()))?;
    bridge
        .host
        .shared
        .borrow_mut()
        .reply(bridge.host.me, req, status, None, detail.unwrap_or_default(), true)
        .map_err(|e| Error::new_from_js_message("fail", "host", &e.to_string()))
}

fn payload_from_js(value: Value<'_>) -> rquickjs::Result<Option<Payload>> {
    if value.is_null() || value.is_undefined() {
        return Ok(None);
    }
    if let Some(s) = value.clone().into_string() {
        return Ok(Some(Payload::new("text/plain", s.to_string()?.into_bytes())));
    }
    if let Some(obj) = value.into_object() {
        let ty: String = obj.get("type").unwrap_or_else(|_| "text/plain".into());
        if let Ok(text) = obj.get::<_, String>("text") {
            return Ok(Some(Payload::new(ty, text.into_bytes())));
        }
        if let Ok(bytes) = obj.get::<_, Vec<u8>>("bytes") {
            return Ok(Some(Payload::new(ty, bytes)));
        }
        return Ok(Some(Payload::new(ty, Vec::new())));
    }
    Ok(None)
}

fn request_object<'js>(ctx: &Ctx<'js>, bridge: &Rc<Bridge>, req: Serve<'_>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("id", req.req)?;
    obj.set("verb", req.verb.keyword())?;
    obj.set("path", req.path)?;
    obj.set("operator", req.operator)?;
    if let Some(body) = req.body {
        obj.set("type", body.content_type.as_str())?;
        obj.set("bytes", body.bytes.clone())?;
        if body.is_text() {
            obj.set("text", String::from_utf8_lossy(&body.bytes).into_owned())?;
        }
    }
    let id = req.req;
    {
        let bridge = bridge.clone();
        obj.set("reply", Function::new(ctx.clone(), move |payload: Value<'_>| host_reply(&bridge, id, payload, true))?)?;
    }
    {
        let bridge = bridge.clone();
        obj.set(
            "fail",
            Function::new(ctx.clone(), move |errno: i32, code: String, detail: Option<String>| {
                host_fail(&bridge, id, errno, code, detail)
            })?,
        )?;
    }
    {
        let bridge = bridge.clone();
        obj.set(
            "forward",
            Function::new(ctx.clone(), move |path: String| {
                bridge
                    .host
                    .shared
                    .borrow_mut()
                    .forward(bridge.host.me, id, &path)
                    .map_err(|e| Error::new_from_js_message("forward", "host", &e.to_string()))
            })?,
        )?;
    }
    Ok(obj)
}

fn answer_object<'js>(ctx: &Ctx<'js>, answer: &Answer<'_>) -> Result<Object<'js>> {
    let obj = Object::new(ctx.clone())?;
    obj.set("ok", answer.status.is_ok())?;
    obj.set("done", answer.done)?;
    obj.set("errno", answer.status.errno)?;
    obj.set("code", answer.status.code.as_ref())?;
    obj.set("detail", answer.detail)?;
    if let Some(body) = answer.body {
        obj.set("type", body.content_type.as_str())?;
        obj.set("bytes", body.bytes.clone())?;
        if body.is_text() {
            obj.set("text", String::from_utf8_lossy(&body.bytes).into_owned())?;
        }
    }
    Ok(obj)
}

struct NsResolver {
    mounts: BTreeSet<String>,
}

impl Resolver for NsResolver {
    fn resolve<'js>(
        &mut self,
        _ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> Result<String, Error> {
        if name == "__host" && (base.starts_with('/') || base == "__host") {
            return Ok("__host".into());
        }
        if name.starts_with('/') {
            if mount_covers_any(&self.mounts, name) {
                return Ok(name.to_string());
            }
            return Err(Error::new_resolving_message(base, name, "path is not mounted in this object's view"));
        }
        if name.starts_with("./") || name.starts_with("../") {
            return Ok(resolve_relative(if base.is_empty() { "./" } else { base }, name));
        }
        // The entry module is imported by its file name.
        if !name.contains('/') && (name.ends_with(".js") || name.ends_with(".ts")) {
            return Ok(name.to_string());
        }
        Err(Error::new_resolving_message(base, name, "only relative files and mounted paths can be imported"))
    }
}

struct NsLoader {
    files: std::collections::BTreeMap<String, String>,
    mounts: BTreeSet<String>,
}

impl Loader for NsLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attributes: Option<ImportAttributes<'js>>,
    ) -> Result<Module<'js>, Error> {
        if name == "__host" {
            return Module::declare(
                ctx.clone(),
                name,
                r#"
                const h = globalThis.__othismo_host;
                export function call(verb, path, payload) {
                  return new Promise((resolve, reject) => h.call(verb, path, payload, resolve, reject));
                }
                export function watch(path, cb) {
                  return new Promise((resolve, reject) => h.watch(path, cb, resolve, reject));
                }
                "#,
            );
        }
        if name.starts_with('/') {
            if !mount_covers_any(&self.mounts, name) {
                return Err(Error::new_loading(name));
            }
            let src = mount_module(name);
            return Module::declare(ctx.clone(), name, src);
        }
        let source = self
            .files
            .get(name)
            .or_else(|| self.files.get(&format!("{name}.js")))
            .or_else(|| self.files.get(&format!("{name}.ts")))
            .ok_or_else(|| Error::new_loading(name))?;
        Module::declare(ctx.clone(), name, source.as_str())
    }
}

fn mount_module(path: &str) -> String {
    format!(
        r#"
        import {{ call, watch }} from "__host";
        const at = {path:?};
        function join(p) {{
          if (p == null || p === "" || p === "/") return at;
          if (typeof p === "string" && p.startsWith("/")) return p;
          return at.replace(/\/$/, "") + "/" + String(p).replace(/^\//, "");
        }}
        const proxy = {{
          path: at,
          read(p) {{ return call("read", join(p), null); }},
          stat(p) {{ return call("stat", join(p), null); }},
          list(p) {{ return call("list", join(p), null); }},
          write(a, b) {{
            if (typeof a === "string" && (b !== undefined || a.startsWith("/"))) return call("write", join(a), b ?? null);
            return call("write", at, a ?? null);
          }},
          create(a, b) {{
            if (typeof a === "string" && (b !== undefined || a.startsWith("/"))) return call("create", join(a), b ?? null);
            return call("create", at, a ?? null);
          }},
          remove(p) {{ return call("remove", join(p), null); }},
          watch(a, b) {{
            if (typeof a === "function") return watch(at, a);
            return watch(join(a), b);
          }},
          call(verb, p, payload) {{ return call(verb, join(p), payload ?? null); }},
        }};
        export default proxy;
        "#
    )
}

fn mount_covers_any(mounts: &BTreeSet<String>, path: &str) -> bool {
    mounts.iter().any(|at| at == "/" || path == at || path.starts_with(&format!("{at}/")))
}

fn resolve_relative(base: &str, name: &str) -> String {
    let mut parts: Vec<&str> = base.split('/').collect();
    parts.pop();
    for seg in name.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

/// Collect mount points from an instance view.
pub fn mount_set<'a>(ats: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    ats.into_iter().map(|s| s.to_string()).collect()
}
