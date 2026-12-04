// Fleet acceptor (deployed asset): JS-only member of the fleet. The
// runtime forwards resolved host answers here; the acceptor writes the
// answer bytes into the shared slot and wakes the parked engine thread
// with Atomics.notify — the same futex operation the core's exported
// `accept`/`acceptError` path performs on wasm-side acceptors.
//
// Views are created per accept: the shared memory grows during compiles
// (wasm heap growth detaches cached ArrayBuffer views).

let memory = null;
let layout = null;

self.onmessage = (event) => {
  const data = event.data;
  switch (data.type) {
    case "init": {
      layout = data.layout;
      memory = data.memory;
      self.postMessage({ type: "ready" });
      break;
    }
    case "accept": {
      // data: { slot, ok, payload: ArrayBuffer }
      const payload = new Uint8Array(data.payload);
      const base = layout.base + data.slot * layout.slotSize;
      const stateOff = base + layout.stateOff;
      const ansLenOff = base + layout.ansLenOff;
      const ansOff = base + layout.ansOff;

      // An answer larger than a slot goes in slot-sized chunks: the engine
      // copies one out, hands the slot back (state 1) and parks again. The
      // next chunk waits for that hand-back, so it never overwrites a
      // chunk the engine has not taken.
      for (let at = 0; ; ) {
        // Views are created per chunk: the shared memory grows during
        // compiles (wasm heap growth detaches cached ArrayBuffer views).
        const u8 = new Uint8Array(memory);
        const dv = new DataView(memory);
        const i32 = new Int32Array(memory); // Atomics requires a typed array
        const state = Math.floor(stateOff / 4); // Element index from the start
        const end = Math.min(at + layout.ansCap, payload.length);
        const chunk = payload.subarray(at, end);
        at = end;
        const last = at >= payload.length;

        u8.set(chunk, ansOff);
        dv.setUint32(ansLenOff, chunk.length, true);
        // Release-store the state last: the woken thread reads it with
        // acquire semantics after Atomics.notify. 4 = a chunk, more follows.
        Atomics.store(i32, state, last ? (data.ok ? 2 : 3) : 4);
        Atomics.notify(i32, state, 1);
        if (last) break;

        // Park until the engine has taken the chunk (the state leaves 4).
        // Half a minute without that: no engine is waiting for the rest.
        for (;;) {
          const woken = Atomics.wait(i32, state, 4, 30000);
          if (Atomics.load(i32, state) !== 4) break;
          if (woken === "timed-out") return;
        }
      }
      break;
    }
  }
};
