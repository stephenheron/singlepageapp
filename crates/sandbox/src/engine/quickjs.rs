//! The rquickjs (native quickjs-ng) engine.
//!
//! Teardown order is what keeps `JS_FreeRuntime` sound: the session's JS values
//! (the pending-op resolvers, the call promise) are dropped inside
//! `Context::with`, then the `Context`, then the `Runtime`. No JS value is ever
//! stored outside the session, and host functions only capture Rust state
//! (`Rc<dyn HostCalls>` and the resolver map, which is emptied first).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rquickjs::context::EvalOptions;
use rquickjs::function::Rest;
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::prelude::Coerced;
use rquickjs::promise::PromiseState;
use rquickjs::{
    Array, Context, Ctx, Exception, Function, Module, Object, Promise, Runtime, TypedArray, Value,
};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::{CallStatus, Engine, HostCalls, Interrupt, Limits, OpId, Session};
use crate::text;

pub(crate) struct QuickJs;

/// The intrinsics of the Bun sandbox's QuickJS build. quickjs-ng's
/// `JS_NewContext` also adds native `performance`, `atob`/`btoa` and
/// `DOMException`, which would pre-empt the runtime's polyfills; leaving them
/// out keeps the same objects (and behaviour) as before.
type Intrinsics = (
    rquickjs::context::intrinsic::Date,
    rquickjs::context::intrinsic::Eval,
    rquickjs::context::intrinsic::RegExpCompiler,
    rquickjs::context::intrinsic::RegExp,
    rquickjs::context::intrinsic::Json,
    rquickjs::context::intrinsic::Proxy,
    rquickjs::context::intrinsic::MapSet,
    rquickjs::context::intrinsic::TypedArrays,
    rquickjs::context::intrinsic::Promise,
    rquickjs::context::intrinsic::WeakRef,
);

struct HostResolver(Rc<dyn HostCalls>);
struct HostLoader(Rc<dyn HostCalls>);

impl Resolver for HostResolver {
    fn resolve<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        base: &str,
        name: &str,
        _attrs: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<String> {
        self.0
            .resolve_module(base, name)
            .map_err(|msg| throw_error(ctx, &msg))
    }
}

impl Loader for HostLoader {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _attrs: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let source = self
            .0
            .load_module(name)
            .map_err(|msg| throw_error(ctx, &msg))?;
        Module::declare(ctx.clone(), name, source)
    }
}

/// Throw `new Error(message)` and return the "exception pending" marker.
fn throw_error(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
    match Exception::from_message(ctx.clone(), message) {
        Ok(e) => e.throw(),
        Err(e) => e,
    }
}

impl Engine for QuickJs {
    fn with_session<R>(
        limits: Limits,
        interrupt: Arc<Interrupt>,
        host: Rc<dyn HostCalls>,
        f: impl FnOnce(&mut dyn Session) -> R,
    ) -> Result<R, String> {
        let rt = Runtime::new().map_err(|e| e.to_string())?;
        rt.set_memory_limit(limits.memory);
        rt.set_max_stack_size(limits.stack);
        let int = interrupt.clone();
        rt.set_interrupt_handler(Some(Box::new(move || int.should_interrupt())));
        rt.set_loader(HostResolver(host.clone()), HostLoader(host.clone()));
        let context = Context::custom::<Intrinsics>(&rt).map_err(|e| e.to_string())?;
        let out = context.with(|ctx| {
            let mut session = QjsSession {
                ctx: ctx.clone(),
                host,
                ops: Rc::new(RefCell::new(HashMap::new())),
                call: None,
            };
            let out = f(&mut session);
            session.teardown();
            out
        });
        drop(context);
        drop(rt);
        Ok(out)
    }
}

type Ops<'js> = Rc<RefCell<HashMap<OpId, (Function<'js>, Function<'js>)>>>;

struct QjsSession<'js> {
    ctx: Ctx<'js>,
    host: Rc<dyn HostCalls>,
    /// resolve / reject functions of pending async host calls
    ops: Ops<'js>,
    call: Option<Promise<'js>>,
}

impl<'js> QjsSession<'js> {
    fn teardown(&mut self) {
        self.call = None;
        // Take the map out before dropping its values: dropping a JS value must
        // never happen while the map is borrowed.
        let ops = std::mem::take(&mut *self.ops.borrow_mut());
        drop(ops);
        // Free unreachable cycles (e.g. host functions that captured the map)
        // while the context is still fully alive.
        self.ctx.run_gc();
    }

    fn install(&self) -> rquickjs::Result<()> {
        let g = self.ctx.globals();
        let host = &self.host;

        let h = host.clone();
        set_fn(
            &g,
            "__host_kv_get",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| match h
                .kv_get(&arg_string(&ctx, &args, 0)?)
            {
                Ok(Some(v)) => Ok(rquickjs::String::from_str(ctx.clone(), &v)?.into_value()),
                Ok(None) => Ok(Value::new_null(ctx.clone())),
                Err(msg) => Err(throw_error(&ctx, &msg)),
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_kv_set",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let cls = if args.len() >= 3 {
                    arg_string(&ctx, &args, 2)?
                } else {
                    String::new()
                };
                h.kv_set(
                    &arg_string(&ctx, &args, 0)?,
                    &arg_string(&ctx, &args, 1)?,
                    &cls,
                )
                .map_err(|msg| throw_error(&ctx, &msg))?;
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_kv_set_class",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.kv_set_class(&arg_string(&ctx, &args, 0)?, &arg_string(&ctx, &args, 1)?)
                    .map_err(|msg| throw_error(&ctx, &msg))?;
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_kv_remove",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.kv_remove(&arg_string(&ctx, &args, 0)?)
                    .map_err(|msg| throw_error(&ctx, &msg))?;
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_kv_keys",
            move |ctx: Ctx<'js>, _args: Rest<Value<'js>>| match h.kv_keys() {
                Ok(json) => Ok(rquickjs::String::from_str(ctx.clone(), &json)?.into_value()),
                Err(msg) => Err(throw_error(&ctx, &msg)),
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_log",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.log(&arg_string(&ctx, &args, 0)?, &arg_string(&ctx, &args, 1)?);
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_crypto",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let out = h.crypto(&arg_string(&ctx, &args, 0)?);
                Ok(rquickjs::String::from_str(ctx.clone(), &out)?.into_value())
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_random",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let out = h.random(arg_number(&ctx, &args, 0)?);
                Ok(rquickjs::String::from_str(ctx.clone(), &out)?.into_value())
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_uuid",
            move |ctx: Ctx<'js>, _args: Rest<Value<'js>>| {
                Ok(rquickjs::String::from_str(ctx.clone(), &h.uuid())?.into_value())
            },
        )?;

        let h = host.clone();
        let ops = self.ops.clone();
        set_fn(
            &g,
            "__host_fetch",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let json = arg_string(&ctx, &args, 0)?;
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let op = h.start_fetch(json);
                ops.borrow_mut().insert(op, (resolve, reject));
                Ok(promise.into_value())
            },
        )?;
        let h = host.clone();
        let ops = self.ops.clone();
        set_fn(
            &g,
            "__host_sleep",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let json = arg_string(&ctx, &args, 0)?;
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                match h.start_sleep(&json) {
                    Ok(op) => {
                        ops.borrow_mut().insert(op, (resolve, reject));
                    }
                    Err(msg) => {
                        let e = Exception::from_message(ctx.clone(), &msg)?;
                        reject.call::<_, ()>((e,))?;
                    }
                }
                Ok(promise.into_value())
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_clear_sleep",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.clear_sleep(arg_number(&ctx, &args, 0)?);
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        install_text_natives(&g)
    }

    fn eval_script(&self, source: &str, filename: &str) -> rquickjs::Result<Value<'js>> {
        let mut opts = EvalOptions::default();
        opts.global = true;
        opts.strict = false;
        opts.filename = Some(filename.to_owned());
        self.ctx.eval_with_options(source, opts)
    }

    /// The message of the pending exception (after an `Err(Exception)`), or of
    /// another rquickjs error.
    fn error_message(&self, e: rquickjs::Error) -> String {
        if matches!(e, rquickjs::Error::Exception) {
            let v = self.ctx.catch();
            normalize_message(value_message(&self.ctx, v))
        } else {
            e.to_string()
        }
    }

    fn load_inner(
        &mut self,
        runtime: &str,
        prelude: &str,
        entry_name: &str,
        entry_source: &str,
    ) -> rquickjs::Result<Result<(), String>> {
        self.install()?;
        // queueMicrotask is a base object in quickjs-ng; the runtime's polyfill
        // provided it before, so let it again.
        self.ctx.globals().remove("queueMicrotask")?;
        self.eval_script(runtime, "sandbox-runtime.js")?;
        self.eval_script(prelude, "prelude.js")?;

        let module = Module::declare(self.ctx.clone(), entry_name, entry_source)?;
        let (module, promise) = module.eval()?;
        self.run_jobs();
        if promise.state() == PromiseState::Rejected {
            return match promise.result::<Value>() {
                Some(Err(e)) => Ok(Err(self.error_message(e))),
                _ => Ok(Err("module evaluation failed".to_owned())),
            };
        }
        let ns = module.namespace()?;
        let handler: Value = ns.get("default")?;
        if !handler.is_function() {
            return Ok(Err(format!(
                "{entry_name} must `export default` a function"
            )));
        }
        self.ctx.globals().set("__handler", handler)?;
        Ok(Ok(()))
    }
}

/// The byte/text natives behind the runtime's TextEncoder, TextDecoder, atob
/// and btoa (see text.rs). Internal: the runtime deletes them from the global
/// object while it is evaluated, so site code never sees them.
///
/// Bytes cross from JS to Rust as base64 made by the engine's native
/// `Uint8Array.prototype.toBase64` (rquickjs can only read typed-array memory
/// through `unsafe`); bytes from Rust to JS are copied into a new Uint8Array.
fn install_text_natives<'js>(g: &Object<'js>) -> rquickjs::Result<()> {
    // (wellFormedString) -> Uint8Array. The runtime passes well-formed strings
    // (`toWellFormed()`); a lone surrogate would fail the UTF-8 conversion.
    set_fn(
        g,
        "__host_utf8_encode",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let s = arg_string(&ctx, &args, 0)?;
            Ok(TypedArray::<u8>::new(ctx, s.into_bytes())?.into_value())
        },
    )?;
    // (wellFormedString, capacity) -> [Uint8Array, utf16UnitsRead]
    set_fn(
        g,
        "__host_utf8_encode_into",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let s = arg_string(&ctx, &args, 0)?;
            let cap = arg_number(&ctx, &args, 1)?;
            let cap = if cap.is_nan() { 0.0 } else { cap.max(0.0) } as usize;
            let (prefix, read) = text::encode_into_prefix(&s, cap);
            let out = Array::new(ctx.clone())?;
            out.set(
                0,
                TypedArray::<u8>::new_copy(ctx.clone(), prefix.as_bytes())?,
            )?;
            out.set(1, read)?;
            Ok(out.into_value())
        },
    )?;
    // (base64, fatal, stripBom) -> string, or null for invalid input when fatal
    set_fn(
        g,
        "__host_utf8_decode",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let b64 = arg_string(&ctx, &args, 0)?;
            let bytes = STANDARD
                .decode(b64)
                .map_err(|e| throw_error(&ctx, &format!("__host_utf8_decode: {e}")))?;
            match text::utf8_decode(&bytes, arg_bool(&args, 1), arg_bool(&args, 2)) {
                Some(s) => Ok(rquickjs::String::from_str(ctx, &s)?.into_value()),
                None => Ok(Value::new_null(ctx)),
            }
        },
    )?;
    // (string) -> binary string, or null (InvalidCharacterError)
    set_fn(
        g,
        "__host_atob",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| match arg_str_opt(&args, 0)
            .as_deref()
            .and_then(text::atob)
        {
            Some(s) => Ok(rquickjs::String::from_str(ctx, &s)?.into_value()),
            None => Ok(Value::new_null(ctx)),
        },
    )?;
    // (string) -> base64, or null (InvalidCharacterError)
    set_fn(
        g,
        "__host_btoa",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| match arg_str_opt(&args, 0)
            .as_deref()
            .and_then(text::btoa)
        {
            Some(s) => Ok(rquickjs::String::from_str(ctx, &s)?.into_value()),
            None => Ok(Value::new_null(ctx)),
        },
    )?;
    Ok(())
}

/// Argument `i` if it is a string convertible to UTF-8 (not one with a lone
/// surrogate).
fn arg_str_opt(args: &Rest<Value<'_>>, i: usize) -> Option<String> {
    args.0.get(i)?.as_string()?.to_string().ok()
}

/// Argument `i` if it is `true`.
fn arg_bool(args: &Rest<Value<'_>>, i: usize) -> bool {
    args.0.get(i).and_then(Value::as_bool).unwrap_or(false)
}

fn set_fn<'js, F>(g: &Object<'js>, name: &str, f: F) -> rquickjs::Result<()>
where
    F: Fn(Ctx<'js>, Rest<Value<'js>>) -> rquickjs::Result<Value<'js>> + 'js,
{
    let func = Function::new(g.ctx().clone(), f)?.with_name(name)?;
    g.set(name, func)
}

/// Argument `i` coerced with ToString (`undefined` if missing), like
/// quickjs-emscripten's `getString`.
fn arg_string<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>, i: usize) -> rquickjs::Result<String> {
    match args.0.get(i) {
        Some(v) => Ok(v.get::<Coerced<String>>()?.0),
        None => {
            let _ = ctx;
            Ok("undefined".to_owned())
        }
    }
}

/// Argument `i` coerced with ToNumber (NaN if missing).
fn arg_number<'js>(_ctx: &Ctx<'js>, args: &Rest<Value<'js>>, i: usize) -> rquickjs::Result<f64> {
    match args.0.get(i) {
        Some(v) => Ok(v.get::<Coerced<f64>>()?.0),
        None => Ok(f64::NAN),
    }
}

/// What src/sandbox.ts reported for a thrown/rejected value: its `message` if it
/// has one, else `String(value)`.
fn value_message<'js>(ctx: &Ctx<'js>, v: Value<'js>) -> String {
    if let Some(obj) = v.as_object()
        && let Ok(m) = obj.get::<_, Value>("message")
        && !m.is_undefined()
    {
        if let Ok(Coerced(s)) = m.get::<Coerced<String>>() {
            return match syntax_error_location(obj) {
                Some(at) => format!("{s} at {at}"),
                None => s,
            };
        }
        ctx.catch();
    }
    match v.get::<Coerced<String>>() {
        Ok(Coerced(s)) => s,
        Err(_) => {
            ctx.catch();
            "unknown error".to_owned()
        }
    }
}

/// Where a `SyntaxError` was found (`server/x.js:2:11`), from the first frame
/// of its stack, so a site author can find a parse error; `None` for other
/// errors.
fn syntax_error_location(err: &Object<'_>) -> Option<String> {
    let name: String = err.get("name").ok()?;
    if name != "SyntaxError" {
        return None;
    }
    let stack: String = err.get("stack").ok()?;
    let frame = stack.lines().next()?.trim().strip_prefix("at ")?;
    (!frame.is_empty()).then(|| frame.to_owned())
}

/// A stack exhausted by recursion is reported as "stack overflow" (the
/// engine's own text is "Maximum call stack size exceeded").
fn normalize_message(m: String) -> String {
    if m == "Maximum call stack size exceeded" {
        "stack overflow".to_owned()
    } else {
        m
    }
}

impl<'js> Session for QjsSession<'js> {
    fn load(
        &mut self,
        runtime: &str,
        prelude: &str,
        entry_name: &str,
        entry_source: &str,
    ) -> Result<(), String> {
        match self.load_inner(runtime, prelude, entry_name, entry_source) {
            Ok(r) => r,
            Err(e) => Err(self.error_message(e)),
        }
    }

    fn start_call(
        &mut self,
        driver: &str,
        input: &str,
        user: &str,
        env_json: &str,
    ) -> Result<(), String> {
        let run = || -> rquickjs::Result<Promise<'js>> {
            let g = self.ctx.globals();
            g.set("__input", input)?;
            g.set("__user", user)?;
            g.set("__env", env_json)?;
            let v = self.eval_script(driver, "driver.js")?;
            match v.into_promise() {
                Some(p) => Ok(p),
                None => Err(rquickjs::Error::new_from_js("value", "promise")),
            }
        };
        match run() {
            Ok(p) => {
                self.call = Some(p);
                Ok(())
            }
            Err(e) => {
                self.call = None;
                Err(self.error_message(e))
            }
        }
    }

    fn run_jobs(&mut self) {
        while self.ctx.execute_pending_job() {}
    }

    fn call_status(&mut self) -> CallStatus {
        let Some(p) = &self.call else {
            return CallStatus::Done(Err("no call in progress".to_owned()));
        };
        let status = match p.result::<Value>() {
            None => return CallStatus::Pending,
            Some(Ok(v)) => match v.as_string().map(|s| s.to_string()) {
                Some(Ok(s)) => Ok(s),
                // JSON.stringify gave undefined (e.g. a function was returned);
                // src/sandbox.ts then failed in JSON.parse("undefined").
                _ => Err("JSON Parse error: Unexpected identifier \"undefined\"".to_owned()),
            },
            Some(Err(e)) => Err(self.error_message(e)),
        };
        self.call = None;
        CallStatus::Done(status)
    }

    fn settle(&mut self, op: OpId, value: &str) {
        let entry = self.ops.borrow_mut().remove(&op);
        if let Some((resolve, _reject)) = entry
            && resolve.call::<_, ()>((value,)).is_err()
        {
            self.ctx.catch();
        }
    }
}
