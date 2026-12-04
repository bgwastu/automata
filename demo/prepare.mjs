import { copyFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { dirname } from "node:path";
import { fileURLToPath } from "node:url";

const assets = {
  "index.html": "index.html",
  "style.css": "style.css",
  "app.js": "app.js",
  "favicon.png": "automata-icon.png",
  "api/dashboard/view.js": "view.js",
  "api/dashboard/jobs.js": "jobs.js",
  "api/dashboard/logs.js": "logs.js",
  "api/dashboard/monitor.js": "monitor.js",
  "api/dashboard/toast.js": "toast.js",
};

for (const [url, file] of Object.entries(assets)) {
  const destination = new URL(`./.assets/${url}`, import.meta.url);
  await mkdir(dirname(fileURLToPath(destination)), { recursive: true });
  await copyFile(new URL(`../ui/${file}`, import.meta.url), destination);
}

// The worker reports the version in Cargo.toml, so each release deploys a matching demo.
const cargo = await readFile(new URL("../Cargo.toml", import.meta.url), "utf8");
const version = cargo.match(/^version = "(.+)"$/m)?.[1];
if (!version) throw new Error("Cargo.toml has no package version");
await writeFile(new URL("./version.mjs", import.meta.url), `export const version = ${JSON.stringify(version)};\n`);
