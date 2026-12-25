// The demo worker fakes the API the dashboard reads. This holds it to the shapes the server
// recorded in contract.json. Run with `node --test demo/contract.test.mjs`.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

const read = (path) => readFile(new URL(path, import.meta.url), "utf8");
// Wrangler imports Cargo.toml as text; Node needs it inlined.
const source = (await read("./worker.mjs")).replace(
  'import cargo from "../Cargo.toml";',
  `const cargo = ${JSON.stringify(await read("../Cargo.toml"))};`,
);
const { default: worker } = await import(`data:text/javascript,${encodeURIComponent(source)}`);
const contract = JSON.parse(await read("./contract.json"));
const dynamic = ["images", "image_names", "image_refs", "image_info", "route_access"];

function shape(value, path, out) {
  if (Array.isArray(value)) value.forEach((item) => shape(item, `${path}[]`, out));
  else if (value && typeof value === "object") {
    for (const [key, item] of Object.entries(value)) {
      const next = `${path}.${dynamic.some((name) => path.endsWith(`.${name}`)) ? "*" : key}`;
      out.add(next);
      shape(item, next, out);
    }
  }
  return out;
}

const get = async (path) => {
  const response = await worker.fetch(new Request(`https://demo.example${path}`));
  assert.equal(response.status, 200, path);
  return response.json();
};

test("the demo returns every field the server does", async () => {
  const found = new Set();
  const state = await get("/api/state");
  shape(state, "state", found);
  for (const { name } of state.apps) {
    for (const view of ["deployments", "jobs", "activity"]) shape(await get(`/api/apps/${name}/${view}`), view, found);
    shape(await get(`/api/monitoring?app=${name}`), "monitoring", found);
  }
  shape(await get("/api/monitoring"), "monitoring", found);
  // A field only counts as missing where the demo has the object that should hold it.
  const parent = (path) => path.slice(0, path.lastIndexOf("."));
  const present = new Set([...found].flatMap((path) => [path, parent(path)]));
  const missing = contract.filter((path) => !found.has(path) && present.has(parent(path)));
  assert.deepEqual(missing, []);
});
