//! Parallel multi-page PNG export over a borrowed render pool.
//!
//! typst-render is scalar, and pages export strictly sequentially today:
//! the fleet backend walks pages one `export-png` op at a time on the
//! state's bound engine worker, so an N-page export pays the raster cost
//! N times in a row (measured on the clone editor: a 3-page 600-ppi
//! export costs ~2x its slowest single page; the gap grows with page
//! count because raster cost dominates).
//!
//! This module adds a work-sharing batch: the JS runtime borrows idle
//! engine workers — each an independent wasm instance over the SAME
//! shared memory, so state slots and the cached layout are fleet-wide —
//! parks them in [`render_pool_worker`], and dispatches one
//! [`render_pages_batch`] op to the bound worker. The batch fetches the
//! cached layout under a brief lock (it is an `Arc<PagedDocument>`),
//! publishes per-page jobs into the shared heap, and every pool thread
//! plus the dispatch thread itself claims pages off an atomic counter.
//! Results return as raw per-page PNG bytes in request order, so the
//! JS-side zip assembly and its byte layout are untouched.
//!
//! Safety model:
//! - Rendering reads the immutable cached layout and allocates fresh
//!   buffers; renders never host-query (fonts are pre-loaded), and no
//!   compile can overlap (the batch is ONE queued op on the state's
//!   bound worker, so later edits/compiles queue behind it).
//! - The allocator is the shared-memory std build (+atomics), already
//!   exercised by concurrent compiles on engine workers.
//! - Wave scheduling caps the sum of in-flight raster bytes
//!   ([`RENDER_BUDGET`]) using each page's exact raster dimensions, so
//!   huge pages (a 2280-ppi A4 raster alone is ~2 GiB) render in
//!   sequential waves instead of aborting the 4 GiB heap — page size,
//!   not thread count, bounds parallelism exactly where memory does.
//! - A watchdog bounds every wave: a pool thread lost to a trap (OOM,
//!   bug) fails the batch with a clean error instead of hanging the
//!   export; the abandoned job arena is deliberately leaked so a
//!   straggler cannot write into freed memory.
//! - With zero borrowed workers the batch still completes — the
//!   dispatch thread renders every page itself, identically.

use core::sync::atomic::{AtomicU32, Ordering};
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::sync::atomic::{AtomicUsize, Ordering as Relaxed};
use std::sync::Arc;
use crate::compat::PagedDocument;
use wasm_bindgen::prelude::*;

use crate::channel::{notify32, now_ms, wait32_timeout};
use crate::world;
use crate::STATES;

/// Sum of in-flight raster bytes a single wave may hold. The heap caps
/// at 4 GiB and a 2280-ppi A4 raster alone is ~2 GiB, so this budget
/// naturally serializes print-resolution exports while giving 600-ppi
/// batches ~13 concurrent A4 pages.
const RENDER_BUDGET: u64 = 1_200_000_000;
/// Watchdog per wave: a lost pool thread (trap) fails the batch instead
/// of hanging the export.
const WAVE_WATCHDOG_MS: i64 = 45_000;
/// Park poll interval: the notify path is primary; this only serves the
/// release handshake if a wake was ever lost.
const PARK_POLL_MS: i64 = 500;

/// Pool state word: 0 = idle (workers park), >0 = batch generation in
/// flight. Every wave bumps it at start and resets it to 0 at end.
static POOL_EPOCH: AtomicU32 = AtomicU32::new(0);
/// Set when the pool is released: parked workers return to their JS
/// message loop instead of re-parking.
static POOL_RELEASE: AtomicU32 = AtomicU32::new(0);
/// Set when a wave watchdog fired: stragglers must not claim jobs from
/// the NEXT batch (their stale epoch wake would double-render).
static POOL_ABANDONED: AtomicU32 = AtomicU32::new(0);
/// Batch description, published (Release) before the epoch bump and
/// read (Acquire) by pool threads after waking.
static POOL_DOC_PTR: AtomicU32 = AtomicU32::new(0);
static POOL_JOBS_PTR: AtomicU32 = AtomicU32::new(0);
static POOL_PPI_BITS: AtomicU32 = AtomicU32::new(0);
static POOL_WAVE_START: AtomicU32 = AtomicU32::new(0);
static POOL_TOTAL: AtomicU32 = AtomicU32::new(0);
static POOL_NEXT: AtomicU32 = AtomicU32::new(0);
static POOL_DONE: AtomicU32 = AtomicU32::new(0);
/// Diagnostics: who rendered what (surfaced in the batch result header).
static POOL_WORKER_RENDERS: AtomicUsize = AtomicUsize::new(0);
static POOL_DISPATCH_RENDERS: AtomicUsize = AtomicUsize::new(0);
static POOL_WAVES: AtomicUsize = AtomicUsize::new(0);
/// Serializes whole batches (two states could otherwise dispatch
/// concurrent batches whose statics collide).
static POOL_LOCK: AtomicU32 = AtomicU32::new(0);

/// One render job in the shared-heap arena. Workers write only their
/// own slot; the batch reads after every wave's completion counter
/// proves all writes happened (Release/Acquire on `done`/`POOL_DONE`).
#[repr(C, align(64))]
struct Job {
    /// 1-based page number (0 = first page), exactly as the per-page
    /// `export-png` op takes it.
    page: u32,
    /// 0 = pending, 1 = ok, 2 = error.
    done: AtomicU32,
    out_ptr: AtomicU32,
    out_len: AtomicU32,
    err_len: AtomicU32,
    err: [u8; 192],
}

/// The entry a borrowed worker runs: parks until a batch publishes a
/// wave, claims pages off the counter, renders them, and hands the PNG
/// bytes back through its job slot. Returns — back to the worker's JS
/// message loop — once a batch releases the pool.
#[wasm_bindgen]
pub fn render_pool_worker() {
    // Fresh entry (first borrow, or re-entry after a release): a stale
    // release flag from the previous batch must not exit this loop.
    POOL_RELEASE.swap(0, Ordering::AcqRel);
    loop {
        if POOL_RELEASE.load(Ordering::Acquire) == 1
            && POOL_EPOCH.load(Ordering::Acquire) == 0
        {
            return;
        }
        let epoch = POOL_EPOCH.load(Ordering::Acquire);
        if epoch == 0 {
            // Parked pool threads cost nothing.
            unsafe { wait32_timeout(&POOL_EPOCH, 0, PARK_POLL_MS) };
            continue;
        }
        if POOL_ABANDONED.load(Ordering::Acquire) == 1 {
            // A timed-out batch owns the arena; claim nothing. Park
            // until the next batch resets the flag.
            unsafe { wait32_timeout(&POOL_EPOCH, epoch, PARK_POLL_MS) };
            continue;
        }
        let job = POOL_NEXT.fetch_add(1, Relaxed::Relaxed);
        if job >= POOL_TOTAL.load(Ordering::Acquire) {
            // Wave fully claimed; wait for the wave to end (epoch -> 0).
            unsafe { wait32_timeout(&POOL_EPOCH, epoch, PARK_POLL_MS) };
            continue;
        }
        let index = POOL_WAVE_START.load(Ordering::Acquire) + job;
        pool_render_one(index as usize, true);
        if POOL_DONE.fetch_add(1, Ordering::AcqRel) + 1
            == POOL_TOTAL.load(Ordering::Acquire)
        {
            unsafe { notify32(&POOL_DONE) };
        }
    }
}

/// Renders one job slot: the exact `export-png` path (same lookup, same
/// size guard, same raster + encode), against the batch's shared layout.
fn pool_render_one(index: usize, by_worker: bool) {
    if by_worker {
        POOL_WORKER_RENDERS.fetch_add(1, Relaxed::Relaxed);
    } else {
        POOL_DISPATCH_RENDERS.fetch_add(1, Relaxed::Relaxed);
    }
    let doc_ptr = POOL_DOC_PTR.load(Ordering::Acquire) as *const PagedDocument;
    let jobs = POOL_JOBS_PTR.load(Ordering::Acquire) as *mut Job;
    let ppi = f32::from_bits(POOL_PPI_BITS.load(Ordering::Acquire));
    // SAFETY: the batch keeps its `Arc` alive for the whole batch and
    // leaks the arena on the abandonment path, so `doc_ptr` and `jobs`
    // stay live; slot `index` is owned exclusively by the claiming
    // thread (the atomic counter handed it out once).
    let (doc, job) = unsafe { (&*doc_ptr, &mut *jobs.add(index)) };
    match world::export_png_page(doc, job.page, ppi) {
        Ok(bytes) => {
            let boxed = bytes.into_boxed_slice();
            let len = boxed.len();
            job.out_len.store(len as u32, Ordering::Release);
            job.out_ptr
                .store(Box::into_raw(boxed) as *mut u8 as u32, Ordering::Release);
            job.done.store(1, Ordering::Release);
        }
        Err(message) => {
            let bytes = message.as_bytes();
            let n = bytes.len().min(job.err.len());
            job.err[..n].copy_from_slice(&bytes[..n]);
            job.err_len.store(n as u32, Ordering::Release);
            job.done.store(2, Ordering::Release);
        }
    }
}

/// Exports every requested page as PNG bytes in ONE call, rendering
/// pages in parallel on the borrowed render pool.
///
/// `pages` holds the same 1-based page numbers the per-page `export-png`
/// op takes (0 = first page). Returns a flat buffer: `u32` count, then
/// count x {page u32, offset u32, len u32} (offsets into the payload
/// that follows, in request order). Any failing page fails the whole
/// call with that page's exact error — matching the sequential
/// per-page loop's fail-fast semantics.
#[wasm_bindgen(js_name = renderPagesBatch)]
pub fn render_pages_batch(state: u32, pages: &[u32], ppi: f32) -> Result<Vec<u8>, JsError> {
    let total = pages.len();
    if total == 0 {
        return Err(JsError::new("export-png-batch: no pages requested"));
    }
    let _guard = PoolGuard::acquire();

    // Brief lock: fetch the immutable layout, then render lock-free.
    // This is the same `Arc<PagedDocument>` the per-page path uses.
    let doc: Arc<PagedDocument> = {
        let states = STATES
            .lock()
            .map_err(|_| JsError::new("states mutex poisoned"))?;
        let st = states
            .get(state as usize)
            .and_then(|slot| slot.as_ref())
            .ok_or_else(|| JsError::new("unknown fleet state"))?;
        st.cached_layout().map_err(|e| JsError::new(&e.to_string()))?
    };

    // Job arena in the shared heap; pool threads load the pointer.
    let arena = Layout::array::<Job>(total)
        .map_err(|_| JsError::new("render pool: job arena layout"))?;
    let jobs = unsafe { alloc_zeroed(arena) as *mut Job };
    if jobs.is_null() {
        return Err(JsError::new("render pool: job arena allocation failed"));
    }
    for (index, &page) in pages.iter().enumerate() {
        unsafe {
            (*jobs.add(index)).page = page;
        }
    }

    // Publish the batch description, then wake the pool per wave.
    POOL_DOC_PTR.store(Arc::as_ptr(&doc) as u32, Ordering::Release);
    POOL_JOBS_PTR.store(jobs as u32, Ordering::Release);
    POOL_PPI_BITS.store(ppi.to_bits(), Ordering::Release);
    POOL_ABANDONED.store(0, Ordering::Release);
    POOL_WORKER_RENDERS.store(0, Relaxed::Relaxed);
    POOL_DISPATCH_RENDERS.store(0, Relaxed::Relaxed);
    POOL_WAVES.store(0, Relaxed::Relaxed);

    // Wave partitioning: greedy run over the request order, summing the
    // exact raster footprints until the budget is full. A page whose
    // raster alone exceeds the budget renders in its own wave — i.e.
    // sequential, exactly like today, instead of aborting the heap.
    let pixel_per_pt = (ppi / 72.0) as f32;
    let mut wave_start = 0usize;
    while wave_start < total {
        let mut wave_end = wave_start + 1;
        let mut sum = world::png_raster_bytes(&doc, pages[wave_start], pixel_per_pt);
        while wave_end < total {
            let bytes = world::png_raster_bytes(&doc, pages[wave_end], pixel_per_pt);
            if sum + bytes > RENDER_BUDGET {
                break;
            }
            sum += bytes;
            wave_end += 1;
        }
        run_wave(wave_start, wave_end)?;
        POOL_WAVES.fetch_add(1, Relaxed::Relaxed);
        wave_start = wave_end;
    }

    // Take every result box first, so the error path frees them all.
    let mut taken: Vec<Option<Vec<u8>>> = Vec::with_capacity(total);
    let mut first_error: Option<String> = None;
    for index in 0..total {
        let job = unsafe { &mut *jobs.add(index) };
        match job.done.load(Ordering::Acquire) {
            1 => {
                let ptr = job.out_ptr.load(Ordering::Acquire) as *mut u8;
                let len = job.out_len.load(Ordering::Acquire) as usize;
                taken.push(Some(unsafe { Vec::from_raw_parts(ptr, len, len) }));
            }
            2 => {
                let n = (job.err_len.load(Ordering::Acquire) as usize)
                    .min(job.err.len());
                let message =
                    String::from_utf8_lossy(&job.err[..n]).into_owned();
                taken.push(None);
                if first_error.is_none() {
                    first_error = Some(message);
                }
            }
            _ => {
                taken.push(None);
                first_error
                    .get_or_insert_with(|| "render pool: page did not complete".into());
            }
        }
    }

    // Idle the pool and release it: parked workers return to their JS
    // loop to pick up the runtime's next borrow.
    POOL_RELEASE.store(1, Ordering::Release);
    unsafe { notify32(&POOL_EPOCH) };
    // Every wave's `POOL_DONE == len` was observed with Acquire before
    // this point, so all worker writes are visible and none are pending.
    unsafe { dealloc(jobs as *mut u8, arena) };

    if let Some(message) = first_error {
        // Dropping `taken` frees every payload box; matches the
        // sequential loop, which discards earlier pages on failure.
        return Err(JsError::new(&message));
    }

    let mut payload = Vec::new();
    let mut out = Vec::with_capacity(4 + total * 12 + 12);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    for (index, bytes) in taken.into_iter().enumerate() {
        let bytes = bytes.expect("ok page without payload");
        out.extend_from_slice(&(pages[index]).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        payload.extend_from_slice(&bytes);
    }
    out.extend_from_slice(&payload);
    // Diagnostic trailer: renders by pool workers, by the dispatch
    // thread, and the wave count (surfaced by the engine worker's
    // fleet-timing log; zero worker renders means the pool never
    // participated and the batch ran sequential).
    out.extend_from_slice(&(POOL_WORKER_RENDERS.load(Relaxed::Relaxed) as u32).to_le_bytes());
    out.extend_from_slice(&(POOL_DISPATCH_RENDERS.load(Relaxed::Relaxed) as u32).to_le_bytes());
    out.extend_from_slice(&(POOL_WAVES.load(Relaxed::Relaxed) as u32).to_le_bytes());
    Ok(out)
}

/// Runs one wave [start, end) of the job arena: wakes the pool, renders
/// alongside it on the dispatch thread, waits under a watchdog.
fn run_wave(start: usize, end: usize) -> Result<(), JsError> {
    let len = (end - start) as u32;
    POOL_TOTAL.store(len, Ordering::Release);
    POOL_NEXT.store(0, Ordering::Release);
    POOL_DONE.store(0, Ordering::Release);
    POOL_RELEASE.store(0, Ordering::Release);
    POOL_WAVE_START.store(start as u32, Ordering::Release);
    POOL_EPOCH.fetch_add(1, Ordering::AcqRel);
    unsafe { notify32(&POOL_EPOCH) };

    // The dispatch thread renders too: with zero borrowed workers the
    // batch still completes, identically, just sequential.
    loop {
        let job = POOL_NEXT.fetch_add(1, Relaxed::Relaxed);
        if job >= len {
            break;
        }
        pool_render_one(start + job as usize, false);
        if POOL_DONE.fetch_add(1, Ordering::AcqRel) + 1 == len {
            unsafe { notify32(&POOL_DONE) };
        }
    }

    let started = now_ms();
    loop {
        let done = POOL_DONE.load(Ordering::Acquire);
        if done == len {
            break;
        }
        if now_ms() - started > WAVE_WATCHDOG_MS as u64 {
            // Abandon: stragglers claim nothing from the next batch, and
            // the arena is leaked so a late write cannot hit freed memory.
            POOL_ABANDONED.store(1, Ordering::Release);
            POOL_EPOCH.store(0, Ordering::Release);
            unsafe { notify32(&POOL_EPOCH) };
            return Err(JsError::new(
                "render pool: wave timed out (a pool worker died?)",
            ));
        }
        unsafe { wait32_timeout(&POOL_DONE, done, 250) };
    }
    POOL_EPOCH.store(0, Ordering::Release);
    unsafe { notify32(&POOL_EPOCH) };
    Ok(())
}

/// Releases parked pool workers back to their JS message loop. The
/// batch itself releases on completion; this export is the JS-side
/// safety net for error paths where the batch op never ran.
#[wasm_bindgen]
pub fn render_pool_release() {
    POOL_RELEASE.store(1, Ordering::Release);
    unsafe { notify32(&POOL_EPOCH) };
}

/// Spin guard around whole batches (rare contention: two states
/// exporting at once). Cheap, and every batch provably terminates.
struct PoolGuard;

impl PoolGuard {
    fn acquire() -> PoolGuard {
        while POOL_LOCK
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            core::hint::spin_loop();
        }
        PoolGuard
    }
}

impl Drop for PoolGuard {
    fn drop(&mut self) {
        POOL_LOCK.store(0, Ordering::Release);
    }
}
