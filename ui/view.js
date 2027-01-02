// Shared helpers: escaping, times, links, status, and updating the page without losing focus.
export const $ = (id) => document.getElementById(id);
export const escape = (value) => String(value ?? "").replace(/[&<>"]/g, (char) => (
  { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[char]
));
export const icon = (name) => `<svg class="icon" aria-hidden="true"><use href="#i-${name}"/></svg>`;
export const appApi = (name) => `/api/apps/${encodeURIComponent(name)}`;

export const appLink = (name, { view, container, range, deploy } = {}) => `#${new URLSearchParams({
  app: name, ...(view && { view }), ...(container && { container }), ...(deploy && { deploy }), ...(range && range !== "1h" && { range }),
})}`;
export const serverLink = (range = "1h") => range === "1h" ? "#server" : `#server?range=${range}`;

const answers = new Map();
const requests = new Map();
const KEEP = 60;

/// The last answer from `path`, to show while a new one loads.
export const cached = (path) => answers.get(path);

/// Fetch JSON. Callers asking for the same path at the same time share one request.
export function getJson(path, first) {
  let request = requests.get(path);
  if (!request) {
    request = (async () => {
      const response = await (first || fetch(path, { cache: "no-store" }));
      if (response.status === 401) location.assign("/");
      if (!response.ok) throw Error(await response.text() || response.statusText);
      const answer = await response.json();
      answers.delete(path);
      answers.set(path, answer);
      if (answers.size > KEEP) answers.delete(answers.keys().next().value);
      return answer;
    })().finally(() => requests.delete(path));
    requests.set(path, request);
  }
  return request;
}

/// Load ahead of a likely click. A failure shows when the page really asks.
export function prefetch(path) {
  if (!answers.has(path)) getJson(path).catch(() => {});
}

const markup = new WeakMap();
/// Replace the content of `node` when it changed, keeping keyboard focus and open details.
export function updateHtml(node, html) {
  if (markup.get(node) === html) return;
  const key = (item) => item.id || item.getAttribute("href") || item.parentElement?.dataset.key;
  const active = document.activeElement;
  const focused = active !== node && node.contains(active) && key(active);
  const open = new Set([...node.querySelectorAll("details[open]")].map((item) => item.dataset.key));
  node.innerHTML = html;
  markup.set(node, html);
  for (const item of node.querySelectorAll("details")) item.open = open.has(item.dataset.key);
  if (focused) {
    [...node.querySelectorAll("a, button, summary")].find((item) => key(item) === focused)?.focus({ preventScroll: true });
  }
}

const exact = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "long" });
const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const monthDay = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const fullDate = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
const timeTag = (at, text) =>
  `<time datetime="${new Date(at).toISOString()}" title="${escape(exact.format(new Date(at)))}">${escape(text)}</time>`;

export function age(at) {
  const minutes = Math.max(0, Math.floor((Date.now() - at) / 60_000));
  return timeTag(at, !minutes ? "just now" : minutes < 60 ? `${minutes}m ago` : minutes < 1440 ? `${Math.floor(minutes / 60)}h ago`
    : `${Math.floor(minutes / 1440)}d ago`);
}

function dayName(at) {
  const date = new Date(at);
  const now = new Date();
  const midnight = (d) => Date.UTC(d.getFullYear(), d.getMonth(), d.getDate());
  const days = (midnight(date) - midnight(now)) / 86_400_000;
  return { "-1": "yesterday", 0: "today", 1: "tomorrow" }[days] ||
    (date.getFullYear() === now.getFullYear() ? monthDay : fullDate).format(date);
}

export function dayTime(at, capital = false) {
  const day = dayName(at);
  return timeTag(at, `${capital ? day.charAt(0).toUpperCase() + day.slice(1) : day} at ${clock.format(new Date(at))}`);
}

/// Only daily schedules are put in words; the rest stay cron.
export function schedule(cron) {
  const daily = /^(\d+) (\d+) \* \* \*$/.exec(cron);
  return daily ? `daily at ${daily[2].padStart(2, "0")}:${daily[1].padStart(2, "0")}` : `<code>${escape(cron)}</code>`;
}

export const external = (url, html) => `<a href="${escape(url)}" target="_blank" rel="noopener">${html}</a>`;

export function commit(git, sha, label = sha?.slice(0, 7)) {
  if (!/^[\w.-]+\/[\w.-]+$/.test(git?.repo || "") || (sha && !/^[a-f0-9]+$/i.test(sha))) return escape(label);
  return external(`https://github.com/${git.repo}${sha ? `/commit/${sha}` : ""}`, escape(label));
}

/// `ghcr.io/owner/name:tag` as `name:tag`.
export const shortImage = (image) => image.split("/").at(-1).replace(/@sha256:([a-f0-9]{12})[a-f0-9]*/, "@$1");

/// Whether the image's tag moves (e.g. `:latest`, `:main`, `:stable`) rather than a pinned version or digest.
export function followsImage(image) {
  if (!image || image.includes("@")) return false;
  const last = image.split("/").at(-1);
  const colon = last.indexOf(":");
  return colon === -1 || !/\d/.test(last.slice(colon + 1));
}

export const releaseNotesUrl = (repo, version) =>
  /^[\w.-]+\/[\w.-]+$/.test(repo || "") ? `https://github.com/${repo}/releases/tag/v${encodeURIComponent(version)}` : null;

/// A version people can compare: what the image calls itself, or the start of its digest.
export function imageVersion(entry, service) {
  const info = entry?.image_info?.[service];
  const tag = /:([^/:@]+)$/.exec(entry?.image_names?.[service] || "")?.[1];
  return info?.version || (tag && tag !== "latest" ? tag : null) || info?.revision?.slice(0, 7) ||
    entry?.images?.[service]?.replace("sha256:", "").slice(0, 7) || "";
}

const imageName = (image) => shortImage(image).replace(/[:@].*$/, "");

/// What a deployment changed: a commit, or an image and its version.
export function deployed(entry, fallback) {
  const names = entry?.image_names || {};
  const updated = entry?.kind === "image_update" ? (entry.updated_services || []).filter((service) => names[service]) : [];
  // An image without a version can say which commit it was built from.
  const info = entry?.image_info?.[updated[0]];
  const git = entry?.kind === "image_update" ? (info?.version ? null : info?.git) : entry?.git || entry?.infra_git;
  if (git?.subject) return { kind: "commit", text: git.subject, git };
  const services = updated.length ? updated : Object.keys(names);
  if (services.length) {
    const more = services.length > 1 ? ` +${services.length - 1}` : "";
    return { kind: "image", text: imageName(names[services[0]]) + more, version: imageVersion(entry, services[0]) };
  }
  return fallback ? { kind: "image", text: shortImage(fallback), version: "" } : { kind: "deploy", text: "Deployment", version: "" };
}

export const deployTitle = (entry, fallback) => {
  const { text, version } = deployed(entry, fallback);
  return version ? `${text} ${version}` : text;
};

/// The same as HTML. The type of a conventional commit and the version step back from the words.
export function deployHtml(entry, fallback) {
  const { kind, text, version } = deployed(entry, fallback);
  const [, type, rest] = (kind === "commit" && /^(\w+(?:\([^)]*\))?!?:)\s+(.+)$/.exec(text)) || [null, "", text];
  return `${type ? `<span class="type">${escape(type)}</span> ` : ""}${escape(rest)}${version ? ` <code class="version">${escape(version)}</code>` : ""}`;
}
export const deployIcon = (entry, fallback) => icon(deployed(entry, fallback).kind === "commit" ? "commit" : "box");

/// Restarting and retrying need sign-in, so an open dashboard and the demo have neither.
export const canAct = (view) => ["access", "password"].includes(view.auth.mode);

/// The app's config in GitHub's editor, where changes belong.
export function editUrl(app, { infra }) {
  const [repo, branch = "main"] = infra.repo.split("#");
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo)) return null;
  return `https://github.com/${repo}/${app.config.endsWith(".yml") ? "edit" : "tree"}/${branch.split("/").map(encodeURIComponent).join("/")}/${app.config}`;
}

/// A command to run on the server, with a button that copies it.
export const command = (text) => `<span class="command"><code>${escape(text)}</code><button type="button" class="copy" data-copy="${
  escape(text)}" aria-label="Copy ${escape(text)}" title="Copy">${icon("copy")}</button></span>`;

const failing = (container) => container.health === "unhealthy" || container.state === "restarting" ||
  (container.state === "exited" && !container.status.startsWith("Exited (0)"));

export function containerStatus(container) {
  const { health, state } = container;
  return {
    tone: failing(container) ? "bad" : health === "starting" ? "busy" : state === "running" ? "good" : "off",
    label: failing(container) || health === "starting" ? health || state : state,
  };
}

/// What the app's containers are doing.
export function appStatus(app, runtimeError) {
  if (runtimeError) return { tone: "off", label: "Status unknown" };
  const problem = app.containers.find(failing);
  const running = app.containers.filter((container) => container.state === "running").length;
  const total = app.containers.length;
  if (problem) return { tone: "bad", label: `${problem.service} is ${containerStatus(problem).label}` };
  if (app.containers.some((container) => container.health === "starting")) return { tone: "busy", label: "Starting" };
  if (running === total && total) return { tone: "good", label: "Running" };
  if (running) return { tone: "warn", label: `${running} of ${total} running` };
  return app.revision ? { tone: "bad", label: "Stopped" } : { tone: "off", label: "Not deployed" };
}

/// The app's state as people should read it. Red: the app itself is not working. Orange: it runs, but
/// its latest change or a task failed. Blue: something is happening right now, which outranks both.
export function appState(app, view) {
  const status = appStatus(app, view.runtime_error);
  if (app.busy?.startsWith("restart")) return { tone: "busy", label: "Restarting" };
  if (app.deployment_phase) return { tone: "busy", label: app.deployment_phase === "queued" ? "Deploy queued" : "Deploying" };
  if (status.tone === "bad") return status;
  const issues = view.issues.filter((issue) => issue.app === app.name);
  if (!issues.length) return status;
  const deploy = app.failed && issues.some((issue) => issue.key.endsWith(":error"));
  return { tone: "warn", label: deploy ? "Deploy failed" : "Needs attention", running: status.tone === "good" };
}

/// Work in progress spins; everything else is a dot. Neither is ever the only sign of a problem.
export const mark = (tone) => `<i class="${tone === "busy" ? "spinner" : `dot ${tone}`}"></i>`;
export const dot = ({ tone, label }) => `${mark(tone)}<span class="sr-only">${escape(label)}</span>`;
export const statusText = ({ tone, label }) => `${mark(tone)}${escape(label)}`;

export function avatar(name) {
  const words = name.match(/[\p{L}\p{N}]+/gu) || [];
  const initials = words.length > 1 ? words[0][0] + words.at(-1)[0] : Array.from(words[0] || "?").slice(0, 2).join("");
  const color = [...name.toLowerCase()].reduce((hash, char) => (Math.imul(hash, 31) + char.codePointAt(0)) >>> 0, 0) % 6;
  return `<span class="avatar avatar-${color}" aria-hidden="true">${escape(initials.toUpperCase())}</span>`;
}
