// Headless fleet smoke test — no browser. deno's workers share memory and
// park on futexes exactly like Chrome's, so the deployed runtime (binder +
// engine worker + acceptor) boots and compiles against the built core
// through the same bench server the browser runs use.
//
// Checks the protocol contract the editor client relies on:
//   deno run --no-lock --allow-net --allow-import --allow-run --allow-env bench/headless.mjs

import process from "node:process";
import { spawn } from "node:child_process";
import { BIG_FILE_DOC } from "./bigfile.mjs";
import { ORIGIN, ROOT, waitForServer } from "./paths.mjs";

const DOC = `#set page(margin: 1cm)
#set text(font: "New Computer Modern", size: 11pt)

= Fleet proof of concept

Hello from the shared-memory engine. #lorem(40)`;

const EDITED = `${DOC}

Flot is misspelled on porpuse here.

== Second section

#lorem(10)`;

const base64 = (bytes) => {
  let out = "";
  for (let i = 0; i < bytes.length; i += 0x8000) {
    out += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  }
  return btoa(out);
};

const server = spawn(process.execPath, ["run", "--allow-net", "--allow-env", "--allow-read", "bench/server.mjs"], {
  cwd: ROOT,
  stdio: ["ignore", "pipe", "inherit"],
});

const failures = [];
/** One named assertion; the run fails if any is false. */
function check(condition, what) {
  console.log(`${condition ? "  ok  " : " FAIL "} ${what}`);
  if (!condition) failures.push(what);
}

let fleet;
try {
  await waitForServer(`${ORIGIN}/`);
  const fontScanB64 = base64(new Uint8Array(await (await fetch(`${ORIGIN}/fonts/scan.bin`)).arrayBuffer()));
  const { Fleet } = await import(`${ORIGIN}/binder/fleet.mjs`);

  const started = performance.now();
  fleet = await Fleet.boot({
    coreUrl: `${ORIGIN}/core/typst_fleet_core_bg.wasm`,
    fontScanB64,
    fontBase: `${ORIGIN}/fonts/files/`,
    workers: 3,
  });
  console.log(`BOOT ${JSON.stringify(fleet.metrics())} wall=${(performance.now() - started).toFixed(1)}ms`);

  // The raw wire: `call` is what the client's round trip resolves to. A
  // wedged engine must be reported, not waited for.
  const within = (ms, promise) =>
    new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`no reply within ${ms} ms: the engine is wedged`)), ms);
      promise.then(
        (value) => {
          clearTimeout(timer);
          resolve(value);
        },
        (error) => {
          clearTimeout(timer);
          reject(error);
        },
      );
    });
  const raw = (request, text) =>
    within(10_000, fleet.call(0, typeof request === "string" ? request : JSON.stringify(request), text));
  const call = async (request, text) => Fleet.parse(await raw(request, text));
  const sync = (text, extra = {}) => ({ op: "compile", path: "main.typ", sync: [{ path: "main.typ", text }], ...extra });

  let wall = performance.now();
  const first = await call(sync(DOC));
  console.log(`COMPILE wall=${(performance.now() - wall).toFixed(1)}ms engine=${first.elapsedMs}ms pages=${first.pageCount}`);
  check(first.pageCount > 0 && !(first.diagnostics ?? []).some((d) => d.severity === "error"), "compile with the file handed over (`sync`)");
  // Wherever a request takes text — a `sync` entry's, an op's `doc` —
  // it may take `{"staged": i}` instead: the bytes the host holds,
  // staged before the request and referred to by index. Nothing is then
  // escaped into JSON and parsed back out, which for a single large file
  // was 5 ms per MiB on every keystroke. The request takes what it
  // refers to; the rest is dropped with it.
  const bytes = new TextEncoder().encode(DOC);
  const stagedDoc = await call({ op: "compile", path: "main.typ", sync: [{ path: "main.typ", text: { staged: 0 } }] }, [bytes, bytes]);
  check(stagedDoc.pageCount === first.pageCount && stagedDoc.error === undefined, "a file staged as bytes compiles the same");
  const leftOver = await call({ op: "compile", path: "main.typ", sync: [{ path: "main.typ", text: { staged: 1 } }] });
  check(
    leftOver.error === "no text staged at 1" && leftOver.crashed === undefined,
    "… what a request does not take is dropped, and asking for it is the host's error, not a crash",
  );
  check((await call({ op: "outline" })).entries?.length === 1, "… and the engine keeps answering");

  const marks = await call({ op: "fingerprints", pages: [0, 1] });
  check(
    /^[0-9a-f]{32}$/.test(marks.hashes?.[0] ?? "") && marks.hashes?.[1] === null,
    "fingerprints: one per page asked for, and null past the end of the document",
  );
  check(Array.isArray(first.outline?.entries) && first.outline.entries.length === 1, "compile carries the outline (no second round trip)");
  const sansOutline = await call({ ...sync(DOC), outline: false });
  check(
    sansOutline.outline == null && sansOutline.pageCount === first.pageCount,
    "… and omits it when the host says `outline: false`, for its own debounced `outline` op",
  );

  const second = await call(sync(EDITED));
  const secondMarks = await call({ op: "fingerprints", pages: [0] });
  const again = await call(sync(EDITED));
  check(second.outline?.entries?.length === 2, "outline follows the edit");
  check(
    (await call({ op: "fingerprints", pages: [0] })).hashes?.[0] === secondMarks.hashes?.[0],
    "an identical recompile answers identical fingerprints",
  );

  // The editor's IDE path: the file's text rides along, no compile involved.
  const highlight = await call({ op: "highlight", path: "main.typ", doc: EDITED });
  check(Array.isArray(highlight.data) && highlight.data.length >= 6, "highlight with an inline document");
  const words = await call({ op: "spellcheck-tokenize", path: "main.typ", doc: EDITED });
  check(Array.isArray(words.data) && words.data.length >= 2, "spellcheck-tokenize with an inline document");

  const profiled = await call(sync(EDITED, { profile: true }));
  // Every compile runs the `compile` scope: a profile without it is an
  // empty one, and the core reads these counts to decide what ages its
  // cache (an empty profile there once meant that nothing ever did).
  check(profiled.profile?.compile === 1, "profile answers timing-scope counts (and never an empty profile)");
  console.log(`PROFILE ${JSON.stringify(profiled.profile)}`);

  // A malformed request is host input: reported, and the engine keeps
  // answering (it used to panic and wedge this worker for good).
  const bad = Fleet.parse(await raw("{not json"));
  check(bad.crashed === true && typeof bad.error === "string", "a malformed request is reported as an error");
  const after = await call({ op: "outline" });
  check(after.entries?.length === 2, "the engine still answers after a malformed request");
  check(Fleet.parse(await raw(sync(EDITED))).pageCount === second.pageCount, "… and still compiles");

  // Memory is bounded. typst never evicts its memo cache, so the core has
  // to: each compile used to leave a whole document layout behind.
  const heap = () => fleet.metrics().sharedMemoryBytes;
  let long = DOC;
  await call(sync(long));
  const growth = [];
  for (let rep = 0; rep < 36; rep++) {
    const before = heap();
    long += `\n\nAppended paragraph ${rep}. #lorem(12)`;
    await call(sync(long));
    growth.push(heap() - before);
  }
  // Retaining CACHE_GENERATIONS old results is by design; past that the
  // heap holds still.
  const steady = growth.slice(-12).reduce((sum, bytes) => sum + bytes, 0) / 12;
  check(steady < 256 * 1024, `the heap holds still across fresh compiles (${(steady / 1024).toFixed(0)} KiB per compile over the last 12)`);

  // Only a compile that produces a new document ages the cache. A compile
  // answered from the cache never looks up the entries beneath that hit,
  // so aging them there threw a layout away that was in full use: a few
  // keystrokes inside comments (or inside a construct that stays invalid
  // until it closes), then one in the prose — and the prose was laid out
  // from nothing. Each line here is a paragraph of its own.
  const PROSE = "The quick brown fox jumps over the lazy dog while the compiler lays out a page of text that nobody reads. ".repeat(3).trim();
  let book = Array.from({ length: 60 }, (_, i) => `Paragraph ${i} of prose. ${PROSE}`).join("\n\n");
  // What the next compile in the prose lays out, with its timing scopes.
  const laidOut = async (text) => {
    const r = await call(sync(text, { profile: true }));
    const scopes = Object.entries(r.profile ?? {}).filter(([scope, count]) => count > 0 && scope !== "compile");
    return { linebreaks: r.profile?.linebreak_simple ?? -1, report: scopes.map(([scope, count]) => `${scope}:${count}`).join(" ") };
  };
  await call(sync(book));
  for (let k = 0; k < 5; k++) await call(sync((book += `\n\n// note ${k}`)));
  let next = await laidOut(book.replace("Paragraph 30 of prose.", "Paragraph 30 of x."));
  console.log(`  after five in comments: ${next.report}`);
  check(next.linebreaks >= 1 && next.linebreaks <= 2, `an edit in the prose, after five in comments, re-lays out its own paragraph (${next.linebreaks} linebreaks)`);
  // A construct that stays invalid until it closes: its keystrokes are
  // prefixes of the final text, so each differs from the last only at its
  // end. (Two changes far apart in one sync re-parse what lies between
  // them: a property of handing typst one text, not of the cache.)
  const closed = `${book}\n\n#for x in (1, 2) [Loops #x. ]`;
  for (let cut = 5; cut >= 1; cut--) await call(sync(closed.slice(0, closed.length - cut * 6)));
  next = await laidOut(closed);
  console.log(`  after five failed compiles: ${next.report}`);
  check(
    next.linebreaks >= 1 && next.linebreaks <= 4,
    `… and after five compiles that failed while a construct was being typed, closing it lays out only what it adds (${next.linebreaks} linebreaks)`,
  );

  // Idle compiles cannot simply never trim. On a project of many included
  // files each compile re-evaluates every included file, idle or not, and
  // what that retains only a trim frees: untrimmed, 300 comment keystrokes
  // took the engine to its 1 GiB ceiling. An idle compile is trimmed by
  // how far the memory has grown since the last trim, so a long stretch
  // plateaus — about 365 MiB over the working set on this project —
  // whatever its shape (a first budget counted timing events instead,
  // which cannot tell one large file from forty small ones: 150 such
  // keystrokes kept 910 MiB). The client's memory backstop is what bounds
  // such a plateau in absolute terms; that is the editor-path bench's.
  {
    const chapters = {};
    for (let i = 1; i <= 40; i++) chapters[`chapter${i}.typ`] = `= Chapter ${i}\n\n${Array.from({ length: 9 }, () => PROSE).join("\n\n")}\n`;
    let withIncludes = `= Chapters\n\n` + Array.from({ length: 40 }, (_, i) => `#include "chapter${i + 1}.typ"`).join("\n\n");
    await call(sync(withIncludes, { sync: [...Object.entries(chapters), ["main.typ", withIncludes]].map(([path, text]) => ({ path, text })) }));
    const before = heap();
    for (let k = 0; k < 150; k++) await call(sync((withIncludes += `\n\n// note ${k}`)));
    const grew = heap() - before;
    check(grew < 512 * 1048576, `150 keystrokes in a comment on a 40-chapter project plateau under 512 MiB (${(grew / 1048576).toFixed(0)} MiB)`);
  }

  // A large engine keeps one generation. typst memoizes the layout of the
  // whole document, and no later compile looks that up again (a hit needs
  // the content hash, which each edit changes), so with two generations
  // the engine held three documents while the user typed — 260 pages
  // settled at 590 MiB, and the 1 GiB ceiling was in sight at 450. Past
  // 128 MiB an engine holds the document in use and the last compile's
  // own output: the first edit that lays something out grows the memory
  // once, and the next one does not. The memory never shrinks, so this
  // runs on a fresh engine. An idle compile is a hit on the document,
  // which keeps the previous one alive through one more edit; that is
  // bounded too, and checked separately.
  fleet.dispose();
  fleet = await Fleet.boot({
    coreUrl: `${ORIGIN}/core/typst_fleet_core_bg.wasm`,
    fontScanB64,
    fontBase: `${ORIGIN}/fonts/files/`,
    workers: 3,
  });
  {
    const MiB = 1048576;
    let large = Array.from({ length: 3600 }, (_, i) => `Paragraph ${i} of prose. ${PROSE}`).join("\n\n");
    const loaded = await call(sync(large));
    const edit = (i) => call(sync((large = large.replace(`Paragraph ${i} of prose.`, `Paragraph ${i} of x.`))));
    const after = { load: heap() };
    await edit(1200);
    after.firstEdit = heap();
    await edit(2400);
    after.secondEdit = heap();
    for (const i of [300, 900, 1500, 2100, 2700, 3300]) await edit(i);
    after.eighthEdit = heap();
    const grew = (from, to) => ((after[to] - after[from]) / MiB).toFixed(0);
    const steps = () =>
      [...Object.entries(after)].map(([step, bytes]) => `${step} ${(bytes / MiB).toFixed(0)} MiB`).join(", ");
    console.log(`  a ${loaded.pageCount}-page document: ${steps()}`);
    check(
      loaded.pageCount > 250 && after.secondEdit - after.firstEdit < 64 * MiB && after.eighthEdit - after.firstEdit < 64 * MiB,
      `a large document holds one generation while typing (first edit +${grew("load", "firstEdit")} MiB, second +${grew("firstEdit", "secondEdit")}, eighth +${grew("firstEdit", "eighthEdit")})`,
    );
    check((await call(sync(large))).same === true, "a compile that changes nothing answers `same`");
    await edit(600);
    after.idleThenEdit = heap();
    console.log(`  … then an idle compile and an edit: ${steps()}`);
    check(
      after.idleThenEdit - after.eighthEdit < 1.5 * (after.firstEdit - after.load),
      `an idle compile keeps the previous document through one edit, and no more (+${grew("eighthEdit", "idleThenEdit")} MiB, where its layout is ${grew("load", "firstEdit")})`,
    );
    // The economical trim must not cost a host that exports: a compile
    // that switches target keeps the layout it left.
    await call({ op: "compile-html", path: "main.typ" });
    next = await laidOut(large.replace("Paragraph 300 of x.", "Paragraph 300 of y."));
    console.log(`  after an HTML export: ${next.report}`);
    check(next.linebreaks >= 1 && next.linebreaks <= 2, `… and an HTML export leaves the paged layout warm (${next.linebreaks} linebreaks)`);
  }

  // A project file past one answer slot (4 MiB) is read whole: its answer
  // travels in chunks. (It used to run past the slot and kill the
  // acceptor, after which nothing ever answered — `raw` bounds the wait.)
  // The binder fetches a project file by its bare path, which a page's
  // URL resolves in a browser: answer it from the bench server here.
  const fetchFromServer = globalThis.fetch;
  globalThis.fetch = (input, init) =>
    String(input).startsWith("big/") ? fetchFromServer(`${ORIGIN}/${input}`) : fetchFromServer(input, init);
  const big = await call(sync(BIG_FILE_DOC));
  check(
    big.pageCount === 1 && !(big.diagnostics ?? []).some((d) => d.severity === "error"),
    "a file past the slot size is read whole",
  );

  // `crash` aborts the engine, for a host to test its recovery: the call
  // is answered `crashed` with the engine's reason, the state it ran is
  // gone, and the worker says so instead of hanging.
  const killed = Fleet.parse(await raw({ op: "crash" }));
  check(
    killed.crashed === true && /crash requested/.test(String(killed.error)),
    "a `crash` op is answered as crashed, with the engine's reason",
  );
  check(Fleet.parse(await raw(sync(DOC))).crashed === true, "… and the state it ran is gone: later calls answer crashed");
} catch (error) {
  console.log("SMOKE-FAIL:", String(error?.stack ?? error).slice(0, 600));
  process.exitCode = 1;
} finally {
  fleet?.dispose();
  server.kill();
}
if (failures.length > 0) {
  console.log(`SMOKE-FAIL: ${failures.length} check(s) failed`);
  process.exitCode = 1;
} else if (!process.exitCode) {
  console.log("SMOKE-OK");
}
process.exit(process.exitCode ?? 0);
