import { $, appAvatar, appLink, hydrateAppAvatars, calendarTime, escape, icon, skeleton, status, updateHtml } from "/api/dashboard/view.js";

const ranges = new Set(["live", "1h", "6h", "24h", "7d", "30d"]);
const formatNumber = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });
const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const clockSeconds = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit", second: "2-digit" });
const date = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const sampleTime = new Intl.DateTimeFormat(undefined, {
  month: "short", day: "numeric", hour: "numeric", minute: "2-digit", second: "2-digit",
});
const time = (at, span) => (span > 86_400_000 ? date : span <= 300_000 ? clockSeconds : clock).format(at);

export function monitorRoute(hash = location.hash) {
  if (hash === "#status") return { range: "live" };
  if (hash !== "#monitoring" && !hash.startsWith("#monitoring?")) return null;
  const params = new URLSearchParams(hash.split("?")[1]);
  const range = params.get("range");
  const app = params.get("app") || undefined;
  const service = app && (params.get("service") || undefined);
  const container = service && (params.get("container") || undefined);
  return { range: ranges.has(range) ? range : "live", app, service, container };
}

export function monitorLink({ range = "live", app, service, container } = {}) {
  const params = new URLSearchParams({
    ...(range !== "live" && { range }), ...(app && { app }), ...(service && { service }), ...(container && { container }),
  });
  return params.size ? `#monitoring?${params}` : "#monitoring";
}

function bytes(value, rate = false) {
  if (value == null) return "—";
  const divisor = value >= 1024 ** 4 ? 4 : value >= 1024 ** 3 ? 3 : value >= 1024 ** 2 ? 2 : value >= 1024 ? 1 : 0;
  return `${formatNumber.format(value / 1024 ** divisor)} ${["B", "KiB", "MiB", "GiB", "TiB"][divisor]}${rate ? "/s" : ""}`;
}

const percent = (value) => value == null ? "—" : `${formatNumber.format(value)}%`;
const traffic = (value) => bytes(value, true);
const measures = {
  cpu: { name: "CPU", format: percent, maximum: 100 },
  memory: { name: "Memory", format: bytes, limit: "memory_limit" },
  disk: { name: "Root disk", format: bytes, limit: "disk_limit" },
  network: { name: "Network", format: traffic, fields: ["rx", "tx"] },
};

function paths(points, field, scaleX, scaleY, step) {
  let last, path = "";
  for (const point of points) {
    const value = point[field];
    if (value == null) {
      last = undefined;
      continue;
    }
    const x = scaleX(point.at).toFixed(2), y = scaleY(value).toFixed(2);
    if (last == null || point.at - last > step * 1.1) path += ` M${x},${y}l.05,0`;
    else path += ` L${x},${y}`;
    last = point.at;
  }
  return path;
}

const chartX = (at, { from, to }) => Math.max(0, Math.min(300, 300 * (at - from) / (to - from)));
const chartY = (value, peak) => 56 - 52 * value / peak;
const eventKind = (event) => event.failed ? "Deploy failed" : ({
  restart: "Restart", deploy: "Deployment", rollback: "Rollback", image_update: "Image update",
})[event.kind];

function chart(report, key, compact, stale) {
  const metric = measures[key];
  const { name, format, fields = [key], limit } = metric;
  const { points, latest, from, to, step } = report;
  const hasPoints = points.some((point) => fields.some((field) => point[field] != null));
  const value = stale ? null : latest?.[fields[0]];
  const capacity = stale ? null : latest?.[limit];
  const peak = Math.max(1, metric.maximum || 0, capacity || 0,
    ...points.flatMap((point) => fields.map((field) => point[field] ?? 0)));
  const x = (at) => chartX(at, report);
  const y = (reading) => chartY(reading, peak);
  const markers = key === "cpu" ? report.events : [];
  const tipId = `metric-tip-${compact ? "resources" : "monitor"}-${key}`;
  return `<figure class="metric-card" data-metric="${key}">
    <figcaption><span class="metric-name">${name}</span>
      <strong>${format(value)}</strong>
      ${key === "network" ? `<span class="metric-secondary">in</span><strong>${traffic(stale ? null : latest?.tx)}</strong><span class="metric-secondary">out</span>`
        : capacity != null ? `<span class="metric-secondary">of ${format(capacity)}</span>` : ""}
    </figcaption>
    ${hasPoints ? `<div class="metric-plot" tabindex="0" role="group" data-peak="${peak}"
      aria-label="${name} chart. Use the arrow keys to inspect samples.">
      <svg viewBox="0 0 300 60" preserveAspectRatio="none" aria-hidden="true">
        <path class="chart-grid" d="M0 5H300 M0 30H300 M0 56H300" />
        ${markers.map((event) => `<line class="chart-marker ${event.failed ? "failed" : event.kind === "restart" ? "restart" : ""}"
          x1="${x(event.at)}" x2="${x(event.at)}" y1="2" y2="58"/>`).join("")}
        ${fields.map((field, index) => `<path class="chart-trace ${index ? "secondary" : ""}" d="${paths(points, field, x, y, step)}" />`).join("")}
        <line class="chart-cursor" hidden y1="2" y2="58"/>
        ${fields.map((_, index) => `<circle class="chart-sample ${index ? "secondary" : ""}" hidden r="3"/>`).join("")}
      </svg>
      <div class="metric-tooltip" id="${tipId}" role="tooltip" hidden></div>
      <span class="sr-only metric-announcement" aria-live="polite"></span>
    </div>${compact ? "" : `<div class="metric-axis"><span>${time(from, to - from)}</span><span>${time(to, to - from)}</span></div>`}`
    : '<div class="metric-empty">No samples in this range</div>'}
  </figure>`;
}

function available(report) {
  return report.collected_at != null && report.to - report.collected_at < 20_000;
}

function metricCards(report, scope, compact = false) {
  const keys = scope.app ? ["cpu", "memory", "network"] : ["cpu", "memory", "disk", "network"];
  return `<div class="metrics-grid ${compact ? "metrics-compact" : ""}">${keys.map(key => chart(report, key, compact, !available(report))).join("")}</div>`;
}

function inventory(view, scope, report, sort) {
  if (scope.container) return "";
  const app = view.apps.find((item) => item.name === scope.app);
  const group = scope.service ? "Containers" : scope.app ? "Services" : "Apps";
  const observed = new Map(report.rows.map((row) => [row.container || row.service || row.app, row]));
  const children = scope.service ? (app?.containers || []).filter(c => c.service === scope.service)
    .map(c => ({ id: c.id, title: c.name, link: monitorLink({ ...scope, container: c.id }), state: c.health || c.state }))
    : scope.app ? [...new Set((app?.containers || []).map(c => c.service))]
      .map(service => ({ id: service, title: service, link: monitorLink({ ...scope, service }) }))
      : view.apps.map(a => ({ id: a.name, title: a.name, link: monitorLink({ ...scope, app: a.name }),
        state: status(a, view.runtime_error).label, avatar: appAvatar(a, view.demo, "small") }));
  const rows = children.map(({ id, ...child }) => ({ ...child, stats: observed.get(id) })).sort((a, b) => {
    if (sort === "name") return a.title.localeCompare(b.title);
    const value = ({ stats }) => sort === "network" ?
      (stats?.rx == null && stats?.tx == null ? -1 : (stats.rx || 0) + (stats.tx || 0)) : stats?.[sort] ?? -1;
    return value(b) - value(a) || a.title.localeCompare(b.title);
  });
  return `<section class="monitor-section" aria-label="${group}">
    <div class="monitor-section-heading"><h2>${group}</h2>
      <label for="monitor-sort">Sort by <select id="monitor-sort">
        ${[["cpu", "CPU"], ["memory", "Memory"], ["network", "Network"], ["name", "Name"]].map(([id, label]) =>
          `<option value="${id}" ${id === sort ? "selected" : ""}>${label}</option>`).join("")}
      </select></label></div>
    ${rows.length ? `<ul class="resource-list" role="list">${rows.map((row, index) => {
      const stats = available(report) ? row.stats : undefined;
      const id = `monitor-resource-${index}`;
      return `<li><a class="resource-card" href="${row.link}" aria-labelledby="${id}">
        <span class="resource-heading">
          <span class="resource-identity">${row.avatar || ""}<span><strong id="${id}">${escape(row.title)}</strong>
            ${row.state ? `<small>${escape(row.state)}</small>` : ""}</span></span>
          ${icon("right")}
        </span>
        <dl>
          <div><dt>CPU</dt><dd>${percent(stats?.cpu)}</dd></div>
          <div><dt>Memory</dt><dd>${bytes(stats?.memory)}</dd></div>
          <div><dt>Network in</dt><dd>${traffic(stats?.rx)}</dd></div>
          <div><dt>Network out</dt><dd>${traffic(stats?.tx)}</dd></div>
        </dl>
      </a></li>`;
    }).join("")}</ul>` : `<p class="muted">No ${group.toLowerCase()} to show.</p>`}
  </section>`;
}

function eventList(report) {
  if (!report.events.length) return "";
  return `<section class="monitor-section"><h2>Recent events</h2><ul class="monitor-events">
    ${report.events.map(event => `<li>${icon(event.failed ? "warning" : event.kind === "restart" ? "activity" : "git")}
      <span>${event.kind === "restart" ? `<strong>${escape(event.label)}</strong>` :
        `<strong><a href="${appLink(event.app, "deployments")}">${escape(event.label)}</a></strong>`}
        <small class="monitor-event-meta"><span>${escape(event.app)}</span><span class="${event.failed ? "bad" : ""}">${eventKind(event)}</span></small>
      </span>${calendarTime(event.at)}</li>`).join("")}
  </ul></section>`;
}

export function renderMonitorContext(view, scope) {
  const app = view.apps.find((item) => item.name === scope.app);
  const container = app?.containers.find((item) => item.id === scope.container)?.name || scope.container;
  const { range } = scope;
  const breadcrumb = $("monitor-scope");
  breadcrumb.hidden = !scope.app;
  const levels = scope.app ? [
    ["Overview", monitorLink({ range })],
    [scope.app, monitorLink({ range, app: scope.app })],
    ...(scope.service ? [[scope.service, monitorLink({ range, app: scope.app, service: scope.service })]] : []),
    ...(container ? [[container]] : []),
  ] : [];
  updateHtml(breadcrumb, levels.map(([label, link], index) => index === levels.length - 1 ?
    `<span aria-current="page">${escape(label)}</span>` : `<a href="${link}">${escape(label)}</a>${icon("right")}`).join(""));
  $("monitor-range").value = range;
}

function nearest(items, at, radius) {
  let match = -1;
  for (const [index, item] of items.entries()) {
    const distance = Math.abs(item.at - at);
    if (distance <= radius) {
      radius = distance;
      match = index;
    }
  }
  return match;
}

function inspectionRows(key, point, appScoped) {
  const { format, limit } = measures[key];
  const reading = (value) => value == null ? "No sample" : format(value);
  if (!point) return [];
  if (key === "network") return [["Received", reading(point.rx)], ["Sent", reading(point.tx)]];
  if (key === "cpu") return [[appScoped ? "Share of total CPU" : "CPU in use", reading(point.cpu)]];
  const rows = [["Used", reading(point[key])]];
  if (point[limit] > 0) {
    rows.push(["Capacity", format(point[limit])]);
    if (point[key] != null) rows.push(["Utilization", percent(100 * point[key] / point[limit])]);
  }
  return rows;
}

function placeTooltip(plot, tooltip, chartPosition) {
  const bounds = plot.getBoundingClientRect();
  const viewport = document.documentElement.clientWidth || window.innerWidth;
  const width = tooltip.offsetWidth;
  const space = bounds.width - width;
  const centered = bounds.width * chartPosition / 300 - width / 2;
  const onPlot = space < 0 ? centered : Math.min(space, Math.max(0, centered));
  const leftEdge = 8 - bounds.left;
  const rightEdge = viewport - 8 - bounds.left - width;
  tooltip.style.left = `${Math.max(leftEdge, Math.min(onPlot, rightEdge))}px`;
  tooltip.classList.toggle("below", bounds.top < tooltip.offsetHeight + 10);
}

function inspectChart(plot, report, index, scope, event, announce = false) {
  const point = report.points[index];
  const tooltip = plot.querySelector(".metric-tooltip");
  if (!announce && tooltip.hidden === !(point || event) &&
      plot.dataset.sampleAt === point?.at.toString() && plot.dataset.eventAt === event?.at.toString()) return;

  const key = plot.closest("[data-metric]").dataset.metric;
  const cursor = plot.querySelector(".chart-cursor");
  const announcement = plot.querySelector(".metric-announcement");
  const dots = [...plot.querySelectorAll(".chart-sample")];
  if (!point && !event) {
    cursor.setAttribute("hidden", "");
    for (const dot of dots) dot.setAttribute("hidden", "");
    tooltip.hidden = true;
    announcement.textContent = "";
    plot.removeAttribute("aria-describedby");
    delete plot.dataset.sample;
    delete plot.dataset.sampleAt;
    delete plot.dataset.eventAt;
    return;
  }

  if (point) {
    plot.dataset.sample = index;
    plot.dataset.sampleAt = point.at;
  } else {
    delete plot.dataset.sample;
    delete plot.dataset.sampleAt;
  }
  if (event) plot.dataset.eventAt = event.at;
  else delete plot.dataset.eventAt;

  const at = point?.at ?? event.at;
  const x = chartX(at, report);
  cursor.setAttribute("x1", x);
  cursor.setAttribute("x2", x);
  cursor.removeAttribute("hidden");
  const fields = measures[key].fields || [key];
  for (const [series, dot] of dots.entries()) {
    const value = point?.[fields[series]];
    dot.toggleAttribute("hidden", value == null);
    if (value != null) {
      dot.setAttribute("cx", x);
      dot.setAttribute("cy", chartY(value, Number(plot.dataset.peak)));
    }
  }

  const rows = inspectionRows(key, point, !!scope.app);
  const timestamp = sampleTime.format(at);
  const eventLabel = event && `${eventKind(event)}${scope.app ? "" : ` for ${event.app}`}`;
  updateHtml(tooltip, `
    <p class="metric-tip-heading"><time datetime="${new Date(at).toISOString()}">${escape(timestamp)}</time></p>
    ${rows.length ? `<dl>${rows.map(([label, value]) => `<div><dt>${escape(label)}</dt><dd>${escape(value)}</dd></div>`).join("")}</dl>` : ""}
    ${event ? `<div class="metric-tip-event ${event.failed ? "bad" : ""}">
      <span>${escape(eventLabel)} <time datetime="${new Date(event.at).toISOString()}">${clockSeconds.format(event.at)}</time></span>
      <p>${escape(event.label)}</p>
    </div>` : ""}`);
  tooltip.hidden = false;
  plot.setAttribute("aria-describedby", tooltip.id);
  placeTooltip(plot, tooltip, x);
  if (announce) {
    announcement.textContent = [timestamp, ...rows.map(([label, value]) => `${label} ${value}`),
      ...(event ? [eventLabel, event.label] : [])].join(". ");
  }
}

export function openMonitoring(node, scope, getView, { compact = false } = {}) {
  const controller = new AbortController();
  const live = scope.range === "live";
  let report, inFlight = false, reconnecting = false, sort = "cpu";
  const markup = () => {
    const inspected = node.querySelector(".metric-plot[data-sample-at], .metric-plot[data-event-at]");
    const stamp = Number(inspected?.dataset.sampleAt);
    const eventStamp = Number(inspected?.dataset.eventAt);
    const metric = inspected?.closest("[data-metric]").dataset.metric;
    const sampleState = reconnecting ? "Reconnecting to metrics…" : report.collected_at == null ? "Waiting for the first sample" :
      !available(report) ? "Samples are stale" : report.docker_ok === false ? "Some container metrics are unavailable" : "";
    const freshness = report.collected_at != null ?
      `Updated <time datetime="${new Date(report.collected_at).toISOString()}">${clockSeconds.format(report.collected_at)}</time>` : "";
    const badge = live && !sampleState ? '<span class="pill good monitor-live">Live</span>' : "";
    const sample = `<span class="monitor-freshness">${badge}${sampleState ? escape(sampleState) : freshness}</span>`;
    const cards = metricCards(report, scope, compact);
    updateHtml(node, compact ? `<header class="monitor-section-heading"><h2>Resources</h2>
      <div class="monitor-compact-controls">${sample}<a href="${monitorLink({ app: scope.app })}">Monitoring ${icon("right")}</a></div></header>${cards}`
      : `<header class="monitor-sample"><span class="monitor-units">${scope.app ?
        "<span>CPU share</span><span>Container working memory</span>" :
        "<span>Working memory</span><span>Default-route network</span>"}</span>
      ${sample}</header>${cards}
      ${inventory(getView(), scope, report, sort)}${eventList(report)}`);
    hydrateAppAvatars(node);
    if (metric) {
      const plot = node.querySelector(`[data-metric="${metric}"] .metric-plot`);
      const index = report.points.findIndex((point) => point.at === stamp);
      const event = report.events.find(item => item.at === eventStamp);
      if (plot && (index >= 0 || event)) inspectChart(plot, report, index, scope, event);
    }
  };
  async function refresh() {
    if (inFlight || controller.signal.aborted) return;
    inFlight = true;
    try {
      const query = new URLSearchParams(Object.entries(scope).filter(([, value]) => value));
      const response = await fetch(`/api/monitoring?${query}`, { signal: controller.signal, cache: "no-store" });
      if (response.status === 401) return location.assign("/");
      if (!response.ok) throw Error("Metrics unavailable");
      report = await response.json();
      reconnecting = false;
      if (!controller.signal.aborted) markup();
    } catch {
      if (!controller.signal.aborted) {
        reconnecting = true;
        if (report) markup();
        else updateHtml(node, '<p class="muted">Could not load monitoring data. Retrying…</p>');
      }
    } finally {
      inFlight = false;
    }
  }
  function sortChanged(event) {
    if (event.target.id !== "monitor-sort" || !report) return;
    sort = event.target.value;
    markup();
    $("monitor-sort")?.focus({ preventScroll: true });
  }
  function hover(event) {
    const plot = event.target.closest(".metric-plot");
    if (!plot || !report) return;
    const bounds = plot.getBoundingClientRect();
    if (!bounds.width) return;
    const span = report.to - report.from;
    const at = report.from + (event.clientX - bounds.left) / bounds.width * span;
    const index = nearest(report.points, at, report.step * .75);
    const markerIndex = plot.closest("[data-metric]").dataset.metric === "cpu" ?
      nearest(report.events, at, 7 * span / bounds.width) : -1;
    inspectChart(plot, report, index, scope, report.events[markerIndex]);
  }
  function unhover(event) {
    const plot = event.target.closest(".metric-plot");
    if (plot && report && !(event.relatedTarget instanceof Node && plot.contains(event.relatedTarget))) {
      inspectChart(plot, report, -1, scope);
    }
  }
  function key(event) {
    const plot = event.target;
    if (!report || !plot.matches(".metric-plot")) return;
    if (event.key === "Escape" && !plot.querySelector(".metric-tooltip").hidden) {
      event.preventDefault();
      event.stopPropagation();
      inspectChart(plot, report, -1, scope);
      return;
    }
    if (!["ArrowLeft", "ArrowRight"].includes(event.key)) return;
    event.preventDefault();
    const direction = event.key === "ArrowLeft" ? -1 : 1;
    const position = Number(plot.dataset.sample ?? (direction < 0 ? report.points.length : -1)) + direction;
    const index = Math.min(report.points.length - 1, Math.max(0, position));
    const markerIndex = plot.closest("[data-metric]").dataset.metric === "cpu" ?
      nearest(report.events, report.points[index].at, report.step / 2) : -1;
    inspectChart(plot, report, index, scope, report.events[markerIndex], true);
  }
  updateHtml(node, skeleton("Loading metrics", compact ? 1 : 2));
  node.addEventListener("change", sortChanged);
  node.addEventListener("pointermove", hover);
  node.addEventListener("pointerout", unhover);
  node.addEventListener("focusout", unhover);
  node.addEventListener("keydown", key);
  refresh();
  const events = live ? new EventSource("/api/monitoring/events") : null;
  events?.addEventListener("sample", ({ data }) => {
    if (Number(data) !== report?.collected_at) refresh();
  });
  const timer = setInterval(refresh, live ? 15_000 : 30_000);
  return () => {
    events?.close();
    controller.abort();
    clearInterval(timer);
    node.removeEventListener("change", sortChanged);
    node.removeEventListener("pointermove", hover);
    node.removeEventListener("pointerout", unhover);
    node.removeEventListener("focusout", unhover);
    node.removeEventListener("keydown", key);
  };
}
