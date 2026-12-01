import { $, appLink, renderApps, renderBackupSummary, renderDeployments, renderHeader, renderLogContainers, renderOverview, renderSnapshots, renderSystemStatus, skeleton, snapshotMessage, status, statusHtml, updateHtml } from "/api/dashboard/view.js";

import { followOutput } from "/api/dashboard/logs.js";
import { dismissToast, toast } from "/api/dashboard/toast.js";
import { openOperations } from "/api/dashboard/jobs.js";

const views = ["overview", "logs", "deployments", "jobs", "activity", "backups"];
const tabs = [...document.querySelectorAll("[data-view]")];
const sortButtons = [...document.querySelectorAll(".app-sort-button")];
const appSearch = $("app-search");
const compareText = new Intl.Collator(undefined, { numeric: true }).compare;
const appApi = (name) => `/api/apps/${encodeURIComponent(name)}`;
let view, current, activeView, panelKey, cleanupPanel;
let refreshing = false;
let refreshAgain = false;
let snapshotApp;
let stale = false;
let sortColumn = "runtime", sortDirection = "ascending";

function route() {
  const hash = new URLSearchParams(location.hash.slice(1));
  const tab = hash.get("view");
  return { name: hash.get("app"), tab: tab === "task" ? "activity" : tab, container: hash.get("container"), systemStatus: location.hash === "#status" };
}

function navigate(hash, focus = false) {
  if (location.hash !== hash) history.pushState(null, "", hash || location.pathname + location.search);
  render();
  if (focus) {
    const { name, systemStatus } = route();
    const target = systemStatus ? $("status-title") : name ? (current ? $("app-name") : $("unavailable")) : $("apps-title");
    target.focus();
    window.scrollTo(0, 0);
  }
}

function goTo(name, tab) {
  navigate(appLink(name, tab));
}

const sortValue = {
  name: (app) => app.name,
  runtime: (app) => {
    const { tone } = status(app, view.runtime_error);
    if (tone === "bad" || app.failed || app.error) return 0;
    if (tone === "busy" || app.busy?.startsWith("deploy")) return 1;
    return tone === "good" ? 2 : 3;
  },
  deployed: (app) => app.deployed_at,
  routes: (app) => app.urls[0],
};

function orderedApps() {
  const query = appSearch.value.trim().toLowerCase();
  const matches = query ? view.apps.filter((app) => app.name.toLowerCase().includes(query) ||
    app.urls.some((url) => url.toLowerCase().includes(query))) : view.apps;
  const direction = sortDirection === "ascending" ? 1 : -1;
  const order = (left, right) => {
    // Missing timestamps and routes stay at the bottom in either direction.
    if (left == null) return right == null ? 0 : 1;
    if (right == null) return -1;
    return direction * (typeof left === "number" ? left - right : compareText(left, right));
  };
  return matches.map((app) => ({ app, value: sortValue[sortColumn](app) }))
    .sort((a, b) => order(a.value, b.value) || a.app.name.localeCompare(b.app.name))
    .map(({ app }) => app);
}

function renderInventory() {
  for (const button of sortButtons) {
    const selected = button.dataset.sort === sortColumn;
    if (selected) button.parentElement.setAttribute("aria-sort", sortDirection);
    else button.parentElement.removeAttribute("aria-sort");
    button.querySelector("use").setAttribute("href", selected ? "#i-down" : "#i-sort");
  }
  const apps = orderedApps();
  appSearch.parentElement.hidden = !view.apps.length;
  $("app-sort").value = `${sortColumn}:${sortDirection}`;
  $("app-sort-mobile").hidden = !apps.length;
  renderApps(apps, view);
}

function render() {
  const { name, tab, container, systemStatus } = route();
  $("system-status").hidden = !systemStatus;
  $("inventory").hidden = !!name || systemStatus;
  $("home-link").hidden = !name && !systemStatus;
  if (systemStatus) $("status-link").setAttribute("aria-current", "page");
  else $("status-link").removeAttribute("aria-current");
  if (!view) {
    $("workspace-loading").hidden = !name;
    if (name) updateHtml($("workspace-loading"), stale ? '<p class="empty">Could not load the app. Retrying…</p>' : skeleton("Loading app details"));
    if (systemStatus) updateHtml($("status-content"), stale ? '<p class="empty">Could not load status. Retrying…</p>' : skeleton("Loading system status"));
    $("inventory-loading").hidden = stale;
    $("empty").hidden = !stale;
    $("empty").textContent = stale ? "Could not load apps. Retrying…" : "";
    return;
  }
  $("workspace-loading").hidden = true;

  current = view.apps.find((app) => app.name === name);
  activeView = views.includes(tab) && (tab !== "backups" || current?.backup) ? tab : "overview";

  renderHeader(view);
  if (systemStatus) renderSystemStatus(view);
  else if (!name) renderInventory();
  $("demo-label").hidden = !view.demo;
  $("workspace").hidden = !current;
  $("unavailable").hidden = !name || !!current;
  if (name && !current) $("unavailable").textContent = `App “${name}” is unavailable.`;

  const id = activeView === "logs" ? container : null;
  const selected = id && current?.containers.find((item) => item.id === id);
  if (current) renderWorkspace(current, id);
  const key = current && JSON.stringify([
    current.name, activeView, id,
    activeView === "logs" ? (id ? selected?.state : current.revision) : activeView === "backups" ? current.backup.last : null,
    activeView === "deployments" ? current.history_head : null,
  ]);
  if (key !== panelKey) {
    cleanupPanel?.();
    panelKey = key;
    cleanupPanel = current && openPanel(current, activeView, id, selected);
  }
}

function renderWorkspace(app, container) {
  $("app-name").textContent = app.name;
  $("app-status").innerHTML = statusHtml(status(app, view.runtime_error));
  $("app-error").hidden = !app.error && !app.failed;
  $("incident-title").textContent = app.failed ? "Latest deploy failed" : "App needs attention";
  $("incident-detail").textContent = app.error || "";
  $("incident-output").hidden = !app.failed;
  $("incident-output").href = appLink(app.name, "activity");
  for (const link of tabs) {
    const tab = link.dataset.view;
    link.href = appLink(app.name, tab);
    link.hidden = tab === "backups" && !app.backup;
    if (tab === activeView) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  $("overview").hidden = activeView !== "overview";
  const output = $("output");
  if (activeView === "activity" && output.parentElement !== $("task-output")) $("task-output").append(output);
  if (activeView === "logs" && output.parentElement !== $("workspace")) $("snapshots").before(output);
  output.hidden = !["logs", "activity"].includes(activeView);
  $("log-container-label").hidden = activeView !== "logs";
  if (activeView === "logs") renderLogContainers(app, container);
  $("snapshots").hidden = activeView !== "backups";
  $("deployments").hidden = activeView !== "deployments";
  $("jobs").hidden = activeView !== "jobs";
  $("activity").hidden = activeView !== "activity";
  $("rollback-hold").hidden = !app.rollback_hold;
  if (activeView === "overview") renderOverview(app, view);
  if (activeView === "backups") renderBackupSummary(app.backup);
}

function openPanel(app, tab, id, container) {
  if (tab === "jobs") return openOperations(app, tab, !view.demo);
  if (tab === "activity") {
    const details = $("task-output");
    details.open = false;
    $("log").hidden = true;
    let stop;
    const toggleOutput = () => {
      if (details.open) stop ||= followOutput(`${appApi(app.name)}/task`, "task", refresh);
      else {
        stop?.();
        stop = undefined;
        $("log").hidden = true;
      }
    };
    details.addEventListener("toggle", toggleOutput);
    const closeActivity = openOperations(app, tab, !view.demo);
    return () => {
      details.removeEventListener("toggle", toggleOutput);
      stop?.();
      closeActivity();
    };
  }
  if (tab === "deployments") {
    const request = new AbortController();
    loadDeployments(app, request.signal);
    return () => request.abort();
  }
  if (tab === "backups") {
    const request = new AbortController();
    loadSnapshots(app, request.signal);
    return () => request.abort();
  }
  if (tab === "logs") {
    const query = new URLSearchParams({ details: "true", ...(id && { container: id }) });
    const url = (id ? container : app.revision) ? `${appApi(app.name)}/logs?${query}` : null;
    return followOutput(url, tab, refresh, {
      source: container?.name,
      unavailable: id ? "This container is unavailable. Choose another container or view all app containers." : "This app has not been deployed.",
    });
  }
}

async function loadDeployments(app, signal) {
  const list = $("deployment-list");
  if (list.dataset.app !== app.name) updateHtml(list, skeleton("Loading deployments"));
  try {
    const response = await fetch(`${appApi(app.name)}/deployments`, { cache: "no-store", signal });
    if (response.status === 401) return signIn();
    if (!response.ok) throw Error(await response.text() || response.statusText);
    const entries = await response.json();
    if (signal.aborted) return;
    renderDeployments(entries, appApi(app.name));
    list.dataset.app = app.name;
  } catch (error) {
    if (!signal.aborted) {
      delete list.dataset.app;
      list.textContent = `Could not load deployments. ${error.message}`;
    }
  }
}

async function loadSnapshots(app, signal) {
  if (snapshotApp !== app.name) updateHtml($("snapshot-list"), skeleton("Loading snapshots"));
  try {
    const response = await fetch(`${appApi(app.name)}/snapshots`, { signal });
    if (response.status === 401) return signIn();
    if (!response.ok) throw Error(await response.text() || response.statusText);
    const snapshots = await response.json();
    if (signal.aborted) return;
    renderSnapshots(snapshots);
    snapshotApp = app.name;
  } catch (error) {
    if (!signal.aborted) {
      snapshotApp = undefined;
      snapshotMessage(`Could not load snapshots. ${error.message}`, "bad");
    }
  }
}

const signIn = () => location.assign("/");

$("log-container").addEventListener("change", (event) => {
  if (current && activeView === "logs") navigate(appLink(current.name, "logs", event.target.value));
});

appSearch.addEventListener("input", () => { if (view) renderInventory(); });

for (const button of sortButtons) {
  button.addEventListener("click", () => {
    const column = button.dataset.sort;
    sortDirection = column === sortColumn
      ? (sortDirection === "ascending" ? "descending" : "ascending")
      : (column === "deployed" ? "descending" : "ascending");
    sortColumn = column;
    renderInventory();
  });
}
$("app-sort").addEventListener("change", (event) => {
  [sortColumn, sortDirection] = event.target.value.split(":");
  renderInventory();
});

$("logout").addEventListener("click", async () => {
  if (!view?.auth.password) return;
  try {
    const response = await fetch("/logout", { method: "POST", headers: { "x-automata": "1" } });
    if (response.status === 401) return signIn();
    if (!response.ok) throw Error(await response.text() || response.statusText);
    location.assign(view.auth.access === "on" ? "/cdn-cgi/access/logout" : "/");
  } catch (error) {
    toast(error.message, {tone:"bad"});
  }
});

document.addEventListener("click", (event) => {
  const link = event.target.closest('a[href^="#"]');
  if (!link || event.button !== 0 || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
  event.preventDefault();
  navigate(link.hash, !link.matches(".tabs a"));
});
window.addEventListener("hashchange", render);

document.addEventListener("keydown", (event) => {
  if (!view || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey ||
      event.target.closest("input, textarea, select, [contenteditable]")) return;
  const key = event.key;
  const { name, systemStatus } = route();
  if (key === "Escape" && (name || systemStatus)) return navigate("", true);
  if (systemStatus) return;
  if (key === "l" && current) goTo(current.name, "logs");
  if (key === "t" && current) goTo(current.name, "activity");
  if (key === "j" || key === "k") {
    const apps = orderedApps();
    const index = apps.findIndex((app) => app.name === current?.name);
    const next = apps[Math.max(0, Math.min(apps.length - 1, index + (key === "j" ? 1 : -1)))];
    if (next) navigate(appLink(next.name), true);
  }
});

async function refresh() {
  if (refreshing) {
    refreshAgain = true;
    return;
  }
  refreshing = true;
  do {
    refreshAgain = false;
    try {
      const response = await fetch("/api/state", { cache: "no-store" });
      if (response.status === 401) return signIn();
      if (!response.ok) throw Error(response.statusText);
      view = await response.json();
      if (view.demo) {
        events.close();
        clearInterval(refreshTimer);
      }
      if (stale) {
        stale = false;
        dismissToast("refresh-error");
      }
      render();
    } catch {
      if (!view) {
        stale = true;
        render();
      }
      else if (!stale) {
        stale = true;
        toast("Could not refresh dashboard data. Retrying…", {tone:"bad", key:"refresh-error"});
      }
    }
  } while (refreshAgain);
  refreshing = false;
}

const events = new EventSource("/api/events");
events.addEventListener("change", refresh);
events.addEventListener("error", refresh);
render();
const refreshTimer = setInterval(refresh, 30000);
refresh();
