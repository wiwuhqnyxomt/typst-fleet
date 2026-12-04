// Editor-path bench: drives typst-platform's real compiler client
// (TypstWasmCompiler — bundled from the platform checkout) against the
// fleet, headless on deno. Nothing here re-implements the client: its
// workers, host queries and queues run exactly as in the browser, with
// the asset routes it asks for answered by the bench.
//
//   FLEET_PLATFORM=<typst-platform>/packages/frontend \
//   deno run --no-lock --allow-all bench/platform.mjs
//
// (`bun` on PATH bundles the client; REPS tunes the edit loop. For a
// baseline, FLEET_PLATFORM, FLEET_CORE and FLEET_BINDER point the same run
// at an older client, core and runtime.)

import process from "node:process";
import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { BIG_FILE_SIZE, bigFileDoc } from "./bigfile.mjs";
import { CORE, FONTS, ORIGIN, ROOT, waitForServer } from "./paths.mjs";

const REPS = Number(process.env.REPS ?? 20);
/** How many times a project is opened, for the load and first-keystroke medians. */
const LOADS = Number(process.env.LOADS ?? 5);
const PLATFORM =
  process.env.FLEET_PLATFORM ?? join(homedir(), "Downloads/typst-editor/typst-platform/packages/frontend");
const CLIENT = join(PLATFORM, "src/editor/TypstWasmCompiler.ts");
if (!existsSync(CLIENT)) throw new Error(`platform client not found: ${CLIENT} (set FLEET_PLATFORM)`);

const server = spawn(process.execPath, ["run", "--allow-net", "--allow-env", "--allow-read", "bench/server.mjs"], {
  cwd: ROOT,
  stdio: ["ignore", "pipe", "inherit"],
});

// ---------------------------------------------------------------- helpers

const ms = (t0) => +(performance.now() - t0).toFixed(2);
const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)];
const pause = (t) => new Promise((resolve) => setTimeout(resolve, t));
const timed = async (task) => {
  const t0 = performance.now();
  await task();
  return ms(t0);
};
/** The promise, or a rejection naming the wait once it outlives `limit`. */
const within = (promise, limit) =>
  new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`no answer within ${limit / 1000} s`)), limit);
    promise.then(
      (value) => (clearTimeout(timer), resolve(value)),
      (error) => (clearTimeout(timer), reject(error)),
    );
  });

const rows = [];
const row = (label, value, unit = "ms") => rows.push(`  ${label.padEnd(50)} ${String(value).padStart(9)} ${unit}`);

// Worker traffic census (kept out of the timed loops: parsing every
// request would distort them). `accept` is one answered host query — the
// compile thread parked while the main thread worked.
const tally = new Map();
let counting = false;
/** Engine round-trip times (ms) within the phase being measured. */
const engineMs = [];
/** The spellcheck pass each keystroke starts, end to end (ms). */
const spellMs = [];
// A worker's uncaught error ends a deno process outright (in a browser
// the page survives and the compile just never answers). Record it, so
// the check waiting on that worker reports it instead of losing the run.
const workerErrors = [];
const NativeWorker = globalThis.Worker;
globalThis.Worker = class extends NativeWorker {
  constructor(url, options) {
    super(url, options);
    this.addEventListener("error", (event) => {
      workerErrors.push(String(event.message ?? "worker error").split("\n")[0]);
      event.preventDefault();
    });
  }
};

const post = Worker.prototype.postMessage;
Worker.prototype.postMessage = function (message, ...rest) {
  if (counting) {
    let key = message?.type ?? "?";
    if (key === "run" && typeof message.request === "string") key = `op:${JSON.parse(message.request).op}`;
    tally.set(key, (tally.get(key) ?? 0) + 1);
  }
  return post.call(this, message, ...rest);
};
async function census(task, per) {
  tally.clear();
  counting = true;
  let elapsed;
  try {
    elapsed = await timed(task);
    await pause(40); // work the task kicked off asynchronously lands here
  } finally {
    counting = false;
  }
  const traffic = [...tally].sort((a, b) => b[1] - a[1]).map(([key, n]) => `${key}×${+(n / per).toFixed(1)}`);
  const queries = {};
  for (const [key, n] of tally) if (key.startsWith("host:")) queries[key.slice(5)] = n / per;
  return { elapsed, traffic: traffic.join("  "), queries };
}

// A package as the host serves it: one tar.gz of many modules.
function packageTarball(files) {
  const dir = mkdtempSync(join(tmpdir(), "fleet-pkg-"));
  for (const [name, text] of Object.entries(files)) writeFileSync(join(dir, name), text);
  const tgz = `${dir}.tgz`;
  const packed = spawnSync("tar", ["-czf", tgz, "-C", dir, "."], { encoding: "utf8" });
  if (packed.status !== 0) throw new Error(`tar failed: ${packed.stderr}`);
  return readFileSync(tgz);
}

// ------------------------------------------------------------- documents

const NCM = `#set page(margin: 1cm)\n#set text(font: "New Computer Modern", size: 11pt)\n`;
const SMALL = `${NCM}\n= Fleet proof of concept\n\nHello from the shared-memory engine. #lorem(40)`;
// Literal prose (parsing cost, unlike `lorem` which is generated): one
// paragraph is ~600 bytes, so the multi-file scenarios below hold a few
// hundred KB of source in total, like a real package or thesis.
const PARAGRAPH =
  "The quick brown fox jumps over the lazy dog while the compiler lays out a page of text that nobody reads. ";
const prose = (paragraphs) => Array.from({ length: paragraphs }, () => PARAGRAPH.repeat(3).trim()).join("\n\n");

/** One long file plus a helper module. */
function stress(pages) {
  let main = `${NCM}= Fleet stress document\n#import "lib.typ": note\n`;
  for (let i = 1; i <= pages; i++) main += `\n== Chapter ${i}\n\n#lorem(80)\n\n#note[aside ${i}]\n\n#pagebreak()\n`;
  return { main, files: { "lib.typ": `#let note(body) = block(inset: 4pt, stroke: 0.5pt, body)` } };
}

/** A package made of many modules, as its files (the host serves it as
 * one tar.gz; typst reads its manifest to find the entrypoint). */
function packageFiles(modules) {
  const files = {
    "typst.toml": '[package]\nname = "bigpkg"\nversion = "0.1.0"\nentrypoint = "lib.typ"\n',
    "lib.typ": Array.from({ length: modules }, (_, i) => `#import "mod${i}.typ": *`).join("\n"),
  };
  for (let i = 0; i < modules; i++) {
    files[`mod${i}.typ`] = `#let fn${i}(x) = x * ${i}\n#let note${i} = [${prose(6)}]\n`;
  }
  return files;
}

/** A project whose only file imports that package. */
const packageProject = {
  main: `${NCM}\n= Package stress\n\n#import "@preview/bigpkg:0.1.0": fn3, note7\n\n$ fn3(21) $\n\n#note7\n`,
  files: {},
};

/** A main file including many project files. */
function chaptersProject(count) {
  const files = {};
  for (let i = 1; i <= count; i++) files[`chapter${i}.typ`] = `= Chapter ${i}\n\n${prose(9)}\n`;
  const main = `${NCM}\n= Chapters\n\n` + Array.from({ length: count }, (_, i) => `#include "chapter${i + 1}.typ"`).join("\n\n");
  return { main, files };
}

// ----------------------------------------------------------------- setup

// The browser would resolve the client's asset URLs against the editor
// origin; answer the routes it asks for from the bench instead.
globalThis.window = globalThis;
const realFetch = globalThis.fetch;
const SCAN = readFileSync(join(FONTS, "scan.bin"));
const PKG_TGZ = packageTarball(packageFiles(60));
globalThis.fetch = (input, init) => {
  const raw = String(typeof input === "string" || input instanceof URL ? input : input.url);
  if (raw === "/v1/fonts/scan.bin") return Promise.resolve(new Response(SCAN, { status: 200 }));
  if (raw === "https://packages.typst.org/preview/bigpkg-0.1.0.tar.gz") {
    return Promise.resolve(new Response(PKG_TGZ, { status: 200 }));
  }
  if (raw.startsWith("/assets/fonts/")) {
    return realFetch(`${ORIGIN}/fonts/files/${raw.slice("/assets/fonts/".length)}`);
  }
  return realFetch(input, init);
};

async function coreId() {
  const bytes = readFileSync(join(CORE, "typst_fleet_core_bg.wasm"));
  const digest = new Uint8Array(await crypto.subtle.digest("SHA-256", bytes));
  const hex = [...digest.slice(0, 6)].map((byte) => byte.toString(16).padStart(2, "0")).join("");
  return `${(bytes.length / 1048576).toFixed(1)} MB sha256:${hex}`;
}

/** The platform's compiler class, once its bundle is loaded. */
let CompilerClass;

/** The client under measurement (see `freshCompiler`). */
let compiler;

/** Spellcheck passes that ran to the end, across every client instance. */
let passes = 0;
/** Resolves once a spellcheck pass has run to the end since `after`. */
const settled = async (after) => {
  while (passes <= after) await pause(10);
};

/** Everything the bench observes about one client instance. */
function instrument(compiler) {
  const callEngine = compiler.callEngine.bind(compiler);
  // Each host query is read from the slot it arrived in; the same bytes
  // name it in the census (`host:<kind>`).
  const answerQuery = compiler.answerQuery.bind(compiler);
  compiler.answerQuery = async (slot, workerIndex = 0) => {
    if (counting) {
      const memory = workerIndex === 1 ? compiler.ideMemory : compiler.memory;
      const layout = workerIndex === 1 ? compiler.ideLayout : compiler.layout;
      const base = layout.base + slot * layout.slotSize;
      const len = new DataView(memory.buffer).getUint32(base + layout.reqLenOff, true);
      const request = new Uint8Array(new Uint8Array(memory.buffer, base + layout.reqOff, len));
      const { kind } = JSON.parse(new TextDecoder().decode(request));
      tally.set(`host:${kind}`, (tally.get(`host:${kind}`) ?? 0) + 1);
    }
    return answerQuery(slot, workerIndex);
  };
  // The raw message round trip (client → worker → client), apart from
  // what the client does around it.
  const roundtrip = compiler.roundtrip.bind(compiler);
  const wire = [];
  compiler.roundtrip = async (...args) => {
    const t0 = performance.now();
    const reply = await roundtrip(...args);
    wire.push(performance.now() - t0);
    return reply;
  };
  compiler.callEngine = async (...args) => {
    const t0 = performance.now();
    const wireBefore = wire.length;
    const result = await callEngine(...args);
    const took = performance.now() - t0;
    const onTheWire = wire.slice(wireBefore).reduce((sum, value) => sum + value, 0);
    engineMs.push(took);
    // TRACE=1: every engine call as it happens (the census below only counts).
    if (process.env.TRACE) {
      const brief = result?.data
        ? { entries: result.data.length }
        : result?.pageCount !== undefined
          ? { engineMs: result.elapsedMs, pages: result.pageCount }
          : result;
      console.log(`      ${args[0]}@w${args[2] ?? 0} ${took.toFixed(2)} ms (on the wire ${onTheWire.toFixed(2)}) ${JSON.stringify(brief).slice(0, 110)}`);
    }
    return result;
  };
  // SPELL=0 measures the compile path without the client's spellcheck pass.
  // The pass an edit starts runs on the main thread next to the compile:
  // time only passes that ran to the end (a newer one supersedes the rest).
  const runSpellcheck = compiler.runSpellcheck.bind(compiler);
  compiler.runSpellcheck = async (...args) => {
    const own = compiler.spellcheckSeq + 1;
    const t0 = performance.now();
    await runSpellcheck(...args);
    if (compiler.spellcheckSeq === own) {
      spellMs.push(performance.now() - t0);
      passes++;
    }
  };
  compiler.setSpellcheckAsk((word) => !/bench/.test(word));
  compiler.configureSpellCheckEarly(process.env.SPELL !== "0", []);
}

/** A client of its own, with idle engines: a load is only cold, and the
 * keystroke after it only a first one, in an engine that has just booted. */
async function freshCompiler() {
  compiler?.destroy();
  compiler = new CompilerClass();
  instrument(compiler);
  await compiler.whenReady();
}

/** A keystroke typst has never seen: a unique word typed at the very end
 * of the document. The first one opens a paragraph of its own, which is
 * valid wherever a document ends (after an `#include` line, a bare word
 * would not be). (Toggling between two known texts measures a
 * whole-document cache hit, not an edit.) */
let typed = 0;
const TYPED = (first = false) => `${first ? "\n\n" : " "}w${++typed}`;
const insertAt = (text, replacement) => [{ range: { start: text.length, end: text.length }, replacement }];

/** The editor's steady state per keystroke: an edit (the client compiles
 * and re-spellchecks), then the highlight refresh for the new text. */
async function keystroke(text) {
  const token = TYPED();
  await compiler.applyEdits("main.typ", insertAt(text, token));
  await compiler.highlight("main.typ", text + token);
}

/** Behaviour the numbers must not be read without. */
const checks = [];
function check(label, actual, expected) {
  const ok = JSON.stringify(actual) === JSON.stringify(expected);
  checks.push(ok);
  row(`  ${ok ? "ok  " : "FAIL"} ${label}`, ok ? "" : `— got ${JSON.stringify(actual)}`, "");
}

async function scenario(name, project) {
  rows.push(name);
  const filesOf = (main) =>
    [...Object.entries(project.files), ["main.typ", main]].map(([file, content]) => ({ name: file, content }));

  /** One keystroke at the very end of `text`: the edit (the client
   * compiles and re-spellchecks), then the highlight refresh. */
  const type = async (text, first) => {
    const token = TYPED(first);
    const before = engineMs.length;
    const spellBefore = spellMs.length;
    const edit = await timed(() => compiler.applyEdits("main.typ", insertAt(text, token)));
    const engine = +engineMs.slice(before).reduce((sum, value) => sum + value, 0).toFixed(2);
    const highlight = process.env.NOHIGHLIGHT ? 0 : await timed(() => compiler.highlight("main.typ", text + token));
    const spell = +spellMs.slice(spellBefore).reduce((sum, value) => sum + value, 0).toFixed(2);
    return { text: text + token, edit, engine, highlight, spell };
  };

  // A load and the first keystroke after it are one sample each, and a
  // single sample wanders several-fold: open the project LOADS times, each
  // in an engine that has just booted, and take medians. The census is of
  // the first load, where fonts and packages are still to be fetched.
  const loads = [];
  const firsts = [];
  let traffic;
  let queries;
  let text;
  for (let load = 0; load < LOADS; load++) {
    if (load > 0) await freshCompiler();
    const main = `// load ${load}\n${project.main}`;
    const open = () => compiler.loadProject(filesOf(main), "main.typ");
    if (load === 0) {
      const counted = await census(open, 1);
      ({ traffic, queries } = counted);
      loads.push(counted.elapsed);
    } else {
      loads.push(await timed(open));
    }
    await pause(400); // what loading kicked off asynchronously (spellcheck) settles first
    const typed = await type(main, true);
    firsts.push(typed.edit);
    text = typed.text;
  }

  // Every keystroke is new text, as in a real editing session.
  const keys = [];
  for (let i = 0; i < REPS; i++) {
    const typed = await type(text, false);
    keys.push(typed);
    text = typed.text;
  }
  const p50 = (key) => median(keys.map((k) => k[key]));

  row(`  load → compiled (median of ${LOADS} cold loads)`, median(loads));
  row("  loadProject: worker traffic (first load)", traffic, "");
  if (name.startsWith("package")) check("a package is one host query", queries.package ?? 0, 1);
  row(`  first keystroke (median of ${LOADS} fresh engines)`, median(firsts));
  row("  applyEdits p50 (edit → compiled)", p50("edit"));
  row("  … of which engine round trips, summed p50", p50("engine"));
  if (process.env.SAMPLES) row("  … raw engine ms per keystroke", keys.map((k) => k.engine).join(" "), "");
  row("  highlight p50", p50("highlight"));
  if (process.env.SPELL !== "0") row("  spellcheck pass p50 (started by the edit)", p50("spell"));

  const perKeystroke = await census(() => keystroke(text), 1);
  row("  per keystroke: worker traffic", perKeystroke.traffic, "");

  row("  pages", compiler.getPages().length, "");
  const diagnostics = compiler.getDiagnostics();
  row(
    "  diagnostics",
    diagnostics.length + (diagnostics.find((d) => d.severity === "error") ? ` — ${diagnostics[0].message}` : ""),
    "",
  );
  // A failing compile is cheap: a fast number must not be one.
  check("no compile errors", diagnostics.filter((d) => d.severity === "error").length, 0);
  await compiler.renderPage(0, 2); // warm the rasterizer; the steady state is what edits pay
  const page = await compiler.renderPage(0, 2);
  row(`  renderPage(0, zoom 2) — ${page.width}x${page.height}`, await timed(() => compiler.renderPage(0, 2)));
  rows.push("");
}

// Watchdog: a wedged worker must not hang the run.
setTimeout(() => {
  console.error("[watchdog] platform bench exceeded 4 minutes");
  process.exit(70);
}, 4 * 60 * 1000).unref();

try {
  await waitForServer(`${ORIGIN}/`);
  const bundle = join(mkdtempSync(join(tmpdir(), "fleet-platform-")), "client.mjs");
  const built = spawnSync("bun", ["build", CLIENT, "--bundle", "--format=esm", "--target=browser", `--outfile=${bundle}`], {
    encoding: "utf8",
  });
  if (built.status !== 0) throw new Error(`bun build failed:\n${built.stderr}`);
  const { TypstWasmCompiler } = await import(pathToFileURL(bundle).href);

  for (const [key, path] of Object.entries({
    CORE_URL: "/core/typst_fleet_core_bg.wasm",
    ENGINE_WORKER_URL: "/binder/engine-worker.js",
    ACCEPTOR_URL: "/binder/acceptor.js",
    FONT_SCAN_URL: "/fonts/scan.bin",
    PACKAGE_INDEX_URL: "/nope/index.json",
    LOCAL_PACKAGE_INDEX_URL: "/nope/local.json",
  })) {
    TypstWasmCompiler[key] = ORIGIN + path;
  }

  CompilerClass = TypstWasmCompiler;
  row("boot (wasm → 2 engines, 2 acceptors, state)", await timed(freshCompiler));

  await scenario("small", { main: SMALL, files: {} });
  await scenario("40 pages + lib.typ", stress(40));
  await scenario("package: 60 modules", packageProject);
  await scenario("40 included chapters", chaptersProject(40));

  // Spellcheck is the client's own pass, started again by every edit. It
  // keeps its work per file, so check the report file by file.
  if (process.env.SPELL !== "0") {
    rows.push("spellcheck (a word starting with zz counts as misspelled)");
    compiler.setSpellcheckAsk((word) => !/^zz/.test(word));
    const misspelled = (path) => compiler.getMisspellings(path).map((m) => m.message);
    const chapter = "= Chapter\n\nAn zzalpha sits in an included file.\n";
    const main = `${NCM}= Main\n\nA zzbeta sits in the main file.\n\n#include "chapter.typ"\n`;
    // Loading schedules a pass of its own; read reports once it has run.
    const loadedAt = passes;
    await compiler.loadProject([{ name: "chapter.typ", content: chapter }, { name: "main.typ", content: main }], "main.typ");
    await settled(loadedAt);
    check("a misspelling in the main file is reported", misspelled("main.typ"), ["zzbeta"]);
    check("a misspelling in an included file is reported", misspelled("chapter.typ"), ["zzalpha"]);
    // An edit starts a pass itself.
    const edited = async (task) => {
      const at = passes;
      await task();
      await settled(at);
    };
    await edited(() => compiler.syncFile("chapter.typ", chapter.replace("zzalpha", "alpha")));
    check("a corrected word stops being reported", misspelled("chapter.typ"), []);
    check("… while the other file's report stands", misspelled("main.typ"), ["zzbeta"]);
    await compiler.configureSpellCheck(true, ["zzbeta"]);
    check("a personal-dictionary entry silences its word", misspelled("main.typ"), []);
    await edited(() => compiler.applyEdits("main.typ", insertAt(main, " A zzgamma follows.")));
    check("a word typed later is reported", misspelled("main.typ"), ["zzgamma"]);
    await compiler.configureSpellCheck(false, []);
    check("switched off, nothing is reported", misspelled(), []);
    rows.push("");
  }

  // The engine warms itself once idle after boot: it compiles a throwaway
  // document, so that a document opened later does not pay for the
  // engine's first fonts and its first run through typst's code (on the
  // core alone: 3.5 ms whatever the document, where the same document's
  // next compile takes 1.3). A document that arrives at once is that
  // first compile instead, and does not queue behind the warm-up.
  rows.push("the warm-up at boot");
  {
    const loads = { atOnce: [], afterIdle: [] };
    let idleTraffic = "";
    let atOnceTraffic = "";
    for (let rep = 0; rep < 5; rep++) {
      // Alternating, so that drift over the run falls on neither.
      for (const mode of rep % 2 ? ["afterIdle", "atOnce"] : ["atOnce", "afterIdle"]) {
        await freshCompiler();
        if (mode === "afterIdle") idleTraffic ||= (await census(() => pause(450), 1)).traffic;
        const opened = await census(() => compiler.loadProject([{ name: "main.typ", content: SMALL }], "main.typ"), 1);
        if (mode === "atOnce") atOnceTraffic ||= opened.traffic;
        loads[mode].push(opened.elapsed);
      }
    }
    row("  load → compiled: opened at once", median(loads.atOnce));
    row("  … opened after a moment of idleness", median(loads.afterIdle));
    row("  what the engine did while idle", idleTraffic, "");
    check("once idle after boot, the engine compiles a throwaway document", /(^|\s)op:compile×1(\s|$)/.test(idleTraffic), true);
    check("… and a document opened at once does not queue behind it", /(^|\s)op:compile×1(\s|$)/.test(atOnceTraffic), true);
    check(
      `… so a document opened later compiles faster (${median(loads.afterIdle).toFixed(1)} ms against ${median(loads.atOnce).toFixed(1)} ms)`,
      median(loads.afterIdle) < median(loads.atOnce),
      true,
    );
  }

  // A project file far larger than an answer slot (4 MiB), read back by
  // typst and checked at the chunk seams. Such a file used to run past
  // the slot: the acceptor died and the compile never answered — which is
  // why this one is bounded in time.
  rows.push("a file past the slot size (5 MiB + 123 bytes)");
  const big = new Uint8Array(BIG_FILE_SIZE);
  for (let i = 0; i < big.length; i++) big[i] = i % 251;
  const whole = bigFileDoc("big.bin");
  let answered = true;
  try {
    await within(
      compiler.loadProject([{ name: "big.bin", content: big }, { name: "main.typ", content: whole }], "main.typ"),
      10000,
    );
  } catch (error) {
    answered = String(error?.message ?? error);
    if (workerErrors.length > 0) answered += ` — a worker died: ${workerErrors[0]}`;
  }
  check("… its compile is answered", answered, true);
  if (answered === true) {
    await pause(50); // the diagnostics land with the compile's answer
    check("… and typst reads it whole, byte for byte", compiler.getDiagnostics().filter((d) => d.severity === "error"), []);
    check("… and lays the document out", compiler.getPages().length, 1);
  }

  // The engine recovers from an aborted core without a page reload. The
  // core aborts on panic; the client rebuilds the engine — a new memory,
  // since the abort may have interrupted the allocator every engine on it
  // shares, a new acceptor, worker and state — and hands the project over
  // again from what it holds. A few aborts in a row and it gives up with
  // `crashed` instead of rebuilding for ever; that is checked last, as it
  // leaves the compiler dead.
  {
    rows.push("recovery from an aborted core");
    const main = `${NCM}= Recovery\n\nBefore the crash.\n`;
    await compiler.loadProject([{ name: "main.typ", content: main }], "main.typ");
    const pagesBefore = compiler.getPages().length;
    const events = [];
    compiler.on("recovered", () => events.push("recovered"));
    compiler.on("crashed", () => events.push("crashed"));
    // A core without the `crash` op answers without crashing: nothing to test.
    const probe = await compiler.callEngine("crash").then(
      () => "answered",
      (error) => String(error?.message ?? error),
    );
    if (probe === "answered") {
      row("  (this core has no `crash` op: recovery not testable)", "", "");
    } else {
      check("… is reported by the call that found it", /crash requested/.test(probe), true);
      await compiler.applyEdits("main.typ", insertAt(main, "\n\nTyped after the crash."));
      await compiler.renderPage(0, 2);
      check("… is recovered from without a page reload", events, ["recovered"]);
      check("… and the document compiles again", compiler.getDiagnostics().filter((d) => d.severity === "error"), []);
      check("… with its pages back", compiler.getPages().length, pagesBefore);
    }
  }
  {
    // A document's first edit adds its second layout: what the document
    // is, not growth worth a rebuild. The backstop's footprint is raised
    // once by the first compile after a load that laid something out
    // (the answer's `same` says which), so with the threshold lowered
    // this edit must not rebuild the engine.
    rows.push("a document's first edit");
    compiler.constructor.REBUILD_GROWTH = 24 * 1048576;
    const project = chaptersProject(130);
    await compiler.loadProject(
      [...Object.entries(project.files), ["main.typ", project.main]].map(([name, content]) => ({ name, content })),
      "main.typ",
    );
    const footprint = compiler.memory.buffer.byteLength;
    const reasons = [];
    compiler.on("recovered", (event) => reasons.push(event.message));
    await compiler.applyEdits("main.typ", insertAt(project.main, "\n\nTyped into the prose. "));
    const grew = compiler.memory.buffer.byteLength - footprint;
    await pause(300);
    check(`… adds the document's second layout (+${(grew / 1048576).toFixed(0)} MiB, past the lowered limit)`, grew > 24 * 1048576, true);
    check("… which is not taken for growth worth a rebuild", reasons, []);
    row(`  memory: ${(footprint / 1048576).toFixed(0)} MiB after load, +${(grew / 1048576).toFixed(0)} MiB after the first edit, no rebuild`, "", "");
  }
  {
    // The memory backstop: an engine whose memory outgrows its footprint
    // after a load is rebuilt on the same path. The threshold is lowered
    // for the test; what grows the memory is comment keystrokes on a
    // project of many included files (each re-evaluates every file).
    rows.push("the memory backstop");
    compiler.constructor.REBUILD_GROWTH = 24 * 1048576;
    const project = chaptersProject(40);
    await compiler.loadProject(
      [...Object.entries(project.files), ["main.typ", project.main]].map(([name, content]) => ({ name, content })),
      "main.typ",
    );
    const footprint = compiler.memory.buffer.byteLength;
    const reasons = [];
    compiler.on("recovered", (event) => reasons.push(event.message));
    let after = project.main;
    for (let k = 0; k < 60 && !reasons.includes("memory"); k++) {
      const note = `\n\n// note ${k}`;
      await compiler.applyEdits("main.typ", insertAt(after, note));
      after += note;
    }
    await pause(300);
    check("… an engine whose memory outgrows its footprint is rebuilt", reasons[0], "memory");
    check("… on a new, smaller memory", compiler.memory.buffer.byteLength <= footprint, true);
    check("… and the document still compiles", compiler.getDiagnostics().filter((d) => d.severity === "error"), []);
    row(`  memory: ${(footprint / 1048576).toFixed(0)} MiB after load → rebuilt at the limit → ${(compiler.memory.buffer.byteLength / 1048576).toFixed(0)} MiB`, "", "");
  }
  {
    // A compile that aborts the core every time it runs. Each rebuild is
    // followed by the compile it was for, so nothing answers in between:
    // rebuilt three times, then given up on — not rebuilt for ever.
    const events = [];
    compiler.on("recovered", () => events.push("recovered"));
    compiler.on("crashed", () => events.push("crashed"));
    compiler.compileCurrent = async () => {
      await compiler.callEngine("crash");
    };
    await compiler.syncFile("main.typ", "= A compile that aborts the core").catch(() => {});
    await pause(300);
    check(
      "… and a core that aborts on every compile is given up on, not rebuilt for ever",
      events,
      ["recovered", "recovered", "recovered", "crashed"],
    );
  }

  const revision = spawnSync("git", ["rev-parse", "--short", "HEAD"], { cwd: ROOT, encoding: "utf8" }).stdout.trim();
  console.log(`\n===== editor path: platform client × fleet core ${await coreId()} (revision ${revision}, reps ${REPS}) =====`);
  console.log(rows.join("\n"));
  console.log(`checks: ${checks.filter(Boolean).length}/${checks.length} passed`);
  if (checks.includes(false)) {
    console.log("PLATFORM-CHECK-FAIL");
    process.exitCode = 1;
  }
} catch (error) {
  console.log("PLATFORM-BENCH-FAIL:", String(error?.stack ?? error).slice(0, 1200));
  process.exitCode = 1;
} finally {
  compiler?.destroy();
  server.kill();
}
process.exit(process.exitCode ?? 0);
