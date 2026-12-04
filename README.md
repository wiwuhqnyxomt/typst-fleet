# typst-fleet

A Typst engine built the way **typst.app** does it: wasm-bindgen, one
`SharedArrayBuffer` memory imported by every worker instance, a pool of
engine workers, and **blocking host calls** — a compile that needs a
font, a file or the date *parks its thread on an in-wasm futex* until an
acceptor writes the answer into shared memory and wakes it.

It is the compiler the typst-platform editor runs: its
`TypstWasmCompiler.ts` is the production client of the core and runtime
built here. `bench/` A/B-benchmarks it against a JSPI-based engine
(typst-wasm mainline).

## Documentation & Reuse

- [Multi-Version Builds (`0.10.0` – `0.15.1`)](docs/MULTI_VERSION.md) — version matrix, `core/src/compat.rs` abstraction layer, local no-Nix builds, and adding new Typst releases
- [Frontend Integration Guide](docs/INTEGRATION.md) — asset layout, worker boot sequence, shared-memory host queries, and supported ops

## Architecture

```
main thread (the client: typst-platform's TypstWasmCompiler,
             or binder/fleet.mjs for the bench)
   ├─ fetches + compiles the core module once
   ├─ creates the shared WebAssembly.Memory (shared: true)
   ├─ spawns N engine workers (binder/engine-worker.js)
   │    └─ initSync({ module, memory }) → shared heap, TLS, slot arena
   ├─ spawns 1 acceptor worker (binder/acceptor.js)
   └─ relays host queries: reads request bytes from the slot,
      resolves them (fetch / clock), forwards answers to the acceptor
```

Host-call flow for one blocking query (mirrors the typst.app protocol):

1. wasm serializes the query into a slot in the shared heap, flips the
   slot state to `QUERY` (release store) and calls
   `globalThis.postMessage` — inside a dedicated worker this is the
   worker's own `postMessage`, so the notification reaches the client
   natively as a JSON **string**.
2. The client parses the notification, reads the request bytes out of
   shared memory (copy-out first — `TextDecoder` rejects shared views),
   and does the real work (font/file fetch, clock).
3. The acceptor writes the answer into the slot, stores the new state
   last (release), and wakes the parked thread with
   `Atomics.notify(Int32Array)` — the same futex operation the core's
   exported `accept`/`acceptError` would perform for a wasm-side
   acceptor.
4. The parked `memory_atomic_wait32` returns; the compile continues
   synchronously on the engine worker.

An answer larger than a slot (4 MiB) — any project file past that size,
a photo, say — travels in slot-sized chunks: the acceptor writes one and
marks the slot *chunk*; the engine copies it out, hands the slot back and
parks again; the acceptor waits for that hand-back before overwriting
the slot. Slots stay small and no file size is out of reach. Nothing
checked this before: such an answer ran past the end of the slot, and
the compile waited forever with no diagnostic.

A blocking query costs three thread hops and as many copies, so the
design goal is to need as few of them as possible: the host *gives* the
engine what it has (see [Project mirror](#project-mirror)) instead of
waiting to be asked — and where it must be asked, a package is asked for
once.

**File text travels as bytes.** The client holds every project file as
UTF-8 bytes. Wherever a request takes text — a `sync` entry's `text`,
an op's `doc` — it may take `{"staged": i}` instead, and the bytes ride
beside the request's JSON, transferred, to be written into the engine's
memory once (`stage_text`) and moved into the mirror. Inline
in JSON, the text was escaped on the way out, parsed back out on the way
in and copied each way: for a single large file that was 5 ms per MiB on
every keystroke, on top of the client decoding the file three times and
re-encoding it once per keystroke to do so. Inline text still works
(probes and small hosts use it).

### Export surface (typst.app parity, verified with wasm-tools)

The core imports shared `wbg.memory` and exports `state_new`, `handle`,
`render_page`, `exportBytes`, `renderPagesBatch`, `state_add_font`,
`state_drop`, `channel_layout`, `accept`, `acceptError` plus the TLS
exports (`__tls_base`, `__wasm_init_tls`, …), matching the surface
observed in typst.app's engine cores. `acceptChunk` and `stage_text`
are this engine's own: the in-wasm acceptor's step of a chunked answer,
and file text handed over as bytes.

### Slot arena

The slot array is **runtime-allocated inside the shared heap**
(`alloc_zeroed` behind a futex spinlock), not a static: a static would
bloat the data section by tens of MiB, while typst.app's cores import
an initial memory of only ~10 MiB and grow on demand. Layout (base,
slot size, field offsets, capacities) travels to the JS side via
`channel_layout()` right after `initSync`.

In-wasm futexes use the nightly intrinsics
`core::arch::wasm32::memory_atomic_wait32(ptr: *mut i32, expected: i32,
timeout: i64) -> i32` and `memory_atomic_notify(ptr: *mut i32, count:
u32) -> u32`, gated by `#![feature(stdarch_wasm_atomic_wait)]` (note:
not `wasm_atomic_wait`; renamed in recent nightlies).

### Project mirror

Each compiler state keeps a **mirror** of the project it compiles:
every file's bytes and, for text, its parsed `Source`, keyed by
host-facing path. The host keeps it current rather than the core
pulling from the host:

- Any op carries `sync: [{ path, text }, …]`, landed before the op
  runs. An op's inline `doc` is the same thing for its own `path`.
  The main file travels with the compile itself: an edit is **one**
  round trip, with no invalidate and no host query.
- A file the mirror lacks is fetched through the blocking channel once
  and stays (package files are immutable for a version). A package is
  asked for **whole**: the first file of it that is needed is answered
  with every file of it, so the next import from it is a mirror hit —
  one round trip per package where there was one per imported file (63
  for a 60-module package).
- A re-parsed file is edited incrementally (`Source::replace`), so a
  keystroke re-parses its own edit.

This matters more than the saved round trips. typst re-reads every
imported file on every compile — comemo validates a memoized evaluation
by calling `world.source(id)` again and hashing the result. Before the
mirror, the core answered each such call with a host round trip
(packages) and a full re-parse (everything), a cost that grew with the
whole project and was paid per keystroke. It also re-parsed the *main*
file from scratch on every compile, which reassigns every span number
in the file and invalidates typst's layout caches far beyond the edit.

With the mirror, a fresh edit anywhere in a 33-page document costs
~7 ms where the cold compile costs ~130 ms.

### What a request looks like

`handle(state, request)` takes one JSON object and answers one:

| op | request | response |
|---|---|---|
| `compile` | `path`, optional `sync`, `profile`, `outline` (`false`: skip the outline in the answer — a heading-heavy document pays the outline query on every keystroke, so a host that refreshes the outline itself on a debounce sets this; the layout itself is not touched) | `diagnostics`, `pageDims`, `pageCount`, `outline` (a read of the layout just produced, unless skipped), `same` (the pages hold nothing the last compile's did not: no page needs looking at again), `elapsedMs`, `profile` |
| `fingerprints` | `pages`: the ones asked about, zero-indexed | `hashes`: of what each page's raster draws — `null` for a page the document does not have |
| `compile-html` | same, against the html-feature library | `diagnostics`, `html` |
| `invalidate`, `clear`, `sync` | `path` / — / `sync` | `ok` |
| `crash` | — | nothing: it aborts the engine, for a host to test its recovery |
| `render`, `export`, `exportBatch` | (worker messages, binary in and out) | RGBA with a 24-byte header / PDF, PNG, SVG bytes |
| `highlight`, `spellcheck-tokenize`, `autocomplete`, `tooltip`, `definition`, `references`, `jump-from-click`, `jump-from-cursor`, `evaluate` | IDE parameters; cursors and ranges are UTF-16 offsets | see `core/src/ide.rs` |
| `set-packages` | the host's package index | `count` |

Host queries are `font`, `file`, `package` and `date` (the engine reads
the clock itself: measuring a compile must not park the thread it
measures). A `package` query carries `all`. A host that understands it
answers with the whole package — a NUL-led magic, then little-endian
`u32` counts: the files, and per file the path length, the path, the
length and the bytes. One that does not answers the single file, which
the core tells apart by that magic: no UTF-8 source can open with a NUL.

### Cache housekeeping

typst memoizes every stage and never evicts — that is the embedder's
job. Without it each compile left a whole document layout behind for
good: ~15 MiB per keystroke on a 33-page document, the heap only ever
grew, and every compile ran 2–4 ms slower than the one before it.

After every compile that lays something out the core therefore evicts: a
memoized result is dropped once it has gone a compile or more without a
hit (how many is `CACHE_GENERATIONS`, below), and one a compile hits
starts over — which is what keeps recompiles incremental.

**A compile that laid something out ages the cache; an idle one does so
only by its work.** An entry ages when a compile goes by without hitting
it, and a compile answered by a high-level hit never looks up the
entries beneath that hit. So trimming after every compile dropped a
layout that was in full use: a few keystrokes inside a comment, then one
in the prose, and the prose was laid out from nothing (measured: all 60
paragraphs of a document where 1 would do, and 407 on a 40-chapter
project; typst's own CLI trims after every recompile).

So the core compares each page of the new document with the one before
it, piece by piece. A piece of layout (a laid-out paragraph, a header, a
page's content) is a frame whose items sit behind an `Arc`, so a clone
shares them with its original; and a compile answered from the cache
hands out clones, however freshly it rebuilds the page frames around
them. The same pieces throughout means nothing was laid out.

It is a pointer comparison wherever typst shares a piece: a group whose
frame is a clone is equal at once. Where it does not share, the
comparison goes down to what a frame holds — a tag is equal at the same
place, a text run by everything its glyphs are shaped from. That second
part is needed more than the source suggests: typst's layout adjusts the
frames it gets from its cache (a resize moves a frame's items), and that
copies a shared frame's items, so even an unchanged page is compared
down to its text runs. Reading their glyphs there cost 0.2 ms a page —
40 ms on a 131-page keystroke, all of it outside typst's own 8 — and
an earlier guess at the cause (the tags) fitted the number and was
wrong; it took a keystroke at the start, anywhere and at the end of the
document to see that the cost was the walk over unchanged pages.

Idle compiles cannot simply never trim. On a project of many included
files each compile re-evaluates every included file, idle or not — typst
does so on any edit to the including file — and what that retains only
a trim frees: about 9 MiB per comment keystroke on a 40-chapter project.
Untrimmed, 300 such keystrokes took the engine to its ceiling.

So an idle compile is trimmed by the memory instead: once it has grown
32 MiB (`TRIM_GROWTH`) since the last trim. The memory never shrinks
(what is freed is kept for reuse), so its growth is what the compiles
since have net-retained, whatever produced it — a first budget counted
timing events instead, and 150 comment keystrokes on that project kept
910 MiB behind its back, since re-evaluating one large file is a single
event. Such a trim always keeps two generations, whatever the engine's
size (below): an idle compile did not look up the paragraphs, so an
economical one would drop them, and the next edit in the prose would be
laid out from nothing.

The price is the cliff moved out of the way, not removed: three trims
with no real compile between them drop the paragraphs, and the next
edit in the prose is laid out from nothing. On that 40-chapter project
that is a dozen or so comment keystrokes in a row; on a single file of a
few pages, hundreds. (typst's own CLI trims after every recompile and
pays it after eleven.) A compile that fails is no document and trims by
the same growth only.

How many is measured rather than inherited (typst's own watch mode
keeps 10):

- **Keeping more makes typing no faster, and every generation costs
  about as much memory as the document's whole layout** — not as much as
  the paragraph that changed. typst memoizes the layout of the document
  itself, and nothing looks that entry up again: a hit needs the same
  content hash, which each edit changes. What keeps a keystroke
  incremental is what lies beneath it, the paragraphs, and every compile
  hits those. So each generation is one more whole document on top of
  the one in use. (A cache hit does return a clone that shares its
  items, but typst's layout then adjusts that frame, and adjusting a
  shared frame copies its items — every text run with its glyph vector.)
- **Two is the least that keeps two compilations of one engine
  incremental.** With a paged and an HTML compile alternating and one
  generation, each throws the other's layout away: the next paged
  compile costs 42 ms on 33 pages where 7 do. A third adds a third copy
  and nothing else.
- **One is all a large engine has room for.** A generation is a whole
  document's layout on top of the one in use, and only the paragraphs
  below it are ever looked up again: with two generations a 260-page
  document settled at 590 MiB, about twice its one-copy footprint. The
  shared memory caps at 4 GiB — `maximum: 65536` pages, the wasm's own
  `--max-memory` — so up to 128 MiB of memory (`SMALL_ENGINE`) an engine
  keeps two, where a second layout is nothing and it can afford to be
  ready for a host that alternates; past it one: the document in use and
  the last compile's own output, nothing older. A compile that switches
  target or main file keeps two either way, so an HTML export or a
  change of preview mode leaves the paged layout warm, and the next
  compile drops it.

The sweep, with 1 / 2 / 10 / 20 generations kept — on a core whose page
comparison still hashed text, so its keystroke is the old 7 ms; the heap
is what the count costs, and is not affected by that: 33 pages typed at
6.9 / 7.0 / 7.0 / 7.3 ms with +15 / +30 / +147 / +293 MiB over the cold
compile; 131 pages at 27.4 / 27.0 / 28.4 ms with +60 / +118 / +586 MiB,
and out of memory at 20.

Only compiles of a document age the cache. An IDE op that lays a small
probe document out (`evaluate`, behind tooltips and completions) retains
nothing worth trimming, and aging the layout on its behalf would throw a
warm document away.

### Page fingerprints

The preview re-rasterizes a page only when what it draws has changed, so
it needs each page's fingerprint — but only for the pages in view, and
hashing a page costs by its content. The `fingerprints` op therefore
hashes the pages asked about, once each per document, and a compile
itself hashes nothing. (It used to hash the whole document twice per
compile. At 131 pages that was 20 ms of a 28 ms keystroke, against 8 ms
of typst's own incremental layout.)

### Failure model

The request is the host's input. Malformed, it is answered
`{"error", "crashed": true}`, never a panic; a path too long for the host
channel is an error, not an abort.

A panic is another matter: this build aborts, and an abort can interrupt
the one allocator every engine on a memory shares. So the state the core
ran is gone, later calls on it answer "unknown fleet state", and nothing
else on that memory is trusted either. (Before the state was taken out of
the table for the duration of an op, a panic also left the table locked
for good: every later request on that worker parked on it forever, at 0%
CPU, with nothing reported.)

The client recovers. typst-platform's `TypstWasmCompiler` rebuilds the
engine — a new memory, acceptor, worker and state — and hands the project
over to it again from what it holds in memory: the files, the fonts, the
package index, then a compile. No network, no page reload. As in the
mainline engine's JSPI backend, three aborts in a row are recovered from
and the fourth is reported (`crashed`, and the editor offers a restart);
only a call that answers starts the count over, so a document that aborts
the core every time it is compiled is given up on, not rebuilt for ever.
(The mainline's own fleet backend has no recovery; neither had the
editor's original client.)

The same rebuild is the client's memory backstop. The core trims typst's
caches; the memory is what actually kills an engine, and a heap that
never compacts can grow for reasons no trim addresses (the plateau an
idle stretch reaches on a project of many included files scales with
what one of its compiles leaves behind). So after every compile the
client compares the main engine's memory with its footprint, and
rebuilds once it has outgrown it by 384 MiB — or past 768 MiB outright,
for a document whose footprint alone is large. The footprint is the
memory after the load or rebuild, raised once by the first compile after
it that laid something out (the answer's `same` says which): a document's
first edit adds its second layout, which is what it is, not growth worth
a rebuild. A pause of a few hundred milliseconds, and nothing the editor
shows.

### Profiling

A compile op accepts `profile: true` and answers with how many times
each of typst's timing scopes ran. A memoized call that hits runs none
of its body, so a scope's count is its number of cache misses — the
cheapest honest answer to "what did this compile actually do". It needs
no clock (scopes are counted, not timed) and no dependency beyond the
`typst-timing` typst already links.

```
identical recompile → {"check stabilized":1,"compile":1,"eval":1,"iter (1)":1,"layout document":1}
a fresh edit        → the same, plus "page run", "realize" ×2, "collect" ×2,
                      "prepare", "linebreak_simple", "introspect pages", "finalize" —
                      one paragraph laid out.
```

### State affinity

comemo's incremental caches are per wasm instance, so each state
sticks to the engine worker that created it; extra calls to one state
queue FIFO on that worker. The pool's parallelism is cross-state
(sessions/tabs) — exactly the fleet topology typst.app uses. The editor
runs two: the main state, and an IDE state for highlighting and
spellcheck tokenization so a long compile never holds those up.

## Layout

- `core/` — Rust core (typst 0.15.1): `src/channel.rs` (slot protocol,
  futexes), `src/world.rs` (State, the mirror, request dispatch),
  `src/fonts.rs` (font-scan → lazy font fetch), `src/diag.rs`
  (diagnostics), `src/ide.rs` (the IDE ops), `src/renderpool.rs`
  (parallel PNG export over borrowed engine workers); built with LTO +
  `build-std` for wasm32-unknown-unknown with atomics.
- `binder/` — the deployed runtime, verbatim: `engine-worker.js` and
  `acceptor.js` (installed into an editor's `tw-fleet/` asset dir
  as-is), plus `fleet.mjs`, the bench binder that drives them.
- `bench/` — `paths.mjs` (shared paths, and a fresh localhost port per
  run), `server.mjs` (static server for them, with COOP=same-origin +
  COEP=require-corp), `client.mjs` (in-page harness: fleet + JSPI
  baseline), `run.mts` (playwright A/B runner), `smoke.mts` (boot +
  compile smoke test, in Chrome), `headless.mjs` (protocol checks and a
  memory-leak guard, without a browser, on deno), `platform.mjs` (drives
  typst-platform's real client and checks its behaviour), `bigfile.mjs`
  (a file past one answer slot, and the document that reads it back),
  `fonts/` (the editor's deployed font book).
- `.github/workflows/ci.yml` — builds the core on GitHub Actions and
  runs the smoke test + bench in headless chromium.

## Measuring

```
npm install                      # playwright
npx playwright install chromium
REPS=5 node --experimental-strip-types bench/run.mts
```

Without `FLEET_TW` the runner reports the fleet alone; point it at the
mainline engine's `assets/tw` to add the JSPI column
(`FLEET_TW=… REPS=5 …`). `BENCH_OUT=<file>` also writes every raw number.
Every path is overridable (`FLEET_CORE`, `FLEET_FONTS`, `FLEET_TW`), see
`bench/paths.mjs`.

No browser around:

```
make smoke-headless              # deno: checks the protocol contract
deno run --no-lock --allow-all bench/platform.mjs   # typst-platform's client × this core
```

Every run takes a fresh port. deno caches the modules it fetches over
HTTP across runs (it ignores `no-store`), so a reused port serves
yesterday's worker, acceptor or core glue. To pin one for manual
probing, run deno with `--reload`.

`bench/platform.mjs` bundles the platform's `TypstWasmCompiler` with bun
and runs it unchanged, so its numbers are about production code. Per
scenario it reports the cold load (median of `LOADS` = 5, each in an
engine that has just booted, since a single sample wanders several-fold
and a warm engine has no cold load), the first keystroke after it
(sampled the same way), the median of the next `REPS`, and a census of
the worker traffic one keystroke costs (ops by name, and each blocking
host query by kind: `font`, `package`). Every keystroke is text typst has
never laid out.

It also checks what the numbers must not be read without, and fails if
one does not hold: each scenario compiled; spellcheck reports file by
file; a package is one host query; a file past the slot size is read
whole; the warm-up at boot; an aborted core recovered from and one that
always aborts given up on; the memory backstop, and a document's first
edit not taken for growth. `FLEET_PLATFORM` points it at another client
checkout, `FLEET_CORE` at
another core and `FLEET_BINDER` at another runtime, so the same run
measures the starting point; `TRACE=1` prints every engine call the
client makes.

### Results

All of it is typst-platform's real client driving the core, on deno on
one machine (Apple M5). "Before" is what this work started from — the
deployed core, client and runtime — run through the same harness
(`FLEET_CORE`, `FLEET_PLATFORM`, `FLEET_BINDER`). The harness passes 28
of 28 behaviour checks on the result. Run against the starting point,
with the 13 checks there were when that was measured, it passed 9: the
package, the large file and the main file's misspellings failed, all
below. Single runs on this machine wander by a third; the shape of every
table below was the same in every run.

**A fresh keystroke, per project** (medians; the first keystroke after
loading is sampled in fresh engines):

| project | load → compiled | first keystroke | per keystroke | of which engine round trips |
|---|---|---|---|---|
| small document | 11.6 → **9.7 ms** | 5.1 → **2.7 ms** | 1.23 → **0.8 ms** | 2.27 → **1.0 ms** |
| 40 pages + `lib.typ` | 18.8 → **18.5 ms** | 39.0 → **7.4 ms** | 2.96 → **2.0 ms** | 3.62 → **2.2 ms** |
| package, 60 modules | 13.6 → **9.6 ms** | 15.1 → **3.0 ms** | 2.75 → **1.2 ms** | 2.58 → **1.3 ms** |
| 40 included chapters | 48.4 → **43.7 ms** | 91.0 → **25.8 ms** | 51.5 → **2.4 ms** | 60.4 → **2.5 ms** |

The old figures on the last line are not a steady state: on that project
each keystroke cost about 2 ms more than the one before it (the leak
below), and this is some 250 compiles into the session.

**What one keystroke asks of the engine**

| | before | after |
|---|---|---|
| blocking host queries | 7: `now` ×6, `file` ×1 (70 on the package project) | **0** |
| compiles | 2: the document, then again for the IDE | **1** |
| ops | compile ×2, invalidate, outline, highlight, spellcheck-tokenize | compile, highlight, spellcheck-tokenize |
| the spellcheck pass, on the main thread | 0.24–3.6 ms | **0.09–0.27 ms** |

Six of the seven host queries were the engine asking for the time, in
order to time itself.

**Loading a project**: blocking host queries, before → after. Small: 8 →
2 (two fonts, at first use). 40 pages: 8 → 0. Package: 70 → **2** (the
package, once, and a font). 40 chapters: 86 → **0**.

**By document size, the engine alone** (a keystroke, whole operation;
typst's own compile for scale):

| pages | before | after | typst's compile |
|---|---|---|---|
| 9 | 2.4 ms | **0.9 ms** | 1 ms |
| 33 | 8.1 ms | **2.5 ms** | 2 ms |
| 66 | 14.4 ms | **5.3 ms** | 4 ms |
| 131 | 27.9 ms | **10.3 ms** | 8 ms |

Below ten pages that is a fixed 0.2–0.6 ms on top of typst's 1 ms, and
nothing done for large documents is paid there: chunking only past
4 MiB, the idle trim and the memory backstop only on growth, one
generation only past 128 MiB.

**Large documents.** By size, a single file (medians of the steady
state; the loads are single cold compiles in fresh engines and are in
the table above):

| document | keystroke: typst's layout \| the rest | memory: boot → after load → while typing |
|---|---|---|
| 1 page | 1 ms \| 0.2 ms | 49 → 50 → 53 MiB |
| 10 pages | 1 ms \| 0.4 ms | 49 → 56 → 71 MiB |
| 30 pages | 2 ms \| 0.5 ms | 49 → 71 → 113 MiB |
| 130 pages | 7 ms \| 2.7 ms | 49 → 143 → **261** MiB (was 320) |
| 260 pages | 14 ms \| 5.5 ms | 49 → 237 → **472** MiB (was 590) |

- **Memory is what was not wise.** typst memoizes the layout of the
  whole document and never looks it up again; with two generations the
  engine held three documents while the user typed, and the then-1 GiB
  ceiling was in sight at 450 pages. Past 128 MiB an engine keeps one:
  on a 328-page document the first edit grows the heap once (+145 MiB)
  and the next eight do not. An idle compile is a hit on the document,
  so it keeps the previous one through one more edit, and no more.
- **The file's text used to cost 5 ms per MiB per keystroke** to reach
  the engine, in JSON, and 2.7 ms per MiB on the main thread to put
  there (three decodes, an encode, two escapes, two clones). As bytes
  it is 4 ms per MiB in the engine (at 4 MiB: 16.8 against 26.8) and
  0.3 ms per MiB on the main thread. What remains is the UTF-8 check,
  typst's own scan of the file as it replaces it, and the encode.
- **Recovery and the backstop**, through the client: a core that aborts
  is rebuilt and handed the project again from memory, with its pages
  back and no page reload; three aborts in a row are given up on; an
  engine whose memory outgrows its footprint is rebuilt on a new, smaller
  memory (165 → 72 MiB in the check); and a document's first edit, which
  adds its second layout (+44 MiB in the check), is not taken for growth.

**The first compile in a fresh engine** costs 3.5 ms whatever the
document, where the same document's next compile takes 1.3: its fonts,
and its first run through typst's code. The client compiles a throwaway
document once the engine has been idle a moment after boot (a document
that arrives at once is that first compile instead, and does not queue
behind it). Opened after that, the small document compiles in 4.6 ms
against 5.2 opened at once. In deno a font is a local hop; in a browser
each is a round trip through the main thread, which this does not
measure.

**A 5 MiB file in the project**: before, the acceptor died and the
compile never answered. After, typst reads it whole and checks the bytes
on either side of each chunk seam.

**Typing at the end of a 40-include document** (ms per keystroke, at the
1st / 5th / 10th / 15th / 20th keystroke):

| typed | before | after |
|---|---|---|
| comment lines | 53 / 67 / 87 / 110 / 117 | 31 / 5.0 / 3.8 / 7.8 / 5.1 |
| paragraphs | 52 / 67 / 89 / 115 / 125 | 32 / 2.9 / 2.5 / 2.6 / 3.5 |
| list items | 53 / 67 / 88 / 112 / 120 | 34 / 3.1 / 2.4 / 2.4 / 2.7 |

**A long session on a 33-page document** (360 paragraphs, one file):

| | before | mirror, no eviction | as shipped |
|---|---|---|---|
| a fresh edit | — | 15 ms, rising to 172 over 45 compiles | **2.6–3.1 ms over 1,200 compiles** |
| shared heap | — | 73 → 742 MiB, still growing | **73 → 111 MiB, holds** |
| appending paragraphs, at the 8th / 16th / 24th | 136 / 193 / 260 ms | 42 / 63 / 88 ms | **2.7 / 2.7 / 3.8 ms** |

For reference, typst 0.15.1's own CLI in watch mode (native, parallel)
reports 9–31 ms per appended paragraph on that document, 51 ms cold.

CI runs the bench in Chrome on every push and posts the table to the
run summary. Those numbers are for tracking regressions between
commits: GitHub's shared runners differ from each other by more than the
differences worth reading into.

### On parallelism (attempted, measured, not shippable)

typst lays its page runs out through rayon (`Engine::parallelize`), and
the native CLI's `--jobs` feeds that pool. The wasm build has every
threading prerequisite (atomics, shared memory, COOP/COEP) but no pool,
so the wasm engine is single-threaded. The rayon pool was wired and
driven end to end (November 2026, local toolchain + Chromium), and the
attempt is documented here so it is not retried blind:

- **The prize is small.** Native A/B: a 200-slide deck compiles 1.3–1.5×
  faster at `-j4` than `-j1` and stops gaining past 4 threads; the same
  content without page breaks gains nothing; heavier slides gain no
  more. Eval, parse, finalize and export are serial, so Amdahl caps it.
  The win lives entirely on *opening* a page-run document (touying-style
  decks, `show heading: pagebreak()` documents); a keystroke re-lays-out
  one run and gains nothing.
- **The pool can spawn in Chrome** once the glue's `snippets/` ships
  next to it, the helper's main-module import is made explicit, and
  boot never awaits it at top level (Chrome does not deliver messages
  queued before a module worker's top-level await resolves — that
  silently wedged boot until the import became a captured promise).
- **But a compile with the pool live never finishes.** wasm-bindgen-
  rayon's model is many wasm *instances* over one shared memory, and
  three layers assume one instance:
  1. fleet's host-query slots: the slot array is an instance static, so
     every helper allocated its own arena (two engines measured at two
     different bases) and parked on queries the binder never saw. Fixed
     in the core (`channel_adopt` + a shared slot lease in the arena's
     leading cell) — the fix is in the shipped build.
  2. the query notification from a helper surfaces on the *engine
     worker's* scope, not the binder's; the engine worker forwards it.
  3. with both fixed, `initThreadPool` itself still fails or poisons:
     the nested workers' handshake runs crossbeam-channel's registry and
     park machinery across instances, which is not sound (send/recv
     errors, lost wakes), and a failure mid-`build_global` leaves a
     half-installed global pool that hangs every later `par_iter` —
     even after the pool attempt "fails gracefully".
- A real fix is a different engine: single-instance wasm threads with
  comemo's memoization table and fleet's channel in explicit shared
  memory — upstream comemo work plus a pthread-style runtime — for a
  prize measured at ≤1.5× on deck-open and zero on keystrokes.

What shipped from the attempt: the pool hook in the engine worker
(inert on plain builds, degradation-safe: preflight, timeout, no
top-level await, boot never wedges), the shared slot lease and the
in-flight parking in the core's channel (correct-by-construction
regardless of threads), and `bench/probe-chrome.mts`, a Playwright
harness that boots the fleet in real Chromium.

### Honest caveats

- The JSPI baseline needs the mainline engine's assets, which are not
  in this repository; CI reports the fleet alone.
- The figures here are deno on one machine (Apple M5), not Chrome. The
  protocol, the thread hops and the cache behaviour are the same; the
  absolute times are not the browser's. CI's own numbers come from
  Chrome on shared runners and are for tracking regressions.
- comemo's eviction also clears a table with one slot per tracked
  object ever created, and that table only grows. Over 1,200 compiles it
  cost about +0.04 ms per hundred: half a millisecond after a thousand
  keystrokes, against the 2–4 ms *per keystroke* eviction removes.
- Two changes far apart in one sync re-parse what lies between them: the
  core hands typst one text per sync, and typst replaces one range.
  Keystrokes change one place at a time, so they never meet this; an undo
  or a format-on-save that rewrites distant places at once pays a
  re-layout of what lies between, once.
- An undo step costs a fresh edit. A reverted edit is re-parsed with new
  span numbers, so it is not a state typst has seen: 7 ms on 33 pages,
  whatever the generation count.
- A generation is a copy of the document's layout on top of the working
  set. A small engine keeps two; a large one one, two while comments and
  edits alternate (an idle compile is a hit on the document). The
  shared memory caps at 4 GiB (`maximum: 65536` pages, the wasm's
  `--max-memory`), reached while typing by a document of roughly 2,000
  pages; past that the engine still dies for want of room.
- The first edit after a load adds the document's second layout, and
  the client's backstop is told so by the answer's `same`. A core
  without that field (before this) leaves the backstop with the older,
  stricter footprint.
- Diagnostics carry **byte offsets**.
- The chunked answer path runs in CI's Chrome smoke test and in the
  deno harnesses. Staged text has run in the deno harnesses only (the
  editor-path bench, which is the platform's client). Neither has been
  tried in Safari or Firefox.

## CI (GitHub Actions)

The core needs the nix toolchain (nightly + `build-std`), so it is built
off-machine: `.github/workflows/ci.yml` runs `make core` on every push
(`core` job, cargo cache keyed on the lockfiles) and uploads `core/pkg`
as the `core-pkg` artifact; the `bench` job then runs the headless
checks against that exact artifact (the protocol contract, bounded
memory, what a compile lays out, a file past the answer slot), and
after them the smoke test and the bench in headless chromium, posting
the table to the run summary (`bench-results` holds the raw numbers).

The headless checks come first because they are the ones that notice a
leak, a cache that drops a layout in use, or a broken contract; the
browser bench measures, and a build whose every keystroke re-laid out
the whole document passed it as green.

From a clone, the loop is a handful of commands:

```
make ci                # push HEAD and follow its run to the end
make ci-status         # the five most recent runs
make ci-pull           # install the run's core-pkg into core/pkg
make deploy-platform   # core/pkg + binder/*.js -> typst-platform's tw-fleet,
                       # pinning the deploy revision to the wasm's hash
```

`gh` must be logged in (`gh auth login`); the repo is read from
`origin`. Without a browser locally, `make smoke-headless` checks a
pulled core in seconds.

## Protocol notes (learned the hard way)

- The engine worker imports the wasm-bindgen glue **statically**
  (`--target web` emits named module-level exports; `initSync({module,
  memory})`, `__wbindgen_start(thread_stack_size)`).
- `--export=__heap_base` + `--export=__data_end` link args are required
  or bindgen fails ("failed to find `__heap_base` for injecting thread
  id").
- wasm's `globalThis.postMessage` lands on the client as a JSON
  **string** — parse it.
- `Atomics.store/notify` require an **Int32Array** (DataView is only
  valid for BigInt64 views).
- The shared memory grows during compiles — **never cache** typed-array
  views of it across messages (detached buffers); create them per use.
- `TextDecoder` cannot decode shared-memory views (Chrome); copy bytes
  out first.
- The compat worker sends **no init ack** (init only assigns the role);
  wait for the first `status: "idle"` notification — and notifications
  require a `subscribe` request per channel first.
- A worker that stops answering with every thread asleep and every slot
  empty is parked on a lock, not compiling. Sample it before believing
  a benchmark that says it is slow.
- Replaying two known documents back and forth measures typst's
  whole-document cache hit, not an edit. A real keystroke produces
  content typst has never laid out. (Twice, a bench here did exactly
  that and called it an edit.)
- deno caches every module it fetches over HTTP across runs, ignoring
  `no-store`. On a reused port it then serves yesterday's worker or
  glue: a correct transport looked like a deterministic crash until
  `--reload` showed the old acceptor running. The bench takes a fresh
  port per run.
- `new Uint8Array(memory)` for a `WebAssembly.Memory` is an **empty**
  array, not a view: pass `memory.buffer`. The acceptor's `memory` is
  that buffer, not the memory object.
- A slow start is a symptom, not a property of the engine. After a cold
  compile the next few are slower, for exactly as many as the cache
  keeps: with ten generations the first ten keystrokes cost two to four
  times the steady state and the fall came at the eleventh, the first
  compile at which anything could be evicted; with two it is two. That
  was the cache filling with un-evicted generations. It was blamed on
  code tiering up and "fixed" with a warm-up before the count was
  measured.
