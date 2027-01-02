// What each screen shows: Apps, App and Server.
import {
  $, age, appApi, appLink, appState, avatar, canAct, command, commit, containerStatus, dayTime, deployed, deployHtml,
  deployIcon, deployTitle, dot, editUrl, escape, external, followsImage, icon, imageVersion, releaseNotesUrl, schedule,
  shortImage, statusText, updateHtml,
} from "/api/dashboard/view.js";
import { bytes, percent } from "/api/dashboard/monitor.js";

// The line that says what went wrong, as the server picks it for alerts.
function summary(detail) {
  const [first = "", ...rest] = detail.split("\n").map((line) => line.trim()).filter(Boolean);
  return first.endsWith("keeps failing after start") ? first : rest.at(-1) || first;
}

/// What an app's issue is about: `app:web:job:tidy` is about a job.
const topic = (issue) => issue.key.split(":")[2];
const backupTopics = ["backup", "coverage", "overdue", "restore"];
/// Whether something on the Backups or Jobs tab needs attention.
export const tabProblem = (app, view, tab) => view.issues.some((issue) => issue.app === app.name &&
  (tab === "jobs" ? topic(issue) === "job" : backupTopics.includes(topic(issue))));

/// An issue's title without the app's name, for places that already show it.
function shortTitle(issue) {
  if (topic(issue) === "health") return "Unhealthy";
  const title = issue.title.startsWith(issue.app) ? issue.title.slice(issue.app.length).replace(/^:?\s+/, "") : issue.title;
  return title.charAt(0).toUpperCase() + title.slice(1);
}

const chevron = '<svg class="icon chevron" aria-hidden="true"><use href="#i-right"/></svg>';

/// A problem as one quiet row: what is wrong, and the full message once opened.
function problemRow(key, title, detail) {
  const line = summary(detail);
  const text = `${icon("x")}<span class="change">${escape(title)}</span>`;
  return line === detail && line.length < 90 ? `<li class="row problem">${text}<span class="age">${escape(line)}</span></li>`
    : `<li class="problem"><details data-key="${escape(key)}"><summary>${text}<span class="age">${escape(line)}</span>${chevron}</summary>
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
    issue: status.tone === "bad" || status.tone === "warn",
    noBackup: !!app.no_backup,
    auto: app.image ? followsImage(app.image) : Object.values(app.running_deploy?.image_names || {}).some(followsImage),
    html: `${avatar(app.name)}
      <a class="name" href="${appLink(app.name)}">${escape(app.name)}</a><span class="corner">${dot(status)}</span>
      <span class="host">${hostHtml}</span>
      <span class="last">${note ? `<span class="change ${status.tone}">${escape(note)}</span>`
    : app.revision ? `${deployIcon(app.running_deploy, app.image)}<span class="change" title="${escape(title)}">${deployHtml(app.running_deploy, app.image)}</span>` : ""}
        ${app.no_backup ? '<span class="tag">No backup</span>' : ""}<span class="age">${at ? age(at) : ""}</span></span>`,
  };
}

const invalidCard = ({ name, error }) => ({
  key: name, rank: -1, at: 0, text: name, issue: true, noBackup: false, auto: false,
  html: `${avatar(name)}<strong class="name">${escape(name)}</strong><span class="corner">${dot({ tone: "warn", label: "Problem" })}</span>
    <span class="host"></span><details class="wide invalid" data-key="invalid-${escape(name)}"><summary class="warn">Invalid config${chevron}</summary><p class="muted">${escape(error)}</p></details>`,
});

export function renderApps(view, filter = "all") {
  const all = [...view.invalid.map(invalidCard), ...view.apps.map((app) => appCard(app, view))];
  const counts = {
    all: all.length,
    issues: all.filter((card) => card.issue).length,
    "no-backup": all.filter((card) => card.noBackup).length,
    auto: all.filter((card) => card.auto).length,
  };
  const chips = [
    ["all", `All (${counts.all})`],
    ["issues", `${counts.issues ? '<i class="dot warn" aria-hidden="true"></i> ' : ""}Issues (${counts.issues})`],
    ["no-backup", `No backup (${counts["no-backup"]})`],
    ["auto", `Auto-updating (${counts.auto})`],
  ];
  const filters = $("apps-filters");
  filters.hidden = !all.length;
  updateHtml(filters, chips.map(([key, label]) =>
    `<button type="button" class="filter-chip" data-filter="${key}" aria-pressed="${filter === key}">${label}</button>`).join(""));

  const query = $("search").value.trim().toLowerCase();
  const cards = all
    .filter((card) => card.text.toLowerCase().includes(query))
    .filter((card) => filter === "all" || (filter === "issues" ? card.issue : filter === "no-backup" ? card.noBackup : card.auto))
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
  return `<li title="${escape(hint)}">${host.startsWith("*.") ? escape(host) : external(`https://${host}`, escape(host))}
    <span class="tag">${icon(glyph)}${escape(label)}</span></li>`;
}

export function renderApp(app, view) {
  $("app-title").textContent = app.name;
  updateHtml($("app-avatar"), avatar(app.name));
  const status = appState(app, view);
  const text = statusText(status);
  updateHtml($("app-status"), app.deployment_phase || app.failed
    ? `<a href="${appLink(app.name, { view: "deployments" })}">${text}</a>` : text);
  updateHtml($("hosts"), app.urls.map((host) => hostItem(host, app.route_access?.[host])).join("") +
    (app.no_backup ? `<li><span class="tag">${icon("archive")}No backup</span></li>` : ""));
  const edit = editUrl(app, view);
  $("edit").hidden = !edit;
  if (edit) $("edit").href = edit;
  $("restart").hidden = !canAct(view) || !app.revision;
  $("restart").disabled = !!app.busy;
  $("restart").dataset.app = app.name;
  $("hold").hidden = !app.rollback_hold;
  updateHtml($("hold"), `Deploys paused ${command(`sudo automata resume ${app.name}`)}`);

  const live = app.running_deploy;
  const git = live?.git || live?.infra_git;
  const sha = git && deployed(live, app.image).kind === "commit" ? ` <code class="version">${commit(git, git.sha)}</code>` : "";
  // The latest attempt when it failed, then what is live.
  const failed = !app.deployment_phase && app.failed_deploy;
  // Health is on the status and the containers; jobs and backups have their tabs. The rest goes here.
  const other = view.issues.filter((issue) => issue.app === app.name && !["health", "job", ...backupTopics].includes(topic(issue)) &&
    issue.detail !== app.failed_deploy?.error && !(app.deployment_phase && app.failed));
  const problems = other.map((issue) => problemRow(issue.key, shortTitle(issue), issue.detail)).join("");
  const release = (state, tone, title, at, more) => `<li class="row release"><span class="state ${tone}">${icon(tone === "good" ? "check" : "x")}${state}</span>
    ${title}<span class="age">${at ? age(at) : ""}</span>${more ? `<span class="more">${more}</span>` : ""}</li>`;
  updateHtml($("release"), app.revision || failed || problems ? `<ul class="box rows" role="list">${problems}${
    failed ? release("Failed", "warn", `<a class="name change" href="${appLink(app.name, { view: "deployments", deploy: failed.id })}">${deployHtml(failed)}</a>`,
      failed.at, escape(summary(failed.error)) + (app.can_retry && canAct(view)
        ? ` <button type="button" class="plain" data-act="retry" data-app="${escape(app.name)}">Retry</button>` : "")) : ""}${
    app.revision ? release("Live", "good", `<span class="change">${deployHtml(live, app.image)}${sha}</span>`, app.deployed_at) : ""}</ul>`
    : '<p class="muted">Not deployed</p>');

  updateHtml($("containers"), app.containers.length ? `<ul class="box rows" role="list">${app.containers.map((container) => {
    const state = containerStatus(container);
    const uptime = container.status.replace(/\s*\((healthy|unhealthy|health: starting)\)/, "");
    // Docker shows only an id once a tag has moved on; the deployment knows the name.
    const image = live?.image_names?.[container.service] || container.image;
    return `<li class="row container">${dot(state)}
      <a class="name" href="${appLink(app.name, { view: "logs", container: container.id })}" title="Open logs">${escape(container.service)}</a>
      <span class="change muted" title="${escape(image)}">${escape(shortImage(image))} <span class="tag">${followsImage(image) ? "Auto" : "Pinned"}</span></span>
      <span class="age">${["bad", "busy", "warn"].includes(state.tone) ? `<span class="${state.tone}">${escape(state.label)}</span> ` : ""}${escape(uptime)}</span>
      <span class="row-hint">Logs</span>${icon("right")}</li>`;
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
  <summary><span class="change">${title}</span><span>${state}</span><span class="age">${time}</span>${chevron}</summary>
  <div class="body">${body}</div></details></li>`;
const rows = (items) => `<ul class="box rows" role="list">${items.join("")}</ul>`;

export function deploymentsHtml(app, entries, view) {
  return entries.length ? rows(entries.map((entry, index) => {
    const state = entry.active ? '<span class="good">Live</span>' : entry.error ? '<span class="warn">Failed</span>'
      : entry.kind === "rollback" ? '<span class="muted">Rollback</span>' : "";
    const services = new Set([...Object.keys(entry.image_names || {}), ...Object.keys(entry.images || {})]);
    // What each service ran before, to show what an update replaced.
    const before = entries.slice(index + 1).find((older) => !older.error && Object.keys(older.images || {}).length);
    const images = [...services].map((service) => {
      const id = entry.images?.[service];
      const exact = entry.image_refs?.[service]?.[0] || id;
      const name = entry.image_names?.[service];
      const [now, old] = [imageVersion(entry, service), imageVersion(before, service)];
      const changed = id && before?.images?.[service] && before.images[service] !== id && old !== now;
      const version = changed ? `<code>${escape(old)}</code> → <code>${escape(now)}</code>` : `<code>${escape(now)}</code>`;
      const mode = name ? ` <span class="tag">${followsImage(name) ? "Auto" : "Pinned"}</span>` : "";
      return [service, `${name ? escape(shortImage(name).replace(/[:@].*$/, "")) : "Built here"} ${version}${mode}${
        exact ? ` <button type="button" class="copy" data-copy="${escape(exact)}" aria-label="Copy the digest of ${escape(service)}" title="Copy ${escape(exact)}">${icon("copy")}</button>` : ""}`];
    });
    const known = [entry.commit, entry.infra_commit].some((sha) => sha?.startsWith(entry.rev));
    const rollbackHtml = entry.can_rollback && (canAct(view)
      ? `<button type="button" class="danger-subtle" data-confirm="rollback" data-app="${escape(app.name)}" data-deployment="${escape(entry.id)}" data-label="${escape(deployTitle(entry))}">Rollback</button>`
      : command(`sudo automata rollback ${app.name} ${entry.id}`));
    return opens(entry.id, `${deployIcon(entry)}${deployHtml(entry)}`, state, age(entry.at), `
      ${entry.error ? `<pre>${escape(entry.error)}</pre>` : ""}
      ${facts([
        ["Time", dayTime(entry.at, true)],
        ["App", entry.commit && `${commit(entry.git, entry.commit)} in ${escape(entry.git?.repo)}`],
        ["Infra", entry.infra_git && `${commit(entry.infra_git, entry.infra_git.sha)} in ${escape(entry.infra_git.repo)}`],
        ["Revision", !known && `<code>${escape(entry.rev)}</code>`],
        ...images,
        ["Roll back", rollbackHtml],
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

export function jobsHtml(app, { jobs, runs, timezone }, view) {
  return jobs.length ? rows(jobs.map((job) => {
    const own = runs.filter((run) => run.job_id === job.id);
    const jobArg = /^[\w.-]+$/.test(job.name) ? job.name : `'${job.name.replaceAll("'", "'\\''")}'`;
    const runHtml = canAct(view)
      ? `<button type="button" data-confirm="run-job" data-app="${escape(app.name)}" data-job="${job.id}" data-label="${escape(job.name)}">Run job</button>`
      : command(`sudo automata run ${app.name} ${jobArg}`);
    return opens(`job-${job.id}`, escape(job.name), own.length ? runState(own[0]) : "",
      job.paused ? "Paused" : job.next_at ? `Next ${dayTime(job.next_at)}` : "", `
      ${facts([["Schedule", `<code>${escape(job.schedule)}</code> ${escape(timezone)}`], ["Service", escape(job.service)],
        ["Command", `<code>${escape(job.command[0] === "sh" && job.command[1] === "-c" ? job.command[2] : job.command.join(" "))}</code>`],
        ["Run", runHtml]])}
      ${own.length ? `<ul class="lines" role="list">${own.slice(0, 10).map((run) => `<li>
        <span>${dayTime(run.finished_at ?? run.started_at ?? run.queued_at, true)}</span>
        ${runState(run)}
        ${run.message ? `<span class="wide muted">${escape(run.message)}</span>` : ""}
        ${run.finished_at != null ? `<div class="wide">${savedLog(`${appApi(app.name)}/job-runs/${run.id}/logs`)}</div>` : ""}</li>`).join("")}</ul>` : none("No runs")}`);
  })) : none("No jobs");
}

const size = (value) => value == null ? "" : value >= 1e9 ? `${(value / 1e9).toFixed(1)} GB` : `${(value / 1e6).toFixed(1)} MB`;

export function backupsHtml(app, [snapshots, activity], view) {
  const { last, next, schedule: cron } = app.backup;
  const restores = activity.filter((entry) => ["restore", "restore_test"].includes(entry.kind));
  const bad = last && (!last.ok || last.message) ? opens("last", dayTime(last.at, true), `<span class="warn">${last.ok ? "Incomplete" : "Failed"}</span>`, "",
    `<pre>${escape(last.message || "No details")}</pre>`) : "";
  const late = view.issues.find((issue) => issue.app === app.name && topic(issue) === "overdue");
  return `${late ? `<p class="warn next">${escape(late.detail)}</p>` : ""}<p class="muted next">Next ${next != null ? dayTime(next) : schedule(cron)}</p>
    ${bad || snapshots.length ? rows([bad, ...snapshots.map((item) => opens(item.id, dayTime(item.time, true), `<span class="muted">${escape(item.id.split("/")[0])}</span>`, size(item.size),
      facts([["Test", command(`sudo automata test-restore ${app.name} ${item.id}`)], ["Restore", command(`sudo automata restore ${app.name} ${item.id}`)]])))]) : none("No backups")}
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

export function renderAbout(view) {
  const { auth, infra, settings, latest, release_repo: releaseRepo } = view;
  const repo = infra.repo.split("#")[0];
  const applied = infra.applied_commit;
  const waiting = infra.desired_commit && infra.desired_commit !== applied;
  const backup = settings?.backup;
  const canUpdate = canAct(view) && settings?.automatic_updates !== false;
  const notes = latest && releaseNotesUrl(releaseRepo || "bgwastu/automata", latest);
  const updateRow = latest
    ? [["New version", `${notes ? external(notes, escape(latest)) : escape(latest)}${
      canUpdate ? ` <button type="button" data-confirm="self-update" data-label="${escape(latest)}">Check / Update now</button>` : ""}`]]
    : settings && !settings.automatic_updates ? [["Updates", "Off"]]
      : canUpdate ? [["Updates", '<button type="button" data-confirm="self-update">Check / Update now</button>']] : [];
  const items = [
    ["Infra", `${commit({ repo }, null, repo)} ${applied ? commit({ repo }, applied) : ""}${
      waiting ? `, waiting for ${commit({ repo }, infra.desired_commit)}` : ""}`],
    ["Sign-in", { access: "Cloudflare Access", password: "Password", open: "Off", demo: "Demo" }[auth.mode] || "Unknown"],
    ...(settings?.tunnel_name ? [["Tunnel", escape(settings.tunnel_name)]] : []),
    ["Backups", backup ? `${escape(backup.bucket + (backup.prefix ? `/${backup.prefix}` : ""))}, ${schedule(backup.schedule)}` : "Off"],
    ...updateRow,
  ];
  updateHtml($("about"), items.map(([label, value]) => `<dt>${label}</dt><dd>${value}</dd>`).join(""));
}

const activityIcon = (entry) => {
  if (entry.kind === "backup" || entry.kind === "restore" || entry.kind === "restore_test") return "archive";
  if (entry.kind === "job") return "calendar";
  if (entry.kind === "deployment") {
    if (entry.label === "Image update") return "box";
    if (entry.label === "Rollback") return "refresh";
    return "commit";
  }
  return "activity";
};

export function renderRecentActivity(entries) {
  const section = $("recent-activity-section");
  const list = $("recent-activity");
  if (!entries?.length) {
    section.hidden = true;
    updateHtml(list, "");
    return;
  }
  section.hidden = false;
  updateHtml(list, entries.map((entry) => {
    const [tone, label] = runStates[entry.status] || ["muted", entry.status];
    return `<li class="row activity">
      <a class="name" href="${appLink(entry.app, { view: entry.target })}">${escape(entry.app)}</a>
      <span class="change">${icon(activityIcon(entry))}${escape(entry.label)}${entry.detail ? ` <span class="muted">— ${escape(entry.detail)}</span>` : ""}</span>
      <span class="badge ${tone}">${escape(label)}</span>
      <span class="age">${age(entry.at)}</span>
    </li>`;
  }).join(""));
}

export function renderFrame(view) {
  const { infra, auth, version, demo } = view;
  const [tone, text] = infra.syncing ? ["busy", "Syncing"] : infra.requested > infra.completed ? ["busy", "Sync queued"]
    : infra.access_blocked || infra.result === false ? ["warn", "Sync failed"] : infra.result ? ["good", "Synced"] : ["off", "Not synced"];
  updateHtml($("sync"), statusText({ tone, label: text }));
  const syncing = infra.syncing || infra.requested > infra.completed;
  const syncBtn = $("sync-now");
  syncBtn.hidden = !canAct(view);
  syncBtn.disabled = syncing;
  updateHtml(syncBtn, syncing ? '<i class="spinner" aria-hidden="true"></i>Syncing…' : `${icon("refresh")}Sync now`);
  $("version").textContent = `${version}${demo ? " demo" : ""}`;
  $("logout").hidden = !auth.password;
}
