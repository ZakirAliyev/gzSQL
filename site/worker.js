// The database runs here, so that a slow query does not stop the page.
import { load } from "./gzsql.js";

const engine = fetch("gzsql.wasm").then(async (response) => {
  if (!response.ok) throw new Error(`gzsql.wasm: ${response.status}`);
  return load(await response.arrayBuffer());
});

onmessage = async ({ data: { id, sql } }) => {
  try {
    const run = await engine;
    const start = performance.now();
    const answers = run(sql);
    postMessage({ id, answers, ms: performance.now() - start });
  } catch (error) {
    // After such an error nothing in the engine can be trusted any more.
    postMessage({ id, broken: String(error.message ?? error) });
  }
};
