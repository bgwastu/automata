import { $, appAvatar, appLink, calendarTime, escape, icon, skeleton, status, updateHtml } from "/api/dashboard/view.js";

const ranges = new Set(["1h", "24h", "7d", "30d"]);
const formatNumber = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const date = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const time = (at, span) => (span > 86_400_000 ? date : clock).format(at);

export function monitorRoute(hash = location.hash) {
  if (hash !== "#monitoring" && !hash.startsWith("#monitoring?")) return null;
  const params = new URLSearchParams(hash.split("?")[1]);
  const range = params.get("range");
  return { range: ranges.has(range) ? range : "1h", app: params.get("app") || undefined };
}

export function monitorLink({ range = "1h", app } = {}) {
  const params = new URLSearchParams({ ...(range !== "1h" && { range }), ...(app && { app }) });
  return params.size ? `#monitoring?${params}` : "#monitoring";
}

function bytes(value, rate = false) {
  if (value == null) return "—";
  const unit = value >= 1024 ** 4 ? 4 : value >= 1024 ** 3 ? 3 : value >= 1024 ** 2 ? 2 : value >= 1024 ? 1 : 0;
  return `${formatNumber.format(value / 1024 ** unit)} ${["B", "KiB", "MiB", "GiB", "TiB"][unit]}${rate ? "/s" : ""}`;
}

const percent = (value) => value == null ? "—" : `${formatNumber.format(value)}%`;
const traffic = (value) => bytes(value, true);
const measures = {
  cpu: { name: "CPU", format: percent, maximum: 100 },
  memory: { name: "Memory", format: bytes, limit: "memory_limit" },
  disk: { name: "Disk", format: bytes, limit: "disk_limit" },
  network: { name: "Network", format: traffic, fields: ["rx", "tx"] },
};

function path(points, field, x, y, step) {
  let last, line = "";
  for (const point of points) {
    const value = point[field];
    if (value == null) {
      last = undefined;
      continue;
    }
    const at = `${x(point.at).toFixed(2)},${y(value).toFixed(2)}`;
    line += last == null || point.at - last > step * 1.1 ? ` M${at}l.05,0` : ` L${at}`;
    last = point.at;
  }
  return line;
}

function chart(report, key, compact, stale) {
  const { name, format, fields = [key], limit, maximum = 0 } = measures[key];
  const { points, latest, events, from, to, step } = report;
  const values = points.flatMap((point) => fields.map((field) => point[field]).filter((value) => value != null));
  const current = stale ? {} : latest || {};
  const peak = Math.max(1, maximum, current[limit] || 0, ...values);
  const highest = values.length ? format(Math.max(...values)) : "—";
  const x = (at) => Math.max(0, Math.min(300, 300 * (at - from) / (to - from)));
  const y = (value) => 56 - 52 * value / peak;
  return `<figure class="metric-card" data-metric="${key}">
    <figcaption><span class="metric-name">${name}</span>
      <strong>${format(current[fields[0]])}</strong>
      ${key === "network" ? `<span class="metric-secondary">in</span><strong>${traffic(current.tx)}</strong><span class="metric-secondary">out</span>`
        : current[limit] != null ? `<span class="metric-secondary">of ${format(current[limit])}</span>` : ""}
      <span class="metric-secondary metric-peak">peak ${highest}</span>
    </figcaption>
    ${values.length ? `<svg class="metric-plot" viewBox="0 0 300 60" preserveAspectRatio="none" role="img"
        aria-label="${name}: now ${format(current[fields[0]])}, peak ${highest}">
      <path class="chart-grid" d="M0 5H300 M0 30H300 M0 56H300" />
      ${key === "cpu" ? events.map((event) => `<line class="chart-marker${event.failed ? " failed" : ""}" x1="${x(event.at)}" x2="${x(event.at)}" y1="2" y2="58">
        <title>${escape(`${event.app}: ${event.label}`)}</title></line>`).join("") : ""}
      ${fields.map((field, index) => `<path class="chart-trace${index ? " secondary" : ""}" d="${path(points, field, x, y, step)}" />`).join("")}
    </svg>${compact ? "" : `<div class="metric-axis"><span>${time(from, to - from)}</span><span>${time(to, to - from)}</span></div>`}`
    : '<div class="metric-empty">No samples in this range</div>'}
  </figure>`;
}

// Three missed samples.
const fresh = (report) => report.collected_at != null && report.to - report.collected_at < 100_000;

function appList(view, report, range) {
  const usage = new Map(report.rows.map((row) => [row.app, row]));
  const rows = view.apps.map((app) => ({ app, stats: fresh(report) ? usage.get(app.name) : undefined }))
    .sort((a, b) => (b.stats?.cpu ?? -1) - (a.stats?.cpu ?? -1) || a.app.name.localeCompare(b.app.name));
  return `<section class="monitor-section" aria-label="Apps"><h2>Apps</h2>
    ${rows.length ? `<ul class="resource-list" role="list">${rows.map(({ app, stats }, index) => `<li>
      <a class="resource-card" href="${monitorLink({ range, app: app.name })}" aria-labelledby="monitor-app-${index}">
        <span class="resource-heading">
          <span class="resource-identity">${appAvatar(app, "small")}<span><strong id="monitor-app-${index}">${escape(app.name)}</strong>
            <small>${escape(status(app, view.runtime_error).label)}</small></span></span>
          ${icon("right")}
        </span>
        <dl>
          <div><dt>CPU</dt><dd>${percent(stats?.cpu)}</dd></div>
          <div><dt>Memory</dt><dd>${bytes(stats?.memory)}</dd></div>
          <div><dt>Network in</dt><dd>${traffic(stats?.rx)}</dd></div>
          <div><dt>Network out</dt><dd>${traffic(stats?.tx)}</dd></div>
        </dl>
      </a></li>`).join("")}</ul>` : '<p class="muted">No apps to show.</p>'}
  </section>`;
}

const eventKinds = { deploy: "Deployment", rollback: "Rollback", image_update: "Image update" };

function eventList(report) {
  if (!report.events.length) return "";
  return `<section class="monitor-section"><h2>Deployments in this range</h2><ul class="monitor-events">
    ${report.events.map((event) => `<li>${icon(event.failed ? "warning" : "git")}
      <span><strong><a href="${appLink(event.app, "deployments")}">${escape(event.label)}</a></strong>
        <small class="monitor-event-meta"><span>${escape(event.app)}</span>
        <span class="${event.failed ? "bad" : ""}">${event.failed ? "Deploy failed" : eventKinds[event.kind]}</span></small>
      </span>${calendarTime(event.at)}</li>`).join("")}
  </ul></section>`;
}

export function renderMonitorContext(view, scope) {
  const breadcrumb = $("monitor-scope");
  breadcrumb.hidden = !scope.app;
  updateHtml(breadcrumb, scope.app ? `<a href="${monitorLink({ range: scope.range })}">Overview</a>${icon("right")}
    <span aria-current="page">${escape(scope.app)}</span>` : "");
  $("monitor-range").value = scope.range;
}

export function openMonitoring(node, scope, getView, { compact = false } = {}) {
  const controller = new AbortController();
  let report, loading = false;
  function draw(problem) {
    const note = problem || (report.collected_at == null ? "Waiting for the first sample"
      : !fresh(report) ? "Samples are stale" : report.docker_ok === false ? "Some app metrics are unavailable" : "");
    const updated = report.collected_at != null ? `Updated ${clock.format(report.collected_at)}` : "";
    const freshness = `<span class="monitor-freshness">${escape(note || updated)}</span>`;
    const keys = compact ? ["cpu", "memory", "network"] : scope.app ? ["cpu", "memory", "network"]
      : ["cpu", "memory", "disk", "network"];
    const cards = `<div class="metrics-grid ${compact ? "metrics-compact" : ""}">${
      keys.map((key) => chart(report, key, compact, !fresh(report))).join("")}</div>`;
    updateHtml(node, compact ? `<header class="monitor-section-heading"><h2>Resources</h2>
      <div class="monitor-compact-controls">${freshness}<a href="${monitorLink({ app: scope.app })}">Monitoring ${icon("right")}</a></div></header>${cards}`
      : `<header class="monitor-sample">${freshness}</header>${cards}
      ${scope.app ? "" : appList(getView(), report, scope.range)}${eventList(report)}`);
  }
  async function refresh() {
    if (loading || controller.signal.aborted) return;
    loading = true;
    try {
      const query = new URLSearchParams(Object.entries(scope).filter(([, value]) => value));
      const response = await fetch(`/api/monitoring?${query}`, { signal: controller.signal, cache: "no-store" });
      if (response.status === 401) return location.assign("/");
      if (!response.ok) throw Error("Metrics unavailable");
      report = await response.json();
      if (!controller.signal.aborted) draw();
    } catch {
      if (controller.signal.aborted) return;
      if (report) draw("Reconnecting to metrics…");
      else updateHtml(node, '<p class="muted">Could not load monitoring data. Retrying…</p>');
    } finally {
      loading = false;
    }
  }
  updateHtml(node, skeleton("Loading metrics", compact ? 1 : 2));
  refresh();
  const timer = setInterval(refresh, 30_000);
  return () => {
    controller.abort();
    clearInterval(timer);
  };
}
