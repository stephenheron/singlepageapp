//! Linear memory that WebAssembly and JavaScript share. The crate's only
//! `unsafe` code.
//!
//! `WebAssembly.Memory.prototype.buffer` must be an `ArrayBuffer` over the
//! memory's own bytes: wasm-bindgen and emscripten glue keep typed-array views
//! of it and read and write them between calls. So the bytes are handed to
//! two owners that know nothing of each other, wasmi (as the backing of a
//! linear memory) and QuickJS (as the backing of `ArrayBuffer`s).
//!
//! The design makes that sound without depending on anything outside this
//! file doing the right thing at the right time:
//!
//! - **The bytes never move.** Each memory gets one anonymous mapping, made
//!   here, of its whole capacity (its declared maximum, or less). wasmi uses
//!   it through [`Memory::new_static`], which never reallocates: growing only
//!   moves the memory's length within the mapping, and growing past the
//!   capacity fails (`memory.grow` returns -1). So a pointer into it stays
//!   valid for as long as the mapping lives, whatever wasm does.
//! - **The bytes are freed last.** The mapping ([`LinearBytes`]) is
//!   reference counted. The store holds one reference for as long as it
//!   exists (in an `ExternRef` entity, which a store never frees and which
//!   moves with the store), and every [`View`] (the backing of one JS
//!   `ArrayBuffer`) holds one. The mapping is unmapped when the last of them
//!   goes, in whatever order the store, the instance and the JS runtime are
//!   torn down.
//! - **A view never reaches past the mapping.** [`View::new`] takes the
//!   memory's current pointer and length from wasmi and checks that the
//!   pointer is this mapping's base and the length fits its capacity.
//! - **No Rust reference to the bytes exists while JavaScript runs.** This
//!   module creates exactly one reference, the `&'static mut [u8]` that
//!   `Memory::new_static` takes, and wasmi turns it into a raw pointer at
//!   once. The [`MmapMut`] that owns the mapping is never dereferenced: it
//!   is kept only to unmap. wasmi only forms slices of the bytes while it executes or grows the
//!   memory, and no JavaScript runs then: imported JS functions don't run
//!   inside wasmi (they trap out of it and the call is resumed later, see
//!   `super`), and everything is on one thread (below). Views use the pointer
//!   wasmi reports, so wasmi's accesses and JS's share one provenance.
//! - **One thread.** The store's data type ([`super::Limiter`]) is `!Send`
//!   (checked at compile time below), so the store can't leave the thread the
//!   JS runtime is on, and [`View`] is `!Send` too. wasm and JS never touch the
//!   bytes concurrently.
//!
//! What this does not try to do: keep a view's length current. After the
//! memory grows, an old view still covers the old length (valid bytes, just
//! fewer of them); the JS binding detaches it then, as the JS API requires,
//! but that is behaviour, not safety.
//!
//! The bytes are mapped straight from the OS, not taken from the allocator,
//! so what is resident does not depend on the allocator underneath: the
//! mapping reserves address space, a page becomes resident when it is first
//! written (wasmi zero-fills a memory's current size, so that much always
//! is), and unmapping gives every page back at once. An allocator may
//! instead keep a freed block of this size and, asked for zeroed memory
//! again, write zeros over all of it; on macOS that made whole reservations
//! resident and kept them.
//!
//! This module also has the opaque [`Token`] the binding hands JS to keep a
//! Rust object alive exactly as long as a JS object refers to it.
#![allow(unsafe_code)]

use std::any::Any;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::Arc;

use memmap2::MmapMut;
use wasmi::{ExternRef, Memory, MemoryType, Store};

use super::Limiter;

/// The smallest mapping behind a memory (one wasm page): a mapping can't be
/// empty, and a memory may be.
const MIN_CAPACITY: usize = 65536;

// `Store<Limiter>` must not be `Send` (see the module docs). This fails to
// compile if `Limiter` ever becomes `Send`: with a `Send` impl the trait
// below has two applicable impls and `some_item` is ambiguous (the
// `static_assertions::assert_not_impl_any!` technique).
const _: fn() = || {
    trait AmbiguousIfSend<A> {
        fn some_item() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    #[allow(dead_code)]
    struct Invalid;
    impl<T: ?Sized + Send> AmbiguousIfSend<Invalid> for T {}
    let _ = <Limiter as AmbiguousIfSend<_>>::some_item;
};

/// One memory's bytes: an anonymous mapping of `capacity` bytes, unmapped
/// when the last reference goes. It gives no access to the bytes (the map is
/// never dereferenced), so it is `Send + Sync` as an `ExternRef` must be.
pub(crate) struct LinearBytes {
    /// Owns the mapping; dropped (unmapped) with `self`.
    _map: MmapMut,
    /// The mapping's address, to compare with (never dereferenced).
    base: usize,
    capacity: usize,
    /// Dropped with the mapping (the context's count of live memories).
    _guard: Box<dyn Send + Sync>,
}

/// The store's reference to a memory's bytes.
struct KeepAlive(#[allow(dead_code)] Arc<LinearBytes>);

/// Create a linear memory of type `ty` in `store` over a fresh mapping of
/// `capacity` bytes (at least one wasm page), which must hold its minimum
/// size. `guard` is dropped when the bytes are unmapped.
pub(crate) fn new_memory(
    store: &mut Store<Limiter>,
    ty: MemoryType,
    capacity: usize,
    guard: Box<dyn Send + Sync>,
) -> Result<(Memory, Arc<LinearBytes>), wasmi::Error> {
    let capacity = capacity.max(MIN_CAPACITY);
    let min_bytes = ty.minimum().saturating_mul(65536);
    if u64::try_from(capacity).map_or(true, |c| c < min_bytes) {
        return Err(wasmi::Error::new("memory capacity below its minimum size"));
    }
    let mut map = MmapMut::map_anon(capacity).map_err(|_| wasmi::Error::new("out of memory"))?;
    // The map's own pointer to the mapped bytes (not a reference into them),
    // so it is unaffected by `map` moving into the `Arc` below.
    let ptr = map.as_mut_ptr();
    let bytes = Arc::new(LinearBytes {
        _map: map,
        base: ptr.addr(),
        capacity,
        _guard: guard,
    });
    // The store's reference, held for as long as the store exists. A store
    // never frees an `ExternRef`, and it moves with the store.
    let _ = ExternRef::new(&mut *store, KeepAlive(bytes.clone()));
    // SAFETY: `ptr` points to `capacity` initialized bytes (an anonymous
    // mapping is zero-filled), readable and writable, that nothing else
    // refers to: the mapping was made just above, the `MmapMut` that owns it
    // is never dereferenced, and this is the only reference to its bytes ever
    // created. It is valid for as long as wasmi can use it, which is as long
    // as `store` lives: the `KeepAlive` above keeps the mapping until the
    // store is dropped. (`'static` is what wasmi's signature asks for; wasmi
    // keeps only a raw pointer derived from it and never frees a static
    // buffer.)
    let slice: &'static mut [u8] = unsafe { std::slice::from_raw_parts_mut(ptr, capacity) };
    let memory = Memory::new_static(&mut *store, ty, slice)?;
    Ok((memory, bytes))
}

/// The backing of one JS `ArrayBuffer`: the first `len` bytes of a memory,
/// keeping them alive.
pub(crate) struct View {
    ptr: NonNull<u8>,
    len: usize,
    _bytes: Arc<LinearBytes>,
}

impl View {
    /// A view of `memory`'s current bytes, which must be `bytes` (the memory
    /// `new_memory` created with them). `None` if they are not.
    ///
    /// # Panics
    ///
    /// If `memory` is not from `store` (wasmi's own check).
    pub(crate) fn new(
        store: &Store<Limiter>,
        memory: &Memory,
        bytes: &Arc<LinearBytes>,
    ) -> Option<View> {
        let ptr = NonNull::new(memory.data_ptr(store))?;
        let len = memory.data_size(store);
        (ptr.as_ptr().addr() == bytes.base && len <= bytes.capacity).then(|| View {
            ptr,
            len,
            _bytes: bytes.clone(),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

// SAFETY: `ptr` is the base of the mapping `_bytes` owns (checked in
// `View::new`) and `len` is at most its capacity, so `ptr` is valid for reads
// and writes of `len` initialized bytes for as long as `_bytes` lives, which
// is as long as `self` (moving `self` doesn't move the mapping). The
// mapping never moves (wasmi can't reallocate a static buffer). Writes from
// JS can't race with wasm: one thread (module docs). The pointer carries
// wasmi's provenance, so wasmi's later slices and JS's writes don't
// invalidate each other.
unsafe impl rquickjs::ArrayBufferSource for View {
    fn as_ptr(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    fn len(&self) -> usize {
        self.len
    }
}

/// The backing of an empty `ArrayBuffer` that keeps `keep` alive: the JS
/// binding gives one to each JS object that stands for a Rust one (a module,
/// an instance's store), and the Rust object is dropped when the engine frees
/// the buffer, synchronously, in the same collection that frees the JS object.
pub(crate) struct Token {
    _keep: Rc<dyn Any>,
    /// A real allocation for the empty buffer's pointer to point at.
    byte: Box<u8>,
}

impl Token {
    pub(crate) fn new(keep: Rc<dyn Any>) -> Self {
        Self {
            _keep: keep,
            byte: Box::new(0),
        }
    }
}

// SAFETY: the buffer is empty (`len` is 0), so the pointer is never read or
// written through; it points at a live one-byte allocation owned by `self`,
// valid until `self` is dropped.
unsafe impl rquickjs::ArrayBufferSource for Token {
    fn as_ptr(&self) -> *mut u8 {
        std::ptr::from_ref::<u8>(&*self.byte).cast_mut()
    }

    fn len(&self) -> usize {
        0
    }
}
