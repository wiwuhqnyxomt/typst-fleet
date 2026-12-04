//! Host-call channel over the shared memory.
//!
//! One protocol, three parties:
//! - **Engine worker** (wasm thread running a compile): serializes a host
//!   query (font file, project file, date) into a slot, publishes it, and
//!   *blocks the whole thread* on the slot's state futex — the typst.app
//!   blocking-host-call model.
//! - **Main thread** (JS binder): sees the query via `globalThis.postMessage`
//!   (which is postMessage-to-main from inside a dedicated worker), resolves
//!   it with real work (fetch, clock), and hands the answer to the acceptor.
//! - **Acceptor worker** (JS only): writes the answer into the shared slot,
//!   flips the state, and wakes the blocked thread with `Atomics.notify`.
//!   The core also exports `accept`/`acceptError` — the canonical in-wasm
//!   wake path typst.app uses — for acceptors that hold a wasm instance.
//!
//! An answer larger than a slot — any project file past 4 MiB, a photo
//! say — travels in slot-sized chunks ([`STATE_CHUNK`]): the acceptor
//! writes one, the engine copies it out and hands the slot back, and so
//! on until the last. Slots stay small and no file size is out of reach.
//!
//! The slot array lives in a runtime allocation inside the shared heap (a
//! static would bloat the data section by tens of MiB; typst.app's cores
//! import an initial memory of only ~10 MiB and grow on demand). The JS
//! binder learns the layout via [`channel_layout`] right after `initSync`,
//! before any worker spawns, so allocation is effectively single-threaded;
//! a futex spinlock guards the paranoid case anyway.

use core::arch::wasm32;
use core::sync::atomic::{AtomicU32, Ordering};
use std::alloc::{alloc_zeroed, handle_alloc_error, Layout};
use wasm_bindgen::prelude::*;

/// Slots never grow: a compile serializes one query at a time per state,
/// and states map onto slots round-robin. Raise with the JS binder's
/// expectations in sync (the layout travels over [`channel_layout`]).
pub const SLOT_COUNT: usize = 4;
pub const REQ_CAP: usize = 4096;
/// One answer chunk. It bounds how an answer travels, not how large one
/// may be: larger answers arrive in chunks of this size.
pub const ANS_CAP: usize = 4 * 1024 * 1024;

pub const STATE_EMPTY: u32 = 0;
pub const STATE_QUERY: u32 = 1;
pub const STATE_ANSWERED: u32 = 2;
pub const STATE_ERROR: u32 = 3;
/// A partial answer is in the slot and more of it follows. The engine
/// copies the chunk out, hands the slot back as [`STATE_QUERY`] and parks
/// again; the acceptor waits for exactly that before overwriting the slot.
pub const STATE_CHUNK: u32 = 4;

/// Field offsets in bytes, mirrored by the JS binder (validated via
/// [`channel_layout`] at boot).
#[repr(C, align(64))]
pub struct Slot {
    pub state: AtomicU32,
    pub req_len: AtomicU32,
    pub ans_len: AtomicU32,
    pub pad: [u32; 5],
    pub req: [u8; REQ_CAP],
    pub ans: [u8; ANS_CAP],
}

static SLOTS_PTR: AtomicU32 = AtomicU32::new(0);
static ALLOC_LOCK: AtomicU32 = AtomicU32::new(0);

/// Base of the slot allocation: one leading cell holds the shared slot
/// lease (seen by every instance over the shared memory), followed by the
/// slot array. Allocating once on first use.
fn alloc_base() -> *mut u8 {
    let cached = SLOTS_PTR.load(Ordering::Acquire);
    if cached != 0 {
        return cached as *mut u8;
    }

    while ALLOC_LOCK
        .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        unsafe {
            wait32(&ALLOC_LOCK, 1);
        }
    }

    if SLOTS_PTR.load(Ordering::Acquire) == 0 {
        let layout = Layout::from_size_align(
            SLOT_COUNT * size_of::<Slot>() + size_of::<u32>(),
            align_of::<Slot>(),
        )
        .expect("slot array layout overflows");
        // SAFETY: allocation happens once; on failure we abort via the
        // allocator's handle_alloc_error.
        let base = unsafe { alloc_zeroed(layout) };
        if base.is_null() {
            handle_alloc_error(layout);
        }
        SLOTS_PTR.store(base as u32, Ordering::Release);
    }

    ALLOC_LOCK.store(0, Ordering::Release);
    unsafe {
        notify32(&ALLOC_LOCK);
    }
    SLOTS_PTR.load(Ordering::Acquire) as *mut u8
}

/// The shared lease cell: `query_slot` hands concurrent queriers distinct
/// slots through a `fetch_add` on this, which is what keeps one waiter
/// per slot once layout runs on several threads.
fn lease_cell() -> &'static AtomicU32 {
    // SAFETY: the leading cell of the allocation, initialized to zero.
    unsafe { &*(alloc_base() as *const AtomicU32) }
}

/// Base pointer of the slot array proper (after the lease cell).
fn slots_base() -> *mut Slot {
    // SAFETY: the slot array follows the lease cell in the allocation.
    unsafe { alloc_base().add(size_of::<u32>()) as *mut Slot }
}

fn slot_at(index: usize) -> &'static Slot {
    debug_assert!(index < SLOT_COUNT);
    // SAFETY: base points to `SLOT_COUNT` initialized slots.
    unsafe { &*slots_base().add(index) }
}

/// Mutable view of one slot, for the publishing side of [`host_query`].
fn slot_at_mut(index: usize) -> &'static mut Slot {
    debug_assert!(index < SLOT_COUNT);
    // SAFETY: base points to `SLOT_COUNT` initialized slots; within one
    // host_query the same slot is not accessed concurrently.
    unsafe { &mut *slots_base().add(index) }
}

/// The query submitter: `globalThis.postMessage` resolves to the
/// dedicated worker's port inside engine workers (the message reaches the
/// main-thread binder) and is a plain sink elsewhere.
#[wasm_bindgen(js_namespace = globalThis)]
extern "C" {
    #[wasm_bindgen(js_name = postMessage)]
    fn global_post_message(message: JsValue);
}

/// The host clock in milliseconds. A plain JS call, deliberately not a
/// [`host_query`]: nothing that measures work may park the thread it is
/// measuring (the old `now` host query cost two blocking round trips per
/// compile).
#[wasm_bindgen(js_namespace = Date)]
extern "C" {
    #[wasm_bindgen(js_name = now)]
    fn date_now() -> f64;
}

/// The one clock every module reads: milliseconds on the host clock.
pub fn now_ms() -> u64 {
    date_now() as u64
}

/// Runs one blocking host query on the calling thread: publish, notify
/// the binder, park on the futex until the acceptor answers.
///
/// The answer is copied out so the slot can be reused immediately; one
/// larger than the slot arrives in parts ([`STATE_CHUNK`]).
pub fn host_query(request: &str) -> Result<Vec<u8>, String> {
    let index = query_slot();

    // Concurrent compiles share the slot array; with the rayon pool live,
    // helper threads also query concurrently, so a slot may legitimately
    // be mid-flight. Park on the in-flight state instead of spinning:
    // `wait32` sleeps while the value equals its argument, so this thread
    // sleeps until the query resolves, then re-checks for empty.
    {
        let slot_ref = slot_at(index);
        while slot_ref.state.load(Ordering::Acquire) != STATE_EMPTY {
            if slot_ref.state.load(Ordering::Acquire) == STATE_QUERY {
                unsafe {
                    wait32(&slot_ref.state, STATE_QUERY);
                }
            } else {
                unsafe {
                    wait32(&slot_ref.state, STATE_ANSWERED);
                    wait32(&slot_ref.state, STATE_ERROR);
                }
            }
        }
    }

    let slot_ref = slot_at_mut(index);
    let bytes = request.as_bytes();
    assert!(
        bytes.len() <= REQ_CAP,
        "host query exceeds the request capacity"
    );
    slot_ref.req[..bytes.len()].copy_from_slice(bytes);
    slot_ref.req_len.store(bytes.len() as u32, Ordering::Release);
    slot_ref.state.store(STATE_QUERY, Ordering::Release);

    global_post_message(
        JsValue::from_str(
            &serde_json::json!({ "type": "hostQuery", "slot": index }).to_string(),
        ),
    );

    let mut answer = Vec::new();
    loop {
        match slot_ref.state.load(Ordering::Acquire) {
            STATE_QUERY => {
                // The acceptor wakes with count `u32::MAX`; a timeout
                // would mean a lost binder, so park forever.
                unsafe {
                    wait32(&slot_ref.state, STATE_QUERY);
                }
            }
            STATE_CHUNK => {
                // Part of a larger answer: keep it, and hand the slot
                // back for the next part.
                let len = slot_ref.ans_len.load(Ordering::Acquire) as usize;
                answer.extend_from_slice(&slot_ref.ans[..len]);
                slot_ref.state.store(STATE_QUERY, Ordering::Release);
                unsafe {
                    notify32(&slot_ref.state);
                }
            }
            STATE_ANSWERED => {
                let len = slot_ref.ans_len.load(Ordering::Acquire) as usize;
                answer.extend_from_slice(&slot_ref.ans[..len]);
                slot_ref.state.store(STATE_EMPTY, Ordering::Release);
                return Ok(answer);
            }
            STATE_ERROR => {
                let len = slot_ref.ans_len.load(Ordering::Acquire) as usize;
                let message = String::from_utf8_lossy(&slot_ref.ans[..len]).into_owned();
                slot_ref.state.store(STATE_EMPTY, Ordering::Release);
                return Err(message);
            }
            _ => unreachable!("slot state corrupted"),
        }
    }
}

/// Per-thread slot index: queries always originate from the thread that
/// currently runs a compile, so a round-robin counter is enough — compiles
/// on one state never overlap.
fn query_slot() -> usize {
    // The lease lives in the shared allocation (see `lease_cell`), so
    // concurrent queriers across every instance — engine thread and rayon
    // helpers alike — draw consecutive slots and never share one.
    lease_cell().fetch_add(1, Ordering::Relaxed) as usize % SLOT_COUNT
}

/// Parks the calling thread while `cell` still holds `expected`
/// (`memory_atomic_wait32` returns immediately when the value changed).
///
/// # Safety
/// `cell` must point into live, atomics-enabled shared memory.
pub(crate) unsafe fn wait32(cell: &AtomicU32, expected: u32) {
    unsafe {
        wasm32::memory_atomic_wait32(
            cell.as_ptr() as *mut i32,
            expected as i32,
            -1,
        );
    }
}

/// Like [`wait32`], but gives up after `millis` (the caller re-checks
/// its state word anyway — the timeout only bounds the park). Used by
/// the render pool, where a lost wake must not wedge a worker forever.
///
/// # Safety
/// `cell` must point into live, atomics-enabled shared memory.
pub(crate) unsafe fn wait32_timeout(cell: &AtomicU32, expected: u32, millis: i64) {
    unsafe {
        wasm32::memory_atomic_wait32(
            cell.as_ptr() as *mut i32,
            expected as i32,
            millis.saturating_mul(1_000_000),
        );
    }
}

/// Wakes every thread parked on `cell`.
///
/// # Safety
/// `cell` must point into live, atomics-enabled shared memory.
pub(crate) unsafe fn notify32(cell: &AtomicU32) -> u32 {
    unsafe { wasm32::memory_atomic_notify(cell.as_ptr() as *mut i32, u32::MAX) }
}

/// Canonical in-wasm wake path (typst.app's acceptor calls these on its
/// own instance after writing the answer; the POC's JS acceptor uses
/// `Atomics.notify` directly, which is the same futex operation).
///
/// # Safety
/// `slot` must be below [`SLOT_COUNT`]; exports are raw ABI.
#[wasm_bindgen]
pub unsafe fn accept(slot: u32) -> u32 {
    unsafe { wake(slot, STATE_ANSWERED) }
}

/// See [`accept`].
///
/// # Safety
/// `slot` must be below [`SLOT_COUNT`]; exports are raw ABI.
#[wasm_bindgen(js_name = acceptError)]
pub unsafe fn accept_error(slot: u32) -> u32 {
    unsafe { wake(slot, STATE_ERROR) }
}

/// See [`accept`]: the slot holds part of a larger answer and more of it
/// follows ([`STATE_CHUNK`]). The acceptor waits for the slot to return
/// to [`STATE_QUERY`] before writing the next part.
///
/// # Safety
/// `slot` must be below [`SLOT_COUNT`]; exports are raw ABI.
#[wasm_bindgen(js_name = acceptChunk)]
pub unsafe fn accept_chunk(slot: u32) -> u32 {
    unsafe { wake(slot, STATE_CHUNK) }
}

/// # Safety
/// `slot` must be below [`SLOT_COUNT`].
unsafe fn wake(slot: u32, state: u32) -> u32 {
    let slot_ref = slot_at(slot as usize);
    slot_ref.state.store(state, Ordering::Release);
    unsafe { notify32(&slot_ref.state) }
}

/// Memory layout of the slot array, consumed by the JS binder and the
/// acceptor so both sides index the shared bytes identically. Calling
/// this forces the single runtime allocation of the slots.
#[wasm_bindgen]
pub fn channel_layout() -> String {
    let base = slots_base() as usize;
    serde_json::json!({
        "base": base,
        "slotSize": size_of::<Slot>(),
        "slots": SLOT_COUNT,
        "stateOff": core::mem::offset_of!(Slot, state),
        "reqLenOff": core::mem::offset_of!(Slot, req_len),
        "ansLenOff": core::mem::offset_of!(Slot, ans_len),
        "reqOff": core::mem::offset_of!(Slot, req),
        "ansOff": core::mem::offset_of!(Slot, ans),
        "reqCap": REQ_CAP,
        "ansCap": ANS_CAP,
    })
    .to_string()
}

/// Adopts the slot arena another instance of this module allocated (same
/// shared memory, same layout). Rayon helper instances are created by
/// wasm-bindgen-rayon over the engine worker's shared memory: without
/// adoption each helper would allocate its own arena, publish queries
/// the binder never sees, and park forever. The host passes the base it
/// received via [`channel_layout`].
#[wasm_bindgen]
pub fn channel_adopt(base: u32) {
    SLOTS_PTR.store(base, Ordering::Release);
}
