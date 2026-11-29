import { toast } from "/api/dashboard/toast.js";
import { $, appLink, calendarTime, escape, updateHtml } from "/api/dashboard/view.js";

const statuses = {
  queued: "Queued", running: "Running", cancelling: "Cancelling", cancelled: "Cancelled",
  succeeded: "Succeeded", failed: "Failed", timed_out: "Timed out", interrupted: "Interrupted",
};
const active = (run) => run.finished_at == null;
const empty = (message) => `<p class="muted">${escape(message)}</p>`;
const tone = (s) => ["failed", "timed_out", "interrupted"].includes(s) ? "bad" : s === "succeeded" ? "good" : "muted";

function jobRows(jobs, runs) {
  return jobs.map((job) => {
    const run = runs.find((r) => r.job_id === job.id && active(r));
    const action = (key, label, disabled) =>
      `<button type="button" data-job="${job.id}" data-action="${key}" ${disabled ? "disabled" : ""}>${label}</button>`;
    return `<li class="deployment">
      <div class="deployment-heading">
        <div><strong>${escape(job.name)}</strong> <code>${escape(job.service)}</code>
          <div class="muted"><code>${escape(job.schedule)}</code> ·
            ${job.paused ? "Paused" : job.next_at ? `Next ${calendarTime(job.next_at)}` : "No scheduled run"}</div>
        </div>
        <div class="job-actions">
          ${action("run", "Run now", run)}
          ${action("edit", "Edit")}
          ${action("pause", job.paused ? "Resume" : "Pause")}
          ${action("delete", "Delete", run && run.status !== "queued")}
        </div>
      </div></li>`;
  }).join("");
}

function runRows(runs, api) {
  return runs.map((run) => `<li class="deployment">
    <div class="deployment-heading">
      <div><strong>${escape(run.name)}</strong> <span class="${tone(run.status)}">${statuses[run.status] || escape(run.status)}</span>
      <div class="muted">${calendarTime(run.finished_at ?? run.started_at ?? run.queued_at)}</div></div>
      ${active(run) ? `<button type="button" data-cancel="${run.id}" ${run.status === "cancelling" ? "disabled" : ""}>Cancel run</button>` :
        `<a href="${api}/job-runs/${run.id}/logs" target="_blank" rel="noopener">Run logs</a>`}
    </div>
    ${run.message ? `<p class="deployment-error">${escape(run.message)}</p>` : ""}
  </li>`).join("");
}

function activityRows(app, entries) {
  return entries.map((entry) => `<li class="deployment">
    <div class="deployment-heading">
      <div><strong>${escape(entry.label)}</strong> <span class="${tone(entry.status)}">${statuses[entry.status] || escape(entry.status)}</span>
      <div class="muted">${calendarTime(entry.at)}</div></div>
      <a href="${appLink(app, entry.target)}">${{deployments: "Deployments", backups: "Backups", jobs: "Jobs"}[entry.target] || "Details"}</a>
    </div>
    ${entry.detail ? `<p class="deployment-error">${escape(entry.detail)}</p>` : ""}
  </li>`).join("");
}

export function openOperations(app, view) {
  const controller = new AbortController();
  const { signal } = controller;
  const api = `/api/apps/${encodeURIComponent(app.name)}`;
  const feedback = $("job-feedback");
  const dialog = $("job-editor");
  const form = $("job-form");
  const field = (name) => form.elements.namedItem(name);
  let data, editing, busy = false, loading = false;

  const request = async (url, method = "GET", payload) => {
    const response = await fetch(api + url, { signal, method, cache: "no-store",
      headers: { "x-automata": "1", ...(payload && { "content-type": "application/json" }) },
      body: payload ? JSON.stringify(payload) : undefined });
    if (response.status === 401) {
      window.location.assign("/");
      throw Error("Sign in required");
    }
    if (!response.ok) throw Error(await response.text() || response.statusText);
    return method === "GET" ? response.json() : undefined;
  };

  const show = (node, message) => {
    node.textContent = message;
    node.hidden = !message;
  };

  async function load() {
    if (signal.aborted || loading || busy) return;
    loading = true;
    try {
      const result = await request(view === "jobs" ? "/jobs" : "/activity");
      if (signal.aborted || busy) return;
      if (view === "activity") {
        const rows = activityRows(app.name, result);
        updateHtml($("activity-list"), rows ? `<ol class="deployments">${rows}</ol>` : empty("No activity yet."));
        return;
      }
      data = result;
      const rows = jobRows(data.jobs, data.runs);
      const runs = runRows(data.runs, api);
      updateHtml($("job-list"), rows ? `<ul class="deployments">${rows}</ul>` : empty("No jobs yet."));
      updateHtml($("job-runs"), runs ? `<ol class="deployments">${runs}</ol>` : empty("No runs yet."));
      $("job-new").disabled = !data.services.length;
      $("job-timezone").textContent = data.services.length ? `Schedule time zone ${data.timezone}` : "Deploy an app service to create a job.";
    } catch (error) {
      if (!signal.aborted) {
        if (view === "jobs") show(feedback, error.message);
        else updateHtml($("activity-list"), empty(error.message));
      }
    } finally {
      loading = false;
    }
  }

  async function mutate(path, method, payload, message, after, errorNode) {
    if (busy) return;
    busy = true;
    if (errorNode) show(errorNode, "");
    try {
      await request(path, method, payload);
      if (!signal.aborted) {
        after?.();
        toast(message);
      }
    } catch (error) {
      if (!signal.aborted) {
        if (errorNode) show(errorNode, error.message);
        else toast(error.message, {tone:"bad"});
      }
    } finally {
      busy = false;
      load();
    }
  }

  function openEditor(job) {
    editing = job;
    $("job-editor-title").textContent = job ? "Edit job" : "New job";
    show($("job-form-error"), "");
    const services = new Set(data.services);
    if (job) services.add(job.service);
    field("service").replaceChildren(...[...services].map((s) => new Option(s, s)));
    field("service").value = job?.service || data.services[0];
    field("name").value = job?.name || "";
    field("schedule").value = job?.schedule || "";
    field("command").value = job ? JSON.stringify(job.command) : "";
    field("timeout").value = job?.timeout_seconds || 300;
    dialog.showModal();
  }

  if (view === "jobs") {
    show(feedback, "");
    $("job-new").disabled = true;
    updateHtml($("job-list"), empty("Loading jobs…"));
    updateHtml($("job-runs"), "");
    $("job-timezone").textContent = "";
    $("job-new").addEventListener("click", () => openEditor(), { signal });
    $("job-editor-close").addEventListener("click", () => dialog.close(), { signal });
    form.addEventListener("submit", (event) => {
      event.preventDefault();
      let command;
      try {
        command = JSON.parse(field("command").value);
        if (!Array.isArray(command) || !command.every((arg) => typeof arg === "string")) throw Error();
      } catch {
        return show($("job-form-error"), 'Enter a JSON array of strings, such as ["bun", "refresh.ts"].');
      }
      const spec = {
        name: field("name").value, service: field("service").value, schedule: field("schedule").value,
        command, timeout_seconds: field("timeout").valueAsNumber, paused: editing?.paused || false,
      };
      mutate(editing ? `/jobs/${editing.id}` : "/jobs", editing ? "PATCH" : "POST", spec,
        editing ? "Job updated." : "Job created.", () => dialog.close(), $("job-form-error"));
    }, { signal });
    $("job-list").addEventListener("click", (event) => {
      const button = event.target.closest("[data-job]");
      if (!button || busy) return;
      const job = data?.jobs.find((j) => String(j.id) === button.dataset.job);
      if (!job) return;
      const path = `/jobs/${job.id}`;
      switch (button.dataset.action) {
        case "edit": return openEditor(job);
        case "run": return mutate(path + "/run", "POST", undefined, "Job queued.");
        case "pause": {
          const { id, next_at, ...spec } = job;
          return mutate(path, "PATCH", { ...spec, paused: !job.paused }, job.paused ? "Job resumed." : "Job paused.");
        }
        case "delete":
          if (confirm(`Delete “${job.name}”? Run history will be kept.`)) mutate(path, "DELETE", undefined, "Job deleted.");
      }
    }, { signal });
    $("job-runs").addEventListener("click", (event) => {
      const button = event.target.closest("[data-cancel]");
      if (button) mutate(`/job-runs/${button.dataset.cancel}/cancel`, "POST", undefined, "Cancellation requested.");
    }, { signal });
  } else {
    updateHtml($("activity-list"), empty("Loading activity…"));
  }
  load();
  const timer = setInterval(load, view === "jobs" ? 2500 : 8000);
  return () => {
    controller.abort();
    clearInterval(timer);
    if (view === "jobs" && dialog.open) dialog.close();
  };
}
