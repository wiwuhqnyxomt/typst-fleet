// Fleet-on-8090 e2e probe: signs into the clone editor with a minted
// session cookie, opens the project, verifies the fleet topology boots
// (nested fleet workers under the compat worker), types into the
// document, and watches diagnostics/pages/preview react.
import { chromium } from "playwright";
import { readFileSync, writeFileSync } from "node:fs";

const ORIGIN = "http://localhost:8090";
const PROJECT = `${ORIGIN}/project/pSw8KiMkHCiRUbUMUWWip0`;
const cookieFile = "/private/var/folders/cp/5_4dxln162s0q8twnbxc1zvc0000gn/T/opencode/";
const AUTH_COOKIE = readFileSync(cookieFile + "auth-cookie.txt", "utf8").trim();
const EDITOR_COOKIE = readFileSync(cookieFile + "editor-cookie.txt", "utf8").trim();

const browser = await chromium.launch();
const context = await browser.newContext({ viewport: { width: 1600, height: 1000 } });
await context.addCookies(
  [
    { name: "typst-session", value: AUTH_COOKIE, httpOnly: true },
    { name: "typst-editor-session", value: EDITOR_COOKIE, httpOnly: true },
    { name: "INSECURE_SIGNED_IN", value: "yes" },
  ].map((cookie) => ({ ...cookie, url: "http://localhost:8090" })),
);

const page = await context.newPage();
const consoleLines: string[] = [];
const fleetWorkers: string[] = [];
page.on("console", (m) => {
  const text = m.text();
  consoleLines.push(`${m.type()}: ${text.slice(0, 240)}`);
});
page.on("worker", (w) => {
  const url = w.url();
  if (url.includes("fleet")) fleetWorkers.push(url);
  consoleLines.push(`[worker] ${url}`);
});
page.on("pageerror", (e) => consoleLines.push(`[pageerror] ${String(e).slice(0, 300)}`));

const race = <T>(promise: Promise<T>, ms: number, label: string): Promise<T> =>
  Promise.race([
    promise,
    new Promise<never>((_, reject) =>
      setTimeout(() => reject(new Error(`TIMEOUT: ${label}`)), ms),
    ),
  ]) as Promise<T>;

try {
  console.log("[1] opening project page…");
  await race(page.goto(PROJECT, { waitUntil: "domcontentloaded" }), 30000, "goto");
  await race(
    page.waitForFunction(() => document.readyState === "complete"),
    30000,
    "load",
  );

  const isolation = await race(
    page.evaluate(() => ({
      crossOriginIsolated: (window as { crossOriginIsolated?: boolean }).crossOriginIsolated ?? false,
      sharedArrayBuffer: typeof SharedArrayBuffer !== "undefined",
    })),
    10000,
    "isolation",
  );
  console.log("[2] isolation:", JSON.stringify(isolation));

  // Wait for the editor UI (CodeMirror) and the compat worker chain.
  console.log("[3] waiting for editor boot…");
  await race(
    page.waitForSelector(".cm-editor, .cm-content", { timeout: 60000 }),
    65000,
    "codemirror",
  );
  await race(page.waitForSelector("canvas, img[src*='render'], img[src*='blob']"), 20000, "preview-init").catch(
    () => consoleLines.push("[note] no preview element yet"),
  );

  // Give the fleet time to boot (28.9 MB core fetch + worker spawn).
  await page.waitForTimeout(6000);
  const info = await race(
    page.evaluate(() => ({
      fleetWorkersNamed: performance
        .getEntriesByType("resource")
        .map((r) => r.name)
        .filter((n) => n.includes("tw-fleet"))
        .slice(0, 12),
      coreWasmFetched: performance
        .getEntriesByType("resource")
        .some((r) => r.name.includes("typst_fleet_core_bg.wasm")),
      previewCount: document.querySelectorAll("canvas, img").length,
    })),
    10000,
    "info",
  );
  console.log("[4] fleet signals:", JSON.stringify(info, null, 1));
  console.log("[4] fleet workers observed:", fleetWorkers.length, fleetWorkers.slice(0, 4));

  // Type into the editor.
  console.log("[5] typing…");
  const editor = page.locator(".cm-content").first();
  await editor.click();
  const t0 = Date.now();
  await page.keyboard.press("ControlOrMeta+ArrowDown").catch(() => {});
  await page.keyboard.type("Fleet probe. ", { delay: 40 });
  for (let i = 0; i < 3; i++) {
    await page.keyboard.type(`// line ${i} x ${i * 7}\n`, { delay: 20 });
    await page.waitForTimeout(120);
  }
  console.log(`[5] typed in ${Date.now() - t0}ms`);

  // Wait for the engine to settle and the preview to update.
  await page.waitForTimeout(4000);
  const after = await race(
    page.evaluate(() => ({
      previewCount: document.querySelectorAll("canvas, img").length,
      text: document.querySelector(".cm-content")?.textContent?.slice(0, 200) ?? "",
    })),
    10000,
    "after",
  );
  console.log("[6] after typing:", JSON.stringify(after, null, 1));

  await page.screenshot({
    path: "/private/var/folders/cp/5_4dxln162s0q8twnbxc1zvc0000gn/T/opencode/fleet-editor.png",
    fullPage: false,
  });
  console.log("[7] screenshot saved");

  console.log("--- console tail ---");
  for (const line of consoleLines.slice(-40)) console.log(line);
  writeFileSync(
    "/private/var/folders/cp/5_4dxln162s0q8twnbxc1zvc0000gn/T/opencode/fleet-editor-console.txt",
    consoleLines.join("\n"),
  );
  console.log("PROBE_OK");
} catch (error) {
  console.error("PROBE-FAIL:", String(error).slice(0, 500));
  console.log("--- console tail ---");
  for (const line of consoleLines.slice(-40)) console.log(line);
  writeFileSync(
    "/private/var/folders/cp/5_4dxln162s0q8twnbxc1zvc0000gn/T/opencode/fleet-editor-console.txt",
    consoleLines.join("\n"),
  );
  await page
    .screenshot({ path: "/private/var/folders/cp/5_4dxln162s0q8twnbxc1zvc0000gn/T/opencode/fleet-editor-fail.png" })
    .catch(() => {});
  process.exitCode = 1;
} finally {
  await browser.close();
}
