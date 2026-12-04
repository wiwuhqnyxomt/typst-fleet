//! typst compiled the typst.app way: wasm-bindgen, one shared memory
//! imported by every worker instance, and blocking host calls parked on
//! in-wasm futexes with answers delivered by an acceptor.
//!
//! Export surface (mirroring typst.app's cores):
//! - `state_new`  — one compiler state per engine session
//! - `handle`     — synchronous request dispatch; blocks mid-compile on
//!                  host queries (fonts, files, clock) via [`channel`];
//!                  a panic or a malformed request is reported, never
//!                  wedged (see [`with_state`])
//! - `accept` / `acceptError` — wake a blocked `handle` after the host
//!                  answered (the POC acceptor uses `Atomics.notify`
//!                  directly; these exports remain the canonical path)
//! - `channel_layout` — shared-memory slot layout for the JS side

#![feature(stdarch_wasm_atomic_wait)]

pub mod channel;
mod compat;
mod diag;
mod fonts;
mod ide;
pub mod renderpool;
mod world;

use serde::Deserialize;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use wasm_bindgen::prelude::*;

use world::State;

pub(crate) static STATES: Mutex<Vec<Option<State>>> = Mutex::new(Vec::new());

// Wasm32 has no stderr: the default panic hook's output is dropped
// entirely, which makes worker aborts undiagnosable from the binder.
// Keep the latest panic message in a fixed shared buffer readable via
// [`last_panic`] — diagnostic only, last writer wins under races.
const PANIC_CAP: usize = 4096;
static PANIC_LEN: AtomicUsize = AtomicUsize::new(0);
#[allow(static_mut_refs)]
static mut PANIC_BUF: [u8; PANIC_CAP] = [0; PANIC_CAP];

/// The most recent panic message (empty if none occurred).
#[wasm_bindgen]
pub fn last_panic() -> String {
    #[allow(static_mut_refs)]
    unsafe {
        let len = PANIC_LEN.load(Ordering::SeqCst).min(PANIC_CAP);
        String::from_utf8_lossy(&PANIC_BUF[..len]).into_owned()
    }
}

/// Per-instance startup: capture panic text into [`PANIC_BUF`].
#[wasm_bindgen(start)]
fn fleet_start() {
    std::panic::set_hook(Box::new(|info| {
        let text = format!("{info}");
        #[allow(static_mut_refs)]
        unsafe {
            let bytes = text.as_bytes();
            let n = bytes.len().min(PANIC_CAP);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), PANIC_BUF.as_mut_ptr(), n);
            PANIC_LEN.store(n, Ordering::SeqCst);
        }
    }));
}

#[derive(Deserialize)]
#[allow(non_snake_case)]
struct Config {
    /// Base64 of the font-scanner scan (bincode): book infos + file names.
    /// Absent/empty scans yield an empty book (fonts arrive via
    /// `state_add_font`).
    #[serde(default)]
    fontScan: String,
}

/// Creates one compiler state from the boot config and returns its id.
#[wasm_bindgen]
pub fn state_new(config: &str) -> Result<u32, JsError> {
    let config: Config = serde_json::from_str(config)
        .map_err(|_| JsError::new("invalid fleet boot config"))?;
    let scan = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        config.fontScan,
    )
    .map_err(|_| JsError::new("font scan is not valid base64"))?;
    let remote = fonts::RemoteFonts::from_scan(&scan);
    let state = State::new(remote);

    let mut states = STATES.lock().expect("states mutex poisoned");
    let id = states.len() as u32;
    states.push(Some(state));
    Ok(id)
}

/// Runs `f` on one state without holding the state table's lock while it
/// runs.
///
/// This build aborts on panic, and an abort unwinds without running
/// destructors. A panic inside an op therefore used to leave the table
/// locked for good: every later request on this worker parked on it
/// forever, with nothing reported. Taking the state out for the duration
/// turns that into a clean failure — the slot stays empty, and later
/// requests answer "unknown fleet state".
fn with_state<T>(state: u32, f: impl FnOnce(&mut State) -> T) -> Result<T, JsError> {
    let mut states = STATES.lock().expect("states mutex poisoned");
    let slot = states
        .get_mut(state as usize)
        .filter(|slot| slot.is_some())
        .ok_or_else(|| JsError::new("unknown fleet state"))?;
    let mut taken = slot.take().expect("checked above to be Some");
    drop(states);

    let output = f(&mut taken);

    STATES.lock().expect("states mutex poisoned")[state as usize] = Some(taken);
    Ok(output)
}

/// Dispatches one request for a state and returns the JSON response.
///
/// Runs synchronously on the calling thread: a compile parks on futexes
/// only for what the mirror lacks. An unknown state is an error; a
/// malformed request is answered as a `crashed` error object.
#[wasm_bindgen]
pub fn handle(state: u32, request: &str) -> Result<String, JsError> {
    with_state(state, |state| state.handle(request))
}

/// Renders one page of the state's cached layout into raw RGBA prefixed
/// by a 24-byte header: magic `TPR1`, width u32, height u32, page number
/// u32 (1-based), document hash u64 — all little-endian. Never recompiles.
#[wasm_bindgen]
pub fn render_page(state: u32, index: u32, ppi: f32) -> Result<Vec<u8>, JsError> {
    with_state(state, |state| state.render_page(index, ppi))?
        .map_err(|message| JsError::new(&message))
}

/// Exports binary bytes (pdf/png/svg) from a state's cached layout; the
/// JSON `request` picks the format (`export-pdf`/`export-png`/
/// `export-svg`). Never recompiles — run the `compile` op first.
#[wasm_bindgen(js_name = exportBytes)]
pub fn export(state: u32, request: &str) -> Result<Vec<u8>, JsError> {
    with_state(state, |state| state.export_binary(request))?
        .map_err(|message| JsError::new(&message))
}

/// Registers font bytes with a state (the host's lazy-font retry path for
/// families missing from the scan); returns the total font count.
#[wasm_bindgen]
pub fn state_add_font(state: u32, data: &[u8]) -> Result<u32, JsError> {
    with_state(state, |state| state.add_font(data.to_vec()))
}

/// Stages text for the next request [`handle`] runs on this engine, as
/// the UTF-8 bytes the host already holds, and returns the index the
/// request refers to it by — `{"staged": i}` in place of a `sync` entry's
/// `text` or of the op's `doc`. The request takes what it refers to;
/// the rest is dropped with it.
#[wasm_bindgen]
pub fn stage_text(bytes: Vec<u8>) -> usize {
    world::stage_text(bytes)
}

/// Drops one compiler state.
#[wasm_bindgen]
pub fn state_drop(state: u32) {
    let mut states = STATES.lock().expect("states mutex poisoned");
    if let Some(slot) = states.get_mut(state as usize) {
        *slot = None;
    }
}
