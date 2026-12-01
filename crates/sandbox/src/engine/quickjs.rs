//! The rquickjs (native quickjs-ng) engine.
//!
//! Teardown order is what keeps `JS_FreeRuntime` sound: the session's JS values
//! (the pending-op resolvers, the call promise, the captured `toBase64`) are
//! dropped inside `Context::with`, then the `Context`, then the `Runtime`. No
//! JS value is ever stored outside the session, and host functions only
//! capture Rust state (`Rc<dyn HostCalls>`) and the session's shared cells,
//! which are emptied first.
//!
//! Bytes cross the boundary as `Uint8Array`s. From Rust to JS they are copied
//! into a new array allocated on the engine's heap (so they count against the
//! context's memory limit). From JS to Rust, rquickjs offers no safe way to
//! read typed-array memory (`as_bytes` is `unsafe`, and this crate forbids
//! `unsafe`), so [`Bytes::read`] has the engine's native
//! `Uint8Array.prototype.toBase64` (captured before any site code runs)
//! encode the array and decodes that in Rust: two linear passes in native
//! code, a few milliseconds for 5 MB.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use rquickjs::context::EvalOptions;
use rquickjs::function::{Rest, This};
use rquickjs::loader::{ImportAttributes, Loader, Resolver};
use rquickjs::module::Declared;
use rquickjs::prelude::Coerced;
use rquickjs::promise::PromiseState;
use rquickjs::{
    Array, BigInt, Context, Ctx, Exception, Function, Module, Object, Promise, Runtime, TypedArray,
    Value,
};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

use super::{
    CallInput, CallStatus, Engine, FetchRequest, FetchResponse, HostCalls, Interrupt, Limits, OpId,
    Session, Settlement,
};
use crate::crypto::{self, Hash};
use crate::host::{
    HostError, HostErrorKind, ListPage, ListQuery, MAX_FILES_CALL_BYTES, ObjectInfo, PutOptions,
    SqlOutcome, SqlParams, SqlStatement, SqlValue,
};
use crate::keys::{self, Curve, KeyKind, Scheme, SigFormat};
use crate::{Reply, segment, text, web_url};

mod wasm;

pub(crate) struct QuickJs;

/// The engine intrinsics each context gets, including quickjs-ng's native
/// `DOMException`. `JS_NewContext` would also add native `performance` and
/// `atob`/`btoa`; they are left out because the runtime defines its own.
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
    rquickjs::context::intrinsic::DOMException,
);

/// The most `[name, value]` pairs a fetch request may carry.
const MAX_FETCH_HEADERS: usize = 1000;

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

/// Throw `new TypeError(message)`.
fn throw_type(ctx: &Ctx<'_>, message: &str) -> rquickjs::Error {
    Exception::throw_type(ctx, message)
}

/// Copies bytes between JS `Uint8Array`s and Rust (see the module docs).
#[derive(Clone)]
struct Bytes<'js>(Rc<RefCell<Option<Function<'js>>>>);

impl<'js> Bytes<'js> {
    /// Capture `Uint8Array.prototype.toBase64` (before any site code runs).
    fn capture(ctx: &Ctx<'js>) -> rquickjs::Result<Self> {
        let proto: Object = ctx
            .globals()
            .get::<_, Object>("Uint8Array")?
            .get("prototype")?;
        Ok(Self(Rc::new(RefCell::new(Some(proto.get("toBase64")?)))))
    }

    fn clear(&self) {
        let f = self.0.borrow_mut().take();
        drop(f);
    }

    /// The bytes of `v`, which must be a `Uint8Array` (or a subclass, like
    /// `Buffer`); `what` names the argument in the TypeError otherwise.
    fn read(
        &self,
        ctx: &Ctx<'js>,
        v: Option<&Value<'js>>,
        what: &str,
    ) -> rquickjs::Result<Vec<u8>> {
        let arr = v
            .and_then(Value::as_object)
            .filter(|o| o.is_typed_array::<u8>())
            .and_then(|o| TypedArray::<u8>::from_object(o.clone()).ok())
            .ok_or_else(|| throw_type(ctx, &format!("{what} must be a Uint8Array")))?;
        let Some(raw) = arr.as_raw() else {
            return Err(throw_type(ctx, &format!("{what} is detached")));
        };
        if raw.is_empty() {
            return Ok(Vec::new());
        }
        let Some(to_base64) = self.0.borrow().clone() else {
            return Err(throw_error(ctx, "the context is shutting down"));
        };
        let b64: rquickjs::String = to_base64.call((This(arr),))?;
        STANDARD
            .decode(b64.to_string()?)
            .map_err(|e| throw_error(ctx, &format!("{what}: {e}")))
    }

    /// A new `Uint8Array` holding a copy of `bytes`.
    fn write(ctx: &Ctx<'js>, bytes: &[u8]) -> rquickjs::Result<Value<'js>> {
        Ok(TypedArray::<u8>::new_copy(ctx.clone(), bytes)?.into_value())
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
        let wasm_limits = crate::wasm::Limits {
            memory: limits.wasm_memory,
            fuel_slice: crate::wasm::FUEL_SLICE,
        };
        rt.set_loader(HostResolver(host.clone()), HostLoader(host.clone()));
        let context = Context::custom::<Intrinsics>(&rt).map_err(|e| e.to_string())?;
        let out = context.with(|ctx| {
            let mut session = QjsSession {
                ctx: ctx.clone(),
                host,
                ops: Rc::new(RefCell::new(HashMap::new())),
                call: None,
                bytes: None,
                wasm: Rc::new(wasm::WasmJs::new(wasm_limits, interrupt)),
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
    /// Set by `install`.
    bytes: Option<Bytes<'js>>,
    /// WebAssembly (`wasm.rs`).
    wasm: Rc<wasm::WasmJs<'js>>,
}

impl<'js> QjsSession<'js> {
    fn teardown(&mut self) {
        self.call = None;
        // Take the map out before dropping its values: dropping a JS value must
        // never happen while the map is borrowed.
        let ops = std::mem::take(&mut *self.ops.borrow_mut());
        drop(ops);
        if let Some(b) = self.bytes.take() {
            b.clear();
        }
        // The memory buffers it holds, the error classes and suspended calls.
        // (Groups and modules are owned by JS tokens and go with the runtime;
        // their memories' bytes outlive every buffer over them either way.)
        self.wasm.clear();
        // Free unreachable cycles (e.g. host functions that captured the map)
        // while the context is still fully alive.
        self.ctx.run_gc();
    }

    fn install(&mut self) -> rquickjs::Result<()> {
        let g = self.ctx.globals();
        let host = &self.host;
        let bytes = Bytes::capture(&self.ctx)?;
        self.bytes = Some(bytes.clone());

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
                Ok(keys) => {
                    let out = Array::new(ctx.clone())?;
                    for (i, k) in keys.iter().enumerate() {
                        out.set(i, k.as_str())?;
                    }
                    Ok(out.into_value())
                }
                Err(msg) => Err(throw_error(&ctx, &msg)),
            },
        )?;
        let h = host.clone();
        let b = bytes.clone();
        set_fn(
            &g,
            "__host_sql",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let statements = sql_statements(&ctx, &b, args.0.first())?;
                match h.sql_run(&statements) {
                    Ok(outcomes) => sql_outcomes(&ctx, &outcomes),
                    Err(msg) => Err(throw_error(&ctx, &msg)),
                }
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_sql_exec",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.sql_exec(&arg_str(&ctx, &args, 0, "sql script")?)
                    .map_err(|msg| throw_error(&ctx, &msg))?;
                Ok(Value::new_undefined(ctx.clone()))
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
        install_files_natives(&g, host, &bytes)?;
        install_crypto_natives(&g, &bytes)?;

        let h = host.clone();
        let ops = self.ops.clone();
        let b = bytes.clone();
        set_fn(
            &g,
            "__host_fetch",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                let req = fetch_request(&ctx, &b, args.0.first())?;
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let op = h.start_fetch(req);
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
                let id = arg_number(&ctx, &args, 0, "sleep id")?;
                let ms = arg_number(&ctx, &args, 1, "sleep ms")?;
                let (promise, resolve, reject) = Promise::new(&ctx)?;
                let op = h.start_sleep(id, ms);
                ops.borrow_mut().insert(op, (resolve, reject));
                Ok(promise.into_value())
            },
        )?;
        let h = host.clone();
        set_fn(
            &g,
            "__host_clear_sleep",
            move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
                h.clear_sleep(arg_number(&ctx, &args, 0, "sleep id")?);
                Ok(Value::new_undefined(ctx.clone()))
            },
        )?;
        install_text_natives(&g, &bytes)?;
        install_url_natives(&g)?;
        install_segment_native(&g)?;
        wasm::install(&self.ctx, &g, &self.wasm, &bytes)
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

/// `ctx.files` (`docs/file-storage.md`). Keys are strings of 1 to 1024
/// bytes without control characters (a TypeError / RangeError otherwise,
/// checked here so site code gets them before anything reaches the host).
/// An info record is `{ key, size, sha256, contentType, public, modified }`.
///
/// - `__host_files_put(key, bytes, options)` -> info; `options` is
///   `{ contentType, public, ifMatch, ifNoneMatch }`, each `null` when absent
/// - `__host_files_get(key, offset, length)` -> `{ info, bytes }` or `null`
/// - `__host_files_head(key)` -> info or `null`
/// - `__host_files_delete(key)` -> boolean
/// - `__host_files_list(prefix, delimiter, after, limit)` ->
///   `{ objects, prefixes, next }`
/// - `__host_files_copy(from, to, options)` -> info
/// - `__host_files_set_public(key, public)`
fn install_files_natives<'js>(
    g: &Object<'js>,
    host: &Rc<dyn HostCalls>,
    bytes: &Bytes<'js>,
) -> rquickjs::Result<()> {
    let h = host.clone();
    let b = bytes.clone();
    set_fn(
        g,
        "__host_files_put",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let key = file_key(&ctx, &args, 0, "key")?;
            let data = args.0.get(1);
            if let Some(arr) = data
                .and_then(Value::as_object)
                .filter(|o| o.is_typed_array::<u8>())
                .and_then(|o| TypedArray::<u8>::from_object(o.clone()).ok())
                && arr.len() as u64 > MAX_FILES_CALL_BYTES
            {
                return Err(Exception::throw_range(
                    &ctx,
                    &format!(
                        "ctx.files.put: at most {MAX_FILES_CALL_BYTES} bytes per call \
                     (upload larger files with `singlepage files put`)"
                    ),
                ));
            }
            let data = b.read(&ctx, data, "ctx.files.put data")?;
            let opts = put_options(&ctx, args.0.get(2))?;
            match h.files_put(&key, data, &opts) {
                Ok(info) => info_value(&ctx, &info),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_get",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let key = file_key(&ctx, &args, 0, "key")?;
            let offset = opt_count(&ctx, args.0.get(1), "offset")?.unwrap_or(0);
            let len = opt_count(&ctx, args.0.get(2), "length")?;
            if len.is_some_and(|n| n > MAX_FILES_CALL_BYTES) {
                return Err(Exception::throw_range(
                    &ctx,
                    &format!("ctx.files.get: at most {MAX_FILES_CALL_BYTES} bytes per call"),
                ));
            }
            match h.files_get(&key, offset, len) {
                Ok(Some((info, data))) => {
                    let out = Object::new(ctx.clone())?;
                    out.set("info", info_value(&ctx, &info)?)?;
                    out.set("bytes", Bytes::write(&ctx, &data)?)?;
                    Ok(out.into_value())
                }
                Ok(None) => Ok(Value::new_null(ctx.clone())),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_head",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let key = file_key(&ctx, &args, 0, "key")?;
            match h.files_head(&key) {
                Ok(Some(info)) => info_value(&ctx, &info),
                Ok(None) => Ok(Value::new_null(ctx.clone())),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_delete",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let key = file_key(&ctx, &args, 0, "key")?;
            match h.files_delete(&key) {
                Ok(existed) => Ok(Value::new_bool(ctx.clone(), existed)),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_list",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let text = |i: usize, what: &str| -> rquickjs::Result<Option<String>> {
                match args.0.get(i) {
                    None => Ok(None),
                    Some(v) if v.is_null() || v.is_undefined() => Ok(None),
                    Some(v) => js_string(&ctx, v, &format!("ctx.files.list: {what}")).map(Some),
                }
            };
            let q = ListQuery {
                prefix: text(0, "prefix")?.unwrap_or_default(),
                delimiter: text(1, "delimiter")?.unwrap_or_default(),
                after: text(2, "after")?,
                limit: match opt_count(&ctx, args.0.get(3), "limit")? {
                    None => 0,
                    Some(n) if (1..=1000).contains(&n) => n as usize,
                    Some(_) => {
                        return Err(Exception::throw_range(
                            &ctx,
                            "ctx.files.list: limit is from 1 to 1000",
                        ));
                    }
                },
            };
            match h.files_list(&q) {
                Ok(page) => list_value(&ctx, &page),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_copy",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let from = file_key(&ctx, &args, 0, "source key")?;
            let to = file_key(&ctx, &args, 1, "destination key")?;
            let opts = put_options(&ctx, args.0.get(2))?;
            match h.files_copy(&from, &to, &opts) {
                Ok(info) => info_value(&ctx, &info),
                Err(e) => Err(host_error(&ctx, e)),
            }
        },
    )?;
    let h = host.clone();
    set_fn(
        g,
        "__host_files_set_public",
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let key = file_key(&ctx, &args, 0, "key")?;
            let Some(public) = args.0.get(1).and_then(Value::as_bool) else {
                return Err(throw_type(
                    &ctx,
                    "ctx.files.setPublic: public must be a boolean",
                ));
            };
            h.files_set_public(&key, public)
                .map_err(|e| host_error(&ctx, e))?;
            Ok(Value::new_undefined(ctx.clone()))
        },
    )
}

/// A host error as site code sees it: a `RangeError` for an argument out of
/// range, else an `Error` with the host's message.
fn host_error(ctx: &Ctx<'_>, e: HostError) -> rquickjs::Error {
    match e.kind {
        HostErrorKind::Range => Exception::throw_range(ctx, &e.message),
        HostErrorKind::Quota | HostErrorKind::Other => throw_error(ctx, &e.message),
    }
}

/// Argument `i` as a `ctx.files` key.
fn file_key<'js>(
    ctx: &Ctx<'js>,
    args: &Rest<Value<'js>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<String> {
    let key = arg_str(ctx, args, i, &format!("ctx.files: the {what}"))?;
    let why = if key.is_empty() {
        "must not be empty".to_owned()
    } else if key.len() > 1024 {
        "is at most 1024 bytes".to_owned()
    } else if key.chars().any(|c| c.is_ascii_control()) {
        "must not contain control characters".to_owned()
    } else {
        return Ok(key);
    };
    Err(Exception::throw_range(
        ctx,
        &format!("ctx.files: the {what} {why}"),
    ))
}

/// An optional non-negative safe integer (`null` / `undefined` for none).
fn opt_count<'js>(
    ctx: &Ctx<'js>,
    v: Option<&Value<'js>>,
    what: &str,
) -> rquickjs::Result<Option<u64>> {
    let Some(v) = v.filter(|v| !v.is_null() && !v.is_undefined()) else {
        return Ok(None);
    };
    let Some(n) = v.as_number() else {
        return Err(throw_type(
            ctx,
            &format!("ctx.files: {what} must be a number"),
        ));
    };
    if !(n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n)) {
        return Err(Exception::throw_range(
            ctx,
            &format!("ctx.files: {what} must be a non-negative integer"),
        ));
    }
    Ok(Some(n as u64))
}

/// `{ contentType, public, ifMatch, ifNoneMatch }`, each `null` (or absent)
/// when not given; `null` / `undefined` for no options at all.
fn put_options<'js>(ctx: &Ctx<'js>, v: Option<&Value<'js>>) -> rquickjs::Result<PutOptions> {
    let Some(v) = v.filter(|v| !v.is_null() && !v.is_undefined()) else {
        return Ok(PutOptions::default());
    };
    let Some(obj) = v.as_object() else {
        return Err(throw_type(ctx, "ctx.files: options must be an object"));
    };
    let text = |name: &str| -> rquickjs::Result<Option<String>> {
        let v: Value = obj.get(name)?;
        if v.is_null() || v.is_undefined() {
            return Ok(None);
        }
        js_string(ctx, &v, &format!("ctx.files: {name}")).map(Some)
    };
    let public: Value = obj.get("public")?;
    let public = if public.is_null() || public.is_undefined() {
        None
    } else {
        match public.as_bool() {
            Some(b) => Some(b),
            None => return Err(throw_type(ctx, "ctx.files: public must be a boolean")),
        }
    };
    Ok(PutOptions {
        content_type: text("contentType")?,
        default_type: text("defaultType")?,
        public,
        if_match: text("ifMatch")?,
        if_none_match: text("ifNoneMatch")?,
    })
}

/// An info record.
fn info_value<'js>(ctx: &Ctx<'js>, info: &ObjectInfo) -> rquickjs::Result<Value<'js>> {
    let out = Object::new(ctx.clone())?;
    out.set("key", info.key.as_str())?;
    out.set("size", info.size as f64)?;
    out.set("sha256", info.sha256.as_str())?;
    out.set("contentType", info.content_type.as_str())?;
    out.set("public", info.public)?;
    out.set("modified", info.modified as f64)?;
    Ok(out.into_value())
}

/// `{ objects: [info], prefixes: [string], next: string | null }`.
fn list_value<'js>(ctx: &Ctx<'js>, page: &ListPage) -> rquickjs::Result<Value<'js>> {
    let out = Object::new(ctx.clone())?;
    let objects = Array::new(ctx.clone())?;
    for (i, o) in page.objects.iter().enumerate() {
        objects.set(i, info_value(ctx, o)?)?;
    }
    out.set("objects", objects)?;
    let prefixes = Array::new(ctx.clone())?;
    for (i, p) in page.prefixes.iter().enumerate() {
        prefixes.set(i, p.as_str())?;
    }
    out.set("prefixes", prefixes)?;
    match &page.next {
        Some(n) => out.set("next", n.as_str())?,
        None => out.set("next", Value::new_null(ctx.clone()))?,
    }
    Ok(out.into_value())
}

/// Digests, HMAC and randomness (crypto.rs), for the runtime's `crypto` and
/// the bundler's `node:crypto` shim:
///
/// - `__host_digest(hash, data)` -> Uint8Array
/// - `__host_hmac(hash, key, data)` -> Uint8Array
/// - `__host_hmac_verify(hash, key, data, signature)` -> boolean (constant time)
/// - `__host_random(n)` -> Uint8Array of `n` random bytes, `n` an integer
///   from 0 to 65536
/// - `__host_uuid()` -> string (v4)
///
/// `hash` is a Web Crypto name (`"SHA-256"`); byte arguments are Uint8Arrays.
/// A wrong argument type throws a TypeError, an unsupported hash an Error.
fn install_crypto_natives<'js>(g: &Object<'js>, bytes: &Bytes<'js>) -> rquickjs::Result<()> {
    set_fn(g, "__host_digest", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let hash = arg_hash(&ctx, &args, 0)?;
            let data = b.read(&ctx, args.0.get(1), "data")?;
            Bytes::write(&ctx, &crypto::digest(hash, &data))
        }
    })?;
    set_fn(g, "__host_hmac", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let hash = arg_hash(&ctx, &args, 0)?;
            let key = b.read(&ctx, args.0.get(1), "key")?;
            let data = b.read(&ctx, args.0.get(2), "data")?;
            Bytes::write(&ctx, &crypto::hmac(hash, &key, &data))
        }
    })?;
    set_fn(g, "__host_hmac_verify", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let hash = arg_hash(&ctx, &args, 0)?;
            let key = b.read(&ctx, args.0.get(1), "key")?;
            let data = b.read(&ctx, args.0.get(2), "data")?;
            let sig = b.read(&ctx, args.0.get(3), "signature")?;
            Ok(Value::new_bool(
                ctx,
                crypto::hmac_verify(hash, &key, &data, &sig),
            ))
        }
    })?;
    set_fn(
        g,
        "__host_random",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let n = arg_number(&ctx, &args, 0, "byte count")?;
            if !(n.fract() == 0.0 && (0.0..=crypto::MAX_RANDOM_BYTES as f64).contains(&n)) {
                return Err(Exception::throw_range(
                    &ctx,
                    &format!(
                        "byte count must be an integer from 0 to {}",
                        crypto::MAX_RANDOM_BYTES
                    ),
                ));
            }
            let out = crypto::random(n as usize).map_err(|e| throw_error(&ctx, &e))?;
            Bytes::write(&ctx, &out)
        },
    )?;
    set_fn(
        g,
        "__host_uuid",
        |ctx: Ctx<'js>, _args: Rest<Value<'js>>| {
            Ok(rquickjs::String::from_str(ctx, &crypto::uuid())?.into_value())
        },
    )?;
    install_key_natives(g, bytes)
}

/// Public-key signatures (keys.rs):
///
/// - `__host_key_import(format, data, curve?)` -> `{ type: "public" |
///   "private", kty: "RSA" | "EC", der, spki, modulusLength?,
///   publicExponent?, namedCurve? }`, where `der` is PKCS#8 (private) or SPKI
///   (public), `spki` the public half, and `publicExponent` big-endian bytes;
///   `format` is pem, spki, pkcs8, pkcs1, sec1, jwk (UTF-8 JSON) or raw (an
///   EC point on `curve`)
/// - `__host_sign(scheme, hash, pkcs8, data, encoding)` -> Uint8Array
/// - `__host_verify(scheme, hash, spki, signature, data, encoding)` -> boolean
///
/// `scheme` is `RSASSA-PKCS1-v1_5` or `ECDSA`, `encoding` `ieee-p1363` or
/// `der` (ECDSA signatures only). Bad key material throws an Error; a
/// malformed signature verifies as false.
fn install_key_natives<'js>(g: &Object<'js>, bytes: &Bytes<'js>) -> rquickjs::Result<()> {
    set_fn(g, "__host_key_import", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let format = arg_str(&ctx, &args, 0, "key format")?;
            let data = b.read(&ctx, args.0.get(1), "key data")?;
            let curve = match args.0.get(2) {
                None => None,
                Some(v) if v.is_undefined() => None,
                Some(v) => Some(
                    Curve::parse(&js_string(&ctx, v, "curve")?)
                        .map_err(|e| throw_error(&ctx, &e))?,
                ),
            };
            let key = keys::import(&format, &data, curve).map_err(|e| throw_error(&ctx, &e))?;
            let out = Object::new(ctx.clone())?;
            out.set("type", if key.private { "private" } else { "public" })?;
            match &key.kind {
                KeyKind::Rsa {
                    modulus_bits,
                    public_exponent,
                } => {
                    out.set("kty", "RSA")?;
                    out.set("modulusLength", *modulus_bits)?;
                    out.set("publicExponent", Bytes::write(&ctx, public_exponent)?)?;
                }
                KeyKind::Ec(c) => {
                    out.set("kty", "EC")?;
                    out.set("namedCurve", c.name())?;
                }
            }
            out.set("der", Bytes::write(&ctx, &key.der)?)?;
            out.set("spki", Bytes::write(&ctx, &key.spki)?)?;
            Ok(out.into_value())
        }
    })?;
    set_fn(g, "__host_sign", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let scheme = arg_scheme(&ctx, &args, 0)?;
            let hash = arg_hash(&ctx, &args, 1)?;
            let key = b.read(&ctx, args.0.get(2), "key")?;
            let data = b.read(&ctx, args.0.get(3), "data")?;
            let format = arg_sig_format(&ctx, &args, 4)?;
            let sig =
                keys::sign(scheme, hash, &key, &data, format).map_err(|e| throw_error(&ctx, &e))?;
            Bytes::write(&ctx, &sig)
        }
    })?;
    set_fn(g, "__host_verify", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let scheme = arg_scheme(&ctx, &args, 0)?;
            let hash = arg_hash(&ctx, &args, 1)?;
            let key = b.read(&ctx, args.0.get(2), "key")?;
            let sig = b.read(&ctx, args.0.get(3), "signature")?;
            let data = b.read(&ctx, args.0.get(4), "data")?;
            let format = arg_sig_format(&ctx, &args, 5)?;
            let ok = keys::verify(scheme, hash, &key, &sig, &data, format)
                .map_err(|e| throw_error(&ctx, &e))?;
            Ok(Value::new_bool(ctx, ok))
        }
    })?;
    Ok(())
}

/// The byte/text natives behind the runtime's TextEncoder, TextDecoder, atob
/// and btoa (see text.rs). Internal: the runtime deletes them from the global
/// object while it is evaluated, so site code never sees them.
fn install_text_natives<'js>(g: &Object<'js>, bytes: &Bytes<'js>) -> rquickjs::Result<()> {
    // (wellFormedString) -> Uint8Array. The runtime passes well-formed strings
    // (`toWellFormed()`); a lone surrogate would fail the UTF-8 conversion.
    set_fn(
        g,
        "__host_utf8_encode",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let s = arg_string(&ctx, &args, 0)?;
            Bytes::write(&ctx, s.as_bytes())
        },
    )?;
    // (wellFormedString, capacity) -> [Uint8Array, utf16UnitsRead]
    set_fn(
        g,
        "__host_utf8_encode_into",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let s = arg_string(&ctx, &args, 0)?;
            let cap = arg_number(&ctx, &args, 1, "capacity")?;
            let cap = if cap.is_nan() { 0.0 } else { cap.max(0.0) } as usize;
            let (prefix, read) = text::encode_into_prefix(&s, cap);
            let out = Array::new(ctx.clone())?;
            out.set(0, Bytes::write(&ctx, prefix.as_bytes())?)?;
            out.set(1, read)?;
            Ok(out.into_value())
        },
    )?;
    // (Uint8Array, fatal, stripBom) -> string, or null for invalid input when fatal
    set_fn(g, "__host_utf8_decode", {
        let b = bytes.clone();
        move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let data = b.read(&ctx, args.0.first(), "input")?;
            match text::utf8_decode(&data, arg_bool(&args, 1), arg_bool(&args, 2)) {
                Some(s) => Ok(rquickjs::String::from_str(ctx, &s)?.into_value()),
                None => Ok(Value::new_null(ctx)),
            }
        }
    })?;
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

/// The URL parser behind the runtime's `URL` and `URLSearchParams` (see
/// web_url.rs). Internal like the text natives. Strings must be well formed
/// (the runtime converts to USVString first); anything else is a TypeError.
///
/// - `__host_url_parse(input, base?)` -> the 11 component strings, or null
/// - `__host_url_set(href, setter, value)` -> the 11 component strings, or
///   null (an invalid `href` value)
/// - `__host_form_parse(query)` -> `[[name, value], ...]`
fn install_url_natives<'js>(g: &Object<'js>) -> rquickjs::Result<()> {
    fn parts<'js>(ctx: &Ctx<'js>, p: Option<web_url::Parts>) -> rquickjs::Result<Value<'js>> {
        let Some(p) = p else {
            return Ok(Value::new_null(ctx.clone()));
        };
        let out = Array::new(ctx.clone())?;
        for (i, s) in p.iter().enumerate() {
            out.set(i, s.as_str())?;
        }
        Ok(out.into_value())
    }
    set_fn(
        g,
        "__host_url_parse",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let input = arg_str(&ctx, &args, 0, "url")?;
            let base = match args.0.get(1) {
                None => None,
                Some(v) if v.is_undefined() => None,
                Some(v) => Some(js_string(&ctx, v, "base")?),
            };
            parts(&ctx, web_url::parse(&input, base.as_deref()))
        },
    )?;
    set_fn(
        g,
        "__host_url_set",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let href = arg_str(&ctx, &args, 0, "href")?;
            let setter = arg_str(&ctx, &args, 1, "setter")?;
            let value = arg_str(&ctx, &args, 2, "value")?;
            parts(&ctx, web_url::set(&href, &setter, &value))
        },
    )?;
    set_fn(
        g,
        "__host_form_parse",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let query = arg_str(&ctx, &args, 0, "query")?;
            let out = Array::new(ctx.clone())?;
            for (i, (k, v)) in web_url::form_parse(&query).iter().enumerate() {
                let pair = Array::new(ctx.clone())?;
                pair.set(0, k.as_str())?;
                pair.set(1, v.as_str())?;
                out.set(i, pair)?;
            }
            Ok(out.into_value())
        },
    )
}

/// Text segmentation behind the runtime's `Intl.Segmenter` (see segment.rs).
/// Internal like the URL natives; the text must be well formed.
///
/// - `__host_segment(text, granularity)` -> `[ends, wordLike | null]`: the
///   UTF-16 index where each segment ends and, for "word", whether each is a
///   word. `granularity` is "grapheme", "word" or "sentence".
fn install_segment_native<'js>(g: &Object<'js>) -> rquickjs::Result<()> {
    set_fn(
        g,
        "__host_segment",
        |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
            let text = arg_str(&ctx, &args, 0, "text")?;
            let granularity = segment::Granularity::parse(&arg_str(&ctx, &args, 1, "granularity")?)
                .ok_or_else(|| {
                    throw_type(&ctx, "granularity must be grapheme, word or sentence")
                })?;
            let segments = segment::segment(&text, granularity)
                .ok_or_else(|| throw_error(&ctx, "text too long to segment"))?;
            let ends = Array::new(ctx.clone())?;
            for (i, end) in segments.ends.iter().enumerate() {
                ends.set(i, f64::from(*end))?;
            }
            let out = Array::new(ctx.clone())?;
            out.set(0, ends)?;
            match segments.word_like {
                Some(flags) => {
                    let word_like = Array::new(ctx.clone())?;
                    for (i, flag) in flags.iter().enumerate() {
                        word_like.set(i, *flag)?;
                    }
                    out.set(1, word_like)?;
                }
                None => out.set(1, Value::new_null(ctx.clone()))?,
            }
            Ok(out.into_value())
        },
    )
}

/// `__host_fetch`'s argument: `{ url, method, headers: [[name, value], ...],
/// body: Uint8Array | null, redirect }`, all strings but `body`.
fn fetch_request<'js>(
    ctx: &Ctx<'js>,
    bytes: &Bytes<'js>,
    v: Option<&Value<'js>>,
) -> rquickjs::Result<FetchRequest> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return Err(throw_type(ctx, "fetch request must be an object"));
    };
    let headers_v: Value = obj.get("headers")?;
    let Some(list) = headers_v.as_object().filter(|o| o.is_array()) else {
        return Err(throw_type(
            ctx,
            "fetch headers must be an array of [name, value] pairs",
        ));
    };
    let len = array_len(ctx, list, MAX_FETCH_HEADERS, "fetch headers")?;
    let mut headers = Vec::with_capacity(len);
    for i in 0..len {
        let pair: Value = list.get(i as u32)?;
        let pair = pair.as_object().filter(|o| o.is_array());
        let (name, value) = match pair {
            Some(p) => (p.get::<_, Value>(0)?, p.get::<_, Value>(1)?),
            None => {
                return Err(throw_type(
                    ctx,
                    "a fetch header must be a [name, value] pair",
                ));
            }
        };
        headers.push((
            js_string(ctx, &name, "header name")?,
            js_string(ctx, &value, "header value")?,
        ));
    }
    let body: Value = obj.get("body")?;
    let body = if body.is_null() || body.is_undefined() {
        None
    } else {
        Some(bytes.read(ctx, Some(&body), "fetch body")?)
    };
    Ok(FetchRequest {
        url: js_string(ctx, &obj.get("url")?, "fetch url")?,
        method: js_string(ctx, &obj.get("method")?, "fetch method")?,
        headers,
        body,
        redirect: js_string(ctx, &obj.get("redirect")?, "fetch redirect")?,
    })
}

/// Statements in one `__host_sql` call.
const MAX_SQL_STATEMENTS: usize = 1000;
/// Parameters of one statement (SQLite's own default limit).
const MAX_SQL_PARAMS: usize = 32766;

/// `__host_sql`'s argument: an array of `{ sql, params, first }`, where
/// `params` is an array (`?` values), a plain object (named values) or
/// `null`, and `first` asks for the first row only.
fn sql_statements<'js>(
    ctx: &Ctx<'js>,
    bytes: &Bytes<'js>,
    v: Option<&Value<'js>>,
) -> rquickjs::Result<Vec<SqlStatement>> {
    let Some(list) = v.and_then(Value::as_object).filter(|o| o.is_array()) else {
        return Err(throw_type(ctx, "sql statements must be an array"));
    };
    let len = array_len(ctx, list, MAX_SQL_STATEMENTS, "sql statements")?;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let st: Value = list.get(i as u32)?;
        let Some(st) = st.as_object() else {
            return Err(throw_type(ctx, "a sql statement must be an object"));
        };
        let params: Value = st.get("params")?;
        let params = if params.is_null() || params.is_undefined() {
            SqlParams::Positional(Vec::new())
        } else if let Some(arr) = params.as_object().filter(|o| o.is_array()) {
            let n = array_len(ctx, arr, MAX_SQL_PARAMS, "sql parameters")?;
            let mut values = Vec::with_capacity(n);
            for j in 0..n {
                let v: Value = arr.get(j as u32)?;
                values.push(sql_value(ctx, bytes, &v, &(j + 1).to_string())?);
            }
            SqlParams::Positional(values)
        } else if let Some(obj) = params.as_object() {
            let mut pairs = Vec::new();
            for key in obj.keys::<String>() {
                let key = key?;
                if pairs.len() == MAX_SQL_PARAMS {
                    return Err(Exception::throw_range(
                        ctx,
                        &format!("sql parameters: at most {MAX_SQL_PARAMS} entries"),
                    ));
                }
                let v: Value = obj.get(key.as_str())?;
                let value = sql_value(ctx, bytes, &v, &key)?;
                pairs.push((key, value));
            }
            SqlParams::Named(pairs)
        } else {
            return Err(throw_type(
                ctx,
                "sql parameters must be an array or an object",
            ));
        };
        out.push(SqlStatement {
            sql: js_string(ctx, &st.get("sql")?, "sql")?,
            params,
            first_row_only: st.get::<_, Value>("first")?.as_bool().unwrap_or(false),
        });
    }
    Ok(out)
}

/// A parameter: `null` / `undefined` -> NULL, a boolean -> 0 or 1, a number
/// -> INTEGER when it is a safe integer, else REAL, a BigInt -> INTEGER (it
/// must fit in 64 bits), a string -> TEXT, a Uint8Array -> BLOB. Anything
/// else is a TypeError naming the parameter: objects are never coerced.
fn sql_value<'js>(
    ctx: &Ctx<'js>,
    bytes: &Bytes<'js>,
    v: &Value<'js>,
    name: &str,
) -> rquickjs::Result<SqlValue> {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    if v.is_null() || v.is_undefined() {
        return Ok(SqlValue::Null);
    }
    if let Some(b) = v.as_bool() {
        return Ok(SqlValue::Integer(i64::from(b)));
    }
    if let Some(n) = v.as_int() {
        return Ok(SqlValue::Integer(i64::from(n)));
    }
    if let Some(n) = v.as_float() {
        return Ok(if n.fract() == 0.0 && n.abs() <= MAX_SAFE {
            SqlValue::Integer(n as i64)
        } else {
            SqlValue::Real(n)
        });
    }
    if let Some(s) = v.as_string() {
        return Ok(SqlValue::Text(s.to_string()?));
    }
    if v.is_big_int() {
        let Coerced(digits) = v.get::<Coerced<String>>()?;
        return digits.parse::<i64>().map(SqlValue::Integer).map_err(|_| {
            Exception::throw_range(
                ctx,
                &format!("sql parameter {name}: BigInt out of the 64-bit range"),
            )
        });
    }
    if v.as_object().is_some_and(|o| o.is_typed_array::<u8>()) {
        return bytes
            .read(ctx, Some(v), &format!("sql parameter {name}"))
            .map(SqlValue::Blob);
    }
    Err(throw_type(
        ctx,
        &format!(
            "sql parameter {name} must be null, a boolean, a number, a BigInt, a string or a \
             Uint8Array (JSON.stringify objects)"
        ),
    ))
}

/// `__host_sql`'s result: one `{ columns, rows, changes, lastInsertRowid }`
/// per statement, with each row an array of values in column order.
fn sql_outcomes<'js>(ctx: &Ctx<'js>, outcomes: &[SqlOutcome]) -> rquickjs::Result<Value<'js>> {
    let out = Array::new(ctx.clone())?;
    for (i, o) in outcomes.iter().enumerate() {
        let rec = Object::new(ctx.clone())?;
        let columns = Array::new(ctx.clone())?;
        for (j, c) in o.columns.iter().enumerate() {
            columns.set(j, c.as_str())?;
        }
        rec.set("columns", columns)?;
        let rows = Array::new(ctx.clone())?;
        for (j, row) in o.rows.iter().enumerate() {
            let r = Array::new(ctx.clone())?;
            for (k, v) in row.iter().enumerate() {
                r.set(k, sql_js_value(ctx, v)?)?;
            }
            rows.set(j, r)?;
        }
        rec.set("rows", rows)?;
        rec.set("changes", o.changes as f64)?;
        rec.set(
            "lastInsertRowid",
            sql_js_value(ctx, &SqlValue::Integer(o.last_insert_rowid))?,
        )?;
        out.set(i, rec)?;
    }
    Ok(out.into_value())
}

/// A column value: NULL -> `null`, INTEGER -> a number when it is a safe
/// integer and a BigInt otherwise (never rounded), REAL -> a number, TEXT ->
/// a string, BLOB -> a Uint8Array.
fn sql_js_value<'js>(ctx: &Ctx<'js>, v: &SqlValue) -> rquickjs::Result<Value<'js>> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    Ok(match v {
        SqlValue::Null => Value::new_null(ctx.clone()),
        SqlValue::Integer(n) if (-MAX_SAFE..=MAX_SAFE).contains(n) => {
            Value::new_number(ctx.clone(), *n as f64)
        }
        SqlValue::Integer(n) => BigInt::from_i64(ctx.clone(), *n)?.into_value(),
        SqlValue::Real(n) => Value::new_number(ctx.clone(), *n),
        SqlValue::Text(s) => rquickjs::String::from_str(ctx.clone(), s)?.into_value(),
        SqlValue::Blob(b) => Bytes::write(ctx, b)?,
    })
}

/// `__host_fetch`'s result: `{ status, statusText, url, redirected,
/// headers: [[name, value], ...], body: Uint8Array | null }`.
fn fetch_response<'js>(ctx: &Ctx<'js>, res: &FetchResponse) -> rquickjs::Result<Value<'js>> {
    let out = Object::new(ctx.clone())?;
    out.set("status", res.status)?;
    out.set("statusText", res.status_text.as_str())?;
    out.set("url", res.url.as_str())?;
    out.set("redirected", res.redirected)?;
    let headers = Array::new(ctx.clone())?;
    for (i, (k, v)) in res.headers.iter().enumerate() {
        let pair = Array::new(ctx.clone())?;
        pair.set(0, k.as_str())?;
        pair.set(1, v.as_str())?;
        headers.set(i, pair)?;
    }
    out.set("headers", headers)?;
    match &res.body {
        Some(b) => out.set("body", Bytes::write(ctx, b)?)?,
        None => out.set("body", Value::new_null(ctx.clone()))?,
    }
    Ok(out.into_value())
}

/// The `length` of an array, at most `max` (read as a number: rquickjs's
/// `Array::len` asserts on lengths beyond `i32`).
fn array_len<'js>(
    ctx: &Ctx<'js>,
    arr: &Object<'js>,
    max: usize,
    what: &str,
) -> rquickjs::Result<usize> {
    let len: f64 = arr.get("length")?;
    if !(len.fract() == 0.0 && (0.0..=max as f64).contains(&len)) {
        return Err(Exception::throw_range(
            ctx,
            &format!("{what}: at most {max} entries"),
        ));
    }
    Ok(len as usize)
}

/// `v` if it is a string, else a TypeError naming `what`.
fn js_string<'js>(ctx: &Ctx<'js>, v: &Value<'js>, what: &str) -> rquickjs::Result<String> {
    match v.as_string() {
        Some(s) => s.to_string(),
        None => Err(throw_type(ctx, &format!("{what} must be a string"))),
    }
}

/// Argument `i`, which must be a string (a TypeError naming `what` otherwise).
fn arg_str<'js>(
    ctx: &Ctx<'js>,
    args: &Rest<Value<'js>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<String> {
    match args.0.get(i) {
        Some(v) => js_string(ctx, v, what),
        None => Err(throw_type(ctx, &format!("{what} must be a string"))),
    }
}

/// Argument `i` as a signature scheme name.
fn arg_scheme<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>, i: usize) -> rquickjs::Result<Scheme> {
    Scheme::parse(&arg_str(ctx, args, i, "signature algorithm")?).map_err(|e| throw_error(ctx, &e))
}

/// Argument `i` as a signature encoding name.
fn arg_sig_format<'js>(
    ctx: &Ctx<'js>,
    args: &Rest<Value<'js>>,
    i: usize,
) -> rquickjs::Result<SigFormat> {
    SigFormat::parse(&arg_str(ctx, args, i, "signature encoding")?)
        .map_err(|e| throw_error(ctx, &e))
}

/// Argument `i` as a Web Crypto hash name.
fn arg_hash<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>, i: usize) -> rquickjs::Result<Hash> {
    Hash::parse(&arg_str(ctx, args, i, "hash")?).map_err(|e| throw_error(ctx, &e))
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

/// Argument `i` coerced with ToString (`undefined` if missing).
fn arg_string<'js>(ctx: &Ctx<'js>, args: &Rest<Value<'js>>, i: usize) -> rquickjs::Result<String> {
    match args.0.get(i) {
        Some(v) => Ok(v.get::<Coerced<String>>()?.0),
        None => {
            let _ = ctx;
            Ok("undefined".to_owned())
        }
    }
}

/// Argument `i`, which must be a number (a TypeError naming `what` otherwise).
fn arg_number<'js>(
    ctx: &Ctx<'js>,
    args: &Rest<Value<'js>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<f64> {
    match args.0.get(i).and_then(Value::as_number) {
        Some(n) => Ok(n),
        None => Err(throw_type(ctx, &format!("{what} must be a number"))),
    }
}

/// The message for a thrown/rejected value: its `message` if it has one
/// (with the location for a `SyntaxError`), else `String(value)`.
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

    fn start_call(&mut self, driver: &str, call: &CallInput<'_>) -> Result<(), String> {
        let run = || -> rquickjs::Result<Promise<'js>> {
            let g = self.ctx.globals();
            g.set("__input", call.input)?;
            match call.body {
                Some(b) => g.set("__body", Bytes::write(&self.ctx, b)?)?,
                None => g.set("__body", Value::new_undefined(self.ctx.clone()))?,
            }
            g.set("__user", call.user)?;
            g.set("__env", call.env_json)?;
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
            Some(Ok(v)) => self.reply(v),
            Some(Err(e)) => Err(self.error_message(e)),
        };
        self.call = None;
        CallStatus::Done(status)
    }

    fn settle(&mut self, op: OpId, outcome: Settlement) {
        let entry = self.ops.borrow_mut().remove(&op);
        let Some((resolve, reject)) = entry else {
            return;
        };
        let ctx = &self.ctx;
        let settled = match outcome {
            Settlement::Sleep(s) => resolve.call::<_, ()>((s,)),
            Settlement::Fetch(Ok(res)) => {
                fetch_response(ctx, &res).and_then(|v| resolve.call::<_, ()>((v,)))
            }
            Settlement::Fetch(Err(msg)) => {
                Exception::from_message(ctx.clone(), &msg).and_then(|e| reject.call::<_, ()>((e,)))
            }
        };
        if settled.is_err() {
            self.ctx.catch();
        }
    }
}

impl<'js> QjsSession<'js> {
    /// The driver's result: `[json]`, `[json, Uint8Array]` for a binary
    /// body, or `[json, undefined, true]` for a stored file
    /// (`ctx.files.response`). `json` is not a string when `JSON.stringify`
    /// gave `undefined`.
    fn reply(&self, v: Value<'js>) -> Result<Reply, String> {
        let arr = v
            .as_object()
            .filter(|o| o.is_array())
            .ok_or_else(|| "the driver returned an unexpected value".to_owned())?;
        let read = || -> rquickjs::Result<(Value<'js>, Value<'js>, bool)> {
            Ok((
                arr.get(0)?,
                arr.get(1)?,
                arr.get::<_, Value>(2)?.as_bool().unwrap_or(false),
            ))
        };
        let (json, body, file) = read().map_err(|e| self.error_message(e))?;
        let Some(Ok(json)) = json.as_string().map(rquickjs::String::to_string) else {
            return Err(
                "the handler returned a value JSON can't represent (a function or a symbol)"
                    .to_owned(),
            );
        };
        let body = if body.is_undefined() {
            None
        } else {
            let bytes = self.bytes.as_ref().ok_or("the context is shutting down")?;
            Some(
                bytes
                    .read(&self.ctx, Some(&body), "response body")
                    .map_err(|e| self.error_message(e))?,
            )
        };
        Ok(Reply { json, body, file })
    }
}
