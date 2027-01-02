// CPU, memory, disk and network readings, and their charts.
import { updateHtml } from "/api/dashboard/view.js";

export const ranges = ["1h", "24h", "7d", "30d"];
const number = new Intl.NumberFormat(undefined, { maximumFractionDigits: 1 });

export function bytes(value) {
  if (value == null) return "—";
  const unit = Math.min(4, Math.max(0, Math.floor(Math.log2(Math.max(value, 1)) / 10)));
  return `${number.format(value / 1024 ** unit)} ${["B", "KiB", "MiB", "GiB", "TiB"][unit]}`;
}
export const percent = (value) => value == null ? "—" : `${number.format(value)}%`;
const rate = (value) => value == null ? "—" : `${bytes(value)}/s`;

const measures = {
  cpu: { name: "CPU", format: percent, whole: 100, steps: [5, 10, 25, 50, 100] },
  memory: { name: "Memory", format: bytes, limit: "memory_limit" },
  disk: { name: "Disk", format: bytes, limit: "disk_limit" },
  network: { name: "Network", format: rate, fields: ["rx", "tx"] },
};

/// A round number just above `value`, in the unit it is shown in.
function ceiling(value, { format, steps }) {
  const fits = steps?.find((step) => step >= value);
  if (fits) return fits;
  const unit = format === percent ? 1 : 1024 ** Math.max(0, Math.floor(Math.log2(Math.max(value, 1)) / 10));
  const scale = 10 ** Math.floor(Math.log10(Math.max(value / unit, 1)));
  const step = scale * [1, 1.5, 2, 3, 4, 5, 7.5, 10].find((size) => size * scale * unit >= value);
  return unit * (step === 1000 && unit > 1 ? 1024 : step);
}

// Three missed samples.
export const fresh = (report) => report?.collected_at != null && report.to - report.collected_at < 100_000;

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

const clock = new Intl.DateTimeFormat(undefined, { hour: "numeric", minute: "2-digit" });
const day = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric" });
const dayClock = new Intl.DateTimeFormat(undefined, { month: "short", day: "numeric", hour: "numeric", minute: "2-digit" });
const DAY = 86_400_000;

const reading = (key, values) => {
  const { format, fields = [key], limit } = measures[key];
  return `<strong>${format(values[fields[0]])}</strong>${key === "network" ? ` <span class="in">in</span> <strong>${rate(values.tx)}</strong> <span class="out">out</span>`
    : values[limit] != null ? ` <span>/ ${format(values[limit])}</span>` : ""}`;
};

// The server is drawn against what it has. An app is drawn against its own peak, or it would be a flat line.
function chart(report, key, server) {
  const measure = measures[key];
  const { name, format, fields = [key], limit, whole } = measure;
  const { points, events, from, to, step } = report;
  const latest = fresh(report) && report.latest || {};
  const values = points.flatMap((point) => fields.map((field) => point[field]).filter((value) => value != null));
  const peak = Math.max(0, ...values);
  const top = (server && (whole || latest[limit])) || ceiling(peak, measure);
  const x = (at) => Math.max(0, Math.min(300, 300 * (at - from) / (to - from)));
  const y = (value) => 97 - 94 * Math.min(value / top, 1);
  const label = (at) => (to - from > DAY ? day : clock).format(at);
  const line = fields.map((field) => path(points, field, x, y, step));
  // Close each unbroken run of the first line down to the axis.
  const area = line[0].split(" M").filter(Boolean).map((run) => {
    const xs = [...run.matchAll(/([\d.]+),[\d.]+(?= L|$|l)/g)].map((match) => match[1]);
    return xs.length > 1 ? `M${run.replace("l.05,0", "")} L${xs.at(-1)},97 L${xs[0]},97Z` : "";
  }).join(" ");
  return `<figure class="box usage" data-measure="${key}">
    <figcaption><span class="label">${name}</span><span class="when" data-idle="${values.length ? `Peak ${format(peak)}` : ""}"></span>
      <span class="reading">${reading(key, latest)}</span></figcaption>
    ${values.length ? `<div class="plot"><svg viewBox="0 0 300 100" preserveAspectRatio="none" role="img"
        aria-label="${name}: now ${format(latest[fields[0]])}, peak ${format(peak)}">
      <path class="grid" d="M0 3H300 M0 50H300 M0 97H300" />
      <path class="area" d="${area}" />
      ${line.map((d, index) => `<path class="trace${index ? " second" : ""}" d="${d}" />`).join("")}
      ${events.map((event) => `<line class="marker${event.failed ? " failed" : ""}" x1="${x(event.at)}" x2="${x(event.at)}" y1="86" y2="97" />`).join("")}
      <line class="cursor" y1="3" y2="97" hidden />
    </svg><span class="top">${format(top)}</span><span class="mid">${format(top / 2)}</span></div>
    <div class="times"><span>${label(from)}</span><span>${label((from + to) / 2)}</span><span>${to - from > DAY ? "Today" : "Now"}</span></div>`
    : '<p class="muted">No data</p>'}
  </figure>`;
}

/// Point at a chart, or focus it and use the arrow keys, to read every chart at that moment.
function inspect(node, report) {
  const { points, events, from, to } = report;
  const span = to - from;
  let pointed = null;
  const draw = (values, text, x, note = "") => {
    for (const figure of node.querySelectorAll(".usage")) {
      figure.querySelector(".reading").innerHTML = reading(figure.dataset.measure, values);
      const when = figure.querySelector(".when");
      // Only the chart being read names the deploy.
      when.textContent = text == null ? when.dataset.idle : text + (figure.dataset.measure === (pointed || "cpu") ? note : "");
      const cursor = figure.querySelector(".cursor");
      cursor?.toggleAttribute("hidden", x == null);
      for (const end of ["x1", "x2"]) cursor?.setAttribute(end, x ?? 0);
    }
  };
  const show = (index) => {
    node.dataset.at = index;
    const point = points[index];
    // The deploy this moment belongs to, if one is close enough to point at.
    const near = events.filter((event) => Math.abs(event.at - point.at) < span / 80)
      .sort((a, b) => Math.abs(a.at - point.at) - Math.abs(b.at - point.at))[0];
    const time = (span > DAY ? dayClock : clock).format(point.at);
    draw(point, time, 300 * (point.at - from) / span, near ? `, ${near.failed ? "failed deploy" : "deploy"}: ${near.label}` : "");
  };
  const reset = () => {
    delete node.dataset.at;
    draw(fresh(report) && report.latest || {}, null, null);
  };
  const nearest = (at) => points.reduce((best, point, index) =>
    Math.abs(point.at - at) < Math.abs(points[best].at - at) ? index : best, 0);
  const point = (event) => {
    const plot = event.target.closest?.(".plot");
    const area = plot?.getBoundingClientRect();
    pointed = plot?.parentElement.dataset.measure;
    if (area && points.length) show(nearest(from + span * (event.clientX - area.left) / area.width));
    else reset();
  };
  node.onpointermove = point;
  node.onpointerdown = point;
  node.onpointerleave = reset;
  node.onfocusout = reset;
  node.onkeydown = (event) => {
    const move = { ArrowLeft: -1, ArrowRight: 1 }[event.key];
    pointed = null;
    if (event.key === "Escape") reset();
    if (!move || !points.length) return;
    event.preventDefault();
    const now = node.dataset.at == null ? points.length : +node.dataset.at;
    show(Math.max(0, Math.min(points.length - 1, now + move * (event.shiftKey ? 10 : 1))));
  };
  // New readings arrive while someone is pointing: stay where they are.
  if (node.dataset.at != null && points[node.dataset.at]) show(+node.dataset.at);
  else reset();
}

export function drawUsage(node, report, keys, problem) {
  const note = problem || (report.collected_at != null && !fresh(report) ? "Out of date"
    : report.docker_ok === false ? "Some data missing" : "");
  updateHtml(node, `${note ? `<p class="warn">${note}</p>` : ""}<div class="usages" id="${node.id}-charts" tabindex="0" role="group" aria-label="Usage charts. Arrow keys read values.">${
    keys.map((key) => chart(report, key, keys.includes("disk"))).join("")}</div>`);
  inspect(node, report);
}

export const usagePath = ({ app, range }) => `/api/monitoring?${new URLSearchParams({ range, ...(app && { app }) })}`;
