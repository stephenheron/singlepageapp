//! The `__host_wasm_*` calls behind the runtime's `WebAssembly` namespace
//! (`runtime/wasm.lazy.js`), over [`crate::wasm`]. Internal to the runtime
//! like the text natives: it captures them and deletes them from the global
//! object.
//!
//! This is the one place where engine values cross the host boundary
//! (`docs/host-calls.md`): a memory's `buffer` is an `ArrayBuffer` over the
//! wasm memory's own bytes (`wasm/shared_memory.rs`), and a JS object that
//! stands for a Rust one holds an opaque token (an empty `ArrayBuffer` that
//! owns the Rust object). Everything else is numbers, BigInts, strings and
//! arrays of them.
//!
//! Values cross as one-letter type codes and raw values (`type_codes`): `i`
//! i32 (number), `I` i64 (BigInt), `f` f32 and `d` f64 (number), `r` funcref
//! (`null` or a function handle), `e` externref (`null` or the runtime's
//! number for the value). The runtime converts JS values to these before a
//! call (ToWebAssemblyValue can run JS) and these are checked here again.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use rquickjs::function::{Rest, This};
use rquickjs::{Array, ArrayBuffer, BigInt, Constructor, Ctx, Exception, Function, Object, Value};

use wasmi::{ExternType, FuncType, Nullable, Ref, RefType, Val, ValType};

use super::{Bytes, throw_error, throw_type};
use crate::engine::Interrupt;
use crate::wasm::shared_memory::{Token, View};
use crate::wasm::{
    ExportInfo, Group, ImportArg, Limits, Outcome, WasmCore, WasmError, f32_val, f64_val,
    type_codes,
};

/// The runtime's error classes.
struct ErrorClasses<'js> {
    compile: Constructor<'js>,
    link: Constructor<'js>,
    runtime: Constructor<'js>,
}

/// One live `memory.buffer`.
struct ViewEntry<'js> {
    group: Weak<Group>,
    group_id: u64,
    memory: u32,
    buffer: ArrayBuffer<'js>,
    len: usize,
}

/// The context's wasm state on the engine side. Holds JS values, so it is
/// cleared in the session's teardown, inside `Context::with`.
pub(super) struct WasmJs<'js> {
    core: WasmCore,
    errors: RefCell<Option<ErrorClasses<'js>>>,
    views: RefCell<Vec<ViewEntry<'js>>>,
    /// `ArrayBuffer.prototype.transfer*` as the engine defined them.
    transfers: RefCell<Vec<Function<'js>>>,
}

impl<'js> WasmJs<'js> {
    pub(super) fn new(limits: Limits, interrupt: Arc<Interrupt>) -> Self {
        Self {
            core: WasmCore::new(limits, interrupt),
            errors: RefCell::new(None),
            views: RefCell::new(Vec::new()),
            transfers: RefCell::new(Vec::new()),
        }
    }

    /// Drop every JS value and suspended call (teardown).
    pub(super) fn clear(&self) {
        let e = self.errors.borrow_mut().take();
        drop(e);
        let v = std::mem::take(&mut *self.views.borrow_mut());
        drop(v);
        let t = std::mem::take(&mut *self.transfers.borrow_mut());
        drop(t);
        self.core.clear();
    }

    fn throw(&self, ctx: &Ctx<'js>, e: WasmError) -> rquickjs::Error {
        let class = |which: u8, m: &str| {
            let ctor = self.errors.borrow().as_ref().map(|c| match which {
                0 => c.compile.clone(),
                1 => c.link.clone(),
                _ => c.runtime.clone(),
            });
            match ctor {
                Some(ctor) => match ctor.construct::<_, Value>((m,)) {
                    Ok(err) => ctx.throw(err),
                    Err(e) => e,
                },
                None => throw_error(ctx, m),
            }
        };
        match e {
            WasmError::Compile(m) => class(0, &m),
            WasmError::Link(m) => class(1, &m),
            WasmError::Runtime(m) => class(2, &m),
            WasmError::Range(m) => Exception::throw_range(ctx, &m),
            WasmError::Type(m) => throw_type(ctx, &m),
            WasmError::Interrupted => throw_interrupted(ctx),
        }
    }

    /// Detach the buffers of `group`'s memories that have grown since (the JS
    /// API's "refresh the memory buffer"), and forget those of dropped groups.
    /// Called whenever wasm may have grown a memory, before JS runs again.
    fn refresh(&self, group: &Group, force: Option<u32>) {
        let mut stale = Vec::new();
        self.views.borrow_mut().retain(|v| {
            if v.group.strong_count() == 0 {
                return false;
            }
            if v.group_id != group.id {
                return true;
            }
            let current = self.core.memory_size(group, v.memory).ok();
            if force == Some(v.memory) || current != Some(v.len) {
                stale.push(v.buffer.clone());
                return false;
            }
            true
        });
        for mut b in stale {
            b.detach();
        }
    }

    fn is_view(&self, v: &Value<'js>) -> bool {
        self.views.borrow().iter().any(|e| e.buffer.as_value() == v)
    }
}

/// Throw the engine's own uncatchable "interrupted" error: the deadline has
/// passed (the caller checked), so the interrupt handler stops this loop at
/// its first check, the same way it stops a JS loop.
fn throw_interrupted(ctx: &Ctx<'_>) -> rquickjs::Error {
    match ctx.eval::<(), _>("for (;;) {}") {
        Err(e) => e,
        Ok(()) => throw_error(ctx, "interrupted"),
    }
}

// --- argument checks ----------------------------------------------------------------

fn arg<'a, 'js>(args: &'a Rest<Value<'js>>, i: usize) -> Option<&'a Value<'js>> {
    args.0.get(i)
}

/// An id or handle: a non-negative integer number.
fn id_arg(ctx: &Ctx<'_>, args: &Rest<Value<'_>>, i: usize, what: &str) -> rquickjs::Result<u64> {
    match arg(args, i).and_then(Value::as_number) {
        Some(n) if n.fract() == 0.0 && (0.0..=9_007_199_254_740_991.0).contains(&n) => Ok(n as u64),
        _ => Err(throw_type(
            ctx,
            &format!("{what} must be a non-negative integer"),
        )),
    }
}

fn u32_arg(ctx: &Ctx<'_>, args: &Rest<Value<'_>>, i: usize, what: &str) -> rquickjs::Result<u32> {
    let n = id_arg(ctx, args, i, what)?;
    u32::try_from(n)
        .map_err(|_| Exception::throw_range(ctx, &format!("{what} must be at most 2^32 - 1")))
}

/// `null`/`undefined` or a u32.
fn opt_u32_arg(
    ctx: &Ctx<'_>,
    args: &Rest<Value<'_>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<Option<u32>> {
    match arg(args, i) {
        None => Ok(None),
        Some(v) if v.is_null() || v.is_undefined() => Ok(None),
        Some(_) => u32_arg(ctx, args, i, what).map(Some),
    }
}

fn array_arg<'js>(
    ctx: &Ctx<'js>,
    args: &Rest<Value<'js>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<Array<'js>> {
    arg(args, i)
        .and_then(|v| v.as_array().cloned())
        .ok_or_else(|| throw_type(ctx, &format!("{what} must be an array")))
}

fn str_arg(
    ctx: &Ctx<'_>,
    args: &Rest<Value<'_>>,
    i: usize,
    what: &str,
) -> rquickjs::Result<String> {
    match arg(args, i).and_then(Value::as_string) {
        Some(s) => s.to_string(),
        None => Err(throw_type(ctx, &format!("{what} must be a string"))),
    }
}

/// The elements of `arr`, which must have exactly `n` (at most 100 000).
fn elements<'js>(
    ctx: &Ctx<'js>,
    arr: &Array<'js>,
    n: usize,
    what: &str,
) -> rquickjs::Result<Vec<Value<'js>>> {
    let len: f64 = arr.as_object().get("length")?;
    if len != n as f64 {
        return Err(throw_type(ctx, &format!("{what}: expected {n} values")));
    }
    (0..n).map(|i| arr.get::<Value>(i)).collect()
}

fn type_code(ctx: &Ctx<'_>, s: &str) -> rquickjs::Result<ValType> {
    Ok(match s {
        "i" => ValType::I32,
        "I" => ValType::I64,
        "f" => ValType::F32,
        "d" => ValType::F64,
        "r" => ValType::FuncRef,
        "e" => ValType::ExternRef,
        _ => {
            return Err(throw_type(
                ctx,
                &format!("unknown WebAssembly value type {s:?}"),
            ));
        }
    })
}

// --- values ---------------------------------------------------------------------------

/// A raw value of type `t` from JS (see the module docs).
fn to_val<'js>(
    ctx: &Ctx<'js>,
    core: &WasmCore,
    group: &Group,
    t: ValType,
    v: &Value<'js>,
) -> rquickjs::Result<Val> {
    let bad = |want: &str| throw_type(ctx, &format!("a WebAssembly {want} value was expected"));
    let opt_handle = |v: &Value<'js>| -> rquickjs::Result<Option<u32>> {
        if v.is_null() {
            return Ok(None);
        }
        match v.as_number() {
            Some(n) if n.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&n) => {
                Ok(Some(n as u32))
            }
            _ => Err(bad("reference")),
        }
    };
    let wasm_err = |e| core_err(ctx, e);
    Ok(match t {
        ValType::I32 => match v.as_int() {
            Some(n) => Val::I32(n),
            None => match v.as_float() {
                Some(n) if n.fract() == 0.0 && (i32::MIN as f64..=i32::MAX as f64).contains(&n) => {
                    Val::I32(n as i32)
                }
                _ => return Err(bad("i32")),
            },
        },
        ValType::I64 => match v.as_big_int() {
            Some(b) => Val::I64(
                b.clone()
                    .to_i64()
                    .map_err(|_| Exception::throw_range(ctx, "BigInt out of the i64 range"))?,
            ),
            None => return Err(bad("i64 (BigInt)")),
        },
        ValType::F32 => f32_val(v.as_number().ok_or_else(|| bad("f32"))?),
        ValType::F64 => f64_val(v.as_number().ok_or_else(|| bad("f64"))?),
        ValType::FuncRef => Val::FuncRef(core.func_ref(group, opt_handle(v)?).map_err(wasm_err)?),
        ValType::ExternRef => {
            Val::ExternRef(core.extern_ref(group, opt_handle(v)?).map_err(wasm_err)?)
        }
        ValType::V128 => return Err(throw_type(ctx, "v128 values can't cross into JavaScript")),
    })
}

fn to_ref<'js>(
    ctx: &Ctx<'js>,
    core: &WasmCore,
    group: &Group,
    t: RefType,
    v: &Value<'js>,
) -> rquickjs::Result<Ref> {
    let vt = match t {
        RefType::Func => ValType::FuncRef,
        RefType::Extern => ValType::ExternRef,
    };
    Ok(match to_val(ctx, core, group, vt, v)? {
        Val::FuncRef(f) => Ref::Func(f),
        Val::ExternRef(e) => Ref::Extern(e),
        _ => return Err(throw_type(ctx, "not a reference")),
    })
}

/// A raw JS value for `v`.
fn from_val<'js>(
    ctx: &Ctx<'js>,
    core: &WasmCore,
    group: &Group,
    v: &Val,
) -> rquickjs::Result<Value<'js>> {
    Ok(match v {
        Val::I32(n) => Value::new_int(ctx.clone(), *n),
        Val::I64(n) => BigInt::from_i64(ctx.clone(), *n)?.into_value(),
        Val::F32(n) => Value::new_number(ctx.clone(), f64::from(n.to_float())),
        Val::F64(n) => Value::new_number(ctx.clone(), n.to_float()),
        Val::FuncRef(Nullable::Null) | Val::ExternRef(Nullable::Null) => {
            Value::new_null(ctx.clone())
        }
        Val::FuncRef(Nullable::Val(f)) => {
            Value::new_number(ctx.clone(), f64::from(core.func_handle(group, *f)))
        }
        Val::ExternRef(Nullable::Val(r)) => match core.extern_index(group, r) {
            Some(i) => Value::new_number(ctx.clone(), f64::from(i)),
            None => Value::new_null(ctx.clone()),
        },
        Val::V128(_) => return Err(throw_type(ctx, "v128 values can't cross into JavaScript")),
    })
}

fn from_vals<'js>(
    ctx: &Ctx<'js>,
    core: &WasmCore,
    group: &Group,
    vals: &[Val],
) -> rquickjs::Result<Array<'js>> {
    let out = Array::new(ctx.clone())?;
    for (i, v) in vals.iter().enumerate() {
        out.set(i, from_val(ctx, core, group, v)?)?;
    }
    Ok(out)
}

fn func_type_js<'js>(ctx: &Ctx<'js>, ty: &FuncType) -> rquickjs::Result<Array<'js>> {
    let out = Array::new(ctx.clone())?;
    out.set(0, type_codes(ty.params()))?;
    out.set(1, type_codes(ty.results()))?;
    Ok(out)
}

/// Rethrow a [`WasmError`] without the binding's state (argument checks).
fn core_err(ctx: &Ctx<'_>, e: WasmError) -> rquickjs::Error {
    match e {
        WasmError::Range(m) => Exception::throw_range(ctx, &m),
        WasmError::Interrupted => throw_interrupted(ctx),
        other => throw_type(ctx, &other.to_string()),
    }
}

fn token<'js>(ctx: &Ctx<'js>, keep: Rc<dyn std::any::Any>) -> rquickjs::Result<Value<'js>> {
    Ok(ArrayBuffer::from_source(ctx.clone(), Token::new(keep))?.into_value())
}

// --- the calls ------------------------------------------------------------------------

type Js<'js> = Rc<WasmJs<'js>>;

fn set<'js, F>(g: &Object<'js>, name: &str, js: &Js<'js>, f: F) -> rquickjs::Result<()>
where
    F: Fn(&Ctx<'js>, &WasmJs<'js>, &Rest<Value<'js>>) -> rquickjs::Result<Value<'js>> + 'js,
{
    let js = js.clone();
    super::set_fn(g, name, move |ctx: Ctx<'js>, args: Rest<Value<'js>>| {
        f(&ctx, &js, &args)
    })
}

impl<'js> WasmJs<'js> {
    fn group(
        &self,
        ctx: &Ctx<'js>,
        args: &Rest<Value<'js>>,
        i: usize,
    ) -> rquickjs::Result<Rc<Group>> {
        let id = id_arg(ctx, args, i, "group")?;
        self.core.group(id).map_err(|e| self.throw(ctx, e))
    }

    /// The outcome of a call or resume, as `[results]` or `[call, func, args]`.
    fn outcome(
        &self,
        ctx: &Ctx<'js>,
        group: &Group,
        r: Result<Outcome, WasmError>,
    ) -> rquickjs::Result<Value<'js>> {
        self.refresh(group, None);
        // wasm may have grown its memory (`memory.grow` can't collect).
        self.relieve(ctx, 0);
        let out = Array::new(ctx.clone())?;
        match r.map_err(|e| self.throw(ctx, e))? {
            Outcome::Done(vals) => out.set(0, from_vals(ctx, &self.core, group, &vals)?)?,
            Outcome::Import { call, func, args } => {
                out.set(0, call as f64)?;
                out.set(1, func)?;
                out.set(2, from_vals(ctx, &self.core, group, &args)?)?;
            }
        }
        Ok(out.into_value())
    }

    /// The vals for a list of raw JS values of `types`.
    fn vals(
        &self,
        ctx: &Ctx<'js>,
        group: &Group,
        types: &[ValType],
        arr: &Array<'js>,
    ) -> rquickjs::Result<Vec<Val>> {
        elements(ctx, arr, types.len(), "WebAssembly values")?
            .iter()
            .zip(types)
            .map(|(v, t)| to_val(ctx, &self.core, group, *t, v))
            .collect()
    }

    /// Collect garbage (which frees unreachable groups at once, through
    /// their tokens) and tell the budget.
    fn collect(&self, ctx: &Ctx<'js>) {
        ctx.run_gc();
        self.core.budget().collected();
    }

    /// Collect garbage if the budget asks for it before `needed` more bytes
    /// (`Budget::wants_gc`). Called around every operation that can take
    /// memory, since dropped instances hold theirs until collected.
    fn relieve(&self, ctx: &Ctx<'js>, needed: usize) {
        if self.core.budget().wants_gc(needed) {
            self.collect(ctx);
        }
    }

    /// Run `f`, collecting garbage first if the budget asks; if it still
    /// fails on the memory budget, collect and run it again.
    fn with_gc<T>(
        &self,
        ctx: &Ctx<'js>,
        needed: usize,
        mut f: impl FnMut() -> Result<T, WasmError>,
    ) -> Result<T, WasmError> {
        self.relieve(ctx, needed);
        match f() {
            Err(WasmError::Range(_)) => {
                self.collect(ctx);
                f()
            }
            r => r,
        }
    }
}

/// Install the `__host_wasm_*` calls and guard `ArrayBuffer.prototype`'s
/// transfer methods (a memory's buffer can't be transferred).
pub(super) fn install<'js>(
    ctx: &Ctx<'js>,
    g: &Object<'js>,
    js: &Js<'js>,
    bytes: &Bytes<'js>,
) -> rquickjs::Result<()> {
    // (CompileError, LinkError, RuntimeError)
    set(g, "__host_wasm_init", js, |ctx, js, args| {
        let ctor = |i: usize| {
            arg(args, i)
                .and_then(|v| v.as_constructor().cloned())
                .ok_or_else(|| throw_type(ctx, "an error class was expected"))
        };
        *js.errors.borrow_mut() = Some(ErrorClasses {
            compile: ctor(0)?,
            link: ctor(1)?,
            runtime: ctor(2)?,
        });
        Ok(Value::new_undefined(ctx.clone()))
    })?;
    // (bytes) -> boolean
    let b = bytes.clone();
    set(g, "__host_wasm_validate", js, move |ctx, js, args| {
        let wasm = b.read(ctx, arg(args, 0), "WebAssembly module bytes")?;
        Ok(Value::new_bool(ctx.clone(), js.core.validate(&wasm)))
    })?;
    // (bytes) -> [id, token, [[module, name, kind]], [[name, kind]]]
    let b = bytes.clone();
    set(g, "__host_wasm_compile", js, move |ctx, js, args| {
        let wasm = b.read(ctx, arg(args, 0), "WebAssembly module bytes")?;
        let module = js
            .with_gc(ctx, wasm.len(), || js.core.compile(&wasm))
            .map_err(|e| js.throw(ctx, e))?;
        let out = Array::new(ctx.clone())?;
        out.set(0, module.id as f64)?;
        out.set(1, token(ctx, module.clone())?)?;
        let imports = Array::new(ctx.clone())?;
        for (i, d) in module.shape.imports.iter().enumerate() {
            let e = Array::new(ctx.clone())?;
            e.set(0, d.module.as_str())?;
            e.set(1, d.name.as_str())?;
            e.set(2, d.kind)?;
            imports.set(i, e)?;
        }
        out.set(2, imports)?;
        let exports = Array::new(ctx.clone())?;
        for (i, (name, kind)) in module.shape.exports.iter().enumerate() {
            let e = Array::new(ctx.clone())?;
            e.set(0, name.as_str())?;
            e.set(1, *kind)?;
            exports.set(i, e)?;
        }
        out.set(3, exports)?;
        Ok(out.into_value())
    })?;
    // (module, name) -> [Uint8Array]
    set(g, "__host_wasm_custom_sections", js, |ctx, js, args| {
        let module = js
            .core
            .module(id_arg(ctx, args, 0, "module")?)
            .map_err(|e| js.throw(ctx, e))?;
        let name = str_arg(ctx, args, 1, "section name")?;
        let out = Array::new(ctx.clone())?;
        let mut n = 0;
        for (sname, data) in &module.shape.custom {
            if *sname == name {
                out.set(n, Bytes::write(ctx, data)?)?;
                n += 1;
            }
        }
        Ok(out.into_value())
    })?;
    // () -> [id, token]
    set(g, "__host_wasm_group", js, |ctx, js, _args| {
        let group = js.core.new_group();
        let out = Array::new(ctx.clone())?;
        out.set(0, group.id as f64)?;
        out.set(1, token(ctx, group)?)?;
        Ok(out.into_value())
    })?;
    // (group, module, [[code, value?]]) -> [[[func, params, results]], exports, start]
    // code: 0 a JS function, 1 a function, 2 a memory, 3 a table, 4 a global
    // (each value a handle), 5 a value for a new immutable global.
    set(g, "__host_wasm_instantiate", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let module = js
            .core
            .module(id_arg(ctx, args, 1, "module")?)
            .map_err(|e| js.throw(ctx, e))?;
        let list = array_arg(ctx, args, 2, "imports")?;
        let types = js
            .core
            .import_types(&group, &module)
            .map_err(|e| js.throw(ctx, e))?;
        let entries = elements(ctx, &list, types.len(), "imports")?;
        let mut imports = Vec::with_capacity(types.len());
        for (entry, ty) in entries.iter().zip(&types) {
            let pair = entry
                .as_array()
                .ok_or_else(|| throw_type(ctx, "an import must be a [code, value] pair"))?;
            let code: Value = pair.get(0)?;
            let value: Value = pair.get(1)?;
            let handle = || match value.as_number() {
                Some(n) if n.fract() == 0.0 && (0.0..=u32::MAX as f64).contains(&n) => Ok(n as u32),
                _ => Err(throw_type(ctx, "an import handle must be a number")),
            };
            let import = match code.as_int() {
                Some(0) => ImportArg::Host,
                Some(1) => ImportArg::Func(handle()?),
                Some(2) => ImportArg::Memory(handle()?),
                Some(3) => ImportArg::Table(handle()?),
                Some(4) => ImportArg::Global(handle()?),
                Some(5) => {
                    let ExternType::Global(gt) = ty else {
                        return Err(js.throw(
                            ctx,
                            WasmError::Link("a value can only be imported as a global".to_owned()),
                        ));
                    };
                    let t = gt.content();
                    let ok = match t {
                        ValType::I64 => value.is_big_int(),
                        ValType::I32 | ValType::F32 | ValType::F64 => value.is_number(),
                        _ => false,
                    };
                    if !ok {
                        return Err(js.throw(
                            ctx,
                            WasmError::Link(format!(
                                "WebAssembly.Instance: the global import's value doesn't match its type ({})",
                                type_codes(&[t])
                            )),
                        ));
                    }
                    let v = if t == ValType::I32 {
                        // ToWebAssemblyValue: ToInt32.
                        let n = value.as_number().unwrap_or(0.0);
                        Val::I32(js_to_int32(n))
                    } else {
                        to_val(ctx, &js.core, &group, t, &value)?
                    };
                    ImportArg::Value(v)
                }
                _ => return Err(throw_type(ctx, "unknown import code")),
            };
            imports.push(import);
        }
        // Instantiation creates memories as it goes, so collect garbage
        // before, not after a failure.
        js.relieve(ctx, WasmCore::instantiation_bytes(&module));
        let info = js
            .core
            .instantiate(&group, &module, imports)
            .map_err(|e| js.throw(ctx, e))?;
        let out = Array::new(ctx.clone())?;
        let hosts = Array::new(ctx.clone())?;
        for (i, (h, ty)) in info.hosts.iter().enumerate() {
            let e = Array::new(ctx.clone())?;
            e.set(0, *h)?;
            let t = func_type_js(ctx, ty)?;
            e.set(1, t.get::<Value>(0)?)?;
            e.set(2, t.get::<Value>(1)?)?;
            hosts.set(i, e)?;
        }
        out.set(0, hosts)?;
        let exports = Array::new(ctx.clone())?;
        for (i, (name, e)) in info.exports.iter().enumerate() {
            let x = Array::new(ctx.clone())?;
            x.set(0, name.as_str())?;
            match e {
                ExportInfo::Func { handle, ty } => {
                    x.set(1, "function")?;
                    x.set(2, *handle)?;
                    x.set(3, type_codes(ty.params()))?;
                    x.set(4, type_codes(ty.results()))?;
                }
                ExportInfo::Memory { handle } => {
                    x.set(1, "memory")?;
                    x.set(2, *handle)?;
                }
                ExportInfo::Table { handle, element } => {
                    x.set(1, "table")?;
                    x.set(2, *handle)?;
                    x.set(3, ref_code(*element))?;
                }
                ExportInfo::Global { handle, ty } => {
                    x.set(1, "global")?;
                    x.set(2, *handle)?;
                    x.set(3, type_codes(&[ty.content()]))?;
                    x.set(4, ty.mutability().is_mut())?;
                }
            }
            exports.set(i, x)?;
        }
        out.set(1, exports)?;
        match info.start {
            Some(h) => out.set(2, h)?,
            None => out.set(2, Value::new_null(ctx.clone()))?,
        }
        Ok(out.into_value())
    })?;
    // (group, func) -> [params, results]
    set(g, "__host_wasm_func_type", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let ty = js
            .core
            .func_type(&group, u32_arg(ctx, args, 1, "function")?)
            .map_err(|e| js.throw(ctx, e))?;
        Ok(func_type_js(ctx, &ty)?.into_value())
    })?;
    // (group, params, results) -> handle of a new function that calls JS
    set(g, "__host_wasm_host_func", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let types = |i: usize, what: &str| -> rquickjs::Result<Vec<ValType>> {
            let s = str_arg(ctx, args, i, what)?;
            if s.len() > 1000 {
                return Err(throw_type(ctx, "too many WebAssembly values"));
            }
            s.chars()
                .map(|c| type_code(ctx, c.encode_utf8(&mut [0; 4])))
                .collect()
        };
        let params = types(1, "parameter types")?;
        let results = types(2, "result types")?;
        let h = js.core.host_func(&group, params, results);
        Ok(Value::new_number(ctx.clone(), f64::from(h)))
    })?;
    // (group, func, args) -> [results] | [call, func, args]
    set(g, "__host_wasm_call", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let func = u32_arg(ctx, args, 1, "function")?;
        let ty = js
            .core
            .func_type(&group, func)
            .map_err(|e| js.throw(ctx, e))?;
        if ty.params().contains(&ValType::V128) || ty.results().contains(&ValType::V128) {
            return Err(throw_type(
                ctx,
                "a function with v128 parameters or results can't be called from JavaScript",
            ));
        }
        let vals = js.vals(
            ctx,
            &group,
            ty.params(),
            &array_arg(ctx, args, 2, "arguments")?,
        )?;
        // Growth inside wasm can't collect garbage, so make room first.
        js.relieve(ctx, 0);
        let r = js.core.call(&group, func, &vals);
        js.outcome(ctx, &group, r)
    })?;
    // (call, results) -> [results] | [call, func, args]
    set(g, "__host_wasm_resume", js, |ctx, js, args| {
        let call = id_arg(ctx, args, 0, "call")?;
        let group = js.core.pending_group(call).map_err(|e| js.throw(ctx, e))?;
        let types = js
            .core
            .pending_results(call)
            .map_err(|e| js.throw(ctx, e))?;
        let vals =
            array_arg(ctx, args, 1, "results").and_then(|a| js.vals(ctx, &group, &types, &a));
        let vals = match vals {
            Ok(v) => v,
            Err(e) => {
                js.core.abort(call);
                return Err(e);
            }
        };
        let r = js.core.resume(call, &vals);
        js.outcome(ctx, &group, r)
    })?;
    // (call)
    set(g, "__host_wasm_abort", js, |ctx, js, args| {
        js.core.abort(id_arg(ctx, args, 0, "call")?);
        Ok(Value::new_undefined(ctx.clone()))
    })?;

    // --- memories
    // (group, initial, maximum | null) -> handle
    set(g, "__host_wasm_memory_new", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let min = u32_arg(ctx, args, 1, "initial")?;
        let max = opt_u32_arg(ctx, args, 2, "maximum")?;
        let h = js
            .with_gc(ctx, min as usize * 65536, || {
                js.core.memory_new(&group, min, max)
            })
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), f64::from(h)))
    })?;
    // (group, memory) -> ArrayBuffer over the memory
    set(g, "__host_wasm_memory_buffer", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let h = u32_arg(ctx, args, 1, "memory")?;
        js.refresh(&group, None);
        if let Some(v) = js
            .views
            .borrow()
            .iter()
            .find(|v| v.group_id == group.id && v.memory == h)
        {
            return Ok(v.buffer.clone().into_value());
        }
        let m = js.core.memory(&group, h).map_err(|e| js.throw(ctx, e))?;
        let view = View::new(&m.store, &m.memory, &m.bytes)
            .ok_or_else(|| throw_error(ctx, "WebAssembly.Memory: its bytes are not shareable"))?;
        drop(m);
        let len = view.len();
        if len > i32::MAX as usize {
            return Err(Exception::throw_range(
                ctx,
                "WebAssembly.Memory: too large for an ArrayBuffer",
            ));
        }
        let buffer = ArrayBuffer::from_source(ctx.clone(), view)?;
        js.views.borrow_mut().push(ViewEntry {
            group: Rc::downgrade(&group),
            group_id: group.id,
            memory: h,
            buffer: buffer.clone(),
            len,
        });
        Ok(buffer.into_value())
    })?;
    // (group, memory, delta) -> old size in pages
    set(g, "__host_wasm_memory_grow", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let h = u32_arg(ctx, args, 1, "memory")?;
        let delta = u32_arg(ctx, args, 2, "delta")?;
        let r = js.with_gc(ctx, delta as usize * 65536, || {
            js.core.memory_grow(&group, h, delta)
        });
        js.refresh(&group, Some(h));
        let old = r.map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), old as f64))
    })?;

    // --- tables
    // (group, "r" | "e", initial, maximum | null, init) -> handle
    set(g, "__host_wasm_table_new", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let element = match str_arg(ctx, args, 1, "element type")?.as_str() {
            "r" => RefType::Func,
            "e" => RefType::Extern,
            _ => return Err(throw_type(ctx, "unknown table element type")),
        };
        let min = u32_arg(ctx, args, 2, "initial")?;
        let max = opt_u32_arg(ctx, args, 3, "maximum")?;
        let undefined = Value::new_undefined(ctx.clone());
        let init = to_ref(
            ctx,
            &js.core,
            &group,
            element,
            arg(args, 4).unwrap_or(&undefined),
        )?;
        let h = js
            .with_gc(ctx, min as usize * 8, || {
                js.core.table_new(&group, element, min, max, init)
            })
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), f64::from(h)))
    })?;
    // (group, table) -> length
    set(g, "__host_wasm_table_size", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let n = js
            .core
            .table_size(&group, u32_arg(ctx, args, 1, "table")?)
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), n as f64))
    })?;
    // (group, table, index) -> raw value
    set(g, "__host_wasm_table_get", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let v = js
            .core
            .table_get(
                &group,
                u32_arg(ctx, args, 1, "table")?,
                u32_arg(ctx, args, 2, "index")?,
            )
            .map_err(|e| js.throw(ctx, e))?;
        from_val(ctx, &js.core, &group, &v)
    })?;
    // (group, table, index, raw value)
    set(g, "__host_wasm_table_set", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let h = u32_arg(ctx, args, 1, "table")?;
        let i = u32_arg(ctx, args, 2, "index")?;
        let t = js
            .core
            .table_element(&group, h)
            .map_err(|e| js.throw(ctx, e))?;
        let undefined = Value::new_undefined(ctx.clone());
        let v = to_ref(ctx, &js.core, &group, t, arg(args, 3).unwrap_or(&undefined))?;
        js.core
            .table_set(&group, h, i, v)
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_undefined(ctx.clone()))
    })?;
    // (group, table, delta, raw init) -> old length
    set(g, "__host_wasm_table_grow", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let h = u32_arg(ctx, args, 1, "table")?;
        let delta = u32_arg(ctx, args, 2, "delta")?;
        let t = js
            .core
            .table_element(&group, h)
            .map_err(|e| js.throw(ctx, e))?;
        let undefined = Value::new_undefined(ctx.clone());
        let init = to_ref(ctx, &js.core, &group, t, arg(args, 3).unwrap_or(&undefined))?;
        let old = js
            .with_gc(ctx, delta as usize * 8, || {
                js.core.table_grow(&group, h, delta, init)
            })
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), old as f64))
    })?;

    // --- globals
    // (group, type code, mutable, raw value) -> handle
    set(g, "__host_wasm_global_new", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let t = type_code(ctx, &str_arg(ctx, args, 1, "global type")?)?;
        let mutable = arg(args, 2).and_then(Value::as_bool).unwrap_or(false);
        let undefined = Value::new_undefined(ctx.clone());
        let v = to_val(ctx, &js.core, &group, t, arg(args, 3).unwrap_or(&undefined))?;
        let h = js
            .core
            .global_new(&group, v, mutable)
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_number(ctx.clone(), f64::from(h)))
    })?;
    // (group, global) -> raw value
    set(g, "__host_wasm_global_get", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let v = js
            .core
            .global_get(&group, u32_arg(ctx, args, 1, "global")?)
            .map_err(|e| js.throw(ctx, e))?;
        from_val(ctx, &js.core, &group, &v)
    })?;
    // (group, global, raw value)
    set(g, "__host_wasm_global_set", js, |ctx, js, args| {
        let group = js.group(ctx, args, 0)?;
        let h = u32_arg(ctx, args, 1, "global")?;
        let ty = js
            .core
            .global_type(&group, h)
            .map_err(|e| js.throw(ctx, e))?;
        if !ty.mutability().is_mut() {
            return Err(throw_type(
                ctx,
                "WebAssembly.Global: can't set an immutable global",
            ));
        }
        let undefined = Value::new_undefined(ctx.clone());
        let v = to_val(
            ctx,
            &js.core,
            &group,
            ty.content(),
            arg(args, 2).unwrap_or(&undefined),
        )?;
        js.core
            .global_set(&group, h, v)
            .map_err(|e| js.throw(ctx, e))?;
        Ok(Value::new_undefined(ctx.clone()))
    })?;

    guard_transfers(ctx, js)
}

fn ref_code(t: RefType) -> &'static str {
    match t {
        RefType::Func => "r",
        RefType::Extern => "e",
    }
}

/// ECMAScript ToInt32 of a number.
fn js_to_int32(n: f64) -> i32 {
    if !n.is_finite() {
        return 0;
    }
    let m = n.trunc().rem_euclid(4_294_967_296.0);
    (m as u64 as u32) as i32
}

/// Make `ArrayBuffer.prototype.transfer`, `transferToFixedLength` and
/// `transferToImmutable` throw a TypeError for a memory's buffer, as the JS
/// API requires (its buffers can't be detached by JS). The engine's own
/// functions stay reachable only from here; this runs before any site code.
fn guard_transfers<'js>(ctx: &Ctx<'js>, js: &Js<'js>) -> rquickjs::Result<()> {
    let proto: Object = ctx
        .globals()
        .get::<_, Object>("ArrayBuffer")?
        .get("prototype")?;
    for name in ["transfer", "transferToFixedLength", "transferToImmutable"] {
        let Some(orig) = proto.get::<_, Value>(name)?.as_function().cloned() else {
            continue;
        };
        let length: usize = orig.get::<_, Option<f64>>("length")?.unwrap_or(0.0) as usize;
        let index = {
            let mut t = js.transfers.borrow_mut();
            t.push(orig);
            t.len() - 1
        };
        let js = js.clone();
        let f = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'js>, this: This<Value<'js>>, args: Rest<Value<'js>>| {
                if js.is_view(&this.0) {
                    return Err(throw_type(
                        &ctx,
                        "a WebAssembly.Memory's buffer can't be transferred",
                    ));
                }
                let orig = js.transfers.borrow().get(index).cloned();
                match orig {
                    Some(orig) => orig.call::<_, Value>((This(this.0), Rest(args.0))),
                    None => Err(throw_error(&ctx, "the context is shutting down")),
                }
            },
        )?
        .with_name(name)?
        .with_length(length)?;
        proto.set(name, f)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::js_to_int32;

    #[test]
    fn to_int32_wraps_like_javascript() {
        assert_eq!(js_to_int32(4_294_967_296.0 + 5.0), 5);
        assert_eq!(js_to_int32(2_147_483_648.0), i32::MIN);
        assert_eq!(js_to_int32(-1.5), -1);
        assert_eq!(js_to_int32(f64::NAN), 0);
    }
}
