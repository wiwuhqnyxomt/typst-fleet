// Chrome-only probe: does the rayon pool spawn in real Chromium, and what
// does a deck compile cost with it? The engine workers post their pool
// status; the binder ignores those messages, so this listens at the page
// level via console output (engine-worker console.warn forwards to the
// page's console for nested workers? No: engine-worker is a worker — its
// console does not reach the page. So this patches nothing: instead, the
// probe re-boots the fleet TWICE in the page via the in-page client, and
// times deck compiles. The pool's effect shows in the timing, and the
// worker-side status is surfaced through the binder's metrics (which do
// not include it) — so the honest signal is timing + a marker: the probe
// evaluates in-page whether Worker nesting works at all first.
import { chromium } from "playwright";
import { spawn } from "node:child_process";
import { ORIGIN, ROOT, waitForServer } from "./paths.mjs";

const server = spawn(process.execPath, ["bench/server.mjs"], {
  cwd: ROOT,
  env: { ...process.env, FLEET_CORE: process.env.FLEET_CORE, FLEET_BINDER: process.env.FLEET_BINDER },
  stdio: ["ignore", "pipe", "inherit"],
});

const browser = await chromium.launch();
const page = await browser.newPage();
page.on("console", (m) => console.log("[console]", m.type(), m.text().slice(0, 220)));
page.on("requestfailed", (r) => console.log("[reqfail]", r.url()));
try {
  await waitForServer(`${ORIGIN}/`);
  await page.goto(`${ORIGIN}/`, { waitUntil: "domcontentloaded" });

  // 1. Can a module worker spawn a nested module worker in Chrome at all?
  const nesting = await page.evaluate(async () => {
    const src = `
      let nested = null;
      try {
        nested = new Worker(new URL("/binder/snippets/wasm-bindgen-rayon-38edf6e439f6d70d/src/workerHelpers.js", import.meta.url), { type: "module" });
        nested.onerror = (e) => self.postMessage({ t: "nested-error", e: e.message });
      } catch (e) { self.postMessage({ t: "nested-throw", e: String(e) }); }
      setTimeout(() => self.postMessage({ t: "nested-spawned", alive: !!nested }), 1500);
    `;
    const w = new Worker(URL.createObjectURL(new Blob([src], { type: "text/javascript" })), { type: "module", name: "nest-probe" });
    return await new Promise((resolve) => {
      const events = [];
      w.onmessage = (e) => { events.push(e.data); console.log("[nest]", JSON.stringify(e.data)); };
      w.onerror = (e) => { events.push({ t: "outer-error", e: e.message }); console.log("[nest-outer-error]", e.message); };
      setTimeout(() => resolve(events), 4000);
    });
  });
  console.log("NESTING:", JSON.stringify(nesting));

  // 2. Full fleet boot in-page and deck compile timing (the binder's
  //    engine worker awaits the pool with an 8s timeout; its console is
  //    visible as worker console? In Playwright, worker console messages
  //    DO surface on the page's console event).
  const boot = await page.evaluate(async () => {
    const { Fleet } = await import("/binder/fleet.mjs");
    const fontScanB64 = btoa(String.fromCharCode(...new Uint8Array(await (await fetch("/fonts/scan.bin")).arrayBuffer())));
    const fleet = await Fleet.boot({
      coreUrl: "/core/typst_fleet_core_bg.wasm",
      fontScanB64,
      fontBase: "/fonts/files/",
      workers: 2,
    });
    self.__fleet = fleet;
    return { bootMs: fleet.metrics().bootMs, workers: fleet.metrics().engineWorkers };
  });
  console.log("BOOT:", JSON.stringify(boot));

  const decks = await page.evaluate(async () => {
    const { Fleet } = await import("/binder/fleet.mjs");
    const fleet = self.__fleet;
    const parse = (v) => Fleet.parse(v);
    const compile = (doc) => fleet.call(0, JSON.stringify({ op: "compile", path: "main.typ", sync: [{ path: "main.typ", text: doc }] }));
    const BULLET = "A bullet point with enough words to be a real slide line, roughly. ";
    const deck = (n) => { const slides = []; for (let i = 1; i <= n; i++) slides.push(`= Slide ${i}\n\n` + Array.from({ length: 8 }, (_, b) => `- ${BULLET} (point ${b + 1} of slide ${i})`).join("\n") + `\n\n${Array.from({ length: 4 }, () => BULLET + BULLET).join(" ")}`); return `#set page(width: 16cm, height: 9cm, margin: 1.2cm)\n#set text(size: 16pt)\n\n${slides.join("\n\n#pagebreak()\n\n")}\n`; };
    const out = [];
    await compile(deck(20));
    for (const n of [50, 100, 200, 400]) {
      const doc = deck(n);
      const t0 = performance.now();
      const r = parse(await compile(doc));
      out.push(`${n} slides: pages=${r.pageCount} typst=${r.elapsedMs}ms wall=${Math.round(performance.now() - t0)}ms`);
    }
    // The comemo question: parallel open filled the HELPER instances'
    // caches; the ENGINE instance's is cold for page runs. Does the first
    // edit cost a full re-layout (collapse) or stay incremental?
    const doc400 = deck(400);
    await compile(doc400);
    for (let k = 0; k < 2; k++) {
      const edited = doc400.replace("= Slide 200", `= Slide 200 v${k}`);
      const t0 = performance.now();
      const r = parse(await compile(edited));
      out.push(`edit-after-parallel-open #${k}: typst=${r.elapsedMs}ms wall=${Math.round(performance.now() - t0)}ms pages=${r.pageCount}`);
    }
    return out;
  });
  for (const line of decks) console.log("DECK", line);
  console.log("CHROME-PROBE-DONE");
} catch (e) {
  console.log("PROBE-FAIL:", String(e).slice(0, 400));
} finally {
  await browser?.close().catch(() => {});
  server.kill();
}
