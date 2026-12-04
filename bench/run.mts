// Playwright runner: drives the fleet bench — and, when FLEET_TW points at
// the mainline engine's assets, the JSPI baseline behind the compat
// worker — in one isolated Chrome page, then prints the table.
//
// Symmetric per scenario:
// - freshDocument: REPS compiles of a doc never seen before (rep 0 is
//   the cold compile; reps 1.. recompile identical content, i.e. the
//   pure incremental-cache hit path);
// - incremental: REPS compiles, each after appending a comment typst has
//   never seen — the cheapest real edit (the module is evaluated again,
//   every paragraph is a cache hit). Toggling one comment in and out
//   would replay two documents typst has already laid out, i.e. measure
//   the same whole-document hit as the row above.
//
// Boot semantics differ and are labeled honestly:
// - fleet boot = wasm fetch/compile + worker fleet + state_new (no compile);
// - JSPI boot  = worker boot + font scan/preload + FIRST compile of the
//   probe doc (the compat worker's observable ready boundary is the
//   first `idle` status).
//
//   REPS=5 node --experimental-strip-types bench/run.mts
//   FLEET_TW=<assets/tw> REPS=5 node --experimental-strip-types bench/run.mts
//   BENCH_OUT=results.json ...   also writes every raw number

import { chromium } from "playwright";
import { execSync, spawn } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { ORIGIN, ROOT, TW, waitForServer } from "./paths.mjs";

const REPS = Number(process.env.REPS ?? 5);
const FLEET_WORKERS = Number(process.env.FLEET_WORKERS ?? 0) || undefined;
const SCENARIOS = ["small", "40p"];

const server = spawn(process.execPath, ["bench/server.mjs"], {
  cwd: ROOT,
  stdio: ["ignore", "pipe", "inherit"],
});

async function call(page, message) {
  const id = Math.random();
  const reply = await page.evaluate(
    ({ id, message }) =>
      new Promise((resolve) => {
        const handler = (event) => {
          const data = event.data;
          // Skip our own request event: window.postMessage to self
          // dispatches exactly one message, which both the client's
          // onmessage and this listener receive.
          if (data?.__request === true) return;
          if (data?.id === id) {
            self.removeEventListener("message", handler);
            resolve(data);
          }
        };
        self.addEventListener("message", handler);
        self.postMessage({ __request: true, ...message, id });
      }),
    { id, message },
  );
  const what = `${message.type}${message.scenario ? `:${message.scenario}` : ""}`;
  console.log(`[call] ${what} ->`, reply?.error ? `ERROR ${String(reply.error).slice(0, 160)}` : "ok");
  if (reply?.error) throw new Error(`${what}: ${reply.error}`);
  return reply;
}

// ---------- fleet side ----------

async function fleetRun(page) {
  const booted = await call(page, { type: "boot", workers: FLEET_WORKERS });

  const scenarios = {};
  for (const scenario of SCENARIOS) {
    const fresh = await call(page, { type: "compile", scenario, reps: REPS });
    const incremental = await call(page, { type: "compile", scenario, reps: REPS, incremental: true });
    scenarios[scenario] = { freshDocument: fresh.results, incremental: incremental.results };
  }

  const typing = await call(page, { type: "typing", reps: REPS });
  const memory = await call(page, { type: "memory" });

  // Free the fleet before the baseline phase reads page memory.
  await call(page, { type: "dispose" });
  return { boot: booted.metrics, scenarios, typing: typing.results, memory: memory.metrics };
}

// ---------- JSPI baseline ----------

async function baselineRun(page) {
  const booted = await call(page, { type: "baselineBoot" });

  const scenarios = {};
  for (const scenario of SCENARIOS) {
    const fresh = await call(page, { type: "baselineCompile", scenario, reps: REPS });
    const incremental = await call(page, { type: "baselineEdits", scenario, reps: REPS });
    scenarios[scenario] = { freshDocument: fresh.results, incremental: incremental.results };
  }

  const typing = await call(page, { type: "baselineTyping", reps: REPS });
  const memory = await call(page, { type: "baselineMemory" });
  const pageMem = await call(page, { type: "memory" });
  return {
    boot: booted.metrics,
    scenarios,
    typing: typing.results,
    memory: { ...memory.metrics, pageMemory: pageMem.metrics ?? null },
  };
}

// ---------- report ----------

function quantile(values, q) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))] : null;
}

const p50 = (v) => quantile(v, 0.5);
const mib = (bytes) => (bytes == null ? null : bytes / 1024 / 1024);

/** Every reported number: [section, label, fleet value, JSPI value]. */
function rows(fleet, jspi) {
  const out = [];
  const row = (section, label, f, b = null) => out.push([section, label, f, b]);
  const firstCompile = fleet.scenarios.small.freshDocument[0]?.wallMs ?? null;

  row("boot", "boot to ready (fleet) / to 1st idle (JSPI), ms", fleet.boot?.bootMs, jspi?.boot?.bootMs);
  row(
    "boot",
    "+ first small compile (fleet total), ms",
    firstCompile == null ? null : (fleet.boot?.bootMs ?? 0) + firstCompile,
    jspi?.boot?.bootMs,
  );
  row("boot", "engine workers", fleet.boot?.engineWorkers, jspi && 1);

  for (const scenario of SCENARIOS) {
    const fs = fleet.scenarios[scenario];
    const bs = jspi?.scenarios[scenario];
    const fFresh = fs.freshDocument;
    const bFresh = bs?.freshDocument ?? [];
    row(scenario, "cold compile wall (rep 0), ms", fFresh[0]?.wallMs, bFresh[0]?.wallMs);
    row(scenario, "cold in-engine, ms", fFresh[0]?.engineMs);
    row(
      scenario,
      "warm recompile wall p50 (same doc), ms",
      p50(fFresh.slice(1).map((r) => r.wallMs)),
      p50(bFresh.slice(1).map((r) => r.wallMs)),
    );
    row(scenario, "warm recompile in-engine p50, ms", p50(fFresh.slice(1).map((r) => r.engineMs)));
    row(
      scenario,
      "incremental compile (comment appended) wall p50, ms",
      p50(fs.incremental.map((r) => r.wallMs)),
      p50((bs?.incremental ?? []).map((r) => r.wallMs)),
    );
    row(scenario, "… of that, in-engine p50, ms", p50(fs.incremental.map((r) => r.engineMs)));
  }

  const bTyping = jspi?.typing;
  row(
    "typing",
    "append paragraph at end p50 (240-para doc), ms",
    p50(fleet.typing?.appends ?? []),
    p50(bTyping?.appends.map((r) => r.wallMs) ?? []),
  );
  row(
    "typing",
    "in-place edit and its revert (two compiles) p50, ms",
    p50(fleet.typing?.edits ?? []),
    p50(bTyping?.edits.map((r) => r.wallMs) ?? []),
  );

  row("memory", "shared memory initial, MiB", mib(fleet.boot?.initialSharedMemoryBytes));
  row("memory", "shared memory peak, MiB", mib(fleet.memory?.sharedMemoryBytes));
  row("memory", "page JS heap, MiB", mib(fleet.memory?.usedJsHeapBytes), mib(jspi?.memory?.pageMemory?.usedJsHeapBytes));
  return out;
}

function report(fleet, jspi, timingLines) {
  const lines = [];
  const revision = execSync("git rev-parse --short HEAD", { cwd: ROOT }).toString().trim();
  lines.push(
    `================ ${jspi ? "A/B: fleet (typst.app tech) vs JSPI" : "fleet (typst.app tech)"} ================`,
  );
  lines.push(`revision=${revision}  reps=${REPS}  fleetWorkers=${fleet.boot?.engineWorkers ?? "?"}  chrome=playwright headless`);

  const fmt = (v) => (v == null ? "" : Number.isInteger(v) ? String(v) : v.toFixed(1));
  let section = null;
  for (const [name, label, f, b] of rows(fleet, jspi)) {
    if (name !== section) {
      section = name;
      lines.push("", name);
    }
    const winner = f == null || b == null ? "" : f < b ? "  <- fleet" : f > b ? "  <- JSPI" : "  =";
    lines.push(`  ${label.padEnd(50)} ${fmt(f).padStart(9)}${jspi ? ` ${fmt(b).padStart(9)}` : ""}${winner}`);
  }

  for (const scenario of SCENARIOS) {
    const fresh = fleet.scenarios[scenario].freshDocument;
    const marks = [...new Set(fresh.map((r) => r.page0))];
    lines.push(
      `  ${scenario}: pages=${fresh[0]?.pageCount} page-0 fingerprint=${marks.length === 1 ? marks[0] : "UNSTABLE!"}` +
        ` diagnostics=${fresh[0]?.diagnostics}` +
        (fresh[0]?.firstError ? ` first="${fresh[0].firstError}"` : ""),
    );
  }

  // The typing doc compiles cleanly or its numbers mean nothing.
  const typed = fleet.typing ?? {};
  if (typed.pages > 0 && typed.diagnostics === 0) {
    lines.push(`  typing: pages=${typed.pages} diagnostics=0`);
  } else {
    lines.push(`  typing: COMPILE FAILED (pages=${typed.pages} diagnostics=${typed.diagnostics}) — its rows are void`);
  }

  const bm = jspi?.memory ?? {};
  const text = (bytes) => (bytes == null ? "n/a" : `${mib(bytes).toFixed(1)} MiB`);
  lines.push(
    "",
    `  memory: fleet SAB ${text(fleet.boot?.initialSharedMemoryBytes)} -> ${text(fleet.memory?.sharedMemoryBytes)}` +
      ` (shared by ${fleet.boot?.engineWorkers} workers + acceptor), page JS ${text(fleet.memory?.usedJsHeapBytes)}`,
  );
  if (jspi) {
    lines.push(
      `          jspi realmWasm ${text(bm.realmWasmBytes)} + nestedWasm ${text(bm.nestedWasmBytes)},` +
        ` workerHeap ${text(bm.workerHeapBytes)} + nestedHeap ${text(bm.nestedHeapBytes)}`,
    );
    const compileLines = timingLines.filter((line) => line.includes("] compile "));
    lines.push("", "  [tw-timing] baseline engine compile lines (last = warmest):");
    for (const line of compileLines.slice(-6)) lines.push(`    ${line.slice(0, 200)}`);
  }
  return lines.join("\n");
}

let browser;
try {
  await waitForServer(`${ORIGIN}/`);
  browser = await chromium.launch({ args: ["--js-flags=--expose-gc"] });
  const page = await browser.newPage();
  const timingLines = [];
  page.on("crash", () => console.error("[run] PAGE CRASHED"));
  page.on("console", (m) => {
    const text = m.text();
    if (text.includes("[tw-timing]")) timingLines.push(text);
    if (m.type() === "error") console.error("[console]", text.slice(0, 200));
  });
  page.on("pageerror", (e) => console.error("[pageerror]", String(e).slice(0, 200)));
  page.on("workererror", (e) => console.error("[workererror]", e.message ?? e));

  // Watchdog: never hang silently.
  const watchdog = setTimeout(() => {
    console.error("[watchdog] run exceeded 8 minutes");
    process.exit(70);
  }, 8 * 60 * 1000);

  await page.goto(`${ORIGIN}/`, { waitUntil: "domcontentloaded" });
  const fleet = await fleetRun(page);
  const jspi = TW ? await baselineRun(page) : null;
  clearTimeout(watchdog);

  const text = report(fleet, jspi, timingLines);
  console.log(`\n${text}`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    writeFileSync(process.env.GITHUB_STEP_SUMMARY, `# Bench\n\n\`\`\`\n${text}\n\`\`\`\n`, { flag: "a" });
  }
  if (process.env.BENCH_OUT) {
    const out = resolve(ROOT, process.env.BENCH_OUT);
    mkdirSync(dirname(out), { recursive: true });
    writeFileSync(out, JSON.stringify({ reps: REPS, workers: FLEET_WORKERS, fleet, jspi }));
    console.log(`[run] raw results -> ${out}`);
  }
} finally {
  await browser?.close().catch(() => {});
  server.kill();
}
