// Container and deploy output: reads each line, colours problems, filters, and follows the end.
import { $, escape } from "/api/dashboard/view.js";

const CAP = 4000;
const clock = new Intl.DateTimeFormat(undefined, { hour: "2-digit", minute: "2-digit", second: "2-digit", hourCycle: "h23" });
const full = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "long" });

const words = { trace: "", debug: "", info: "", log: "", notice: "", warn: "warn", warning: "warn", error: "bad", err: "bad", fatal: "bad", panic: "bad", critical: "bad" };
// Uppercase or marked levels only: "0 errors" and "error page served" are not errors.
const badLine = /\b(ERROR|FATAL|PANIC|CRITICAL|CRIT|Traceback)\b|\blevel=["']?(error|fatal|panic)|\[(error|fatal|crit|emerg|alert)\]|^\W*error:|\b[A-Z]\w*(Error|Exception):|\bError:|" 5\d\d /;
const warnLine = /\b(WARN|WARNING)\b|\blevel=["']?warn|\[warn(ing)?\]|^\W*warn(ing)?:/;

const levelOf = (text) => badLine.test(text) ? "bad" : warnLine.test(text) ? "warn" : "";

/// Structured lines become their message, then the other fields.
function structured(text) {
  if (!/^\s*\{.*\}\s*$/.test(text)) return null;
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    return null;
  }
  const { level, severity, msg, message, event, ...rest } = data;
  for (const key of ["time", "ts", "timestamp"]) delete rest[key];
  const title = [msg, message, event].find((value) => typeof value === "string" && value) || "";
  if (event !== undefined && event !== title) rest.event = event;
  const named = level ?? severity;
  const tone = typeof named === "number" ? (named >= 50 ? "bad" : named >= 40 ? "warn" : "") : words[String(named).toLowerCase()] ?? "";
  const status = Number(rest.status);
  return {
    message: title,
    fields: Object.entries(rest).filter(([, value]) => value !== null && value !== "")
      .map(([key, value]) => `${key}=${typeof value === "object" ? JSON.stringify(value) : value}`).join("  "),
    tone: tone || (status >= 500 && status < 600 ? "bad" : ""),
  };
}

function parse(raw, containers, only) {
  const match = raw.match(/^(?:(.+?)\s+\|\s?)?(\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(?:\.\d+)?Z)(?: (.*))?$/);
  const [, name, at, rest = ""] = match || [null, null, null, raw];
  // Drop terminal colours, and the app's own timestamp when Docker's is already shown.
  let text = rest.replace(/\x1b\[[\d;?]*[A-Za-z]/g, "");
  if (at) text = text.replace(/^\[?\d{4}[-/]\d\d[-/]\d\d[T ]\d\d:\d\d:\d\d(?:[.,]\d+)?(?: ?(?:Z|UTC|[+-]\d\d:?\d\d))?\]?\s*/, "");
  const source = containers.find((item) => item.name === name?.trim()) || only;
  return { raw, at, source, name: name?.trim(), ...(structured(text) || { message: text, fields: "", tone: levelOf(text) }) };
}

/// Text with every match of `query` marked.
function marked(text, query) {
  if (!query) return escape(text);
  const lower = text.toLowerCase();
  let html = "", from = 0;
  for (let at = lower.indexOf(query); at >= 0; at = lower.indexOf(query, from)) {
    html += `${escape(text.slice(from, at))}<mark>${escape(text.slice(at, at + query.length))}</mark>`;
    from = at + query.length;
  }
  return html + escape(text.slice(from));
}

function line(record, query, showSource) {
  const row = document.createElement("div");
  row.className = `log-entry ${record.tone}${record.at ? "" : " raw"}${showSource ? "" : " solo"}`;
  row.raw = record.raw;
  row.innerHTML = `${record.at ? `<time datetime="${record.at}" title="${escape(full.format(new Date(record.at)))}">${clock.format(new Date(record.at))}</time>` : ""}${
    record.at && showSource ? `<b class="source-${(record.source?.index ?? 0) % 5}">${escape(record.source?.service || record.name)}</b>` : ""}<span>${
    marked(record.message, query) || (record.fields ? "" : " ")}${record.fields ? ` <i>${marked(record.fields, query)}</i>` : ""}</span>`;
  return row;
}

/// Follow `url` in the output panel. `containers` name the sources; `only` is set when one is chosen.
export function followOutput(url, refresh, { app, containers = [], only, unavailable, waiting = "No output" } = {}) {
  const log = $("log");
  const search = $("log-search");
  const errors = $("log-errors");
  const copy = $("log-copy");
  const jump = $("log-jump");
  const status = $("stream-status");
  const records = [];
  const known = new Set();
  const showSource = !only && containers.length > 1;
  let cursor = 0, frame = 0, unseen = 0;
  let connected = false, reconnecting = false, closed = false, following = true;
  let ended = "", copied = "";
  let sortUntil = 0, unordered = false, top = 0;
  log.style.setProperty("--source", `${Math.min(16, Math.max(0, ...containers.map((item) => item.service.length)))}ch`);

  // Filters survive changing container, not changing app.
  if (log.dataset.app !== app) {
    search.value = "";
    errors.setAttribute("aria-pressed", "false");
    log.dataset.app = app;
  }
  const query = () => search.value.trim().toLowerCase();
  const onlyErrors = () => errors.getAttribute("aria-pressed") === "true";
  const matches = (record, text) => (!onlyErrors() || record.tone === "bad") &&
    (!text || record.raw.toLowerCase().includes(text) || `${record.message} ${record.fields}`.toLowerCase().includes(text));

  // Says something only when lines are missing or late; a healthy stream needs no caption.
  function showStatus() {
    const text = copied || ended || (reconnecting ? "Reconnecting…" : !connected ? "Connecting…" : !records.length ? waiting
      : log.hidden ? "No matches" : "");
    if (status.textContent !== text) status.textContent = text;
    status.hidden = !text;
    copy.disabled = log.hidden;
    const count = records.reduce((sum, record) => sum + (record.tone === "bad"), 0);
    errors.hidden = !count && !onlyErrors();
    errors.textContent = `${count} error${count === 1 ? "" : "s"}`;
    jump.hidden = following || log.hidden;
    jump.textContent = unseen ? `↓ ${unseen} new` : "↓ Latest";
  }

  const toEnd = () => {
    following = true;
    unseen = 0;
    log.scrollTop = log.scrollHeight;
    top = log.scrollTop;
  };

  function draw(reset = false) {
    if (reset) {
      log.replaceChildren();
      cursor = 0;
    }
    const text = query();
    const chunk = document.createDocumentFragment();
    for (; cursor < records.length; cursor += 1) {
      const record = records[cursor];
      record.node = matches(record, text) ? line(record, text, showSource) : null;
      if (record.node) chunk.append(record.node);
    }
    if (!following && !reset) unseen += chunk.childElementCount;
    log.append(chunk);
    log.hidden = !log.childElementCount;
    if (reset) following = true;
    if (following) unseen = 0;
    showStatus();
    if (following) toEnd();
  }

  log.hidden = true;
  log.replaceChildren();
  showStatus();
  if (!url) {
    status.textContent = unavailable;
    return undefined;
  }

  const stream = new EventSource(url);
  stream.onopen = () => {
    connected = true;
    reconnecting = false;
    sortUntil = performance.now() + 2000;
    showStatus();
  };
  stream.onerror = () => {
    connected = false;
    reconnecting = stream.readyState !== EventSource.CLOSED;
    if (!reconnecting) ended = "Logs unavailable";
    showStatus();
    refresh();
  };
  const end = (message) => {
    ended = message;
    stream.close();
    showStatus();
  };
  stream.addEventListener("end", () => end(records.length ? "" : "No output"));
  stream.addEventListener("log-error", (event) => end(event.data));
  stream.onmessage = ({ data }) => {
    if (known.has(data)) return;
    // Decided when a line arrives. A page in a background tab may not draw it until much later.
    unordered ||= showSource && performance.now() < sortUntil;
    const record = parse(data, containers, only);
    // Docker repeats its last lines after a reconnect; lines without a time may repeat for real.
    if (record.at) known.add(data);
    records.push(record);
    frame ||= requestAnimationFrame(() => {
      frame = 0;
      const removed = records.splice(0, Math.max(records.length - CAP, 0));
      const before = log.scrollHeight;
      for (const old of removed) {
        known.delete(old.raw);
        old.node?.remove();
      }
      cursor = Math.max(0, cursor - removed.length);
      if (!following) log.scrollTop -= before - log.scrollHeight;
      // Docker sends each container's history as a block. Put those in order; after that, lines arrive in order.
      const late = unordered && records.some((item, index) => index && item.at < records[index - 1].at);
      unordered = false;
      if (late) records.sort((a, b) => a.at < b.at ? -1 : a.at > b.at ? 1 : 0);
      draw(late);
    });
  };
  stream.addEventListener("clear", () => {
    records.length = 0;
    known.clear();
    draw(true);
  });

  // Scrolling up to read stops following; returning to the end resumes it.
  log.onscroll = () => {
    const atEnd = log.scrollTop + log.clientHeight >= log.scrollHeight - 8;
    const up = log.scrollTop < top;
    top = log.scrollTop;
    if (atEnd === following || (!atEnd && !up)) return;
    following = atEnd;
    if (atEnd) unseen = 0;
    showStatus();
  };
  jump.onclick = () => {
    toEnd();
    showStatus();
    log.focus({ preventScroll: true });
  };
  search.oninput = () => draw(true);
  errors.onclick = () => {
    errors.setAttribute("aria-pressed", String(!onlyErrors()));
    draw(true);
  };
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText([...log.children].map((row) => row.raw).join("\n"));
      copied = "Copied";
    } catch {
      copied = "Could not copy";
    }
    if (closed) return;
    showStatus();
    setTimeout(() => {
      copied = "";
      if (!closed) showStatus();
    }, 1500);
  };
  return () => {
    closed = true;
    stream.close();
    cancelAnimationFrame(frame);
    jump.hidden = true;
    for (const [node, event] of [[log, "onscroll"], [jump, "onclick"], [search, "oninput"], [errors, "onclick"], [copy, "onclick"]]) node[event] = null;
  };
}
