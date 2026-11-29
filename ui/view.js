export const $ = (id) => document.getElementById(id);
export const escape = (value) => String(value ?? "").replace(/[&<>"]/g, (char) => (
  { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[char]
));

export const icon = (name) => `<svg class="icon" aria-hidden="true"><use href="#i-${name}"/></svg>`;
const time = (ms) => new Date(ms).toLocaleString();
export const appLink = (name, view = "overview", container) => `#${new URLSearchParams({
  app: name, ...(view !== "overview" && { view }), ...(container && { container }),
})}`;
const age = (at) => {
  const minutes = Math.max(0, Math.floor((Date.now() - at) / 60_000));
  if (!minutes) return "Just now";
  if (minutes < 60) return `${minutes}m ago`;
  if (minutes < 1440) return `${Math.floor(minutes / 60)}h ago`;
  return `${Math.floor(minutes / 1440)}d ago`;
};
const when = (at) => `<time datetime="${new Date(at).toISOString()}" title="${escape(time(at))}">${age(at)}</time>`;

const github = (repo, sha, label = sha ? sha.slice(0, 7) : repo) => {
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo) || (sha && !/^[a-f0-9]+$/i.test(sha))) return `<code>${escape(label)}</code>`;
  const url = `https://github.com/${repo}${sha ? `/commit/${sha}` : ""}`;
  return `<a href="${url}" target="_blank" rel="noopener"><code>${escape(label)}</code></a>`;
};

const failing = (container) => container.health === "unhealthy" || container.state === "restarting" ||
  (container.state === "exited" && !container.status.startsWith("Exited (0)"));

export function status(app, runtimeError) {
  if (runtimeError) return { tone: "muted", label: "Runtime unknown" };
  const problem = app.containers.find(failing);
  const running = app.containers.filter((container) => container.state === "running").length;
  const total = app.containers.length;
  if (problem) return { tone: "bad", label: `${problem.service} ${problem.health === "unhealthy" ? "unhealthy" : problem.state}` };
  if (app.containers.some((container) => container.health === "starting")) return { tone: "busy", label: "Starting" };
  if (running === total && total > 0) return { tone: "good", label: "Running" };
  if (running) return { tone: "busy", label: `${running} of ${total} running` };
  return app.rev ? { tone: "bad", label: "Stopped" } : { tone: "muted", label: "Not deployed" };
}

export const statusHtml = ({ tone, label }) =>
  `<span class="status ${tone}">${icon({ good: "check", bad: "warning", busy: "clock", muted: "minus" }[tone])}${escape(label)}</span>`;

export const skeleton = (label, rows = 3) => `<div role="status"><span class="sr-only">${escape(label)}</span>
  <div class="skeleton-list" aria-hidden="true">${'<div class="skeleton-row"><i></i><i></i><i></i></div>'.repeat(rows)}</div></div>`;

const markup = new WeakMap();
export function updateHtml(node, html) {
  if (markup.get(node) === html) return;
  const active = document.activeElement;
  const focusKey = (item) => item.getAttribute("href") || item.dataset.restore || item.dataset.rollback || item.parentElement?.dataset.event;
  const key = active && node.contains(active) && focusKey(active);
  const expanded = new Set([...node.querySelectorAll("details[data-event][open]")].map((item) => item.dataset.event));
  node.innerHTML = html;
  markup.set(node, html);
  for (const item of node.querySelectorAll("details[data-event]")) item.open = expanded.has(item.dataset.event);
  if (key) {
    const target = [...node.querySelectorAll("a, button, summary")].find((item) => focusKey(item) === key);
    target?.focus({ preventScroll: true });
  }
}

function syncStatus(infra) {
  if (infra.syncing) return { tone: "busy", label: "Syncing" };
  if (infra.requested > infra.completed) return { tone: "busy", label: "Sync queued" };
  if (infra.access_blocked) return { tone: "bad", label: "Access blocked" };
  if (infra.review_required) return { tone: "busy", label: "Review required" };
  if (infra.result === false) return { tone: "bad", label: "Sync incomplete" };
  if (infra.result === true) return { tone: "good", label: "Synced" };
  return { tone: "muted", label: "Waiting for first sync" };
}

export function renderAccessPreview(entries) {
  $("sync-review-access").hidden = !entries.length;
  updateHtml($("sync-access-list"), entries.map(entry => `<li>
    <strong>${escape(entry.hostname)}</strong> <span class="pill">${escape(entry.status)}</span>
    <dl>
      <dt>Protect</dt><dd>${entry.protect[0] === "/" ? "Whole hostname" : entry.protect.map(p => `<code>${escape(p)}</code>`).join(", ")}</dd>
      <dt>Public paths</dt><dd>${entry.public_paths.map(p => `<code>${escape(p)}</code>`).join(", ") || "None"}</dd>
      <dt>Allowed emails</dt><dd>${escape(entry.allowed_count)}</dd>
    </dl>
    <p>${escape(entry.detail)}</p>
  </li>`).join(""));
}

export function renderHeader(view) {
  const { infra, auth } = view;
  const repo = infra.repo.split("#")[0];
  const applied = infra.applied?.commit;
  const fetched = infra.commit && infra.commit !== applied;
  updateHtml($("infra"), `${github(repo)}${applied ? `<span class="commit-ref" title="Last applied commit">${github(repo, applied, "@" + applied.slice(0, 7))}</span>` : ""}`);
  const sync = syncStatus(infra);
  updateHtml($("sync-state"), sync.tone === "good" ? ""
    : statusHtml(sync) + (fetched ? `<span class="muted">Fetched ${github(repo, infra.commit)}</span>` : ""));
  const synced = $("synced");
  synced.textContent = infra.synced_at ? `${infra.result ? "Synced" : "Checked"} ${age(infra.synced_at).toLowerCase()}` : "";
  synced.title = infra.synced_at ? time(infra.synced_at) : "";
  if (infra.synced_at) synced.dateTime = new Date(infra.synced_at).toISOString();
  else synced.removeAttribute("datetime");
  $("logout").hidden = !auth.password;
  $("version").textContent = `Automata ${view.version}${view.latest ? ` / ${view.latest} available` : ""}`;
  const alerts = [
    infra.error && `Infra: ${infra.error}`,
    view.runtime_error && `Runtime status unavailable: ${view.runtime_error}`,
    view.tunnel_error && `Tunnel: ${view.tunnel_error}`,
    view.self_error && `Self-update: ${view.self_error}`,
    auth.mode === "access" && auth.access === "failed" && `Cloudflare Access: ${auth.access_error}`,
    auth.mode === "open" && "The dashboard is open to anyone who can reach it (dashboard.auth: open).",
    ...view.invalid.map((item) => `apps/${item.name}: ${item.error}`),
  ].filter(Boolean);
  $("alerts").hidden = !alerts.length;
  updateHtml($("alerts"), alerts.map((message) => `<li>${escape(message)}</li>`).join(""));
}

export function renderSystemStatus(view) {
  const { auth, infra, settings } = view;
  const [repo, branch] = infra.repo.split("#", 2);
  const unknown = '<span class="muted">Unknown</span>';
  const disabled = '<span class="muted">Disabled</span>';
  const unset = '<span class="muted">Not configured</span>';
  const code = value => `<code>${escape(value)}</code>`;
  const card = (title, items) => `<section><h2>${title}</h2><dl class="facts">${items.map(([label, value]) =>
    `<dt>${label}</dt><dd>${value}</dd>`).join("")}</dl></section>`;
  const access = {
    on: { tone: "good", label: "Application detected" },
    off: { tone: "muted", label: "No Access application detected" },
    failed: { tone: "bad", label: "Access check failed" },
  };
  const backup = settings?.backup;
  const applied = infra.applied?.commit;
  const cards = [
    card("Runtime", [
      ["Version", code(view.version)],
      ...(view.latest ? [["Latest release", code(view.latest)]] : []),
      ["Docker", statusHtml(view.runtime_error ? { tone: "bad", label: "Unavailable" } : { tone: "good", label: "Reachable" })],
      ["Automatic updates", settings ? (settings.automatic_updates ? "Enabled" : disabled) : unknown],
      ...(view.busy ? [["Current task", escape(view.busy)]] : []),
    ]),
    card("Dashboard", [
      ["Hostname", view.domain ? code(view.domain) : '<span class="muted">Local only</span>'],
      ["Sign-in", ({ access: "Cloudflare Access", password: "Password", open: "Open", demo: "Public demo" })[auth.mode] || unknown],
      ["Cloudflare Access", statusHtml(access[auth.access] || { tone: "muted", label: "Checking" })],
      ["Cloudflare Tunnel", view.tunnel_error ? statusHtml({ tone: "bad", label: "Sync failed" })
        : (settings?.tunnel_name ? code(settings.tunnel_name) : unset)],
      ["Cloudflare API", settings?.cloudflare_api_configured ? "Token configured" : "Not configured"],
      ...(infra.access_management?.checked_at ? [["Access checked", calendarTime(infra.access_management.checked_at, new Date())]] : []),
      ...(infra.access_management?.problem ? [["Access issue", escape(infra.access_management.problem)]] : []),
    ]),
    card("Infra sync", [
      ["Source", github(repo)],
      ...(/^[\w.-]+\/[\w.-]+$/.test(repo) ? [["Branch", code(branch || "main")]] : []),
      ["Status", statusHtml(syncStatus(infra))],
      ...(infra.applied ? [["Last applied", applied ? github(repo, applied) : calendarTime(infra.applied.at, new Date())]] : []),
      ...(infra.commit && infra.commit !== applied ? [["Fetched commit", github(repo, infra.commit)]] : []),
      ...(infra.synced_at ? [["Last checked", calendarTime(infra.synced_at, new Date())]] : []),
    ]),
    card("Schedules", [
      ["Server time zone", settings ? escape(settings.timezone) : unknown],
      ["Image updates", settings ? code(settings.image_check_schedule) : unknown],
      ["Cleanup", settings ? (settings.cleanup_schedule ? code(settings.cleanup_schedule) : disabled) : unknown],
      ["R2 backups", backup ? code(backup.bucket + (backup.prefix ? "/" + backup.prefix : "")) : unset],
      ...(backup ? [["Default backup", code(backup.schedule)]] : []),
    ]),
  ];
  updateHtml($("status-content"), `<div class="system-grid">${cards.join("")}</div>`);
}

const routeLink = (url) => url.startsWith("*.") ? escape(url) :
  `<a class="route-link" href="https://${escape(url)}" target="_blank" rel="noopener"><span>${escape(url).split("/").join("/<wbr>")}</span>${icon("external")}</a>`;
const routesList = (urls) => `<ul class="routes">${urls.map((url) => `<li>${routeLink(url)}</li>`).join("")}</ul>`;

function deployCell(app, repo) {
  const link = appLink(app.name, "activity");
  const last = app.commit || app.infra_commit;
  const deployed = last ? github(app.commit ? app.source?.split(/[#@]/)[0] || "" : repo, last) : "";
  const at = app.deployed_at ? when(app.deployed_at) : "";
  const successful = [deployed, at].filter(Boolean).join(" ");
  if (app.busy?.startsWith("deploy")) {
    return statusHtml({ tone: "busy", label: app.busy.endsWith("queued") ? "Deploy queued" : "Deploying" }) +
      (successful ? `<span class="cell-meta">Last success ${successful}</span>` : "");
  }
  if (app.failed || app.error) {
    const label = app.failed ? "Deploy failed" : "Needs attention";
    return `<a class="status bad" href="${app.failed ? link : appLink(app.name)}">${icon("warning")}${label}</a>` +
      (successful ? `<span class="cell-meta">Last success ${successful}</span>` : "");
  }
  if (!app.rev) return '<span class="muted">No deploy yet</span>';
  return `<span class="deploy-ok">${at ? `<span><span class="deploy-label">Deployed </span>${at}</span>` : ""}${deployed || (at ? "" : "Deployed")}</span>`;
}

export function renderApps(apps, view) {
  const list = $("apps");
  const existing = new Map([...list.children].map((row) => [row.dataset.name, row]));
  const focus = document.activeElement;
  const repo = view.infra.repo.split("#")[0];
  let attention = 0;
  apps.forEach((app, index) => {
    let row = existing.get(app.name);
    if (!row) {
      row = document.createElement("tr");
      row.dataset.name = app.name;
      row.setAttribute("role", "row");
      row.innerHTML = '<th scope="row" role="rowheader"></th><td role="cell" class="runtime-cell"></td><td role="cell" class="deploy-cell"></td><td role="cell" class="route-cell"></td>';
      updateHtml(row.cells[0], `<a class="app-link" href="${appLink(app.name)}"><span class="app-glyph">${icon("box")}</span><span>${escape(app.name)}</span>${icon("right")}</a>`);
    }
    existing.delete(app.name);
    const runtime = status(app, view.runtime_error);
    if (runtime.tone === "bad" || app.failed || app.error) attention += 1;
    updateHtml(row.cells[1], statusHtml(runtime));
    updateHtml(row.cells[2], deployCell(app, repo));
    updateHtml(row.cells[3], app.urls.length ? routesList(app.urls) : '<span class="muted">No routes</span>');
    if (list.children[index] !== row) list.insertBefore(row, list.children[index] || null);
  });
  for (const row of existing.values()) row.remove();
  if (list.contains(focus) && document.activeElement !== focus) focus.focus({ preventScroll: true });
  $("app-summary").textContent = attention ? `${attention} need attention` : "";
  $("inventory-loading").hidden = true;
  $("infra-strip").hidden = false;
  $("app-table").hidden = !apps.length;
  $("empty").hidden = !!apps.length;
  $("empty").textContent = "No apps yet. Add an app under apps/ in the infra repository.";
}

export function renderLogContainers(app, selected) {
  const containers = [...app.containers].sort((a, b) => a.name.localeCompare(b.name));
  const options = containers.map(({ id, name, state }) => `<option value="${escape(id)}">${escape(`${name} (${state})`)}</option>`);
  if (selected && !containers.some(({ id }) => id === selected)) {
    options.push(`<option value="${escape(selected)}" disabled>Container unavailable</option>`);
  }
  const select = $("log-container");
  updateHtml(select, '<option value="">All app containers</option>' + options.join(""));
  select.value = selected || "";
}

function containerRow(app, container) {
  const { id, name, service, health, state, image, status } = container;
  const tone = failing(container) ? "bad" : health === "starting" ? "busy" : state === "running" ? "good" : "muted";
  const label = health || state;
  return `<li class="container-row"><div class="container-name"><strong>${escape(service)}</strong>
    ${name === service ? "" : `<span class="cell-meta">${escape(name)}</span>`}</div>
    <div class="container-state">${statusHtml({ tone, label: label.charAt(0).toUpperCase() + label.slice(1) })}
      <span class="cell-meta">${escape(status.replace(/\s*\((healthy|unhealthy|health: starting)\)/, ""))}</span></div>
    <code class="container-image">${escape(image)}</code>
    <a class="logs-link" href="${appLink(app.name, "logs", id)}" aria-label="Logs for ${escape(name)}">${icon("terminal")}Logs</a></li>`;
}

const routeAccess = {
  protected: ["shield", "Access protected", "good"],
  public_bypass: ["globe", "Access bypass", "busy"],
  path_scoped: ["shield", "Path-scoped Access", "busy"],
  no_application: ["globe", "No Access application", "muted"],
  unknown: ["minus", "Access unknown", "muted"],
};

function routeCard(host, access, managed) {
  const [glyph, label, tone] = routeAccess[access?.status] || routeAccess.unknown;
  const paths = access?.public_paths || [];
  return `<li class="route-card">
    <div class="route-card-heading">
      <div class="route-host">${icon("globe")}${routeLink(host)}</div>
      <div class="route-badges"><span class="pill ${tone}">${icon(glyph)}${label}</span>
      ${managed ? '<span class="pill muted">Managed by Automata</span>' : ""}</div>
    </div>
    ${paths.length ? `<div class="route-paths"><span>Public paths</span><ul>${paths.map((path) => `<li><code>${escape(path)}</code></li>`).join("")}</ul></div>` : ""}
  </li>`;
}

export function renderOverview(app, view) {
  const sourceRepo = app.source?.split(/[#@]/)[0];
  const release = [
    sourceRepo && app.commit && `<span>Source ${github(sourceRepo, app.commit)}</span>`,
    app.infra_commit && `<span>Infra ${github(view.infra.repo.split("#")[0], app.infra_commit)}</span>`,
    app.rev && !app.infra_commit && !app.commit && `<span>Revision <code>${escape(app.rev)}</code></span>`,
    app.deployed_at && `<span class="release-time">${calendarTime(app.deployed_at, new Date())}</span>`,
  ].filter(Boolean);
  const routes = app.urls.map((host) => routeCard(host, app.route_access?.[host], app.managed_access?.includes(host))).join("");
  updateHtml($("overview"), `<section class="overview-routes" aria-labelledby="routes-title"><h2 id="routes-title">Routes</h2>
    ${routes ? `<ul class="route-cards" role="list">${routes}</ul>` : '<p class="muted">No routes configured.</p>'}
    </section><section aria-labelledby="deployment-title"><h2 id="deployment-title">Deployment</h2><dl class="facts">
    ${app.image ? `<dt>Image</dt><dd><code>${escape(app.image)}</code></dd>` : ""}
    ${app.images?.ok === false ? `<dt>Image update</dt><dd class="bad">${escape(app.images.message || "Failed")}</dd>` : ""}
    <dt>Release</dt><dd class="release">${release.join("") || '<span class="muted">Not deployed</span>'}</dd>
  </dl></section><section aria-labelledby="containers-title"><h2 id="containers-title">Containers</h2>
    ${app.containers.length ? `<ul class="container-list" role="list">${app.containers.map((container) => containerRow(app, container)).join("")}</ul>` :
    `<p class="muted">${view.runtime_error ? "Container status is unavailable." : "No containers."}</p>`}</section>`);
}

const dayFormat = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const dateFormat = new Intl.DateTimeFormat(undefined, { year: "numeric", month: "short", day: "numeric" });
const clockFormat = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const exactFormat = new Intl.DateTimeFormat(undefined, {
  year: "numeric", month: "short", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit", timeZoneName: "short",
});

function relativeDay(date, now) {
  const localDay = (d) => Date.UTC(d.getFullYear(), d.getMonth(), d.getDate());
  const days = (localDay(date) - localDay(now)) / 86_400_000;
  return ({ "-1": "Yesterday", 0: "Today", 1: "Tomorrow" })[days] ||
    (date.getFullYear() === now.getFullYear() ? dayFormat : dateFormat).format(date);
}

export function calendarTime(at, now, compact = false) {
  const date = new Date(at);
  const day = now ? relativeDay(date, now) : dateFormat.format(date);
  return `<time datetime="${date.toISOString()}" title="${escape(exactFormat.format(date))}">${escape(day)}${compact ? " · " : " "}<span class="clock">${compact ? "" : "at "}${escape(clockFormat.format(date))}</span></time>`;
}

export function renderBackupSummary({ last, next, schedule }) {
  const now = new Date();
  const failed = last?.ok === false;
  const previous = failed ? "Last backup failed" : "Last backup";
  updateHtml($("backup-summary"), `<div>
    <dt class="${failed ? "bad" : ""}">${icon(failed ? "warning" : last ? "check" : "archive")}${previous}</dt>
    <dd>${last ? calendarTime(last.at, now) : "No backups yet"}</dd>
    ${failed && last.message ? `<dd class="backup-detail">${escape(last.message)}</dd>` : ""}
  </div><div>
    <dt>${icon("clock")}Next backup</dt>
    <dd>${next != null ? calendarTime(next, now) : "No upcoming run"}</dd>
    ${next == null && schedule ? `<dd class="backup-detail">Schedule <code>${escape(schedule)}</code></dd>` : ""}
  </div>`);
}

export function renderSnapshots(list, readOnly = false) {
  const size = (bytes) => bytes == null ? "—" : bytes >= 1e9 ? `${(bytes / 1e9).toFixed(1)} GB` : `${(bytes / 1e6).toFixed(1)} MB`;
  const rows = list.map((item) => `<tr role="row">
    <td class="snapshot-created" role="cell">${calendarTime(item.time)}</td>
    <td class="snapshot-tier" role="cell">${escape(item.id.split("/")[0])}</td>
    <td class="snapshot-size" role="cell">${size(item.size)}</td>
    ${readOnly ? "" : `<td class="snapshot-action" role="cell"><button type="button" data-restore="${escape(item.id)}">Restore…</button></td>`}</tr>`);
  updateHtml($("snapshot-list"), rows.length ? `<table class="snapshot-table" role="table" aria-label="Backup snapshots">
    <thead role="rowgroup"><tr role="row"><th scope="col">Created</th><th scope="col">Retention</th><th scope="col">Size</th>${readOnly ? "" : '<th class="snapshot-action" scope="col">Action</th>'}</tr></thead>
    <tbody role="rowgroup">${rows.join("")}</tbody></table>` :
    '<p class="muted">No snapshots yet.</p>');
}

export function snapshotMessage(message, tone) {
  updateHtml($("snapshot-list"), `<p class="${tone}">${escape(message)}</p>`);
}

const deployKind = { imported: "Existing release", deploy: "Deploy", image_update: "Image update", rollback: "Rollback" };

export function renderDeployments(entries, api, readOnly = false) {
  const rows = entries.map((entry) => {
    const outcome = entry.active ? "Running" : entry.error ? "Failed" : "Succeeded";
    const tone = entry.error ? "bad" : entry.active ? "good" : "muted";
    const images = Object.entries(entry.images).map(([service, id]) =>
      `<dt>${escape(service)}</dt><dd><code>${escape(id)}</code></dd>`).join("");
    return `<li class="deployment">
      <div class="deployment-heading">
        <div><strong>${escape(deployKind[entry.kind])}</strong> <code>${escape(entry.rev)}</code>
          <span class="${tone}">${outcome}</span>
          <div class="muted">${calendarTime(entry.at)}</div>
        </div>
        <div class="deployment-actions">
          ${entry.has_logs ? `<a href="${api}/deployments/${encodeURIComponent(entry.id)}/logs" target="_blank" rel="noopener">Deploy logs</a>` : ""}
          ${entry.can_rollback && !readOnly ? `<button type="button" data-rollback="${escape(entry.id)}" data-rev="${escape(entry.rev)}">Roll back</button>` : ""}
        </div>
      </div>
      ${entry.error ? `<p class="bad deployment-error">${escape(entry.error)}</p>` : ""}
      ${images || entry.commit || entry.infra_commit ? `<details>
        <summary>Commits and images</summary>
        <dl class="facts">
          ${entry.commit ? `<dt>Source commit</dt><dd><code>${escape(entry.commit)}</code></dd>` : ""}
          ${entry.infra_commit ? `<dt>Infra commit</dt><dd><code>${escape(entry.infra_commit)}</code></dd>` : ""}
          ${images}
        </dl>
      </details>` : ""}
    </li>`;
  });
  updateHtml($("deployment-list"), rows.length
    ? `<ol class="deployments">${rows.join("")}</ol>`
    : '<p class="muted">No deployments yet.</p>');
}
