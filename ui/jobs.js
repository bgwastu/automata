import { $, calendarTime, escape, icon, skeleton, updateHtml } from "/api/dashboard/view.js";

const statuses = {
  queued: "Queued", running: "Running", cancelling: "Cancelling", cancelled: "Cancelled",
  succeeded: "Succeeded", failed: "Failed", timed_out: "Timed out", interrupted: "Interrupted",
};

function resultPill(status) {
  const tone = ["failed", "timed_out", "interrupted"].includes(status) ? "bad"
    : status === "succeeded" ? "good" : ["queued", "running", "cancelling"].includes(status) ? "busy" : "muted";
  return `<span class="pill ${tone}">${escape(statuses[status] || status)}</span>`;
}

const empty = (message) => `<p class="list-message">${escape(message)}</p>`;
const list = (rows, message) => rows.length ? `<ol class="event-list" role="list">${rows.join("")}</ol>` : empty(message);
const eventTime = (at) => calendarTime(at, new Date(), true);
const eventIcons = {
  deployment: "layers", job: "calendar", backup: "archive", restore: "archive", restore_test: "archive",
  access_apply: "shield", access_adopt: "shield", access_repair: "shield", access_retire: "shield",
};

function eventRow(glyph, label, meta, result, detail, key) {
  return `<li class="event">
    <span class="event-icon">${icon(glyph)}</span>
    <div class="event-body">
      <strong>${escape(label)}</strong>
      <div class="event-meta">${meta}</div>
      ${detail ? `<details class="disclosure-inline" data-event="${escape(key)}"><summary>Details</summary><p>${escape(detail)}</p></details>` : ""}
    </div>
    <div class="event-result">${result}</div>
  </li>`;
}

function renderJobs(data, api) {
  const jobs = data.jobs.map((job) => eventRow("calendar", job.name,
    `<code>${escape(job.schedule)}</code><span>${escape(job.service)}</span>`,
    job.paused ? resultPill("Paused") : job.next_at ? `<span>Next ${eventTime(job.next_at)}</span>` : "",
  ));
  const runs = data.runs.map((run) => eventRow("terminal", run.name,
    eventTime(run.finished_at ?? run.started_at ?? run.queued_at),
    resultPill(run.status) + (run.finished_at != null ?
      `<a href="${api}/job-runs/${run.id}/logs" target="_blank" rel="noopener">Logs${icon("external")}</a>` : ""),
    run.message, run.id,
  ));
  updateHtml($("job-list"), list(jobs, "No scheduled jobs."));
  updateHtml($("job-runs"), list(runs, "No runs yet."));
  $("job-timezone").textContent = data.jobs.length ? data.timezone : "";
}

export function openOperations(app, view, live = true) {
  const controller = new AbortController();
  const { signal } = controller;
  const api = `/api/apps/${encodeURIComponent(app.name)}`;
  const jobs = view === "jobs";
  const panel = $(jobs ? "job-list" : "activity-list");
  let loading = false;
  let loaded = false;

  updateHtml(panel, skeleton(jobs ? "Loading job schedules" : "Loading activity"));
  if (jobs) {
    updateHtml($("job-runs"), skeleton("Loading run history", 2));
    $("job-timezone").textContent = "";
  }
  async function load() {
    if (loading || signal.aborted) return;
    loading = true;
    try {
      const response = await fetch(`${api}/${view}`, { signal, cache: "no-store" });
      if (response.status === 401) return window.location.assign("/");
      if (!response.ok) throw Error(await response.text() || response.statusText);
      const data = await response.json();
      if (signal.aborted) return;
      if (jobs) renderJobs(data, api);
      else {
        const rows = data.map((entry) => eventRow(eventIcons[entry.kind] || "activity", entry.label,
          eventTime(entry.at), resultPill(entry.status), entry.detail, `${entry.at}/${entry.kind}/${entry.label}`));
        updateHtml(panel, list(rows, "No activity yet."));
      }
      loaded = true;
    } catch (error) {
      if (signal.aborted || loaded) return;
      updateHtml(panel, empty(error.message));
      if (jobs) updateHtml($("job-runs"), "");
    } finally {
      loading = false;
    }
  }
  load();
  const timer = live ? setInterval(load, jobs ? 2500 : 8000) : undefined;
  return () => {
    controller.abort();
    clearInterval(timer);
  };
}
