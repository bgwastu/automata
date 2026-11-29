import { $, appLink, renderAccessPreview, renderApps, renderBackupSummary, renderDeployments, renderHeader, renderLogContainers, renderOverview, renderSnapshots, renderSystemStatus, skeleton, snapshotMessage, status, statusHtml, updateHtml } from "/api/dashboard/view.js";

import { followOutput } from "/api/dashboard/logs.js";
import { dismissToast, toast } from "/api/dashboard/toast.js";
import { openOperations } from "/api/dashboard/jobs.js";

const views = ["overview", "logs", "deployments", "jobs", "activity", "backups"];
const tabs = [...document.querySelectorAll("[data-view]")];
const sortButtons = [...document.querySelectorAll(".app-sort-button")];
const compareText = new Intl.Collator(undefined, { numeric: true }).compare;
const appApi = (name) => `/api/apps/${encodeURIComponent(name)}`;
let view, current, activeView, panelKey, cleanupPanel, syncRequest, syncPlan;
let refreshing = false;
let refreshAgain = false;
let actionPending = false;
let snapshotApp, snapshotChoice;
let stale = false;
let sortColumn = "runtime", sortDirection = "ascending";

function route() {
  const hash = new URLSearchParams(location.hash.slice(1));
  const tab = hash.get("view");
  return { name: hash.get("app"), tab: tab === "task" ? "activity" : tab, container: hash.get("container"), systemStatus: location.hash === "#status" };
}

function navigate(hash, focus = false) {
  $("app-actions").open = false;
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
  const direction = sortDirection === "ascending" ? 1 : -1;
  const order = (left, right) => {
    // Missing timestamps and routes stay at the bottom in either direction.
    if (left == null) return right == null ? 0 : 1;
    if (right == null) return -1;
    return direction * (typeof left === "number" ? left - right : compareText(left, right));
  };
  return view.apps.map((app) => ({ app, value: sortValue[sortColumn](app) }))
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
  $("app-sort").value = `${sortColumn}:${sortDirection}`;
  $("app-sort-mobile").hidden = !view.apps.length;
  renderApps(orderedApps(), view);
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
  const pending = view.infra.requested > view.infra.completed || syncRequest > view.infra.completed;
  $("demo-label").hidden = !view.demo;
  $("sync").hidden = !!view.demo;
  $("sync").disabled = view.demo || actionPending || pending;
  $("sync-preview").disabled = actionPending || pending;
  $("sync-label").textContent = pending ? "Syncing…" : (view.infra.access_blocked || view.infra.review_required) ? "Review sync" : "Sync";
  if (syncRequest !== undefined && view.infra.completed >= syncRequest) {
    syncRequest = undefined;
    const applied = view.infra.applied?.commit?.slice(0, 7);
    const detail = applied ? " Last applied commit: " + applied + "." : "";
    if (view.infra.review_required) {
      toast("Review the pending changes before syncing.", {tone:"bad", key:"sync-review"});
    } else {
      dismissToast("sync-review");
      toast((view.infra.result ? "Sync completed." : "Sync completed with issues.") + detail, {tone:view.infra.result ? "good" : "bad"});
    }
  }
  $("workspace").hidden = !current;
  $("unavailable").hidden = !name || !!current;
  if (name && !current) $("unavailable").textContent = `App “${name}” is unavailable.`;

  const id = activeView === "logs" ? container : null;
  const selected = id && current?.containers.find((item) => item.id === id);
  if (current) renderWorkspace(current, id);
  const key = current && JSON.stringify([
    current.name, activeView, id,
    activeView === "logs" ? (id ? selected?.state : current.rev) : activeView === "backups" ? current.backup.last : null,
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
  $("app-actions").hidden = !!view.demo;
  $("restart").disabled = view.demo || actionPending || !!app.busy || !app.rev;
  $("backup").hidden = !app.backup;
  $("backup").disabled = $("restart").disabled;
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
  $("rollback-hold").hidden = view.demo || !app.rollback_hold;
  if (activeView === "overview") renderOverview(app, view);
  if (activeView === "backups") {
    renderBackupSummary(app.backup);
    for (const button of $("snapshot-list").querySelectorAll("button")) button.disabled = $("backup").disabled;
  }
  if (activeView === "deployments") updateDeploymentActions();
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
    const url = (id ? container : app.rev) ? `${appApi(app.name)}/logs?${query}` : null;
    return followOutput(url, tab, refresh, {
      source: container?.name,
      unavailable: id ? "This container is unavailable. Choose another container or view all app containers." : "This app has not been deployed.",
    });
  }
}

function updateDeploymentActions() {
  const disabled = actionPending || !!current.busy;
  $("resume-deploys").disabled = disabled;
  for (const button of $("deployment-list").querySelectorAll("button")) button.disabled = disabled;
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
    renderDeployments(entries, appApi(app.name), !!view.demo);
    list.dataset.app = app.name;
    updateDeploymentActions();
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
    renderSnapshots(snapshots, !!view.demo);
    snapshotApp = app.name;
    for (const button of $("snapshot-list").querySelectorAll("button")) button.disabled = $("backup").disabled;
  } catch (error) {
    if (!signal.aborted) {
      snapshotApp = undefined;
      snapshotMessage(`Could not load snapshots. ${error.message}`, "bad");
    }
  }
}

const signIn = () => location.assign("/");

async function post(path) {
  if (view?.demo) return false;
  const response = await fetch(path, { method: "POST", headers: { "x-automata": "1" } });
  if (response.status === 401) {
    signIn();
    return false;
  }
  if (!response.ok) throw Error(await response.text() || response.statusText);
  return response;
}

async function action(path, label, onSuccess) {
  if (actionPending) return;
  actionPending = true;
  render();
  try {
    if (await post(path)) {
      toast(label);
      onSuccess?.();
      refresh();
    }
  } catch (error) {
    toast(error.message, {tone:"bad"});
  } finally {
    actionPending = false;
    render();
  }
}

async function previewSync() {
  if ($("sync-preview").disabled) return;
  actionPending = true;
  render();
  syncPlan = undefined;
  const dialog = $("sync-review");
  const note = $("sync-review-note");
  const changes = $("sync-review-list");
  const apply = $("sync-review-apply");
  apply.hidden = true;
  note.hidden = true;
  changes.replaceChildren();
  renderAccessPreview([]);
  $("sync-review-loading").hidden = false;
  dialog.showModal();
  try {
    const res = await fetch("/api/sync/preview", {cache:"no-store"});
    if (res.status === 401) { dialog.close(); return signIn(); }
    if (!res.ok) throw Error(await res.text() || res.statusText);
    syncPlan = await res.json();
    const labels = {
      deploy:"Deploy", held:"Keep rolled back", error:"Needs attention", remove_app:"Remove app",
      add_route:"Add route", change_route:"Change route", remove_route:"Remove route",
    };
    changes.replaceChildren(...syncPlan.changes.map(change => {
      const li = document.createElement("li");
      li.textContent = `${labels[change.operation] || change.operation} · ${change.subject} · ${change.detail}`;
      return li;
    }));
    renderAccessPreview(syncPlan.access || []);
    const hasChanges = syncPlan.changes.length || syncPlan.access_has_work;
    note.textContent = view.demo
      ? "This preview uses sample configuration."
      : syncPlan.access_blocked
      ? "Resolve the Cloudflare Access blocks below before applying."
      : syncPlan.review_required
      ? "Review these changes before applying them."
      : hasChanges ? "Changes found in the latest config." : "No pending changes.";
    note.hidden = false;
    apply.hidden = view.demo || syncPlan.access_blocked || !hasChanges;
    apply.classList.toggle("danger", syncPlan.review_required);
  } catch (error) {
    note.textContent = error.message;
    note.hidden = false;
  } finally {
    $("sync-review-loading").hidden = true;
    actionPending = false;
    render();
  }
}

async function sync(approved) {
  if ($("sync").disabled) return;
  if (view.infra.access_blocked || (view.infra.review_required && !approved)) return previewSync();
  actionPending = true;
  render();
  try {
    const query = approved ? `?${new URLSearchParams({approved})}` : "";
    const response = await post("/api/sync" + query);
    if (response) syncRequest = (await response.json()).request;
  } catch (error) {
    toast(error.message, {tone:"bad"});
  } finally {
    actionPending = false;
    render();
    refresh();
  }
}

function appAction(kind, label, query = "") {
  if (!current || $("restart").disabled) return;
  const { name } = current;
  const hash = location.hash;
  action(`${appApi(name)}/${kind}${query}`, label, () => {
    if (current?.name === name && location.hash === hash) goTo(name, "activity");
  });
}

$("sync").addEventListener("click", () => sync());
$("sync-preview").addEventListener("click", previewSync);
$("sync-review-close").addEventListener("click", () => $("sync-review").close());
$("sync-review-apply").addEventListener("click", () => {
  if (!syncPlan || syncPlan.access_blocked || (!syncPlan.changes.length && !syncPlan.access_has_work)) return;
  $("sync-review").close();
  sync(syncPlan.id);
});
$("restart").addEventListener("click", () => appAction("restart", "Restart requested."));
$("backup").addEventListener("click", () => appAction("backup", "Backup requested."));
$("resume-deploys").addEventListener("click", () => {
  if (current?.rollback_hold) action(`${appApi(current.name)}/resume`, "Resuming automatic deploys.");
});
$("deployment-list").addEventListener("click", (event) => {
  const button = event.target.closest("[data-rollback]");
  if (!button || !current || button.disabled) return;
  if (confirm(`Roll back ${current.name} to ${button.dataset.rev}? Stored volumes will stay intact. Automatic deploys will pause.`)) {
    appAction("rollback", "Rollback requested.", `?${new URLSearchParams({ deployment: button.dataset.rollback })}`);
  }
});
$("log-container").addEventListener("change", (event) => {
  if (current && activeView === "logs") navigate(appLink(current.name, "logs", event.target.value));
});
$("snapshot-list").addEventListener("click", (event) => {
  const button = event.target.closest("[data-restore]");
  if (!button || !current || $("restart").disabled) return;
  snapshotChoice = { name: current.name, id: button.dataset.restore };
  $("snapshot-choice-id").textContent = snapshotChoice.id;
  $("snapshot-choices").showModal();
});

function useSnapshot(test) {
  const choice = snapshotChoice;
  $("snapshot-choices").close();
  if (current?.name !== choice?.name || $("restart").disabled) return;
  const query = `?${new URLSearchParams({ snapshot: choice.id })}`;
  appAction(test ? "test-restore" : "restore", test ? "Test restore requested." : "Restore requested.", query);
}

$("snapshot-choice-close").addEventListener("click", () => $("snapshot-choices").close());
$("snapshot-test").addEventListener("click", () => useSnapshot(true));
$("snapshot-apply").addEventListener("click", () => useSnapshot(false));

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
    if (!await post("/logout")) return;
    location.assign(view.auth.access === "on" ? "/cdn-cgi/access/logout" : "/");
  } catch (error) {
    toast(error.message, {tone:"bad"});
  }
});

document.addEventListener("click", (event) => {
  if (!$("app-actions").contains(event.target)) $("app-actions").open = false;
  const link = event.target.closest('a[href^="#"]');
  if (!link || event.button !== 0 || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
  event.preventDefault();
  navigate(link.hash, !link.matches(".tabs a"));
});
window.addEventListener("hashchange", () => {
  $("app-actions").open = false;
  render();
});

document.addEventListener("keydown", (event) => {
  if (document.querySelector("dialog[open]") || !view || event.metaKey || event.ctrlKey || event.altKey || event.shiftKey ||
      event.target.closest("input, textarea, select, [contenteditable]")) return;
  const key = event.key;
  if (key === "Escape" && $("app-actions").open) {
    $("app-actions").open = false;
    $("app-actions").querySelector("summary").focus();
    return;
  }
  const { name, systemStatus } = route();
  if (key === "Escape" && (name || systemStatus)) return navigate("", true);
  if (systemStatus) return;
  if (key === "s") sync();
  if (key === "r") appAction("restart", "Restart requested.");
  if (key === "b" && current?.backup) appAction("backup", "Backup requested.");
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
updateHtml($("sync-review-loading"), skeleton("Checking for pending changes", 2));
render();
const refreshTimer = setInterval(refresh, 30000);
refresh();
