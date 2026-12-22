// What each screen shows: Apps, App and Server.
import {
  $, age, appApi, appLink, appState, avatar, commit, containerStatus, dayTime, deployTitle, dot, escape, external, icon,
  schedule, shortImage, statusText, updateHtml,
} from "/api/dashboard/view.js";
import { bytes, percent } from "/api/dashboard/monitor.js";

// The line that says what went wrong, as the server picks it for alerts.
function summary(detail) {
  const [first = "", ...rest] = detail.split("\n").map((line) => line.trim()).filter(Boolean);
  return first.endsWith("keeps failing after start") ? first : rest.at(-1) || first;
}

/// An issue's title without the app's name, for places that already show it.
function shortTitle(issue) {
  if (issue.key.endsWith(":health")) return "Unhealthy";
  const title = issue.title.startsWith(issue.app) ? issue.title.slice(issue.app.length).replace(/^:?\s+/, "") : issue.title;
  return title.charAt(0).toUpperCase() + title.slice(1);
}

/// A problem as one quiet row: what is wrong, and the full message once opened.
function problemRow(key, title, detail) {
  const line = summary(detail);
  const text = `${icon("x")}<span class="change">${escape(title)}</span>`;
  return line === detail && line.length < 90 ? `<li class="row problem">${text}<span class="age">${escape(line)}</span></li>`
    : `<li class="problem"><details data-key="${escape(key)}"><summary>${text}<span class="age">${escape(line)}</span></summary>
      <div class="body"><pre>${escape(detail)}</pre></div></details></li>`;
}

/// Problems no app shows. An app's own appear on its card and where they belong on its page.
export function renderAlerts(view, app) {
  const listed = new Set(view.apps.map((item) => item.name));
  const invalid = new Set(view.invalid.map((item) => `app:${item.name}:config`));
  const issues = app ? [] : view.issues.filter((issue) => !listed.has(issue.app) && !invalid.has(issue.key));
  $("alerts").hidden = !issues.length;
  updateHtml($("alerts"), issues.map((issue) => problemRow(issue.key, issue.title, issue.detail)).join(""));
}

/// Whether the last backup failed or left something out.
export const backupProblem = (app) => !!app.backup?.last && (!app.backup.last.ok || !!app.backup.last.message);

// A card says what is wrong, or what is happening, or else what was deployed last.
function appCard(app, view) {
  const issues = view.issues.filter((issue) => issue.app === app.name);
  const title = app.revision ? deployTitle(app.running_deploy, app.image) : "";
  const status = appState(app, view);
  let note = status.tone === "good" ? "" : status.label;
  if (status.tone === "warn" && issues.length) {
    note = shortTitle(issues[0]) + (issues.length > 1 ? ` +${issues.length - 1}` : "");
  }
  const at = app.deployment_activity_at ?? app.deployed_at;
  const [host, ...others] = app.urls;
  const hostHtml = !host ? "" : (host.startsWith("*.") ? escape(host) : external(`https://${host}`, escape(host))) +
    (others.length ? ` <span title="${escape(others.join(", "))}">+${others.length}</span>` : "");
  return {
    key: app.name, rank: { bad: 0, warn: 1, busy: 2 }[status.tone] ?? 3, at: at ?? 0, text: [app.name, title, ...app.urls].join(" "),
    html: `${avatar(app.name)}
      <a class="name" href="${appLink(app.name)}">${escape(app.name)}</a><span class="corner">${dot(status)}</span>
      <span class="host">${hostHtml}</span>
      <span class="change ${note ? status.tone : ""}" title="${escape(note || title)}">${escape(note || title)}</span>
      <span class="age">${at ? age(at) : ""}</span>`,
  };
}

const invalidCard = ({ name, error }) => ({
  key: name, rank: -1, at: 0, text: name,
  html: `${avatar(name)}<strong class="name">${escape(name)}</strong><span class="corner">${dot({ tone: "warn", label: "Problem" })}</span>
    <span class="host"></span><details class="wide invalid" data-key="invalid-${escape(name)}"><summary class="warn">Invalid config</summary><p class="muted">${escape(error)}</p></details>`,
});

export function renderApps(view) {
  const all = [...view.invalid.map(invalidCard), ...view.apps.map((app) => appCard(app, view))];
  const query = $("search").value.trim().toLowerCase();
  const cards = all.filter((card) => card.text.toLowerCase().includes(query))
    .sort((a, b) => a.rank - b.rank || b.at - a.at || a.key.localeCompare(b.key));
  updateHtml($("apps"), cards.map((card) => `<li class="card">${card.html}</li>`).join(""));
  $("empty").hidden = !!cards.length;
  $("empty").textContent = all.length ? "No matches" : "No apps yet";
}

const access = {
  protected: ["shield", "Protected"],
  path_scoped: ["shield", "Partly protected"],
  public_bypass: ["globe", "Public"],
  no_application: ["globe", "Public"],
};

function hostItem(host, route) {
  const [glyph, label] = access[route?.status] || ["minus", "Access unknown"];
  const paths = route?.public_paths || [];
  const hint = label + (paths.length ? `. Public: ${paths.join(", ")}` : "");
  return `<li title="${escape(hint)}">${icon(glyph)}<span class="sr-only">${escape(hint)}</span>${
    host.startsWith("*.") ? escape(host) : external(`https://${host}`, escape(host))}</li>`;
}

export function renderApp(app, view) {
  $("app-title").textContent = app.name;
  updateHtml($("app-avatar"), avatar(app.name));
  const status = appState(app, view);
  const text = statusText(status.running ? { tone: "warn", label: "Running" } : status);
  updateHtml($("app-status"), app.deployment_phase || app.failed
    ? `<a href="${appLink(app.name, { view: "deployments" })}">${text}</a>` : text);
  updateHtml($("hosts"), app.urls.map((host) => hostItem(host, app.route_access?.[host])).join(""));
  $("hold").hidden = !app.rollback_hold;
  $("hold").textContent = `Deploys paused. Resume with: automata resume ${app.name}`;

  const git = app.running_deploy?.git || app.running_deploy?.infra_git;
  const title = deployTitle(app.running_deploy, app.image);
  // The latest attempt when it failed, then what is live. The icons say which is which.
  const failed = !app.deployment_phase && app.failed_deploy;
  // Health is on the status and the containers, backups on their tab. Whatever is left goes here.
  const other = view.issues.filter((issue) => issue.app === app.name && !/:(health|backup|coverage)$/.test(issue.key) &&
    issue.detail !== app.failed_deploy?.error && !(app.deployment_phase && app.failed));
  const problems = other.map((issue) => problemRow(issue.key, shortTitle(issue), issue.detail)).join("");
  updateHtml($("release"), app.revision || failed || problems ? `<ul class="box rows" role="list">${problems}${failed ? `<li class="row release">
      <span class="warn">${icon("x")}</span><a class="name change" href="${appLink(app.name, { view: "deployments", deploy: failed.id })}"
        title="${escape(summary(failed.error))}"><span class="sr-only">Failed: </span>${escape(deployTitle(failed))}</a>
      <span class="age">${age(failed.at)}</span></li>` : ""}${app.revision ? `<li class="row release">
      <span class="good">${icon("check")}</span><span class="change"><span class="sr-only">Live: </span>${git ? commit(git, git.sha, title) : escape(title)}</span>
      <span class="age">${app.deployed_at ? age(app.deployed_at) : ""}</span></li>` : ""}</ul>` : '<p class="muted">Not deployed</p>');

  updateHtml($("containers"), app.containers.length ? `<ul class="box rows" role="list">${app.containers.map((container) => {
    const state = containerStatus(container);
    const uptime = container.status.replace(/\s*\((healthy|unhealthy|health: starting)\)/, "").replace(/^Up /, "");
    return `<li class="row container">${dot(state)}
      <a class="name" href="${appLink(app.name, { view: "logs", container: container.id })}" title="Logs">${escape(container.service)}</a>
      <span class="change muted" title="${escape(container.image)}">${escape(shortImage(container.image))}</span>
      <span class="age">${["bad", "busy", "warn"].includes(state.tone) ? `<span class="${state.tone}">${escape(state.label)}</span> ` : ""}${escape(uptime)}</span>
      ${icon("right")}</li>`;
  }).join("")}</ul>` : `<p class="muted">${view.runtime_error ? "Docker unavailable" : "None"}</p>`);
}

export function renderLogContainers(app, selected) {
  const containers = logSources(app);
  $("log-containers").hidden = containers.length < 2 && !selected;
  const item = (label, id) => `<a href="${appLink(app.name, { view: "logs", container: id })}" data-stay ${
    (id || "") === (selected || "") ? 'aria-current="true"' : ""}>${escape(label)}</a>`;
  updateHtml($("log-containers"), item("All") + containers.map(({ id, service }) => item(service, id)).join(""));
}

/// The app's containers as the log names and colours them. Copies of one service keep their full name.
export function logSources(app) {
  return [...app.containers].sort((a, b) => a.name.localeCompare(b.name)).map(({ id, name, service }, index, all) =>
    ({ id, name, index, service: all.filter((other) => other.service === service).length > 1 ? name : service }));
}

/// A saved log, read in place. `openLogs` holds what has been loaded, by address.
export const openLogs = new Map();
function savedLog(url) {
  const text = openLogs.get(url);
  return text == null ? `<button type="button" class="plain" data-log="${escape(url)}">Show log</button>`
    : `<pre class="console saved" tabindex="0">${escape(text.trim() || "No output")}</pre>`;
}

const facts = (items) => `<dl class="facts">${items.filter(([, value]) => value)
  .map(([label, value]) => `<dt>${escape(label)}</dt><dd>${value}</dd>`).join("")}</dl>`;
const none = (text) => `<p class="muted">${text}</p>`;

/// A row that opens: what it is, how it went if that matters, and when.
const opens = (key, title, state, time, body) => `<li><details data-key="${escape(key)}">
  <summary><span class="change">${title}</span><span>${state}</span><span class="age">${time}</span></summary>
  <div class="body">${body}</div></details></li>`;
const rows = (items) => `<ul class="box rows" role="list">${items.join("")}</ul>`;

export function deploymentsHtml(app, entries) {
  return entries.length ? rows(entries.map((entry) => {
    const state = entry.active ? '<span class="good">Live</span>' : entry.error ? '<span class="warn">Failed</span>'
      : entry.kind === "rollback" ? '<span class="muted">Rollback</span>' : "";
    const services = new Set([...Object.keys(entry.image_names || {}), ...Object.keys(entry.images || {})]);
    const images = [...services].map((service) => {
      const refs = [entry.image_names?.[service], ...(entry.image_refs?.[service] || []), entry.images?.[service]].filter(Boolean);
      return [service, [...new Set(refs)].map((ref) => `<code>${escape(ref)}</code>`).join("<br>")];
    });
    const known = [entry.commit, entry.infra_commit].some((sha) => sha?.startsWith(entry.rev));
    return opens(entry.id, escape(deployTitle(entry)), state, age(entry.at), `
      ${entry.error ? `<pre>${escape(entry.error)}</pre>` : ""}
      ${facts([
        ["Time", dayTime(entry.at, true)],
        ["App", entry.commit && `${commit(entry.git, entry.commit)} ${escape(entry.git?.repo)}`],
        ["Infra", entry.infra_commit && `${commit(entry.infra_git, entry.infra_commit)} ${escape(entry.infra_git?.repo)}`],
        ["Revision", !known && `<code>${escape(entry.rev)}</code>`],
        ...images,
      ])}
      ${entry.has_logs ? savedLog(`${appApi(app.name)}/deployments/${encodeURIComponent(entry.id)}/logs`) : ""}`);
  })) : none("No deploys");
}

const runStates = {
  queued: ["busy", "Queued"], running: ["busy", "Running"], cancelling: ["busy", "Cancelling"],
  cancelled: ["muted", "Cancelled"], succeeded: ["good", "OK"],
  failed: ["bad", "Failed"], timed_out: ["bad", "Timed out"], interrupted: ["bad", "Interrupted"],
};
const runState = ({ status }) => {
  const [tone, label] = runStates[status] || ["muted", status];
  return `<span class="${tone}">${escape(label)}</span>`;
};

export function jobsHtml(app, { jobs, runs, timezone }) {
  return jobs.length ? rows(jobs.map((job) => {
    const own = runs.filter((run) => run.job_id === job.id);
    return opens(`job-${job.id}`, escape(job.name), own.length ? runState(own[0]) : "",
      job.paused ? "Paused" : job.next_at ? `Next ${dayTime(job.next_at)}` : "", `
      ${facts([["Schedule", `<code>${escape(job.schedule)}</code> ${escape(timezone)}`], ["Container", escape(job.service)]])}
      ${own.length ? `<ul class="lines" role="list">${own.slice(0, 10).map((run) => `<li>
        <span>${dayTime(run.finished_at ?? run.started_at ?? run.queued_at, true)}</span>
        ${runState(run)}
        ${run.message ? `<span class="wide muted">${escape(run.message)}</span>` : ""}
        ${run.finished_at != null ? `<div class="wide">${savedLog(`${appApi(app.name)}/job-runs/${run.id}/logs`)}</div>` : ""}</li>`).join("")}</ul>` : none("No runs")}`);
  })) : none("No jobs");
}

const size = (value) => value == null ? "" : value >= 1e9 ? `${(value / 1e9).toFixed(1)} GB` : `${(value / 1e6).toFixed(1)} MB`;

export function backupsHtml(app, [snapshots, activity]) {
  const { last, next, schedule: cron } = app.backup;
  const restores = activity.filter((entry) => ["restore", "restore_test"].includes(entry.kind));
  const bad = backupProblem(app) ? opens("last", dayTime(last.at, true), `<span class="warn">${last.ok ? "Incomplete" : "Failed"}</span>`, "",
    `<pre>${escape(last.message || "No details")}</pre>`) : "";
  return `<p class="muted next">Next ${next != null ? dayTime(next) : schedule(cron)}</p>
    ${bad || snapshots.length ? rows([bad, ...snapshots.map((item) => `<li class="row"><span class="change">${dayTime(item.time, true)}</span>
      <span class="muted">${escape(item.id.split("/")[0])}</span><span class="age">${size(item.size)}</span></li>`)]) : none("No backups")}
    ${restores.length ? `<header class="section"><h2>Restores</h2></header>${rows(restores.map((entry) => `<li class="row">
      <span class="change">${escape(entry.label)}</span>${runState(entry)}<span class="age">${dayTime(entry.at, true)}</span>
      ${entry.detail ? `<span class="wide muted">${escape(entry.detail)}</span>` : ""}</li>`))}` : ""}`;
}

/// Every app's share, largest first, with bars against the largest.
export function renderServerApps(view, report, fresh, by) {
  const usage = new Map(report.rows.map((row) => [row.app, row]));
  const apps = view.apps.map((app) => ({ name: app.name, stats: fresh ? usage.get(app.name) : undefined }))
    .sort((a, b) => (b.stats?.[by] ?? -1) - (a.stats?.[by] ?? -1) || a.name.localeCompare(b.name));
  const cell = (stats, key, text) => {
    const most = Math.max(...apps.map((app) => app.stats?.[key] ?? 0));
    return `<td>${text(stats?.[key])}<span class="bar"><i style="width:${most ? Math.round(100 * (stats?.[key] ?? 0) / most) : 0}%"></i></span></td>`;
  };
  const head = (key, label) => `<th scope="col" aria-sort="${key === by ? "descending" : "none"}"><button id="sort-${key}" type="button" class="plain" data-sort="${key}">${label}</button></th>`;
  updateHtml($("server-apps"), apps.length ? `<table class="box"><thead><tr><th scope="col">App</th>${head("cpu", "CPU")}${head("memory", "Memory")}</tr></thead>
    <tbody>${apps.map(({ name, stats }) => `<tr>
      <th scope="row">${avatar(name)}<a class="name" href="${appLink(name)}">${escape(name)}</a></th>
      ${cell(stats, "cpu", percent)}${cell(stats, "memory", bytes)}</tr>`).join("")}</tbody></table>` : "");
}

export function renderAbout({ auth, infra, settings, latest }) {
  const repo = infra.repo.split("#")[0];
  const applied = infra.applied_commit;
  const waiting = infra.desired_commit && infra.desired_commit !== applied;
  const backup = settings?.backup;
  const items = [
    ["Infra", `${commit({ repo }, null, repo)} ${applied ? commit({ repo }, applied) : ""}${
      waiting ? `, waiting for ${commit({ repo }, infra.desired_commit)}` : ""}`],
    ["Sign-in", { access: "Cloudflare Access", password: "Password", open: "Off", demo: "Demo" }[auth.mode] || "Unknown"],
    ...(settings?.tunnel_name ? [["Tunnel", escape(settings.tunnel_name)]] : []),
    ["Backups", backup ? `${escape(backup.bucket + (backup.prefix ? `/${backup.prefix}` : ""))}, ${schedule(backup.schedule)}` : "Off"],
    ...(settings && !settings.automatic_updates ? [["Updates", "Off"]] : []),
    ...(latest ? [["New version", escape(latest)]] : []),
  ];
  updateHtml($("about"), items.map(([label, value]) => `<dt>${label}</dt><dd>${value}</dd>`).join(""));
}

export function renderFooter({ infra, auth, version, demo }) {
  const synced = infra.synced_at ? ` ${age(infra.synced_at)}`.replace(/(\d+[mhd])</, "$1 ago<") : "";
  updateHtml($("sync"), infra.syncing ? "Syncing" : infra.requested > infra.completed ? "Sync queued"
    : infra.access_blocked || infra.result === false ? `<span class="bad">Sync incomplete</span>${synced}`
    : infra.result ? `Synced${synced}` : "Not synced yet");
  $("version").textContent = `${version}${demo ? " demo" : ""}`;
  $("logout").hidden = !auth.password;
}
