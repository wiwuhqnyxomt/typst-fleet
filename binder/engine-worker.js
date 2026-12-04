// Fleet engine worker: one wasm instance sharing the fleet's memory,
// serving compiles synchronously. Query flow mirrors typst.app's cores:
// wasm parks the worker on in-module futexes while the host resolves
// the query and the acceptor wakes it.
//
// `globalThis.postMessage` from inside wasm resolves to this worker's
// own postMessage, so host-query notifications reach the runtime
// natively. `glueUrl` selects which Typst version's JS glue to load.

let coreMod = null;

// Wasm has no stderr; a Rust panic aborts to an `unreachable` trap.
// Attach the core's shared panic buffer to surfaced WebAssembly traps.
const panicSuffix = (error) => {
  try {
    if (!(error instanceof WebAssembly.RuntimeError)) return "";
    const text = coreMod?.last_panic?.();
    const stack = String(error?.stack ?? "").slice(0, 800);
    const parts = [];
    if (text) parts.push(`panic: ${text.slice(0, 300).replace(/\0/g, "")}`);
    if (stack) parts.push(`stack: ${stack}`);
    return parts.length ? ` | ${parts.join(" || ")}` : "";
  } catch {
    return "";
  }
};

const errorMessage = (error, includePanic = true) =>
  String(error?.message ?? error) + (includePanic ? panicSuffix(error) : "");

const copyToTransferBuffer = (bytes) =>
  bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);

const asRequestJson = (request) =>
  typeof request === "string" ? request : JSON.stringify(request);

const replyWith = (id, errType, fn, includePanic = true) => {
  try {
    const { msg, transfer } = fn();
    self.postMessage({ id, ...msg }, transfer ?? []);
  } catch (error) {
    self.postMessage({
      type: errType,
      id,
      error: errorMessage(error, includePanic),
    });
  }
};

const unpackBatch = (bytes, timing) => {
  const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  const count = view.getUint32(0, true);
  const entries = [];
  const transfer = [];
  const payloadBase = bytes.byteOffset + 4 + count * 12;
  for (let i = 0; i < count; i++) {
    const header = 4 + i * 12;
    const page = view.getUint32(header, true);
    const offset = view.getUint32(header + 4, true);
    const length = view.getUint32(header + 8, true);
    const start = payloadBase + offset;
    const buffer = bytes.buffer.slice(start, start + length);
    entries.push({ page, buffer });
    transfer.push(buffer);
  }
  if (timing && count > 0) {
    const lastHeader = 4 + (count - 1) * 12;
    const trailer =
      bytes.byteOffset +
      payloadBase +
      view.getUint32(lastHeader + 4, true) +
      view.getUint32(lastHeader + 8, true);
    const coreStats = `${view.getUint32(trailer, true)}w/${view.getUint32(trailer + 4, true)}d/${view.getUint32(trailer + 8, true)}waves`;
    console.log(`[fleet-timing] png-batch-core pages=${count} ${coreStats}`);
  }
  return { entries, transfer };
};

self.onmessage = async (event) => {
  const data = event.data;
  switch (data.type) {
    case "init": {
      try {
        coreMod = await import(data.glueUrl || "./typst_fleet_core.js");
        coreMod.initSync({ module: data.module, memory: data.memory });
        const layout = JSON.parse(coreMod.channel_layout());
        self.postMessage({ type: "ready", layout });
      } catch (error) {
        self.postMessage({
          type: "initError",
          error: String(error?.stack ?? error).slice(0, 2000),
        });
      }
      break;
    }

    case "createState": {
      replyWith(
        data.id,
        "stateError",
        () => ({
          msg: {
            type: "stateReady",
            state: coreMod.state_new(JSON.stringify({ fontScan: data.fontScanB64 })),
          },
        }),
        false,
      );
      break;
    }

    case "run": {
      let response;
      try {
        for (const bytes of data.text ?? []) {
          coreMod.stage_text(bytes instanceof Uint8Array ? bytes : new Uint8Array(bytes));
        }
        response = coreMod.handle(data.state, asRequestJson(data.request));
      } catch (error) {
        response = JSON.stringify({
          error: errorMessage(error, true),
          crashed: true,
        });
      }
      self.postMessage({ type: "done", id: data.id, response });
      break;
    }

    case "render": {
      replyWith(data.id, "renderError", () => {
        const buffer = copyToTransferBuffer(
          coreMod.render_page(data.state, data.index, data.ppi),
        );
        return { msg: { type: "rendered", buffer }, transfer: [buffer] };
      });
      break;
    }

    case "addFont": {
      replyWith(
        data.id,
        "fontError",
        () => ({
          msg: {
            type: "fontAdded",
            count: coreMod.state_add_font(data.state, data.data),
          },
        }),
        false,
      );
      break;
    }

    case "export": {
      replyWith(data.id, "exportError", () => {
        const buffer = copyToTransferBuffer(
          coreMod.exportBytes(data.state, asRequestJson(data.request)),
        );
        return { msg: { type: "exported", buffer }, transfer: [buffer] };
      });
      break;
    }

    case "drop": {
      coreMod.state_drop(data.state);
      break;
    }

    case "pool": {
      try {
        coreMod.render_pool_worker();
      } catch {
        // Re-entering on the next `pool` message is always safe.
      }
      break;
    }

    case "poolRelease": {
      try {
        coreMod.render_pool_release();
      } catch {}
      break;
    }

    case "exportBatch": {
      replyWith(data.id, "exportBatchError", () => {
        const request =
          typeof data.request === "string"
            ? JSON.parse(data.request)
            : data.request;
        const pages = Uint32Array.from(request.pages);
        const bytes = coreMod.renderPagesBatch(data.state, pages, request.ppi);
        const { entries, transfer } = unpackBatch(bytes, data.timing);
        return { msg: { type: "exportedBatch", entries }, transfer };
      });
      break;
    }
  }
};
