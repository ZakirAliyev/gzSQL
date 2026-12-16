// Runs the engine, which was built for WASI, with the few parts of WASI it uses.

/** Gives a function that runs SQL and returns a list of what each statement gave. */
export async function load(wasm) {
  let memory;
  const view = () => new DataView(memory.buffer);
  const NOT_SUPPORTED = 52;
  const BAD_FILE = 8;

  const wasi = {
    clock_time_get(clock, _precision, out) {
      const ms = clock === 0 ? Date.now() : performance.now();
      view().setBigUint64(out, BigInt(Math.round(ms * 1000)) * 1000n, true);
      return 0;
    },
    random_get(at, len) {
      crypto.getRandomValues(new Uint8Array(memory.buffer, at, len));
      return 0;
    },
    environ_sizes_get(count, size) {
      view().setUint32(count, 0, true);
      view().setUint32(size, 0, true);
      return 0;
    },
    environ_get: () => 0,
    // Only the message of a panic is ever written.
    fd_write(_fd, parts, count, written) {
      let total = 0;
      let text = "";
      for (let i = 0; i < count; i++) {
        const at = view().getUint32(parts + i * 8, true);
        const len = view().getUint32(parts + i * 8 + 4, true);
        text += new TextDecoder().decode(new Uint8Array(memory.buffer, at, len));
        total += len;
      }
      console.error(text);
      view().setUint32(written, total, true);
      return 0;
    },
    fd_prestat_get: () => BAD_FILE,
    proc_exit(code) {
      throw new Error(`the engine stopped with code ${code}`);
    },
  };
  const imports = new Proxy(wasi, {
    get: (known, name) => known[name] ?? (() => NOT_SUPPORTED),
  });

  const { instance } = await WebAssembly.instantiate(wasm, {
    wasi_snapshot_preview1: imports,
  });
  const engine = instance.exports;
  memory = engine.memory;
  engine._initialize();

  return (sql) => {
    const bytes = new TextEncoder().encode(sql);
    const at = engine.input(bytes.length);
    new Uint8Array(memory.buffer, at, bytes.length).set(bytes);
    const len = engine.run();
    const answer = new Uint8Array(memory.buffer, engine.output(), len);
    return JSON.parse(new TextDecoder().decode(answer));
  };
}
