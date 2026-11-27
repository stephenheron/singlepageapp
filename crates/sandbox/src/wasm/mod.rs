//! WebAssembly for site code: the engine-independent half of the JS API's
//! `WebAssembly` namespace, on the wasmi interpreter.
//!
//! The JS binding (`engine/quickjs/wasm.rs`) and the runtime's classes
//! (`runtime/wasm.lazy.js`) sit on top of this. Here are the context's wasm
//! objects, its limits and the call loop:
//!
//! - **Groups.** A wasmi store (with its own engine) holding the instances
//!   that link to each other and the memories, tables and globals they share.
//!   An instance goes in the group of the memories, tables and globals it
//!   imports, else in a new one. A group is freed when JS holds nothing of it
//!   (the binding's tokens), and its compiled code with it. wasmi frees
//!   nothing inside a store or an engine before the whole thing goes, so this
//!   is what keeps a pooled context that instantiates on every call from
//!   growing without bound.
//! - **Calls are resumable.** An imported JS function is a wasmi host function
//!   that doesn't run JS: it traps out of wasmi with its arguments
//!   ([`ImportCall`]). The call is suspended, the binding runs the JS function
//!   and resumes the call with its results (or drops it if the function
//!   threw). So JS never runs inside wasmi, the store is never borrowed while
//!   JS runs, and JS -> wasm -> JS -> wasm nests freely.
//! - **Fuel ties wasm to the deadline.** wasm runs in slices of
//!   [`Limits::fuel_slice`] units of fuel (about one per instruction). When a
//!   slice runs out the call stops resumably; if the context's [`Interrupt`]
//!   says the deadline has passed it is dropped (the binding then throws the
//!   engine's own uncatchable interrupt, so the call times out exactly like a
//!   JS loop), else it gets another slice.
//! - **One memory budget per context** ([`Budget`]): linear memory (current
//!   size), table elements and module code, summed over every group, checked
//!   in wasmi's resource limiter. Exceeding it fails the allocation:
//!   `memory.grow` returns -1, a constructor or instantiation throws a
//!   `RangeError`.

pub(crate) mod rewrite;
pub(crate) mod shared_memory;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use wasmi::errors::{ErrorKind, LimiterError, MemoryError, TableError};
use wasmi::{
    CompilationMode, Config, CustomFuelCosts, Engine, Extern, ExternRef, ExternType, F32, F64,
    Func, FuncType, Global, GlobalType, Instance, Memory, MemoryType, Module, Mutability, Nullable,
    Ref, RefType, ResourceLimiter, ResumableCall, ResumableCallHostTrap, Store, Table, TableType,
    Val, ValType,
};

use crate::engine::Interrupt;
use shared_memory::LinearBytes;

/// The limits one context's wasm runs under.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Bytes of linear memory, table elements and module code (see [`Budget`]).
    pub memory: usize,
    /// Fuel per slice between deadline checks.
    pub fuel_slice: u64,
}

/// Fuel per slice: a few milliseconds of wasmi on one core, so a call runs at
/// most that long past its deadline.
pub(crate) const FUEL_SLICE: u64 = 1 << 20;
/// Calls suspended in JS at once (JS -> wasm -> JS nesting). Each holds a
/// wasmi value stack.
const MAX_SUSPENDED: usize = 16;
/// Linear memories alive in one context. Each reserves (but doesn't commit)
/// address space for its maximum size, at most the context's budget.
const MAX_MEMORIES: usize = 32;
/// The least budget use, and the fewest live memories, at which the engine is
/// asked to collect garbage (see [`Budget::wants_gc`]).
const GC_FLOOR_BYTES: usize = 16 * 1024 * 1024;
const GC_FLOOR_MEMORIES: usize = 8;
/// What one table element is charged.
const TABLE_ELEMENT_BYTES: usize = 8;
/// Instances, tables and memories per group (wasmi's own counts).
const MAX_INSTANCES: usize = 1000;
const MAX_TABLES: usize = 100;
const MAX_STORE_MEMORIES: usize = 100;
/// wasmi's call depth and value stack (in 8-byte cells) per call.
const MAX_RECURSION: usize = 4096;
const MAX_STACK_CELLS: usize = 512 * 1024;

/// The context's wasm memory budget, shared by all its groups.
pub(crate) struct Budget {
    limit: usize,
    used: Cell<usize>,
    /// Live linear memories (decremented when their bytes are freed, which
    /// may be after their group, so atomic: the guard lives in
    /// [`LinearBytes`]).
    memories: Arc<AtomicUsize>,
    /// The use and the memory count past which the engine should collect
    /// garbage: twice what was live after the last collection.
    gc_at_bytes: Cell<usize>,
    gc_at_memories: Cell<usize>,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Cell::new(0),
            memories: Arc::new(AtomicUsize::new(0)),
            gc_at_bytes: Cell::new(GC_FLOOR_BYTES.min(limit)),
            gc_at_memories: Cell::new(GC_FLOOR_MEMORIES),
        }
    }

    /// Whether the engine should collect garbage before `needed` more bytes
    /// are taken. A dropped instance's store, and so its memory, is only
    /// freed when the engine collects it, and the engine doesn't see wasm
    /// memory as pressure on its own heap. So the binding asks here around
    /// every operation and collects once use has doubled since the last
    /// collection (or would pass the limit): garbage is bounded by what is
    /// live, not by the whole budget.
    pub(crate) fn wants_gc(&self, needed: usize) -> bool {
        self.used.get().saturating_add(needed) > self.gc_at_bytes.get()
            || self.memories.load(Ordering::Relaxed) >= self.gc_at_memories.get()
    }

    /// The engine has collected garbage: what is charged now is live.
    pub(crate) fn collected(&self) {
        let bytes = self.used.get().saturating_mul(2).max(GC_FLOOR_BYTES);
        self.gc_at_bytes.set(bytes.min(self.limit));
        let memories = self.memories.load(Ordering::Relaxed).saturating_mul(2);
        self.gc_at_memories
            .set(memories.clamp(GC_FLOOR_MEMORIES, MAX_MEMORIES));
    }

    fn take(&self, n: usize) -> bool {
        match self.used.get().checked_add(n) {
            Some(total) if total <= self.limit => {
                self.used.set(total);
                true
            }
            _ => false,
        }
    }

    fn give(&self, n: usize) {
        self.used.set(self.used.get().saturating_sub(n));
    }

    /// Bytes still available.
    pub(crate) fn remaining(&self) -> usize {
        self.limit.saturating_sub(self.used.get())
    }
}

/// Bytes taken from the budget for as long as this lives.
struct Charge {
    budget: Rc<Budget>,
    bytes: usize,
}

impl Charge {
    fn new(budget: &Rc<Budget>, bytes: usize) -> Option<Self> {
        budget.take(bytes).then(|| Self {
            budget: budget.clone(),
            bytes,
        })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.budget.give(self.bytes);
    }
}

/// Decrements the live-memory count when a memory's bytes are freed.
struct MemoryCount(Arc<AtomicUsize>);

impl Drop for MemoryCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A group's resource limiter (its store's data): charges linear memory and
/// table growth to the context's [`Budget`] and gives it back when the store
/// goes. `!Send` (it holds an `Rc`), which `shared_memory` relies on.
pub(crate) struct Limiter {
    budget: Rc<Budget>,
    /// Bytes this store holds.
    held: usize,
    /// The last growth allowed, given back if it then fails.
    pending_memory: usize,
    pending_table: usize,
}

impl Limiter {
    fn grow(
        &mut self,
        current: usize,
        desired: usize,
        max: Option<usize>,
        scale: usize,
    ) -> Option<usize> {
        if max.is_some_and(|m| desired > m) {
            return None;
        }
        let delta = desired.checked_sub(current)?.checked_mul(scale)?;
        if !self.budget.take(delta) {
            return None;
        }
        self.held += delta;
        Some(delta)
    }

    fn undo(&mut self, delta: usize) {
        self.held = self.held.saturating_sub(delta);
        self.budget.give(delta);
    }
}

impl ResourceLimiter for Limiter {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        self.pending_memory = 0;
        Ok(match self.grow(current, desired, maximum, 1) {
            Some(delta) => {
                self.pending_memory = delta;
                true
            }
            None => false,
        })
    }

    fn memory_grow_failed(&mut self, _error: &MemoryError) -> Result<(), LimiterError> {
        let d = std::mem::take(&mut self.pending_memory);
        self.undo(d);
        Ok(())
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        self.pending_table = 0;
        Ok(
            match self.grow(current, desired, maximum, TABLE_ELEMENT_BYTES) {
                Some(delta) => {
                    self.pending_table = delta;
                    true
                }
                None => false,
            },
        )
    }

    fn table_grow_failed(&mut self, _error: &TableError) -> Result<(), LimiterError> {
        let d = std::mem::take(&mut self.pending_table);
        self.undo(d);
        Ok(())
    }

    fn instances(&self) -> usize {
        MAX_INSTANCES
    }

    fn tables(&self) -> usize {
        MAX_TABLES
    }

    fn memories(&self) -> usize {
        MAX_STORE_MEMORIES
    }
}

impl Drop for Limiter {
    fn drop(&mut self) {
        self.budget.give(self.held);
    }
}

/// How a wasm operation failed, as the JS API reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WasmError {
    Compile(String),
    Link(String),
    Runtime(String),
    Range(String),
    Type(String),
    /// The deadline passed while wasm ran.
    Interrupted,
}

impl fmt::Display for WasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WasmError::Compile(m)
            | WasmError::Link(m)
            | WasmError::Runtime(m)
            | WasmError::Range(m)
            | WasmError::Type(m) => f.write_str(m),
            WasmError::Interrupted => f.write_str("interrupted"),
        }
    }
}

type WResult<T> = Result<T, WasmError>;

/// What an imported JS function's trampoline reports: its arguments.
#[derive(Debug)]
struct ImportCall {
    host: u32,
    args: Vec<Val>,
}

impl fmt::Display for ImportCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "call of imported function {}", self.host)
    }
}

impl wasmi::errors::HostError for ImportCall {}

/// Handles for entities shown to JS. wasmi's handles have no `Eq` or `Hash`,
/// but their `Debug` text names the store and the index, which identifies
/// one, so the same entity always gets the same handle (and JS the same
/// object for it).
struct Registry<T> {
    items: Vec<T>,
    keys: HashMap<String, u32>,
}

impl<T: Copy + fmt::Debug> Registry<T> {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            keys: HashMap::new(),
        }
    }

    fn handle(&mut self, item: T) -> u32 {
        let key = format!("{item:?}");
        if let Some(&h) = self.keys.get(&key) {
            return h;
        }
        let h = self.items.len() as u32;
        self.items.push(item);
        self.keys.insert(key, h);
        h
    }

    fn get(&self, h: u32) -> WResult<T> {
        self.items
            .get(h as usize)
            .copied()
            .ok_or_else(|| WasmError::Type("unknown WebAssembly object".to_owned()))
    }
}

/// A module as compiled: its shape and the rewritten bytes.
pub(crate) struct ModuleData {
    pub id: u64,
    pub shape: rewrite::Shape,
    _charge: Charge,
}

/// One store and everything in it (see the module docs).
pub(crate) struct Group {
    pub id: u64,
    engine: Engine,
    store: RefCell<Store<Limiter>>,
    /// Modules compiled in this group's engine, by module id, with their
    /// charge for the engine's copy of the code.
    compiled: RefCell<HashMap<u64, (Module, Charge)>>,
    funcs: RefCell<Registry<Func>>,
    memories: RefCell<Registry<Memory>>,
    /// The bytes of each memory handle (every memory is made in
    /// [`shared_memory::new_memory`]).
    memory_bytes: RefCell<HashMap<u32, Arc<LinearBytes>>>,
    tables: RefCell<Registry<Table>>,
    globals: RefCell<Registry<Global>>,
    /// `externref` values: index `i` stands for the binding's value `i`.
    externs: RefCell<Vec<ExternRef>>,
    /// Imported JS functions: host id -> func handle.
    hosts: RefCell<Vec<u32>>,
    /// Whether an instance lives here.
    has_instance: Cell<bool>,
}

/// A memory created for the binding, with its bytes.
pub(crate) struct MemoryRef<'a> {
    pub store: std::cell::Ref<'a, Store<Limiter>>,
    pub memory: Memory,
    pub bytes: Arc<LinearBytes>,
}

/// One export of an instance.
pub(crate) enum ExportInfo {
    Func { handle: u32, ty: FuncType },
    Memory { handle: u32 },
    Table { handle: u32, element: RefType },
    Global { handle: u32, ty: GlobalType },
}

pub(crate) struct InstanceInfo {
    /// The imported JS functions, in import order: their func handles and types.
    pub hosts: Vec<(u32, FuncType)>,
    pub exports: Vec<(String, ExportInfo)>,
    /// The start function, to call before the instance is used.
    pub start: Option<u32>,
}

/// One import, resolved by the binding.
pub(crate) enum ImportArg {
    /// A JS function.
    Host,
    Func(u32),
    Memory(u32),
    Table(u32),
    Global(u32),
    /// A new immutable global with this value.
    Value(Val),
}

/// Where a call stands when it returns to JS.
pub(crate) enum Outcome {
    Done(Vec<Val>),
    /// wasm called an imported JS function: run it, then [`WasmCore::resume`]
    /// call `call` with its results (or [`WasmCore::abort`] it).
    Import {
        call: u64,
        func: u32,
        args: Vec<Val>,
    },
}

struct Suspended {
    group: Rc<Group>,
    trap: ResumableCallHostTrap,
    outputs: Vec<Val>,
    results: Vec<ValType>,
}

/// A context's wasm state.
pub(crate) struct WasmCore {
    limits: Limits,
    interrupt: Arc<Interrupt>,
    budget: Rc<Budget>,
    config: Config,
    /// Validates modules without compiling them.
    validator: Engine,
    next_id: Cell<u64>,
    modules: RefCell<HashMap<u64, Weak<ModuleData>>>,
    groups: RefCell<HashMap<u64, Weak<Group>>>,
    suspended: RefCell<HashMap<u64, Suspended>>,
}

fn config(mode: CompilationMode) -> Config {
    let mut c = Config::default();
    // Lazy translation (and, in the group engines, lazy validation) of a
    // function happens on its first call and is charged fuel by default; but
    // when that charge exceeds what is left, wasmi fails the call with a trap
    // instead of stopping it resumably. One function's translation is
    // bounded by its size, so it isn't metered: only executed code is.
    c.fuel_cost(CustomFuelCosts {
        bytes_copied_per_fuel: 64,
        fuel_per_bytes_translated: 0,
        fuel_per_bytes_validated: 0,
    });
    c.consume_fuel(true)
        .compilation_mode(mode)
        .ignore_custom_sections(true)
        .set_max_recursion_depth(MAX_RECURSION)
        .set_max_stack_height(MAX_STACK_CELLS)
        .set_max_cached_stacks(1);
    c
}

fn val_type_char(t: ValType) -> char {
    match t {
        ValType::I32 => 'i',
        ValType::I64 => 'I',
        ValType::F32 => 'f',
        ValType::F64 => 'd',
        ValType::V128 => 'v',
        ValType::FuncRef => 'r',
        ValType::ExternRef => 'e',
    }
}

/// A type list as the binding's one-letter codes (`"iIfdvre"`).
pub(crate) fn type_codes(types: &[ValType]) -> String {
    types.iter().map(|t| val_type_char(*t)).collect()
}

/// The message of a trap or another runtime failure.
fn trap_message(e: &wasmi::Error) -> String {
    match e.as_trap_code() {
        Some(code) => code.to_string(),
        None => e.to_string(),
    }
}

fn is_budget_error(e: &wasmi::Error) -> bool {
    matches!(
        e.kind(),
        ErrorKind::Memory(MemoryError::ResourceLimiterDeniedAllocation)
            | ErrorKind::Memory(MemoryError::OutOfBoundsGrowth)
            | ErrorKind::Memory(MemoryError::OutOfSystemMemory)
            | ErrorKind::Table(TableError::ResourceLimiterDeniedAllocation)
            | ErrorKind::Table(TableError::GrowOutOfBounds)
            | ErrorKind::Table(TableError::OutOfSystemMemory)
    )
}

impl WasmCore {
    pub(crate) fn new(limits: Limits, interrupt: Arc<Interrupt>) -> Self {
        let config = config(CompilationMode::Lazy);
        Self {
            validator: Engine::new(&self::config(CompilationMode::LazyTranslation)),
            limits,
            interrupt,
            budget: Rc::new(Budget::new(limits.memory)),
            config,
            next_id: Cell::new(1),
            modules: RefCell::new(HashMap::new()),
            groups: RefCell::new(HashMap::new()),
            suspended: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn budget(&self) -> &Budget {
        &self.budget
    }

    fn id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    /// Drop the context's suspended calls (it is being torn down).
    pub(crate) fn clear(&self) {
        let s = std::mem::take(&mut *self.suspended.borrow_mut());
        drop(s);
    }

    pub(crate) fn validate(&self, wasm: &[u8]) -> bool {
        Module::validate(&self.validator, wasm).is_ok() && rewrite::rewrite(wasm).is_ok()
    }

    /// Validate and read a module.
    pub(crate) fn compile(&self, wasm: &[u8]) -> WResult<Rc<ModuleData>> {
        Module::validate(&self.validator, wasm).map_err(|e| WasmError::Compile(e.to_string()))?;
        let shape = rewrite::rewrite(wasm).map_err(WasmError::Compile)?;
        let charge = Charge::new(&self.budget, shape.bytes.len()).ok_or_else(|| {
            WasmError::Range("WebAssembly: out of memory for the module's code".to_owned())
        })?;
        let data = Rc::new(ModuleData {
            id: self.id(),
            shape,
            _charge: charge,
        });
        self.modules
            .borrow_mut()
            .insert(data.id, Rc::downgrade(&data));
        self.prune();
        Ok(data)
    }

    pub(crate) fn module(&self, id: u64) -> WResult<Rc<ModuleData>> {
        self.modules
            .borrow()
            .get(&id)
            .and_then(Weak::upgrade)
            .ok_or_else(|| WasmError::Type("unknown WebAssembly.Module".to_owned()))
    }

    pub(crate) fn group(&self, id: u64) -> WResult<Rc<Group>> {
        self.groups
            .borrow()
            .get(&id)
            .and_then(Weak::upgrade)
            .ok_or_else(|| WasmError::Type("unknown WebAssembly object".to_owned()))
    }

    /// Forget dropped modules and groups.
    fn prune(&self) {
        self.modules
            .borrow_mut()
            .retain(|_, w| w.strong_count() > 0);
        self.groups.borrow_mut().retain(|_, w| w.strong_count() > 0);
    }

    pub(crate) fn new_group(&self) -> Rc<Group> {
        self.prune();
        let engine = Engine::new(&self.config);
        let mut store = Store::new(
            &engine,
            Limiter {
                budget: self.budget.clone(),
                held: 0,
                pending_memory: 0,
                pending_table: 0,
            },
        );
        store.limiter(|l| l as &mut dyn ResourceLimiter);
        let group = Rc::new(Group {
            id: self.id(),
            engine,
            store: RefCell::new(store),
            compiled: RefCell::new(HashMap::new()),
            funcs: RefCell::new(Registry::new()),
            memories: RefCell::new(Registry::new()),
            memory_bytes: RefCell::new(HashMap::new()),
            tables: RefCell::new(Registry::new()),
            globals: RefCell::new(Registry::new()),
            externs: RefCell::new(Vec::new()),
            hosts: RefCell::new(Vec::new()),
            has_instance: Cell::new(false),
        });
        self.groups
            .borrow_mut()
            .insert(group.id, Rc::downgrade(&group));
        group
    }

    /// Bytes the defined memories of `module` need at instantiation.
    pub(crate) fn instantiation_bytes(module: &ModuleData) -> usize {
        module
            .shape
            .memories
            .iter()
            .map(|(min, _)| *min as usize * 65536)
            .sum::<usize>()
            + module.shape.bytes.len()
    }

    /// A new memory in `group`.
    fn create_memory(&self, group: &Group, ty: MemoryType) -> WResult<Memory> {
        let count = &self.budget.memories;
        if count.fetch_add(1, Ordering::Relaxed) >= MAX_MEMORIES {
            count.fetch_sub(1, Ordering::Relaxed);
            return Err(WasmError::Range(format!(
                "WebAssembly.Memory: at most {MAX_MEMORIES} memories per context"
            )));
        }
        let guard = Box::new(MemoryCount(count.clone()));
        let max_bytes = ty.maximum().map_or(u64::MAX, |p| p.saturating_mul(65536));
        let min_bytes = ty.minimum().saturating_mul(65536);
        // The memory can never outgrow the budget, so neither need its bytes.
        let capacity = usize::try_from(max_bytes.min(self.limits.memory as u64).max(min_bytes))
            .map_err(|_| WasmError::Range("WebAssembly.Memory: too large".to_owned()))?;
        if min_bytes > self.budget.remaining() as u64 {
            return Err(WasmError::Range(
                "WebAssembly.Memory: out of memory (the context's WebAssembly memory limit)"
                    .to_owned(),
            ));
        }
        let mut store = group.store.borrow_mut();
        let (memory, bytes) =
            shared_memory::new_memory(&mut store, ty, capacity, guard).map_err(|e| {
                WasmError::Range(format!(
                    "WebAssembly.Memory: could not allocate: {}",
                    trap_message(&e)
                ))
            })?;
        drop(store);
        let h = group.memories.borrow_mut().handle(memory);
        group.memory_bytes.borrow_mut().insert(h, bytes);
        Ok(memory)
    }

    /// `new WebAssembly.Memory({ initial, maximum })` in `group`.
    pub(crate) fn memory_new(&self, group: &Group, min: u32, max: Option<u32>) -> WResult<u32> {
        if max.is_some_and(|m| m < min) || min > 65536 || max.is_some_and(|m| m > 65536) {
            return Err(WasmError::Range(
                "WebAssembly.Memory: invalid initial or maximum size".to_owned(),
            ));
        }
        let memory = self.create_memory(group, MemoryType::new(min, max))?;
        Ok(group.memories.borrow_mut().handle(memory))
    }

    /// Compile `module` in `group`'s engine (once).
    fn compiled(&self, group: &Group, module: &ModuleData) -> WResult<Module> {
        if let Some((m, _)) = group.compiled.borrow().get(&module.id) {
            return Ok(m.clone());
        }
        let charge = Charge::new(&self.budget, module.shape.bytes.len()).ok_or_else(|| {
            WasmError::Range("WebAssembly.Instance: out of memory for the module's code".to_owned())
        })?;
        let m = Module::new(&group.engine, &module.shape.bytes)
            .map_err(|e| WasmError::Compile(e.to_string()))?;
        group
            .compiled
            .borrow_mut()
            .insert(module.id, (m.clone(), charge));
        Ok(m)
    }

    /// The types of `module`'s own imports (not the internal memories), in
    /// declaration order, as compiled in `group`.
    pub(crate) fn import_types(
        &self,
        group: &Group,
        module: &ModuleData,
    ) -> WResult<Vec<ExternType>> {
        let m = self.compiled(group, module)?;
        let order = wasmi_order(module);
        let mut types: Vec<Option<ExternType>> = vec![None; order.len()];
        for (i, imp) in m.imports().enumerate() {
            if let Some(&decl) = order.get(i) {
                types[decl] = Some(imp.ty().clone());
            }
        }
        types
            .into_iter()
            .take(module.shape.imports.len())
            .map(|t| {
                t.ok_or_else(|| WasmError::Link("the module's imports don't match".to_owned()))
            })
            .collect()
    }

    /// Instantiate `module` in `group` with `imports` (one per module import,
    /// matching [`Self::import_types`]).
    pub(crate) fn instantiate(
        &self,
        group: &Group,
        module: &ModuleData,
        imports: Vec<ImportArg>,
    ) -> WResult<InstanceInfo> {
        let m = self.compiled(group, module)?;
        let types = self.import_types(group, module)?;
        if imports.len() != types.len() {
            return Err(WasmError::Type("wrong number of imports".to_owned()));
        }
        let mut externs = Vec::with_capacity(types.len() + module.shape.memories.len());
        let mut hosts = Vec::new();
        for (arg, ty) in imports.into_iter().zip(types) {
            let ext = match arg {
                ImportArg::Host => {
                    let Some(fty) = ty.func().cloned() else {
                        return Err(WasmError::Link("not a function import".to_owned()));
                    };
                    let (h, func) = Self::new_host_func(group, fty.clone());
                    hosts.push((h, fty));
                    Extern::Func(func)
                }
                ImportArg::Func(h) => Extern::Func(group.funcs.borrow().get(h)?),
                ImportArg::Memory(h) => Extern::Memory(group.memories.borrow().get(h)?),
                ImportArg::Table(h) => Extern::Table(group.tables.borrow().get(h)?),
                ImportArg::Global(h) => Extern::Global(group.globals.borrow().get(h)?),
                ImportArg::Value(v) => Extern::Global(Global::new(
                    &mut *group.store.borrow_mut(),
                    v,
                    Mutability::Const,
                )),
            };
            externs.push(ext);
        }
        for &(min, max) in &module.shape.memories {
            externs.push(Extern::Memory(
                self.create_memory(group, MemoryType::new(min, max))?,
            ));
        }
        // From declaration order to wasmi's.
        let mut decl: Vec<Option<Extern>> = externs.into_iter().map(Some).collect();
        let externs: Vec<Extern> = wasmi_order(module)
            .into_iter()
            .filter_map(|i| decl.get_mut(i).and_then(Option::take))
            .collect();
        let instance = {
            let mut store = group.store.borrow_mut();
            Instance::new(&mut *store, &m, &externs).map_err(|e| {
                if is_budget_error(&e) {
                    WasmError::Range(format!("WebAssembly.Instance: out of memory: {e}"))
                } else if e.as_trap_code().is_some() {
                    WasmError::Runtime(trap_message(&e))
                } else {
                    WasmError::Link(format!("WebAssembly.Instance: {e}"))
                }
            })?
        };
        group.has_instance.set(true);
        self.instance_info(group, instance, hosts)
    }

    fn instance_info(
        &self,
        group: &Group,
        instance: Instance,
        hosts: Vec<(u32, FuncType)>,
    ) -> WResult<InstanceInfo> {
        let store = group.store.borrow();
        let mut exports = Vec::new();
        let mut start = None;
        for e in instance.exports(&*store) {
            let name = e.name().to_owned();
            let info = match e.into_extern() {
                Extern::Func(f) => {
                    let handle = group.funcs.borrow_mut().handle(f);
                    if name == rewrite::START_EXPORT {
                        start = Some(handle);
                        continue;
                    }
                    ExportInfo::Func {
                        handle,
                        ty: f.ty(&*store),
                    }
                }
                Extern::Memory(m) => ExportInfo::Memory {
                    handle: group.memories.borrow_mut().handle(m),
                },
                Extern::Table(t) => ExportInfo::Table {
                    handle: group.tables.borrow_mut().handle(t),
                    element: t.ty(&*store).element(),
                },
                Extern::Global(g) => ExportInfo::Global {
                    handle: group.globals.borrow_mut().handle(g),
                    ty: g.ty(&*store),
                },
            };
            exports.push((name, info));
        }
        Ok(InstanceInfo {
            hosts,
            exports,
            start,
        })
    }

    /// A wasmi function standing for a JS function (see [`ImportCall`]).
    fn new_host_func(group: &Group, ty: FuncType) -> (u32, Func) {
        let host_id = group.hosts.borrow().len() as u32;
        let func = Func::new(&mut *group.store.borrow_mut(), ty, move |_, params, _| {
            Err(wasmi::Error::host(ImportCall {
                host: host_id,
                args: params.to_vec(),
            }))
        });
        let h = group.funcs.borrow_mut().handle(func);
        group.hosts.borrow_mut().push(h);
        (h, func)
    }

    /// A function of `group` that calls a JS function of type
    /// `params -> results`: how a function of another group (an exported
    /// function of another store) becomes a funcref here.
    pub(crate) fn host_func(
        &self,
        group: &Group,
        params: Vec<ValType>,
        results: Vec<ValType>,
    ) -> u32 {
        Self::new_host_func(group, FuncType::new(params, results)).0
    }

    pub(crate) fn func_type(&self, group: &Group, func: u32) -> WResult<FuncType> {
        let f = group.funcs.borrow().get(func)?;
        Ok(f.ty(&*group.store.borrow()))
    }

    /// Call function `func` of `group`.
    pub(crate) fn call(&self, group: &Rc<Group>, func: u32, args: &[Val]) -> WResult<Outcome> {
        let f = group.funcs.borrow().get(func)?;
        let r = {
            let mut store = group.store.borrow_mut();
            let ty = f.ty(&*store);
            let mut outputs: Vec<Val> = ty
                .results()
                .iter()
                .map(|t| Val::default_for_ty(*t))
                .collect();
            set_fuel(&mut store, self.limits.fuel_slice);
            let r = f.call_resumable(&mut *store, args, &mut outputs);
            (r, outputs)
        };
        self.drive(group, r.0, r.1)
    }

    /// Resume suspended call `call` with the imported function's results.
    pub(crate) fn resume(&self, call: u64, results: &[Val]) -> WResult<Outcome> {
        let s = self.take(call)?;
        let Suspended {
            group,
            trap,
            mut outputs,
            ..
        } = s;
        let r = {
            let mut store = group.store.borrow_mut();
            set_fuel(&mut store, self.limits.fuel_slice);
            trap.resume(&mut *store, results, &mut outputs)
        };
        self.drive(&group, r, outputs)
    }

    /// The result types the imported function of suspended call `call` must
    /// return.
    pub(crate) fn pending_results(&self, call: u64) -> WResult<Vec<ValType>> {
        self.suspended
            .borrow()
            .get(&call)
            .map(|s| s.results.clone())
            .ok_or_else(|| WasmError::Type("no such suspended WebAssembly call".to_owned()))
    }

    /// The group of suspended call `call`.
    pub(crate) fn pending_group(&self, call: u64) -> WResult<Rc<Group>> {
        self.suspended
            .borrow()
            .get(&call)
            .map(|s| s.group.clone())
            .ok_or_else(|| WasmError::Type("no such suspended WebAssembly call".to_owned()))
    }

    /// Drop suspended call `call` (its imported function threw).
    pub(crate) fn abort(&self, call: u64) {
        let s = self.suspended.borrow_mut().remove(&call);
        drop(s);
    }

    fn take(&self, call: u64) -> WResult<Suspended> {
        self.suspended
            .borrow_mut()
            .remove(&call)
            .ok_or_else(|| WasmError::Type("no such suspended WebAssembly call".to_owned()))
    }

    /// Run a call until it finishes, traps, calls an import or passes the
    /// deadline.
    fn drive(
        &self,
        group: &Rc<Group>,
        mut r: Result<ResumableCall, wasmi::Error>,
        mut outputs: Vec<Val>,
    ) -> WResult<Outcome> {
        loop {
            match r {
                Err(e) => return Err(WasmError::Runtime(trap_message(&e))),
                Ok(ResumableCall::Finished) => return Ok(Outcome::Done(outputs)),
                Ok(ResumableCall::OutOfFuel(c)) => {
                    if self.interrupt.should_interrupt() {
                        return Err(WasmError::Interrupted);
                    }
                    let mut store = group.store.borrow_mut();
                    set_fuel(&mut store, self.limits.fuel_slice.max(c.required_fuel()));
                    r = c.resume(&mut *store, &mut outputs);
                }
                Ok(ResumableCall::HostTrap(trap)) => {
                    let Some(ImportCall { host, args }) =
                        trap.host_error().downcast_ref::<ImportCall>()
                    else {
                        return Err(WasmError::Runtime(trap_message(trap.host_error())));
                    };
                    let (host, args) = (*host, args.clone());
                    let func = group
                        .hosts
                        .borrow()
                        .get(host as usize)
                        .copied()
                        .ok_or_else(|| WasmError::Runtime("unknown import".to_owned()))?;
                    if self.suspended.borrow().len() >= MAX_SUSPENDED {
                        return Err(WasmError::Range(format!(
                            "WebAssembly: calls nested more than {MAX_SUSPENDED} deep between JavaScript and WebAssembly"
                        )));
                    }
                    let results = trap
                        .host_func()
                        .ty(&*group.store.borrow())
                        .results()
                        .to_vec();
                    let call = self.id();
                    self.suspended.borrow_mut().insert(
                        call,
                        Suspended {
                            group: group.clone(),
                            trap,
                            outputs,
                            results,
                        },
                    );
                    return Ok(Outcome::Import { call, func, args });
                }
            }
        }
    }

    // --- memories, tables, globals ----------------------------------------------

    pub(crate) fn memory<'g>(&self, group: &'g Group, h: u32) -> WResult<MemoryRef<'g>> {
        let memory = group.memories.borrow().get(h)?;
        // Every memory is made by `create_memory`, which records its bytes.
        let bytes = group
            .memory_bytes
            .borrow()
            .get(&h)
            .cloned()
            .ok_or_else(|| WasmError::Type("unknown WebAssembly.Memory".to_owned()))?;
        Ok(MemoryRef {
            store: group.store.borrow(),
            memory,
            bytes,
        })
    }

    /// The size in bytes of memory `h`.
    pub(crate) fn memory_size(&self, group: &Group, h: u32) -> WResult<usize> {
        let memory = group.memories.borrow().get(h)?;
        Ok(memory.data_size(&*group.store.borrow()))
    }

    /// `memory.grow(delta)`: the old size in pages.
    pub(crate) fn memory_grow(&self, group: &Group, h: u32, delta: u32) -> WResult<u64> {
        let memory = group.memories.borrow().get(h)?;
        memory
            .grow(&mut *group.store.borrow_mut(), u64::from(delta))
            .map_err(|_| {
                WasmError::Range(
                    "WebAssembly.Memory.grow(): could not grow the memory (its maximum, or the \
                     context's WebAssembly memory limit)"
                        .to_owned(),
                )
            })
    }

    pub(crate) fn table_new(
        &self,
        group: &Group,
        element: RefType,
        min: u32,
        max: Option<u32>,
        init: Ref,
    ) -> WResult<u32> {
        if max.is_some_and(|m| m < min) || min > 10_000_000 {
            return Err(WasmError::Range(
                "WebAssembly.Table: invalid initial or maximum size".to_owned(),
            ));
        }
        let table = Table::new(
            &mut *group.store.borrow_mut(),
            TableType::new(element, min, max),
            init,
        )
        .map_err(|e| WasmError::Range(format!("WebAssembly.Table: {e}")))?;
        Ok(group.tables.borrow_mut().handle(table))
    }

    pub(crate) fn table_element(&self, group: &Group, h: u32) -> WResult<RefType> {
        let t = group.tables.borrow().get(h)?;
        Ok(t.ty(&*group.store.borrow()).element())
    }

    pub(crate) fn table_size(&self, group: &Group, h: u32) -> WResult<u64> {
        let t = group.tables.borrow().get(h)?;
        Ok(t.size(&*group.store.borrow()))
    }

    pub(crate) fn table_get(&self, group: &Group, h: u32, i: u32) -> WResult<Val> {
        let t = group.tables.borrow().get(h)?;
        let r = t.get(&*group.store.borrow(), u64::from(i)).ok_or_else(|| {
            WasmError::Range("WebAssembly.Table.get(): index out of bounds".to_owned())
        })?;
        Ok(Val::from(r))
    }

    pub(crate) fn table_set(&self, group: &Group, h: u32, i: u32, v: Ref) -> WResult<()> {
        let t = group.tables.borrow().get(h)?;
        t.set(&mut *group.store.borrow_mut(), u64::from(i), v)
            .map_err(|e| WasmError::Range(format!("WebAssembly.Table.set(): {e}")))
    }

    pub(crate) fn table_grow(&self, group: &Group, h: u32, delta: u32, init: Ref) -> WResult<u64> {
        let t = group.tables.borrow().get(h)?;
        t.grow(&mut *group.store.borrow_mut(), u64::from(delta), init)
            .map_err(|e| WasmError::Range(format!("WebAssembly.Table.grow(): {e}")))
    }

    pub(crate) fn global_new(&self, group: &Group, v: Val, mutable: bool) -> WResult<u32> {
        let m = if mutable {
            Mutability::Var
        } else {
            Mutability::Const
        };
        let g = Global::new(&mut *group.store.borrow_mut(), v, m);
        Ok(group.globals.borrow_mut().handle(g))
    }

    pub(crate) fn global_type(&self, group: &Group, h: u32) -> WResult<GlobalType> {
        let g = group.globals.borrow().get(h)?;
        Ok(g.ty(&*group.store.borrow()))
    }

    pub(crate) fn global_get(&self, group: &Group, h: u32) -> WResult<Val> {
        let g = group.globals.borrow().get(h)?;
        Ok(g.get(&*group.store.borrow()))
    }

    pub(crate) fn global_set(&self, group: &Group, h: u32, v: Val) -> WResult<()> {
        let g = group.globals.borrow().get(h)?;
        g.set(&mut *group.store.borrow_mut(), v)
            .map_err(|e| WasmError::Type(format!("WebAssembly.Global: {e}")))
    }

    // --- references --------------------------------------------------------------

    /// The handle JS gets for a function reference.
    pub(crate) fn func_handle(&self, group: &Group, f: Func) -> u32 {
        group.funcs.borrow_mut().handle(f)
    }

    pub(crate) fn func_ref(&self, group: &Group, h: Option<u32>) -> WResult<Nullable<Func>> {
        Ok(match h {
            None => Nullable::Null,
            Some(h) => Nullable::Val(group.funcs.borrow().get(h)?),
        })
    }

    /// The `externref` for the binding's value number `i` (numbered from 0,
    /// each new value next).
    pub(crate) fn extern_ref(&self, group: &Group, i: Option<u32>) -> WResult<Nullable<ExternRef>> {
        let Some(i) = i else {
            return Ok(Nullable::Null);
        };
        let mut externs = group.externs.borrow_mut();
        let i = i as usize;
        // The binding numbers values as it meets them and may number some it
        // never passes here, so fill the gap (bounded: it can't be far ahead).
        if i >= externs.len() + 65536 {
            return Err(WasmError::Type("unknown externref".to_owned()));
        }
        while externs.len() <= i {
            let n = externs.len() as u32;
            let r = ExternRef::new(&mut *group.store.borrow_mut(), n);
            externs.push(r);
        }
        externs
            .get(i)
            .copied()
            .map(Nullable::Val)
            .ok_or_else(|| WasmError::Type("unknown externref".to_owned()))
    }

    /// The binding's value number of an `externref`.
    pub(crate) fn extern_index(&self, group: &Group, r: &ExternRef) -> Option<u32> {
        r.data(&*group.store.borrow())
            .downcast_ref::<u32>()
            .copied()
    }
}

/// wasmi lists a module's imports by kind (functions, tables, memories,
/// globals), each kind in declaration order, rather than in declaration
/// order: entry `i` of the result is the declaration index of wasmi's import
/// `i` (the internal memories, `rewrite`, are the last declared).
fn wasmi_order(module: &ModuleData) -> Vec<usize> {
    let rank = |kind: &str| match kind {
        "function" => 0,
        "table" => 1,
        "memory" => 2,
        _ => 3,
    };
    let kinds: Vec<&str> = module
        .shape
        .imports
        .iter()
        .map(|i| i.kind)
        .chain(module.shape.memories.iter().map(|_| "memory"))
        .collect();
    let mut order: Vec<usize> = (0..kinds.len()).collect();
    order.sort_by_key(|&i| rank(kinds[i]));
    order
}

fn set_fuel(store: &mut Store<Limiter>, fuel: u64) {
    // Fuel metering is always on in these engines, so this can't fail.
    let _ = store.set_fuel(fuel);
}

/// `f32` from a JS number.
pub(crate) fn f32_val(n: f64) -> Val {
    Val::F32(F32::from_float(n as f32))
}

pub(crate) fn f64_val(n: f64) -> Val {
    Val::F64(F64::from_float(n))
}
