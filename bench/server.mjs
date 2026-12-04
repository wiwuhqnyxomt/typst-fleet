// Bench server: static files plus the cross-origin isolation headers the
// fleet requires (SharedArrayBuffer + worker futexes). Localhost only.
//
//   /                → bench/index.html, the binder and other repo files
//   /core/*          → the built core (FLEET_CORE, default core/pkg)
//   /fonts/*         → the font book: scan.bin + files/ (FLEET_FONTS)
//   /tw/*            → optional JSPI baseline assets (FLEET_TW)

import { createServer } from "node:http";
import { readFile } from "node:fs/promises";
import { extname, join, normalize, sep } from "node:path";
import { BINDERS, CORE, FONTS, ORIGIN, PORT, ROOT, TW } from "./paths.mjs";

const MIME = {
  ".mjs": "text/javascript",
  ".js": "text/javascript",
  ".html": "text/html",
  ".json": "application/json",
  ".wasm": "application/wasm",
  ".bin": "application/octet-stream",
  ".ttf": "font/ttf",
  ".otf": "font/otf",
  ".map": "application/json",
};

const ISOLATION = {
  "Cross-Origin-Opener-Policy": "same-origin",
  "Cross-Origin-Embedder-Policy": "require-corp",
};

// URL prefix → directory it exposes, served as `as` + the rest of the
// path. The deployed runtime imports its glue by sibling name, so the
// built core doubles as the binder directory for exactly those files.
const MOUNTS = [
  ["/binder/typst_fleet_core", CORE, "typst_fleet_core"],
  ["/binder/", BINDERS, ""],
  ["/core/", CORE, ""],
  ["/fonts/", FONTS, ""],
  ["/tw/", TW, ""],
];

/** Maps a URL path onto a file inside one of the mounted directories. */
function resolveFile(urlPath) {
  let path;
  try {
    path = normalize(decodeURIComponent(urlPath)).replace(/\\/g, "/");
  } catch {
    return null;
  }
  if (path.includes("\0")) return null;
  for (const [prefix, dir, as] of MOUNTS) {
    if (!dir || !path.startsWith(prefix)) continue;
    const base = dir.endsWith(sep) ? dir : dir + sep;
    const file = join(base, as + path.slice(prefix.length));
    return file.startsWith(base) ? file : null;
  }
  return path === "/" ? join(ROOT, "bench/index.html") : join(ROOT, path);
}

/** A file of any size on demand (`/big/<bytes>`), for the answer path
 * past one slot: byte k holds k mod 251, so a compile can check that it
 * arrived whole (see `bigfile.mjs`). */
const bigFiles = new Map();
function bigFile(size) {
  let bytes = bigFiles.get(size);
  if (!bytes) {
    bytes = new Uint8Array(size);
    for (let i = 0; i < size; i++) bytes[i] = i % 251;
    bigFiles.set(size, bytes);
  }
  return bytes;
}

const server = createServer(async (req, res) => {
  const { pathname } = new URL(req.url, ORIGIN);
  const big = /^\/big\/(\d{1,8})$/.exec(pathname);
  if (big) {
    res.writeHead(200, { ...ISOLATION, "Content-Type": "application/octet-stream", "Cache-Control": "no-store" });
    res.end(bigFile(Number(big[1])));
    return;
  }
  const file = resolveFile(pathname);
  if (!file) {
    res.writeHead(403, ISOLATION).end();
    return;
  }
  try {
    const data = await readFile(file);
    res.writeHead(200, {
      ...ISOLATION,
      "Content-Type": MIME[extname(file)] ?? "application/octet-stream",
      "Cache-Control": "no-store",
    });
    res.end(data);
  } catch {
    res.writeHead(404, ISOLATION).end("not found");
  }
});

server.listen(PORT, "127.0.0.1", () => {
  console.log(`fleet bench server on ${ORIGIN}`);
});
