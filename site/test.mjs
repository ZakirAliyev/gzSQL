// Runs the demo without a browser, after build.mjs: node site/test.mjs

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { EXAMPLES, sampleData } from "./examples.js";
import { load } from "./gzsql.js";

const wasm = readFileSync(new URL("../target/site/gzsql.wasm", import.meta.url));
const begin = async () => {
  const run = await load(wasm);
  const answers = run(sampleData());
  assert.deepEqual(answers.filter((a) => a.error), []);
  assert.equal(answers.length, 6);
  return run;
};

// Each example works by itself, again, and after all others.
const all = await begin();
for (const { name, sql } of [...EXAMPLES, ...EXAMPLES]) {
  const alone = await begin();
  for (const run of [alone, alone, all]) {
    const answers = run(sql());
    assert.ok(answers.length > 0, name);
    for (const answer of answers) {
      assert.equal(answer.error, undefined, name);
      assert.notEqual(answer.count, 0, name);
    }
  }
}

// What the texts in the examples say is true.
const run = await begin();
const result = (name) => run(EXAMPLES.find((e) => e.name === name).sql());
const history = result("Look back in time");
assert.equal(history[2].rows[0][0], "5000");
assert.equal(Number(history[1].rows[0][0]) + history[3].changed, 5000);
const plans = result("Plans and indexes").filter((a) => a.rows).map((a) => a.rows.join("\n"));
assert.match(plans[0], /orders_user/);
assert.doesNotMatch(plans[1], /orders_total/);
assert.match(plans[2], /orders_total/);

// What cannot work in a browser gives an error and breaks nothing.
for (const sql of ["BACKUP TO 'x'", "CREATE USER a PASSWORD 'x' SUPERUSER", "SELEKT 1", "SELECT 'ə\"\\\u0007' || 1 / 0"]) {
  const [{ error }] = run(sql);
  assert.ok(error, sql);
}
const deep = (n) => `SELECT ${"(SELECT ".repeat(n)}1${")".repeat(n)}`;
assert.equal(run(deep(45))[0].rows[0][0], "1");
assert.ok(run(deep(60))[0].error);
assert.deepEqual(run("SELECT 'ə\"\\\u0007' AS \"a\"\"b\"")[0], {
  columns: [{ name: 'a"b', number: false }],
  rows: [['ə"\\\u0007']],
  count: 1,
});
const large = run("SELECT * FROM orders a JOIN orders b ON a.user_id = b.user_id ORDER BY a.total, b.total")[0];
assert.ok(large.count > 2_000_000);
assert.equal(large.rows.length, 500);
console.log("the demo works");
