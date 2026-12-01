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
export const when = (at) => `<time datetime="${new Date(at).toISOString()}" title="${escape(time(at))}">${age(at)}</time>`;

const github = (repo, sha, label = sha ? sha.slice(0, 7) : repo, text = false) => {
  if (!/^[\w.-]+\/[\w.-]+$/.test(repo) || (sha && !/^[a-f0-9]+$/i.test(sha))) return `<code>${escape(label)}</code>`;
  const url = `https://github.com/${repo}${sha ? `/commit/${sha}` : ""}`;
  return `<a href="${url}" target="_blank" rel="noopener">${text ? escape(label) : `<code>${escape(label)}</code>`}</a>`;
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
  return app.revision ? { tone: "bad", label: "Stopped" } : { tone: "muted", label: "Not deployed" };
}

export const statusHtml = ({ tone, label }) =>
  `<span class="status ${tone}">${icon({ good: "check", bad: "warning", busy: "clock", muted: "minus" }[tone])}${escape(label)}</span>`;

export const skeleton = (label, rows = 3) => `<div role="status"><span class="sr-only">${escape(label)}</span>
  <div class="skeleton-list" aria-hidden="true">${'<div class="skeleton-row"><i></i><i></i><i></i></div>'.repeat(rows)}</div></div>`;

const markup = new WeakMap();
export function updateHtml(node, html) {
  if (markup.get(node) === html) return;
  const active = document.activeElement;
  const focusKey = (item) => item.dataset.focus || item.getAttribute("href") || item.id || item.parentElement?.dataset.event || item.closest("[data-metric]")?.dataset.metric;
  const key = active && node.contains(active) && focusKey(active);
  const expanded = new Set([...node.querySelectorAll("details[data-event][open]")].map((item) => item.dataset.event));
  node.innerHTML = html;
  markup.set(node, html);
  for (const item of node.querySelectorAll("details[data-event]")) item.open = expanded.has(item.dataset.event);
  if (key) {
    const target = [...node.querySelectorAll("a, button, summary, select, [tabindex]")].find((item) => focusKey(item) === key);
    target?.focus({ preventScroll: true });
  }
}

function syncStatus(infra) {
  if (infra.syncing) return { tone: "busy", label: "Syncing" };
  if (infra.requested > infra.completed) return { tone: "busy", label: "Sync queued" };
  if (infra.access_blocked) return { tone: "bad", label: "Access blocked" };
  if (infra.result === false) return { tone: "bad", label: "Sync incomplete" };
  if (infra.result === true) return { tone: "good", label: "Synced" };
  return { tone: "muted", label: "Waiting for first sync" };
}

export function renderHeader(view) {
  const { infra, auth } = view;
  const repo = infra.repo.split("#")[0];
  const applied = infra.applied_commit;
  const fetched = infra.desired_commit && infra.desired_commit !== applied;
  const appliedLabel = infra.applied_git?.subject || "Last applied commit";
  updateHtml($("infra"), `${github(repo)}${applied ? `<span class="commit-ref" title="Last applied commit">${github(repo, applied, appliedLabel, true)}</span>` : ""}`);
  const sync = syncStatus(infra);
  updateHtml($("sync-state"), sync.tone === "good" ? ""
    : statusHtml(sync) + (fetched ? `<span class="muted">${github(repo, infra.desired_commit, infra.desired_git?.subject || "Fetched commit", true)}</span>` : ""));
  const synced = $("synced");
  synced.textContent = infra.synced_at ? `${infra.result ? "Synced" : "Checked"} ${age(infra.synced_at).toLowerCase()}` : "";
  synced.title = infra.synced_at ? time(infra.synced_at) : "";
  if (infra.synced_at) synced.dateTime = new Date(infra.synced_at).toISOString();
  else synced.removeAttribute("datetime");
  $("logout").hidden = !auth.password;
  $("version").textContent = `Automata ${view.version}${view.latest ? ` / ${view.latest} available` : ""}`;
  const issues = systemIssues(view);
  $("alerts").hidden = !issues.length || location.hash === "#status" || location.hash.startsWith("#monitoring");
  updateHtml($("alerts"), `<li><a href="#monitoring">${issues.length} infrastructure ${issues.length === 1 ? "issue" : "issues"}</a></li>`);
}

function systemIssues(view) {
  const { infra, auth } = view;
  return [
    view.runtime_error && ["Docker unavailable", view.runtime_error],
    (infra.error || infra.result === false || infra.access_blocked) && ["Infra sync incomplete", infra.error],
    view.tunnel_error && ["Tunnel sync failed", view.tunnel_error],
    view.self_error && ["Automata update failed", view.self_error],
    auth.mode === "access" && auth.access === "failed" && ["Cloudflare Access check failed", auth.access_error],
    infra.access_management?.problem && ["Access rules could not be verified", infra.access_management.problem],
    auth.mode === "open" && ["Dashboard sign-in disabled", "Anyone who can reach the dashboard can view it."],
    ...view.invalid.map((item) => [`${item.name} has invalid config`, item.error]),
  ].filter(Boolean);
}

export function renderDiagnostics(view) {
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
  const applied = infra.applied_commit;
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
      ...(infra.desired_commit && infra.desired_commit !== applied ? [["Fetched commit", github(repo, infra.desired_commit)]] : []),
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
  updateHtml($("monitor-diagnostics"), `<div class="system-grid">${cards.join("")}</div>`);
}

const routeLink = (url) => url.startsWith("*.") ? escape(url) :
  `<a class="route-link" href="https://${escape(url)}" target="_blank" rel="noopener"><span>${escape(url).split("/").join("/<wbr>")}</span>${icon("external")}</a>`;
const routesList = (urls) => `<ul class="routes">${urls.map((url) => `<li>${routeLink(url)}</li>`).join("")}</ul>`;

function deployTitle(entry, fallbackImage) {
  const names = entry?.image_names || {};
  const refs = entry?.updated_services?.length ?
    entry.updated_services.map(service => names[service]).filter(Boolean) : Object.values(names);
  const image = refs[0] || fallbackImage;
  const git = entry?.git || entry?.infra_git;
  const title = entry?.kind === "image_update" ? image : git?.subject || image;
  return title ? escape(title) + (title === image && refs.length > 1 ? ` <small class="muted">+${refs.length - 1}</small>` : "")
    : escape(deployKind[entry?.kind] || "Deployment");
}

function runningImage(app) {
  return app.image || (app.running_deploy?.kind === "image_update" && app.containers.find(c => c.state === "running")?.image);
}

function gitContext(git) {
  return git ? `<span class="git-context"><span class="meta-source">${icon("git")}${escape(git.repo)}</span>
    ${git.branch ? `<span class="branch-tag">${escape(git.branch)}</span>` : ""}</span>` : "";
}

function deployCard(app) {
  const link = appLink(app.name, "deployments");
  const running = app.running_deploy;
  const phase = app.deployment_phase;
  const attempt = phase ? `<a class="deploy-action busy" data-focus="deploy-output" href="${link}">${icon("terminal")}${phase === "queued" ? "Deploy queued" : "Live deploy logs"}</a>`
    : app.failed ? `<a class="deploy-action bad" data-focus="deploy-output" href="${link}">${icon("warning")}Latest deploy failed</a>`
    : app.error ? `<a class="deploy-action bad" href="${appLink(app.name)}">${icon("warning")}Needs attention</a>` : "";
  const time = app.deployed_at ? when(app.deployed_at) : "";
  const meta = gitContext(running?.git || running?.infra_git) + time;
  const attemptTime = (phase || app.failed) && app.deployment_activity_at ? when(app.deployment_activity_at) : "";
  return `<div class="app-release">
    ${app.revision ? `<a class="deploy-subject" href="${link}">${deployTitle(running, runningImage(app))}</a>`
      : `<span class="muted">${phase ? "First deployment" : "No deployment yet"}</span>`}
    ${meta ? `<div class="deploy-meta muted">${meta}</div>` : ""}
    ${attempt ? `<div class="deploy-attempt">${attempt}${attemptTime}</div>` : ""}
  </div>`;
}

const avatarOptions = ["favicon.ico", "favicon.svg", "favicon.png", "apple-touch-icon.png"];
const faviconCache = new Map();

function faviconCandidates(app) {
  const candidates = new Set();
  for (const host of app.urls) {
    if (host.startsWith("*.")) continue;
    try {
      const base = new URL(`https://${host}`);
      if (base.username || base.password) continue;
      base.pathname = base.pathname.replace(/\/?$/, "/");
      for (const file of avatarOptions) candidates.add(new URL(file, base).href);
    } catch {
      // Keep initials for routes without a usable URL.
    }
  }
  return [...candidates];
}

export function appAvatar(app, demo = false, size = "") {
  const name = app.name;
  const words = name.match(/[\p{L}\p{N}]+/gu) || [];
  const initials = words.length > 1 ? words[0][0] + words.at(-1)[0] : Array.from(words[0] || "?").slice(0, 2).join("");
  const color = [...name.toLowerCase()].reduce((hash, char) => (Math.imul(hash, 31) + char.codePointAt(0)) >>> 0, 0) % 6;
  const paths = demo ? [] : faviconCandidates(app);
  return `<span class="app-avatar avatar-color-${color}${size ? ` avatar-${size}` : ""}" aria-hidden="true"
    ${paths.length ? `data-favicon-paths="${escape(JSON.stringify(paths))}"` : ""}>
    <span class="avatar-initials">${escape(initials.toUpperCase())}</span>
  </span>`;
}

async function findFavicon(paths) {
  for (const url of paths) {
    const available = await new Promise((resolve) => {
      const image = new Image();
      image.referrerPolicy = "no-referrer";
      image.onload = () => resolve(true);
      image.onerror = () => resolve(false);
      image.src = url;
    });
    if (available) return url;
  }
  return null;
}

export function hydrateAppAvatars(root) {
  for (const avatar of root.querySelectorAll("[data-favicon-paths]")) {
    const key = avatar.dataset.faviconPaths;
    delete avatar.dataset.faviconPaths;
    let result = faviconCache.get(key);
    if (!result) {
      result = findFavicon(JSON.parse(key));
      faviconCache.set(key, result);
    }
    result.then((url) => {
      if (!url || !avatar.isConnected) return;
      const image = new Image();
      image.alt = "";
      image.referrerPolicy = "no-referrer";
      image.decoding = "async";
      image.hidden = true;
      image.onload = () => {
        image.hidden = false;
        avatar.classList.add("has-app-icon");
      };
      image.onerror = () => image.remove();
      avatar.append(image);
      image.src = url;
    });
  }
}

export function renderApps(apps, view) {
  const list = $("apps");
  const existing = new Map([...list.children].map((card) => [card.dataset.name, card]));
  const focus = document.activeElement;
  apps.forEach((app, index) => {
    let card = existing.get(app.name);
    if (!card) {
      card = document.createElement("li");
      card.className = "app-card";
      card.dataset.name = app.name;
    }
    existing.delete(app.name);
    const runtime = status(app, view.runtime_error);
    const [primary, ...others] = app.urls;
    const urls = primary ? `<span class="app-host">${routeLink(primary)}${others.length ? `<span class="muted" title="${escape(others.join(", "))}">+${others.length}</span>` : ""}</span>` : "";
    updateHtml(card, `<div class="app-card-heading">
      ${appAvatar(app, view.demo)}
      <div class="app-identity"><h2><a class="app-link" href="${appLink(app.name)}">${escape(app.name)}</a></h2>${urls}</div>
      ${statusHtml(runtime)}
    </div>${deployCard(app)}`);
    if (list.children[index] !== card) list.insertBefore(card, list.children[index] || null);
  });
  for (const card of existing.values()) card.remove();
  if (list.contains(focus) && document.activeElement !== focus) focus.focus({ preventScroll: true });
  hydrateAppAvatars(list);
  $("inventory-loading").hidden = true;
  $("infra-strip").hidden = false;
  list.hidden = !apps.length;
  const empty = $("empty");
  const message = view.apps.length ? "No apps match your search." : "No apps yet. Add an app under apps/ in the infra repository.";
  if (empty.textContent !== message) empty.textContent = message;
  empty.hidden = !!apps.length;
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
  const running = app.running_deploy;
  const git = running?.git || running?.infra_git;
  const deployments = appLink(app.name, "deployments");
  const live = app.urls.find((host) => !host.startsWith("*."));
  const log = running?.has_logs ? `/api/apps/${encodeURIComponent(app.name)}/deployments/${encodeURIComponent(running.id)}/logs` : "";
  const releaseLabel = app.containers.some(container => container.state === "running") ? "Running deployment" : "Current deployment";
  updateHtml($("overview-release"), `
    <header class="panel-heading"><h2 id="deployment-title">${releaseLabel}</h2>
      <div class="panel-actions">
        ${app.deployment_phase ? `<a class="busy" href="${deployments}">${icon("terminal")}${app.deployment_phase === "queued" ? "Deploy queued" : "Live deploy logs"}</a>` : ""}
        ${log ? `<a href="${log}" target="_blank" rel="noopener">Deploy logs</a>` : ""}
        <a href="${deployments}">History ${icon("right")}</a>
        ${live ? `<a class="button visit-button" href="https://${escape(live)}" target="_blank" rel="noopener">Visit ${icon("external")}</a>` : ""}
      </div>
    </header>
    ${app.revision ? `
    <div class="release-content">
      <div class="release-primary">
        <h3>${deployTitle(running, runningImage(app))}</h3>
        ${git ? `<p class="release-source">${gitContext(git)} ${github(git.repo, git.sha, "View commit", true)}</p>` : ""}
        ${app.urls.length ? `<div class="release-domains">${routesList(app.urls)}</div>` : ""}
      </div>
      ${app.deployed_at ? `<dl class="release-facts"><dt>Deployed</dt><dd>${calendarTime(app.deployed_at, new Date())}</dd></dl>` : ""}
    </div>` : '<p class="panel-empty muted">No successful deployment yet.</p>'}
    ${app.images?.ok === false ? `<p class="panel-empty bad"><strong>Image update failed</strong> ${escape(app.images.message || "See activity for details")}</p>` : ""}`);
  const routes = app.urls.map((host) => routeCard(host, app.route_access?.[host], app.managed_access?.includes(host))).join("");
  updateHtml($("overview-inventory"), `
    <section aria-labelledby="containers-title"><h2 id="containers-title">Containers</h2>
    ${app.containers.length ? `<ul class="container-list" role="list">${app.containers.map((container) => containerRow(app, container)).join("")}</ul>` :
    `<p class="muted">${view.runtime_error ? "Container status is unavailable." : "No containers."}</p>`}</section>
    ${routes ? `<details class="disclosure" data-event="route-details"><summary>Route and Access details</summary>
      <ul class="route-cards" role="list">${routes}</ul></details>` : ""}`);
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
  return `<time datetime="${date.toISOString()}" title="${escape(exactFormat.format(date))}">${escape(day)} <span class="clock">${compact ? "" : "at "}${escape(clockFormat.format(date))}</span></time>`;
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

export function renderSnapshots(list) {
  const size = (bytes) => bytes == null ? "—" : bytes >= 1e9 ? `${(bytes / 1e9).toFixed(1)} GB` : `${(bytes / 1e6).toFixed(1)} MB`;
  const rows = list.map((item) => `<li class="snapshot-item">
    <span>${icon("archive")} ${calendarTime(item.time)}</span>
    <span class="snapshot-meta"><span class="pill muted">${escape(item.id.split("/")[0])}</span>
      <span>${size(item.size)}</span></span>
  </li>`);
  updateHtml($("snapshot-list"), rows.length ? `<ul class="snapshot-list" role="list" aria-label="Backup snapshots">${rows.join("")}</ul>`
    : '<p class="muted">No snapshots yet.</p>');
}

export function snapshotMessage(message, tone) {
  updateHtml($("snapshot-list"), `<p class="${tone}">${escape(message)}</p>`);
}

const deployKind = { imported: "Existing release", deploy: "Deploy", image_update: "Image update", rollback: "Rollback" };

export function renderDeployments(entries, api) {
  const rows = entries.map((entry) => {
    const outcome = entry.active ? "Running" : entry.error ? "Failed" : "Succeeded";
    const git = entry.git || entry.infra_git;
    const tone = entry.error ? "bad" : entry.active ? "good" : "muted";
    const services = new Set([...Object.keys(entry.image_names || {}), ...Object.keys(entry.images)]);
    const images = [...services].map(service => {
      const refs = [entry.image_names?.[service], ...(entry.image_refs?.[service] || []), entry.images[service]].filter(Boolean);
      return `<dt>${escape(service)}</dt><dd>${[...new Set(refs)].map(ref => `<code>${escape(ref)}</code>`).join("<br>")}</dd>`;
    }).join("");
    return `<li class="deployment">
      <div class="deployment-heading">
        <div><strong>${deployTitle(entry)}</strong>
          <div class="deployment-meta muted"><span>${escape(deployKind[entry.kind] || "Deployment")}</span>${calendarTime(entry.at)}
            ${gitContext(git)}</div>
        </div>
        ${statusHtml({tone, label: outcome})}
        ${entry.has_logs ? `<a class="past-deploy-log" href="${api}/deployments/${encodeURIComponent(entry.id)}/logs" target="_blank" rel="noopener">${icon("terminal")} Deploy logs</a>` : ""}
      </div>
      <details class="disclosure-inline deployment-details" data-event="${escape(entry.id)}">
        <summary>${entry.error ? "Failure and release details" : "Release details"}</summary>
        ${entry.error ? `<p class="bad deployment-error">${escape(entry.error)}</p>` : ""}
        <dl class="facts">
          <dt>Revision</dt><dd><code>${escape(entry.rev)}</code></dd>
          ${entry.commit ? `<dt>Source commit</dt><dd>${github(entry.git?.repo || "", entry.commit, entry.commit)}</dd>` : ""}
          ${entry.infra_commit ? `<dt>Infra commit</dt><dd>${github(entry.infra_git?.repo || "", entry.infra_commit, entry.infra_commit)}</dd>` : ""}
          ${images}
        </dl>
      </details>
    </li>`;
  });
  updateHtml($("deployment-list"), rows.length
    ? `<ol class="deployments">${rows.join("")}</ol>`
    : '<p class="muted">No deployments yet.</p>');
}
