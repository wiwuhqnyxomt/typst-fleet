# Integrating `typst-fleet` into a Web Frontend

`typst-fleet` exposes a synchronous, multi-worker WebAssembly engine designed for browser editors with `Cross-Origin-Opener-Policy: same-origin` and `Cross-Origin-Embedder-Policy: require-corp` (`SharedArrayBuffer` enabled).

## Deployed Asset Layout

Place the built assets in a static directory (e.g. `/assets/tw-fleet/`):

```text
tw-fleet/
├── engine-worker.js          # Module worker driving typst_fleet_core
├── acceptor.js               # Module worker writing host answers into shared memory
├── scan.bin                  # Optional bincode font scan for lazy remote font loading
├── typst_fleet_core.js       # Default version JS glue (e.g. 0.15.1)
├── typst_fleet_core_bg.wasm  # Default version WASM
└── versions/
    └── <v>/
        ├── typst_fleet_core.js
        └── typst_fleet_core_bg.wasm
```

## Boot Sequence

1. Fetch and compile `typst_fleet_core_bg.wasm` once (`WebAssembly.compileStreaming`).
2. Allocate shared `WebAssembly.Memory` (`{ initial, maximum: 65536, shared: true }` for the main engine; smaller cap for an IDE-only engine).
3. Spawn `engine-worker.js` (`{ type: "module" }`) and send:
   ```js
   engineWorker.postMessage({
     type: "init",
     module: compiledWasmModule,
     memory: sharedMemory.buffer, // or WebAssembly.Memory
     glueUrl: "./versions/0.14.2/typst_fleet_core.js", // omit for default ./typst_fleet_core.js
   });
   ```
4. Wait for `{ type: "ready", layout }`, then spawn `acceptor.js` (`{ type: "module" }`) and send `{ type: "init", memory, layout }`.
5. Create a compiler state via `{ type: "createState", id, fontScanB64 }`.

## Host Query Channel

During `run` (`handle`), WASM may park on an in-memory futex and emit `{ type: "hostQuery", slot }` via `postMessage`.
The host reads the JSON request from the shared slot (`{ kind: "file" | "package" | "font" | "date", ... }`), resolves the bytes, and posts `{ type: "accept", slot, ok, payload }` (transferring `payload`) to `acceptor.js`, which writes the response into shared memory and wakes the parked worker with `Atomics.notify`.

## Request Ops (`{ type: "run", state, request, text }`)

Large UTF-8 file contents can be transferred in `data.text` (`Uint8Array[]`) and referenced inside `request` as `{ "staged": i }` to avoid JSON string escaping overhead.

Supported `request.op` values:
- `compile` / `compile-html` — compile project and return diagnostics, page metadata / HTML, and optional `outline`
- `outline` — heading outline from cached layout
- `fingerprints` — per-page layout hashes
- `highlight` / `spellcheck-tokenize` — syntax tokens and spellcheck word spans
- `autocomplete` / `tooltip` / `definition` / `references` — IDE features
- `jump-from-click` / `jump-from-cursor` / `evaluate` — preview navigation & expression probe
- `invalidate` / `clear` / `set-packages` — mirror and package-index management

Binary exports:
- `render` -> `render_page(state, index, ppi)` (returns `TPR1` 24-byte header + RGBA)
- `export` -> `exportBytes(state, request)` (`export-pdf`, `export-png`, `export-svg`)
- `exportBatch` -> parallel PNG export using `pool` / `poolRelease` workers (`renderPagesBatch`)
