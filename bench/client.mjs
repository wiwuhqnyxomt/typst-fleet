// In-page bench client: boots the fleet, exposes compile scenarios and
// memory metrics to the playwright runner via postMessage.

import { Fleet } from "/binder/fleet.mjs";
import { BIG_FILE_DOC } from "/bench/bigfile.mjs";

const status = document.getElementById("status");

async function toBase64(bytes) {
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

const SMALL_DOC = `#set page(margin: 1cm)
#set text(font: "New Computer Modern", size: 11pt)

= Fleet proof of concept

Hello from the shared-memory engine. #lorem(40)`;

function bigDoc(pages) {
  let doc = `#set page(margin: 1cm)
#set text(font: "New Computer Modern", size: 11pt)
= Fleet stress document
`;
  for (let i = 1; i <= pages; i++) {
    doc += `\n== Chapter ${i}\n\n#lorem(80)\n\n#pagebreak()\n`;
  }
  return doc;
}

// Typing in a long document — the cost a writer feels on every
// keystroke. 240 paragraphs of prose (~22 pages, no explicit page breaks):
// each rep appends one paragraph at the end, then changes one character
// inside it and changes it back. The stress doc above does not exercise
// this: it is 40 big `lorem` paragraphs with page breaks between them.
const PROSE =
  "The quick brown fox jumps over the lazy dog while the compiler lays out a page of text that nobody reads. ".repeat(
    3,
  );
const TYPING_PARAGRAPHS = 240;
const appended = (rep) => `\n\nAppended ${rep} of prose. ${PROSE}`;

// Tiny doc used only for the baseline boot probe compile: keeps the
// fresh-compile scenarios genuinely cold (their content and fonts have
// not been touched by boot).
const PROBE_DOC = "= Boot probe\n\nHello.";

let fleet = null;
let fontScanB64 = null;

async function boot(workers) {
  const started = performance.now();
  if (!fontScanB64) {
    const scan = await fetch("/fonts/scan.bin").then((r) => r.arrayBuffer());
    fontScanB64 = await toBase64(new Uint8Array(scan));
  }
  fleet?.dispose();
  fleet = await Fleet.boot({
    coreUrl: "/core/typst_fleet_core_bg.wasm",
    fontScanB64,
    fontBase: "/fonts/files/",
    workers,
  });
  const bootMs = performance.now() - started;
  return { bootMs, ...fleet.metrics() };
}

async function compile(scenario, reps, incremental) {
  const base = scenario === "small" ? SMALL_DOC : bigDoc(40);
  const results = [];
  let text = base;
  for (let rep = 0; rep < reps; rep++) {
    // Incremental mode appends a comment typst has never seen before
    // each rep: the cheapest real edit (the module is evaluated again
    // and every paragraph is a cache hit). Toggling one comment in and
    // out would replay two documents typst has already laid out.
    if (incremental) text += `\n// bench ${rep}`;
    const doc = text;
    const wall0 = performance.now();
    const response = await fleet.call(lastState(), JSON.stringify({
      op: "compile",
      doc,
      path: "main.typ",
    }));
    const wallMs = performance.now() - wall0;
    const parsed = Fleet.parse(response);
    // What page 0 draws — the core hashes it on demand, so the runner can
    // tell that identical recompiles hand out the same document.
    const { hashes } = JSON.parse(await fleet.call(lastState(), JSON.stringify({ op: "fingerprints", pages: [0] })));
    results.push({
      wallMs,
      engineMs: parsed.elapsedMs,
      pageCount: parsed.pageCount,
      page0: hashes?.[0] ?? null,
      diagnostics: parsed.diagnostics?.length ?? -1,
      firstError: parsed.diagnostics?.[0]?.message ?? null,
    });
  }
  return results;
}

async function typing(reps) {
  let text = Array.from(
    { length: TYPING_PARAGRAPHS },
    (_, i) => `Paragraph ${i} of prose. ${PROSE}`,
  ).join("\n\n");
  // The host hands the core its current copy of the file (`sync`): the
  // request an edit actually sends.
  const compile = async () =>
    Fleet.parse(
      await fleet.call(
        lastState(),
        JSON.stringify({ op: "compile", path: "main.typ", sync: [{ path: "main.typ", text }] }),
      ),
    );
  await compile();
  // Per rep: one appended paragraph, then an in-place edit that is
  // reverted again (two compiles; a revert is a fresh edit to typst).
  const appends = [];
  const edits = [];
  let last;
  for (let rep = 0; rep < reps; rep++) {
    let wall0 = performance.now();
    text += appended(rep);
    last = await compile();
    appends.push(performance.now() - wall0);

    wall0 = performance.now();
    const mark = text.length - 2; // inside the last word
    text = text.slice(0, mark) + "x" + text.slice(mark + 1);
    await compile();
    text = text.slice(0, mark) + "." + text.slice(mark + 1);
    last = await compile();
    edits.push(performance.now() - wall0);
  }
  // What the last compile produced: a core that errors on every compile
  // (too old for `sync`) must not pass for a fast one.
  return { appends, edits, pages: last.pageCount, diagnostics: last.diagnostics?.length ?? -1 };
}

// A project file past one answer slot (4 MiB): the answer travels in
// chunks, and typst checks the file it received at the seams.
async function bigFile() {
  const started = performance.now();
  const parsed = Fleet.parse(
    await fleet.call(lastState(), JSON.stringify({ op: "compile", doc: BIG_FILE_DOC, path: "main.typ" })),
  );
  return {
    ms: performance.now() - started,
    pageCount: parsed.pageCount,
    errors: (parsed.diagnostics ?? []).filter((d) => d.severity === "error").map((d) => d.message),
  };
}

function lastState() {
  // One state, created at boot; the binder routes it to its worker.
  return 0;
}

async function memoryMetrics() {
  // Force GC when available (--js-flags=--expose-gc) so the JS heap
  // number reflects live state, not garbage backlog.
  self.gc?.();
  const out = {
    sharedMemoryBytes: fleet?.metrics().sharedMemoryBytes ?? 0,
    uaApi: typeof performance.measureUserAgentSpecificMemory === "function",
    usedJsHeapBytes: performance.memory?.usedJSHeapSize ?? null,
  };
  if (out.uaApi) {
    try {
      const m = await performance.measureUserAgentSpecificMemory();
      out.uaMemoryBytes = m.bytes;
    } catch {
      // Not available in headless builds (needs the UA gating).
    }
  }
  return out;
}

// ---------- JSPI baseline: the mainline engine behind the compat worker ----------
//
// The compat worker (/tw/worker.js) drives the typst-wasm JSPI engine with
// the same op the fleet core performs: a layout-only compile (diagnostics,
// page dims, document hash — `format: "none"` in the worker's recompile).
// Latency is measured wall-clock from request post to the `pages`
// notification, which fires immediately after the compile.

const BASELINE_URL =
  "/tw/worker.js?timing=1&debounce=0" +
  "&fontIndex=/fonts/index.json&fontBase=/fonts/files&fontScan=/fonts/scan.bin" +
  "&core0=/tw/engine/engine.core.wasm&core2=/tw/engine/engine.core2.wasm" +
  "&core3=/tw/engine/engine.core3.wasm&engineWorker=/tw/engine-worker.js";

let baselineWorker = null;
let baselineNextId = 1;
let baselineListeners = new Set();

function baselineListen(fn) {
  baselineListeners.add(fn);
}

async function baselineRequest(name, args) {
  const id = baselineNextId++;
  return new Promise((resolve, reject) => {
    const onResponse = (event) => {
      const data = event.data;
      if (data?.tag === "response" && data.id === id) {
        baselineWorker.removeEventListener("message", onResponse);
        if (data.error) reject(new Error(data.error));
        else resolve(data.response);
      }
    };
    baselineWorker.addEventListener("message", onResponse);
    baselineWorker.postMessage({ tag: "request", id, name, args });
  });
}

async function baselineWaitIdle() {
  return new Promise((resolve) => {
    const onNotify = (event) => {
      const data = event.data;
      if (
        data?.tag === "notification" &&
        data.name === "status" &&
        data.notification?.status === "idle"
      ) {
        baselineWorker.removeEventListener("message", onNotify);
        resolve(data.notification);
      }
    };
    baselineWorker.addEventListener("message", onNotify);
  });
}

async function baselineBoot() {
  baselineWorker?.terminate();
  baselineWorker = new Worker(BASELINE_URL, { name: "baseline-compat", type: "module" });
  baselineNextId = 1;

  const started = performance.now();
  // The compat worker does not acknowledge `init` (it only assigns the
  // role and starts the engine boot in the background); the first
  // `idle` status — after the probe doc compiles — is the observable
  // boot boundary.
  baselineWorker.postMessage({ tag: "init", id: 0 });

  const idlePromise = baselineWaitIdle();
  // Notifications are gated on per-channel subscriptions.
  await baselineRequest("subscribe", { name: "status" });
  await baselineRequest("subscribe", { name: "pages" });
  await baselineRequest("create", { path: "main.typ", data: PROBE_DOC });
  await baselineRequest("setMain", { path: "main.typ" });
  await idlePromise;
  const bootMs = performance.now() - started;
  return { bootMs, includesFirstCompile: true };
}

async function baselineCompile(doc, reps) {
  const results = [];
  // Fresh document: create replaces main.typ and recompiles.
  for (let rep = 0; rep < reps; rep++) {
    const wall0 = performance.now();
    await baselineRequest("create", { path: "main.typ", data: doc });
    await baselineWaitIdle();
    results.push({ wallMs: performance.now() - wall0 });
  }
  return results;
}

async function baselineEdits(scenario, reps) {
  let len = (scenario === "small" ? SMALL_DOC : bigDoc(40)).length;
  const results = [];
  for (let rep = 0; rep < reps; rep++) {
    const wall0 = performance.now();
    // A comment typst has never seen, appended before each rep — the
    // same cheapest real edit as on the fleet side (idle status =
    // compile finished).
    const appended = `\n// bench ${rep}`;
    await baselineRequest("edit", {
      path: "main.typ",
      edits: [{ range: { start: len, end: len }, replacement: appended }],
    });
    await baselineWaitIdle();
    len += appended.length;
    results.push({ wallMs: performance.now() - wall0 });
  }
  return results;
}

async function baselineMemory() {
  const id = baselineNextId++;
  const report = new Promise((resolve) => {
    const onReport = (event) => {
      const data = event.data;
      if (data?.tag === "twMemReport" && data.id === id) {
        baselineWorker.removeEventListener("message", onReport);
        resolve({
          realmWasmBytes: data.realmWasmBytes ?? 0,
          workerHeapBytes: data.workerHeapBytes ?? 0,
          nestedWasmBytes: data.nested?.realmWasmBytes ?? data.nestedRealmWasmBytes ?? 0,
          nestedHeapBytes: data.nested?.workerHeapBytes ?? data.nestedWorkerHeapBytes ?? 0,
        });
      }
    };
    baselineWorker.addEventListener("message", onReport);
  });
  baselineWorker.postMessage({ tag: "twMemProbe", id });
  return report;
}

async function baselineTyping(reps) {
  const results = { appends: [], edits: [] };
  let text = Array.from(
    { length: TYPING_PARAGRAPHS },
    (_, i) => `Paragraph ${i} of prose. ${PROSE}`,
  ).join("\n\n");
  const edit = async (range, replacement) => {
    await baselineRequest("edit", { path: "main.typ", edits: [{ range, replacement }] });
    await baselineWaitIdle();
  };
  await baselineRequest("create", { path: "main.typ", data: text });
  await baselineWaitIdle();
  for (let rep = 0; rep < reps; rep++) {
    let wall0 = performance.now();
    const len = text.length;
    text += appended(rep);
    await edit({ start: len, end: len }, appended(rep));
    results.appends.push({ wallMs: performance.now() - wall0 });

    wall0 = performance.now();
    const mark = text.length - 2;
    await edit({ start: mark, end: mark + 1 }, "x");
    await edit({ start: mark, end: mark + 1 }, text[mark]);
    results.edits.push({ wallMs: performance.now() - wall0 });
  }
  return results;
}

function baselineDispose() {
  baselineWorker?.terminate();
  baselineWorker = null;
  baselineListeners.clear();
}

self.onmessage = async (event) => {
  const data = event.data;
  // NOTE: `self.postMessage` from the page dispatches exactly one message
  // event back to this window — the request itself, not an echo plus the
  // original. The A/B runner marks its requests `__request` so its own
  // in-page listener can skip them; this handler must process them.
  try {
    if (data.type === "boot") {
      const metrics = await boot(data.workers);
      status.textContent = "ready";
      self.postMessage({ type: "booted", id: data.id, metrics });
    } else if (data.type === "compile") {
      const results = await compile(data.scenario, data.reps ?? 1, data.incremental === true);
      self.postMessage({ type: "compiled", id: data.id, results });
    } else if (data.type === "memory") {
      self.postMessage({ type: "memory", id: data.id, metrics: await memoryMetrics() });
    } else if (data.type === "workerInfo") {
      self.postMessage({
        type: "workerInfo",
        id: data.id,
        workerCount: fleet?.metrics().engineWorkers ?? 0,
      });
    } else if (data.type === "baselineBoot") {
      const metrics = await baselineBoot();
      self.postMessage({ type: "baselineBooted", id: data.id, metrics });
    } else if (data.type === "baselineCompile") {
      const doc = data.scenario === "small" ? SMALL_DOC : bigDoc(40);
      const results = await baselineCompile(doc, data.reps ?? 1);
      self.postMessage({ type: "baselineCompiled", id: data.id, results });
    } else if (data.type === "baselineEdits") {
      const results = await baselineEdits(data.scenario ?? "small", data.reps ?? 1);
      self.postMessage({ type: "baselineEdited", id: data.id, results });
    } else if (data.type === "bigfile") {
      self.postMessage({ type: "bigfile", id: data.id, result: await bigFile() });
    } else if (data.type === "typing") {
      const results = await typing(data.reps ?? 1);
      self.postMessage({ type: "typed", id: data.id, results });
    } else if (data.type === "baselineTyping") {
      const results = await baselineTyping(data.reps ?? 1);
      self.postMessage({ type: "baselineTyped", id: data.id, results });
    } else if (data.type === "baselineMemory") {
      const report = await baselineMemory();
      self.postMessage({ type: "baselineMemory", id: data.id, metrics: report });
    } else if (data.type === "baselineDispose") {
      baselineDispose();
      self.postMessage({ type: "baselineDisposed" });
    } else if (data.type === "dispose") {
      fleet?.dispose();
      fleet = null;
      self.postMessage({ type: "disposed", id: data.id });
    } else if (data.type === "debug") {
      self.postMessage({
        type: "debugDump",
        id: data.id,
        dump: fleet?.debugSlots() ?? null,
      });
    }
  } catch (error) {
    self.postMessage({
      type: "error",
      id: data.id,
      message: String(error?.stack ?? error),
    });
  }
};

status.textContent = "client loaded";
