// Fleet binder: the main-thread half of typst.app's engine technology —
// one shared memory, N engine workers, one acceptor.
//
// API mirrors the JSPI engine worker-bus (same method names and response
// shapes) so a benchmark host drives both backends through one client.
// POC-scope deviations by design:
// - cursors/ranges in diagnostics are BYTE offsets, not UTF-16;
// - compile-to-diagnostics only (no raster rendering, no page images);
// - one compile per state at a time (extra calls queue on the worker).
//
// State affinity: comemo's incremental caches live in the *instance*
// that ran the compile, so each state sticks to the engine worker that
// created it. The pool's parallelism is cross-state (sessions/tabs),
// which is exactly the fleet topology typst.app uses.
//
// The workers are the deployed runtime: `engine-worker.js` and
// `acceptor.js` are installed verbatim into the editor's asset tree, so
// this bench exercises the exact bytes production runs.

const ENGINE_WORKER_URL = new URL("./engine-worker.js", import.meta.url);
const ACCEPTOR_URL = new URL("./acceptor.js", import.meta.url);

export class Fleet {
  #memory = null;
  #engineWorkers = [];
  #acceptor = null;
  #layout = null;
  #bindings = new Map(); // state id -> engine worker index
  #queues = new Map(); // worker index -> [{message, resolve}]
  #busy = new Set(); // worker indices currently inside `handle`
  #bootMs = 0;
  #fontBase = null; // prefix for font fetches (e.g. "/fonts/files/")
  #initialMemoryBytes = 0;

  /**
   * Boots the fleet: fetches + compiles the core, creates the shared
   * memory, spawns `workers` engine workers and the acceptor, creates
   * one compiler state, and installs the host-query relay.
   *
   * @param {object} options
   * @param {string} options.coreUrl     raw core wasm (import-memory)
   * @param {string} options.fontScanB64 base64 font-scan (scanner bincode)
   * @param {string} [options.fontBase]  prefix for font fetches
   * @param {number} [options.workers]   engine worker count; default
   *                                     3 + min(cores, 16) pool formula
   *                                     (typst.app sizing) minus the
   *                                     acceptor, floored at 2
   */
  static async boot(options) {
    const fleet = new Fleet();
    const started = performance.now();
    await fleet.#boot(options);
    fleet.#bootMs = performance.now() - started;
    return fleet;
  }

  async #boot({ coreUrl, fontScanB64, workers, fontBase }) {
    this.#fontBase = fontBase ?? null;
    const cores = navigator.hardwareConcurrency ?? 4;
    const workerCount = workers ?? Math.max(2, 3 + Math.min(cores, 16) - 2);

    // 1. The core imports its memory (`wbg.memory`), so the binder
    //    creates one shared memory for the whole fleet. Engine workers
    //    import the wasm-bindgen glue statically.
    const coreBytes = await fetch(coreUrl).then((r) => r.arrayBuffer());
    const coreModule = await WebAssembly.compile(coreBytes);
    this.#memory = new WebAssembly.Memory({
      shared: true,
      initial: 512, // 32 MiB start (typst.app imports ~6-10 MiB); the
      // 17 MiB slot arena is allocated inside wasm at boot, and the heap
      // grows on demand with compiles.
      maximum: 65536, // 4 GiB, the core's --max-memory=4294967296
    });
    this.#initialMemoryBytes = this.#memory.buffer.byteLength;

    // 2. Engine workers share {module, memory}; the first one to init
    //    reveals the slot layout (channel_layout also forces the
    //    single allocation of the slot arena inside the shared heap).
    this.#acceptor = new Worker(ACCEPTOR_URL, { type: "module", name: "fleet-acceptor" });
    this.#acceptor.onerror = (e) =>
      console.error("[fleet] acceptor error:", e.message ?? e);
    const readiness = [];
    for (let index = 0; index < workerCount; index++) {
      const worker = new Worker(ENGINE_WORKER_URL, {
        type: "module",
        name: `fleet-engine-${index}`,
      });
      const bound = index;
      worker.onmessage = (event) => this.#onEngineMessage(bound, event);
      this.#engineWorkers.push(worker);
      this.#queues.set(bound, []);
      readiness.push(
        new Promise((resolve, reject) => {
          const onReady = (event) => {
            if (event.data.type === "initError") {
              worker.removeEventListener("message", onReady);
              reject(new Error(`engine worker ${bound} init: ${event.data.error}`));
              return;
            }
            if (event.data.type !== "ready") return;
            worker.removeEventListener("message", onReady);
            if (!this.#layout) {
              this.#layout = event.data.layout;
              // Acceptor sees the layout only after it exists.
              this.#acceptor.postMessage({
                type: "init",
                memory: this.#memory.buffer,
                layout: this.#layout,
              });
            }
            resolve();
          };
          worker.addEventListener("message", onReady);
          worker.addEventListener("error", (e) =>
            reject(new Error(`engine worker ${bound} errored: ${e.message ?? e}`)),
          );
          worker.postMessage({ type: "init", module: coreModule, memory: this.#memory });
        }),
      );
    }
    await Promise.all(readiness);

    // 3. Host-query relay: wasm's query notification (native
    //    postMessage from the engine worker) carries only the slot
    //    index; the binder reads the request bytes straight from the
    //    shared memory, resolves them (fetch / clock), and forwards the
    //    answer to the acceptor, which wakes the parked thread.
    await this.createState(fontScanB64);
  }

  #onEngineMessage(index, event) {
    let data = event.data;
    // Wasm's postMessage import travels as a JsValue string (the core
    // serializes the notification itself); parse it into shape.
    if (typeof data === "string") {
      try {
        data = JSON.parse(data);
      } catch {
        return;
      }
    }
    switch (data.type) {
      case "hostQuery": {
        this.#answerQuery(data.slot);
        break;
      }
      case "done": {
        // A run finished on this worker: resolve it, then dispatch the
        // queue head (responses route by run id).
        const pending = this.#pending.get(data.id);
        if (pending) {
          this.#pending.delete(data.id);
          pending.resolve(data.response);
        }
        this.#busy.delete(index);
        const queue = this.#queues.get(index);
        if (queue.length > 0) {
          const next = queue.shift();
          this.#dispatch(index, next.message, next.resolve, next.transfer);
        }
        break;
      }
      case "stateReady": {
        const pending = this.#pending.get(data.id);
        if (pending) {
          this.#pending.delete(data.id);
          pending.resolve(data.state);
        }
        break;
      }
      case "stateError": {
        const pending = this.#pending.get(data.id);
        if (pending) {
          this.#pending.delete(data.id);
          pending.reject(new Error(data.error));
        }
        break;
      }
    }
  }

  #pending = new Map(); // message id -> { resolve, reject }

  /** Message id for the next call. */
  #nextId = 1;

  /** Marks a worker busy and posts one run to it. */
  #dispatch(index, message, resolve, transfer = []) {
    const id = this.#nextId++;
    this.#pending.set(id, { resolve, reject: () => {} });
    this.#busy.add(index);
    this.#engineWorkers[index].postMessage({ ...message, id }, transfer);
  }

  #roundtrip(worker, message, transfer) {
    return new Promise((resolve, reject) => {
      const id = this.#nextId++;
      this.#pending.set(id, { resolve, reject });
      worker.postMessage({ ...message, id }, transfer ?? []);
    });
  }

  /**
   * Reads one host query from the shared slot and resolves it:
   * - `font`/`file`: fetch over the network (fonts may hit anywhere,
   *   project files come from the bench server);
   * - `now`/`date`: the main thread's clock.
   * Answers always go through the acceptor (single futex-wake owner).
   */
  async #answerQuery(slot) {
    const layout = this.#layout;
    const base = layout.base + slot * layout.slotSize;
    const u8 = new Uint8Array(this.#memory.buffer);
    const dv = new DataView(this.#memory.buffer);
    const reqLen = dv.getUint32(base + layout.reqLenOff, true);
    // Copy out first: TextDecoder rejects shared-memory views.
    const reqBytes = new Uint8Array(reqLen);
    reqBytes.set(u8.subarray(base + layout.reqOff, base + layout.reqOff + reqLen));
    const request = new TextDecoder().decode(reqBytes);

    try {
      const query = JSON.parse(request);
      let payload = null;
      switch (query.kind) {
        case "font": {
          const url =
            /^[a-z]+:\/\//.test(query.file) || !this.#fontBase
              ? query.file
              : this.#fontBase + query.file;
          const response = await fetch(url);
          if (!response.ok) {
            throw new Error(`not found: ${query.file}`);
          }
          payload = await response.arrayBuffer();
          break;
        }
        case "file": {
          const response = await fetch(query.path);
          if (!response.ok) {
            throw new Error(`not found: ${query.path}`);
          }
          payload = await response.arrayBuffer();
          break;
        }
        case "now": {
          // Bare JSON number — the core parses it as f64 ms.
          payload = new TextEncoder().encode(String(Date.now())).buffer;
          break;
        }
        case "date": {
          const date = new Date(Date.now() + (query.offset ?? 0) * 1000);
          payload = new TextEncoder().encode(
            JSON.stringify([
              date.getFullYear(),
              date.getMonth() + 1,
              date.getDate(),
            ]),
          ).buffer;
          break;
        }
        default:
          throw new Error(`unknown host query kind ${query.kind}`);
      }
      this.#acceptor.postMessage({ type: "accept", slot, ok: true, payload }, [payload]);
    } catch (error) {
      const payload = new TextEncoder().encode(String(error?.message ?? error)).buffer;
      this.#acceptor.postMessage({ type: "accept", slot, ok: false, payload }, [payload]);
    }
  }

  /**
   * Creates one compiler state bound to the least-recently-bound engine
   * worker. Returns the state id.
   */
  async createState(fontScanB64) {
    const workerIndex = this.#bindings.size % this.#engineWorkers.length;
    const id = await this.#roundtrip(
      this.#engineWorkers[workerIndex],
      { type: "createState", fontScanB64 },
    );
    this.#bindings.set(id, workerIndex);
    return id;
  }

  /**
   * Runs one request on the state's bound engine worker. Resolves with
   * the JSON response string from the core's `handle`. `text` is file
   * text as UTF-8 bytes, transferred: the request refers to each by its
   * index (`{ staged: i }`).
   */
  call(state, request, text = []) {
    const workerIndex = this.#bindings.get(state);
    if (workerIndex === undefined) {
      return Promise.reject(new Error(`fleet: unknown state ${state}`));
    }
    return new Promise((resolve) => {
      const message = { type: "run", state, request, text };
      const transfer = text.map((bytes) => bytes.buffer);
      const queue = this.#queues.get(workerIndex);
      if (this.#busy.has(workerIndex) || queue.length > 0) {
        queue.push({ message, resolve, transfer });
      } else {
        this.#dispatch(workerIndex, message, resolve, transfer);
      }
    });
  }

  /** Parses one JSON response string from the core. */
  static parse(response) {
    return JSON.parse(response);
  }

  /** Fleet facts for the benchmark report. */
  metrics() {
    return {
      bootMs: this.#bootMs,
      engineWorkers: this.#engineWorkers.length,
      acceptor: 1,
      sharedMemoryBytes: this.#memory?.buffer.byteLength ?? 0,
      initialSharedMemoryBytes: this.#initialMemoryBytes,
    };
  }

  /** Protocol debugging: per-slot state + request length. */
  debugSlots() {
    if (!this.#layout) return { layout: null, slots: [] };
    const dv = new DataView(this.#memory.buffer);
    const slots = [];
    for (let i = 0; i < this.#layout.slots; i++) {
      const base = this.#layout.base + i * this.#layout.slotSize;
      slots.push({
        state: dv.getUint32(base + this.#layout.stateOff, true),
        reqLen: dv.getUint32(base + this.#layout.reqLenOff, true),
        ansLen: dv.getUint32(base + this.#layout.ansLenOff, true),
      });
    }
    return { layout: this.#layout, slots };
  }

  /** Tears the fleet down. */
  dispose() {
    for (const worker of this.#engineWorkers) worker.terminate();
    this.#acceptor?.terminate();
    this.#engineWorkers = [];
    this.#acceptor = null;
    this.#bindings.clear();
    this.#queues.clear();
    this.#busy.clear();
    this.#pending.clear();
  }
}

export default Fleet;
