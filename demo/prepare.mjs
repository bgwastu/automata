import { copyFile, mkdir } from "node:fs/promises";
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
