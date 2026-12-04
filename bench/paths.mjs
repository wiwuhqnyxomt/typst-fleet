// Shared bench layout: every bench script and the server resolve the same
// paths, so a run needs no machine-specific configuration. Each can be
// overridden through its environment variable.

import { existsSync } from "node:fs";
import { fileURLToPath } from "node:url";

export const ROOT = fileURLToPath(new URL("..", import.meta.url));

/** Built core (wasm-bindgen output of `make core`). */
export const CORE = process.env.FLEET_CORE ?? `${ROOT}core/pkg`;

/** The runtime under test: the engine worker, the acceptor and the bench
 * binder. Point it at an older copy to measure a baseline's own. */
export const BINDERS = process.env.FLEET_BINDER ?? `${ROOT}binder`;

/** The editor's deployed font book: `scan.bin` + `files/`. */
export const FONTS = process.env.FLEET_FONTS ?? `${ROOT}bench/fonts`;

/** JSPI baseline engine assets (the mainline compat worker). Unset → the
 * runner reports the fleet alone. */
export const TW = process.env.FLEET_TW && existsSync(process.env.FLEET_TW) ? process.env.FLEET_TW : null;

// A fresh port per run. deno caches the modules it fetches over HTTP
// across runs (it ignores `no-store`), so a run on a reused port can be
// served yesterday's worker, acceptor or core glue. Published through the
// environment, so the server a harness spawns listens on the same one.
// Pin `PORT` for manual probing only — there, run deno with `--reload`.
if (!process.env.PORT) process.env.PORT = String(20000 + Math.floor(Math.random() * 40000));
export const PORT = Number(process.env.PORT);
export const ORIGIN = `http://127.0.0.1:${PORT}`;

/** Resolves once the bench server answers (it is spawned concurrently). */
export async function waitForServer(url, tries = 100) {
  for (let i = 0; i < tries; i++) {
    try {
      if ((await fetch(url)).ok) return;
    } catch {}
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  throw new Error(`bench server never came up at ${url}`);
}
