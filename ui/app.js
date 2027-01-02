// Routing, data loading and refresh. The dashboard reads, and can restart an app or retry a deploy.
import { $, appApi, appLink, cached, getJson, prefetch, serverLink, updateHtml } from "/api/dashboard/view.js";
import {
  backupsHtml, deploymentsHtml, jobsHtml, renderAbout, renderAlerts, renderApp, renderApps, renderFrame,
  renderRecentActivity, logSources, openLogs, renderLogContainers, renderServerApps, tabProblem,
} from "/api/dashboard/pages.js";
import { drawUsage, fresh, ranges, usagePath } from "/api/dashboard/monitor.js";
import { followOutput } from "/api/dashboard/logs.js";

const lists = {
  deployments: { html: deploymentsHtml, paths: (api) => [`${api}/deployments`] },
  jobs: { html: jobsHtml, paths: (api) => [`${api}/jobs`], every: 5000 },
  backups: { html: backupsHtml, paths: (api) => [`${api}/snapshots`, `${api}/activity`] },
};
const tabs = [...document.querySelectorAll("[data-tab]")];
let view;
let serverReport, sortBy = "memory", appFilter = "all";
let redrawList;
let refreshing = false, refreshAgain = false, stale = false;

const tabOf = (app, wanted) => wanted === "logs" || wanted === "deployments" || (wanted === "jobs" && app?.jobs) ||
  (wanted === "backups" && app?.backup) ? wanted : "overview";

function route() {
  const hash = location.hash.slice(1);
  const [page, query] = hash.split("?");
  // #monitoring is what the server page used to be called.
  const server = page === "server" || page === "monitoring";
  const params = new URLSearchParams(server ? query : hash);
  const range = ranges.includes(params.get("range")) ? params.get("range") : "1h";
  const name = params.get("app");
  if (name) return { page: "app", name, range, view: server ? null : params.get("view"),
    container: params.get("container"), deploy: params.get("deploy") };
  return { page: server ? "server" : "apps", range };
}

function navigate(hash, top = true) {
  if (location.hash !== hash) history.pushState(null, "", hash || location.pathname + location.search);
  render();
  if (!top) return;
  ($("message").hidden ? $(`${route().page}-title`) : $("message")).focus({ preventScroll: true });
  window.scrollTo(0, 0);
}

// A panel stays open until its key changes, so a refresh does not disturb it.
const panels = new Map();
function panel(name, key, open) {
  const current = panels.get(name);
  const wanted = key == null ? null : JSON.stringify(key);
  if ((current?.key ?? null) === wanted) return;
  current?.close?.();
  panels.delete(name);
  if (wanted != null) panels.set(name, { key: wanted, close: open() });
}

/// Show the last answers at once, then fresh ones, then again every `every` milliseconds.
function live(node, paths, draw, every) {
  let closed = false, timer;
  const known = paths.map(cached);
  let drawn = known.every((answer) => answer !== undefined);
  if (drawn) draw(known);
  else updateHtml(node, '<div class="box loading" role="status"><span class="sr-only">Loading</span></div>');
  async function load() {
    let wait = every;
    try {
      const answers = await Promise.all(paths.map((path) => getJson(path)));
      if (closed) return;
      draw(answers);
      drawn = true;
    } catch {
      if (closed) return;
      if (drawn) draw(paths.map(cached), "Reconnecting…");
      else updateHtml(node, '<p class="bad">Reconnecting…</p>');
      wait = Math.max(every || 0, 5000);
    }
    if (wait) timer = setTimeout(load, wait);
  }
  load();
  return () => {
    closed = true;
    clearTimeout(timer);
  };
}

const openUsage = (node, scope, keys, extra) => live(node, [usagePath(scope)], ([report], problem) => {
  drawUsage(node, report, keys, problem);
  extra?.(report);
}, 30_000);

const drawServerApps = () => renderServerApps(view, serverReport, fresh(serverReport), sortBy);

function openList(app, name, wanted) {
  const { html, paths, every } = lists[name];
  return live($("panel"), paths(appApi(app.name)), (answers) => {
    redrawList = () => {
      const latest = view.apps.find((item) => item.name === app.name) || app;
      updateHtml($("panel"), html(latest, answers.length > 1 ? answers : answers[0], view));
    };
    redrawList();
    // A link to one deploy opens it, once.
    const row = wanted && [...$("panel").querySelectorAll("details")].find((item) => item.dataset.key === wanted);
    if (row) {
      row.open = true;
      wanted = null;
    }
  }, view.demo ? undefined : every);
}

function drawRanges(node, current, link) {
  updateHtml(node, ranges.map((range) =>
    `<a href="${link(range)}" data-stay ${range === current ? 'aria-current="true"' : ""}>${range}</a>`).join(""));
}

function mark(link, active) {
  if (active) link.setAttribute("aria-current", "page");
  else link.removeAttribute("aria-current");
}

function render() {
  const at = route();
  mark($("nav-apps"), at.page === "apps");
  mark($("nav-server"), at.page === "server");
  if (dialog.open && at.name !== dialog.dataset.app) dialog.close();
  const app = view && at.page === "app" ? view.apps.find((item) => item.name === at.name) : undefined;
  const page = !view || (at.page === "app" && !app) ? null : at.page;
  for (const name of ["apps", "app", "server"]) $(`${name}-page`).hidden = name !== page;
  $("message").hidden = !!page;
  $("message").textContent = page ? "" : view ? `No app named ${at.name}` : stale ? "Reconnecting…" : "Loading…";
  if (!view) return;

  document.title = at.page === "apps" ? "Automata" : `${at.page === "app" ? at.name : "Server"} | Automata`;
  renderFrame(view);
  renderAlerts(view, app);
  if (page === "apps") renderApps(view, appFilter);
  if (page === "server") {
    renderAbout(view);
    drawRanges($("server-ranges"), at.range, serverLink);
  }
  const tab = app && tabOf(app, at.view);
  if (app) renderAppPage(app, tab, at);

  panel("server", page === "server" ? at.range : null, () =>
    openUsage($("server-usage"), { range: at.range }, ["cpu", "memory", "disk", "network"],
      (report) => {
        serverReport = report;
        drawServerApps();
      }));
  panel("activity", page === "apps" ? [view.commit_catalog, view.infra?.completed,
    view.apps.map((item) => `${item.name}:${item.deployment_activity_at}:${item.backup?.last?.at}`).join(",")] : null, () =>
    live($("recent-activity"), ["/api/activity"], ([entries]) => renderRecentActivity(entries)));
  panel("usage", tab === "overview" ? [app.name, at.range] : null, () =>
    openUsage($("app-usage"), { app: app.name, range: at.range }, ["cpu", "memory", "network"]));
  panel("list", lists[tab] ? [app.name, tab, app.history_head, app.revision, app.backup?.last, view.commit_catalog, at.deploy,
    view.issues.filter((issue) => issue.app === app.name)] : null,
    () => openList(app, tab, at.deploy));
  const deploying = tab === "deployments" && app.deployment_phase === "running";
  const container = tab === "logs" && at.container ? app.containers.find((item) => item.id === at.container) : null;
  panel("output", deploying ? ["deploy", app.name]
    : tab === "logs" ? ["logs", app.name, at.container, at.container ? container?.state : app.revision] : null, () => {
    if (deploying) return followOutput(`${appApi(app.name)}/task`, refresh, { app: `deploy ${app.name}`, waiting: "Waiting…" });
    const query = new URLSearchParams({ details: "true", ...(at.container && { container: at.container }) });
    return followOutput((at.container ? container : app.revision) ? `${appApi(app.name)}/logs?${query}` : null, refresh, {
      app: app.name,
      containers: logSources(app),
      only: logSources(app).find((item) => item.id === at.container),
      unavailable: at.container ? "Container gone" : "Not deployed",
    });
  });
}

function renderAppPage(app, tab, { container, range }) {
  renderApp(app, view);
  for (const link of tabs) {
    const name = link.dataset.tab;
    link.href = appLink(app.name, name === "overview" ? {} : { view: name });
    link.hidden = tabOf(app, name) !== name;
    mark(link, name === tab);
  }
  $("backup-dot").hidden = !tabProblem(app, view, "backups");
  $("job-dot").hidden = !tabProblem(app, view, "jobs");
  $("deploying").hidden = !app.deployment_phase;
  $("deploys-icon").toggleAttribute("hidden", !!app.deployment_phase);
  $("overview").hidden = tab !== "overview";
  $("panel").hidden = !lists[tab];
  $("output").hidden = tab !== "logs" && !(tab === "deployments" && app.deployment_phase === "running");
  $("log-tools").hidden = tab !== "logs";
  if (tab === "overview") drawRanges($("app-ranges"), range, (value) => appLink(app.name, { range: value }));
  if (tab === "logs") renderLogContainers(app, container);
}

$("search").addEventListener("input", () => { if (view) renderApps(view, appFilter); });
$("search").addEventListener("keydown", (event) => {
  const first = $("apps").querySelector("a.name");
  if (event.key === "Enter" && first) navigate(first.hash);
});
$("apps-filters").addEventListener("click", (event) => {
  const button = event.target.closest("[data-filter]");
  if (!button || !view) return;
  appFilter = button.dataset.filter;
  renderApps(view, appFilter);
});

// Saved logs open inside the row that asked for them.
$("panel").addEventListener("click", async (event) => {
  const button = event.target.closest("[data-log]");
  if (!button) return;
  const url = button.dataset.log;
  button.disabled = true;
  try {
    const response = await fetch(url);
    if (!response.ok) throw Error();
    openLogs.set(url, await response.text());
    if (openLogs.size > 20) openLogs.delete(openLogs.keys().next().value);
    redrawList?.();
  } catch {
    button.disabled = false;
    button.textContent = "Could not load. Try again";
  }
});

document.addEventListener("click", async (event) => {
  const button = event.target.closest("[data-copy]");
  if (!button) return;
  event.preventDefault();
  let done = true;
  await navigator.clipboard.writeText(button.dataset.copy).catch(() => { done = false; });
  button.classList.toggle("copied", done);
  $("notice").textContent = done ? "" : "Could not copy";
  setTimeout(() => button.classList.remove("copied"), 1500);
});

let toastTimer;
function showToast(message, tone = "good") {
  const toast = $("toast");
  toast.textContent = message;
  toast.className = `toast ${tone}`;
  toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { toast.hidden = true; }, 3500);
}

async function postAction(button, url, fallbackError, successMessage) {
  if (button) button.disabled = true;
  try {
    const response = await fetch(url, { method: "POST", headers: { "x-automata": "1" } });
    if (response.ok) {
      $("notice").textContent = "";
      if (successMessage) showToast(successMessage, "good");
    } else {
      const error = await response.text() || fallbackError;
      $("notice").textContent = error;
      showToast(error, "bad");
    }
  } catch {
    $("notice").textContent = fallbackError;
    showToast(fallbackError, "bad");
  }
  refresh();
}

const act = (button, what, app, successMessage) =>
  postAction(button, `${appApi(app)}/${what}`, `Could not ${what}`, successMessage);

const dialog = $("confirm");
let pendingConfirm = null;

function askConfirm({ app = "", title, text, confirmLabel, danger = false, run }) {
  dialog.dataset.app = app;
  $("confirm-title").textContent = title;
  $("confirm-text").textContent = text;
  $("confirm-ok").textContent = confirmLabel;
  $("confirm-ok").className = danger ? "danger" : "primary";
  pendingConfirm = run;
  dialog.returnValue = "";
  dialog.showModal();
}

$("restart").addEventListener("click", ({ currentTarget }) => {
  const app = currentTarget.dataset.app;
  askConfirm({
    app,
    title: `Restart ${app}?`,
    text: "It will be down for a few seconds.",
    confirmLabel: "Restart",
    danger: true,
    run: () => act($("restart"), "restart", app, `Restarting ${app}`),
  });
});

$("sync-now").addEventListener("click", ({ currentTarget }) => {
  updateHtml(currentTarget, '<i class="spinner" aria-hidden="true"></i>Syncing…');
  postAction(currentTarget, "/api/sync", "Could not sync", "Sync started");
});

dialog.addEventListener("close", () => {
  const run = pendingConfirm;
  pendingConfirm = null;
  if (dialog.returnValue === "ok" && run) run();
});
// The dialog fills its own box, so a click on the element itself is on the backdrop.
dialog.addEventListener("click", (event) => { if (event.target === dialog) dialog.close(); });

document.addEventListener("click", (event) => {
  const retry = event.target.closest('[data-act="retry"]');
  if (retry) return act(retry, "retry", retry.dataset.app, `Retrying ${retry.dataset.app}`);
  const button = event.target.closest("[data-confirm]");
  if (!button) return;
  const { confirm: kind, app, deployment, job, label } = button.dataset;
  if (kind === "rollback") {
    askConfirm({
      app,
      title: `Roll back ${app}?`,
      text: `Restore ${label} and pause automatic deploys until resumed.`,
      confirmLabel: "Rollback",
      danger: true,
      run: () => postAction(button, `${appApi(app)}/rollback?deployment=${encodeURIComponent(deployment)}`, "Could not roll back", `Rolling back ${app}`),
    });
  } else if (kind === "run-job") {
    askConfirm({
      app,
      title: `Run ${label}?`,
      text: `Run this job now for ${app}.`,
      confirmLabel: "Run job",
      run: () => postAction(button, `${appApi(app)}/jobs/${encodeURIComponent(job)}/run`, "Could not run job", `Queued ${label}`),
    });
  } else if (kind === "self-update") {
    askConfirm({
      title: label ? `Update Automata to ${label}?` : "Check for Automata updates?",
      text: label ? "The new release will be installed and Automata will restart."
        : "Check GitHub for a new release and install it if available.",
      confirmLabel: label ? "Update now" : "Check / Update now",
      run: () => postAction(button, "/api/self-update", "Could not check for updates", "Checking for updates"),
    });
  }
});

$("server-apps").addEventListener("click", (event) => {
  const button = event.target.closest("[data-sort]");
  if (!button) return;
  sortBy = button.dataset.sort;
  drawServerApps();
});

document.addEventListener("keydown", (event) => {
  if (event.key !== "/" || event.metaKey || event.ctrlKey || event.altKey || event.target.closest("input, select")) return;
  event.preventDefault();
  if (route().page === "app" && !$("log-tools").hidden && !$("output").hidden) return $("log-search").focus();
  if (route().page !== "apps") navigate("");
  $("search").focus();
});

$("logout").addEventListener("click", async () => {
  try {
    const response = await fetch("/logout", { method: "POST", headers: { "x-automata": "1" } });
    if (!response.ok && response.status !== 401) throw Error();
    location.assign(response.ok && view.auth.access === "on" ? "/cdn-cgi/access/logout" : "/");
  } catch {
    $("notice").textContent = "Could not sign out";
  }
});

const localLink = (event) => event.target.closest?.('a[href^="#"]');

document.addEventListener("click", (event) => {
  const link = localLink(event);
  if (!link || event.button !== 0 || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
  event.preventDefault();
  navigate(link.hash, !link.closest(".tabs") && !("stay" in link.dataset));
});

// Pointing at a link, or tabbing to it, loads what it opens.
function warm(event) {
  const link = localLink(event);
  if (!link || !view) return;
  const at = new URLSearchParams(link.hash.slice(1));
  const app = view.apps.find((item) => item.name === at.get("app"));
  const range = at.get("range") || "1h";
  if (!app) {
    if (link.hash.startsWith("#server")) prefetch(usagePath({ range: new URLSearchParams(link.hash.split("?")[1]).get("range") || "1h" }));
    return;
  }
  const tab = tabOf(app, at.get("view"));
  if (tab === "overview") prefetch(usagePath({ app: app.name, range }));
  else lists[tab]?.paths(appApi(app.name)).forEach(prefetch);
}
document.addEventListener("pointerover", warm);
document.addEventListener("focusin", warm);
window.addEventListener("hashchange", render);

let events, timer;
async function refresh() {
  if (refreshing) {
    refreshAgain = true;
    return;
  }
  refreshing = true;
  do {
    refreshAgain = false;
    try {
      const first = window.firstState;
      window.firstState = undefined;
      view = await getJson("/api/state", first);
      if (stale) $("notice").textContent = "";
      stale = false;
    } catch {
      stale = true;
      if (view) $("notice").textContent = "Reconnecting…";
    }
    render();
  } while (refreshAgain);
  refreshing = false;
  if (!events && !view?.demo) listen();
}

function listen() {
  // The stream opens with a change event. The state just loaded already covers the first one.
  let opened = false;
  events = new EventSource("/api/events");
  events.addEventListener("change", () => {
    if (opened) refresh();
    opened = true;
  });
  events.addEventListener("error", refresh);
  timer ??= setInterval(refresh, 30_000);
}

render();
refresh();
