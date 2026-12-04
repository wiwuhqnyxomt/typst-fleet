// Fleet boot smoke test: boots the fleet and runs one small compile.
// Exits non-zero when the fleet does not boot or the compile errors.
import { chromium } from "playwright";
import { spawn } from "node:child_process";
import { ORIGIN, ROOT, waitForServer } from "./paths.mjs";

const server = spawn(process.execPath, ["bench/server.mjs"], {
  cwd: ROOT,
  stdio: ["ignore", "pipe", "inherit"],
});

const race = (promise, ms, label) => {
  let timer;
  return Promise.race([
    promise.finally(() => clearTimeout(timer)),
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`TIMEOUT: ${label}`)), ms);
    }),
  ]);
};

/** One client request; resolves with the client's reply (matched by id). */
function request(page, message, limit = 120_000) {
  return race(
    page.evaluate(
      (message) =>
        new Promise((resolve) => {
          const handler = (event) => {
            const data = event.data;
            if (data?.__request === true || data?.id !== message.id) return;
            self.removeEventListener("message", handler);
            resolve(data);
          };
          self.addEventListener("message", handler);
          self.postMessage({ __request: true, ...message });
        }),
      { ...message, id: Math.random() },
    ),
    limit,
    message.type,
  );
}

let browser;
let page;
try {
  await waitForServer(`${ORIGIN}/`);
  browser = await chromium.launch();
  page = await browser.newPage();
  page.on("console", (m) => console.log("[console]", m.type(), m.text().slice(0, 300)));
  page.on("response", (r) => {
    if (r.status() >= 400) console.log("[http]", r.status(), r.url());
  });
  page.on("requestfailed", (r) => console.log("[reqfail]", r.url(), r.failure()?.errorText));
  page.on("pageerror", (e) => console.log("[pageerror]", String(e).slice(0, 400)));
  page.on("worker", (w) => console.log("[worker created]", w.url()));
  page.on("crash", () => console.log("[page crashed]"));

  await race(page.goto(`${ORIGIN}/`, { waitUntil: "domcontentloaded" }), 20_000, "goto");

  const sanity = await race(
    page.evaluate(async () => ({
      scanBytes: (await fetch("/fonts/scan.bin").then((r) => r.arrayBuffer())).byteLength,
      glue: (await fetch("/binder/typst_fleet_core.js")).status,
      wasm: (await fetch("/core/typst_fleet_core_bg.wasm")).status,
    })),
    20_000,
    "sanity",
  );
  console.log("[sanity]", JSON.stringify(sanity));
  if (sanity.scanBytes === 0 || sanity.glue !== 200 || sanity.wasm !== 200) {
    throw new Error(`assets missing: ${JSON.stringify(sanity)}`);
  }

  const boot = await request(page, { type: "boot", workers: 3 });
  console.log("BOOT:", JSON.stringify(boot).slice(0, 600));
  if (boot.type !== "booted") throw new Error(`fleet boot: ${boot.message}`);

  const compiled = await request(page, { type: "compile", scenario: "small", reps: 2 });
  console.log("COMPILE:", JSON.stringify(compiled, null, 2).slice(0, 1200));
  if (compiled.type !== "compiled") throw new Error(`compile: ${compiled.message}`);
  const first = compiled.results[0];
  if (!(first.pageCount > 0) || first.firstError) {
    throw new Error(`compile output: pages=${first.pageCount} error=${first.firstError}`);
  }
  // A project file past one answer slot (4 MiB): its answer travels in
  // chunks. It used to run past the slot and kill the acceptor, after
  // which nothing ever answered — which is what the bound on the wait
  // turns into a failure.
  const big = await request(page, { type: "bigfile" }, 30_000);
  console.log("BIGFILE:", JSON.stringify(big.result));
  if (big.result.pageCount !== 1 || big.result.errors.length) {
    throw new Error(`file past the slot size: pages=${big.result.pageCount} errors=${JSON.stringify(big.result.errors)}`);
  }
  console.log("SMOKE-OK");
} catch (error) {
  console.log("SMOKE-FAIL:", String(error?.message ?? error).slice(0, 400));
  process.exitCode = 1;
  try {
    const dump = await request(page, { type: "debug" });
    console.log("SLOT-DUMP:", JSON.stringify(dump.dump));
  } catch (e) {
    console.log("no dump:", String(e?.message ?? e));
  }
} finally {
  await browser?.close().catch(() => {});
  server.kill();
}
