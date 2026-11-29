const minute = 60_000;
const hour = 60 * minute;
const day = 24 * hour;
const infraCommit = "be0d247eab8f026af27fc5f35ecd185981c0a93c";
const nextCommit = "f32b6a1f916f0a278cb86bd00f371f4dfcc9facc";

const samples = [
  {
    name: "studio-api", repository: "example/studio-api", commit: "43fc731af324d07d5da57187d2eacd62bbb04f22",
    routes: { "api.studio.example": { status: "protected", public_paths: ["/health", "/webhooks", "/webhooks/*"] } },
    managed: ["api.studio.example"], services: { web: "ghcr.io/example/studio-api:1.8.2", db: "postgres:17-alpine", cache: "redis:7-alpine" },
    backup: true, job: "Refresh search index", deployedHours: 3,
  },
  {
    name: "portfolio", repository: "example/portfolio", commit: "113db8e0f98c481facf8202dce82bca6ccc11ad9",
    routes: { "studio.example": { status: "no_application", public_paths: [] } },
    services: { web: "ghcr.io/example/portfolio:2.3.1" }, deployedHours: 18,
  },
  {
    name: "metrics", image: "grafana/grafana:12.2.1",
    routes: { "metrics.studio.example": { status: "protected", public_paths: [] } },
    managed: ["metrics.studio.example"], services: { web: "grafana/grafana:12.2.1" },
    backup: true, deployedHours: 48,
  },
  {
    name: "queue-worker", repository: "example/queue-worker", commit: "b2a2d55c7aac3c85d8e9c20ba281532e4462e78d",
    routes: {}, services: { worker: "ghcr.io/example/queue-worker:1.4.0" },
    job: "Purge expired jobs", deployedHours: 9,
  },
  {
    name: "notes", image: "ghcr.io/example/notes:0.9.0",
    routes: { "notes.studio.example": { status: "path_scoped", public_paths: [] } },
    services: { web: "ghcr.io/example/notes:0.9.0" }, deployedHours: 32,
    failure: "The new web container did not pass its health check. The previous release is still running.",
  },
];

function appState(sample, now) {
  const deployed = now - sample.deployedHours * hour;
  const containers = Object.entries(sample.services).map(([service, image], index) => ({
    id: `${sample.name}-${service}`, name: `${sample.name}-${service}-1`, service, image,
    state: "running", health: index === 0 || service === "db" ? "healthy" : null,
    status: `Up ${sample.deployedHours} hours${index === 0 ? " (healthy)" : ""}`,
  }));
  return {
    name: sample.name, source: sample.repository ? sample.repository + "#main" : null,
    urls: Object.keys(sample.routes), route_access: sample.routes, managed_access: sample.managed || [],
    rev: sample.commit?.slice(0, 7) || infraCommit.slice(0, 7), commit: sample.commit || null,
    infra_commit: infraCommit, image: sample.image || null, containers, deployed_at: deployed,
    failed: sample.failure ? nextCommit : null, error: sample.failure || null, busy: null,
    backup: sample.backup ? { schedule: "0 3 * * *", next: now + 7 * hour, last: { at: now - 17 * hour, ok: true } } : null,
    history_head: "current", rollback_hold: false,
  };
}

function status(now) {
  return {
    demo: true, version: "0.6.0", latest: null,
    domain: "automata-demo.wastu.workers.dev", auth: { mode: "demo", access: "off", password: false },
    infra: {
      repo: "example/studio-infra", commit: infraCommit, requested: 0, completed: 0, syncing: false,
      result: true, synced_at: now - 2 * minute, applied: { commit: infraCommit, at: now - 3 * hour },
      access_management: { checked_at: now - 2 * minute, problem: null },
    },
    settings: {
      automatic_updates: true, timezone: "UTC", image_check_schedule: "0 * * * *",
      cleanup_schedule: "0 4 * * 0", tunnel_name: "studio-edge", cloudflare_api_configured: false,
      backup: { bucket: "studio-backups", prefix: "", schedule: "0 3 * * *" },
    },
    apps: samples.map(sample => appState(sample, now)), invalid: [],
  };
}

function deployments(sample, now) {
  const app = appState(sample, now);
  const current = {
    id: "current", kind: "deploy", active: true, rev: app.rev, at: app.deployed_at,
    commit: app.commit, infra_commit: infraCommit, images: sample.services, has_logs: true,
  };
  const previous = {
    ...current, id: "previous", active: false, rev: "8fd652a", at: current.at - 3 * day, can_rollback: true,
  };
  return sample.failure ? [
    { ...current, id: "failed", active: false, rev: nextCommit.slice(0, 7), at: now - 28 * minute, error: sample.failure },
    current, previous,
  ] : [current, previous];
}

function snapshots(sample, now) {
  if (!sample.backup) return [];
  return [["daily", 17 * hour, 88_034_000], ["daily", 41 * hour, 86_662_000], ["weekly", 6 * day, 81_403_000]]
    .map(([tier, age, size]) => {
      const time = new Date(now - age).toISOString();
      return { id: `${tier}/${time.slice(0, 10)}`, time, size };
    });
}

function jobs(sample, now) {
  const service = Object.keys(sample.services)[0];
  if (!sample.job) return { jobs: [], runs: [], services: [service], timezone: "UTC" };
  return {
    jobs: [{ id: 1, name: sample.job, service, schedule: "15 * * * *", next_at: now + 19 * minute }],
    runs: [
      { id: 2, name: sample.job, status: "succeeded", finished_at: now - 41 * minute },
      { id: 1, name: sample.job, status: "failed", finished_at: now - 101 * minute,
        message: "The upstream request timed out. The next scheduled run succeeded." },
    ],
    services: [service], timezone: "UTC",
  };
}

function activity(sample, now) {
  const entries = deployments(sample, now).map(entry => ({
    kind: "deployment", label: `Deploy ${entry.rev}`, at: entry.at,
    status: entry.error ? "failed" : "succeeded", detail: entry.error,
  }));
  if (sample.backup) entries.push({ kind: "backup", label: "Backup", at: now - 17 * hour, status: "succeeded" });
  if (sample.managed) entries.push({
    kind: "access_apply", label: "Applied Access policy", at: now - 2 * day, status: "succeeded", detail: sample.managed[0],
  });
  for (const run of jobs(sample, now).runs) {
    entries.push({ kind: "job", at: run.finished_at, label: run.name, status: run.status, detail: run.message });
  }
  return entries.sort((a, b) => b.at - a.at);
}

const preview = {
  id: "demo-preview", commit: nextCommit, review_required: true, access_has_work: true, access_blocked: false,
  changes: [{ operation: "deploy", subject: "studio-api", detail: "f32b6a1" }],
  access: [{
    hostname: "api.studio.example", protect: ["/"], public_paths: ["/health", "/webhooks", "/webhooks/*", "/status"],
    allowed_count: 2, status: "Update policy", detail: "The sample change adds a public status endpoint.",
  }],
};

const text = (body, status = 200) => new Response(body, {
  status, headers: { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff" },
});
const json = value => Response.json(value, { headers: { "Cache-Control": "no-store" } });
const stream = lines => new Response(lines.map(line => `data: ${line}\n\n`).join("") + "event: end\ndata: 1\n\n", {
  headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-store" },
});

function containerOutput(sample, selected, now) {
  return Object.keys(sample.services)
    .filter(service => !selected || selected === `${sample.name}-${service}`)
    .flatMap((service, index) => {
      const action = service === "db" ? ["database system is ready to accept connections", "checkpoint complete"] :
        service === "cache" ? ["Ready to accept connections", "Connected clients: 2"] :
        service === "worker" ? ["Connected to queue", "Processed job #1042 in 18ms"] :
        ["Listening on port 3000", "GET /health 200 4ms", "GET /v1/projects 200 23ms"];
      const name = `${sample.name}-${service}-1`;
      return action.map((message, step) => `${name}  | ${new Date(now - (8 - index + 0.1 - step / 2) * minute).toISOString()} ${message}`);
    });
}

export default {
  fetch(request) {
    if (request.method !== "GET" && request.method !== "HEAD") {
      return new Response("The Automata demo is read-only.", { status: 405, headers: { Allow: "GET, HEAD" } });
    }
    const url = new URL(request.url);
    const now = Date.now();
    if (url.pathname === "/api/state") return json(status(now));
    if (url.pathname === "/api/sync/preview") return json(preview);
    if (url.pathname === "/api/events") return new Response(null, { status: 204 });
    const route = /^\/api\/apps\/([a-z0-9-]+)\/(.+)$/.exec(url.pathname);
    const sample = route && samples.find(item => item.name === route[1]);
    if (!sample) return text("Not found", 404);

    switch (route[2]) {
      case "logs": return stream(containerOutput(sample, url.searchParams.get("container"), now));
      case "task": return stream(sample.failure ? ["Starting deployment…", sample.failure] :
        ["Image pulled successfully.", "Container health checks passed.", "Deployment complete."]);
      case "jobs": return json(jobs(sample, now));
      case "activity": return json(activity(sample, now));
      case "snapshots": return json(snapshots(sample, now));
      case "deployments": return json(deployments(sample, now));
      case "deployments/current/logs":
      case "deployments/previous/logs": return text("Pulling image…\nStarting containers…\nHealth checks passed.\n");
      case "deployments/failed/logs": return sample.failure ? text(sample.failure + "\n") : text("Not found", 404);
      case "job-runs/2/logs": return sample.job ? text(`${sample.job}\nCompleted successfully.\n`) : text("Not found", 404);
      case "job-runs/1/logs": return sample.job ? text(`${sample.job}\nThe upstream request timed out.\n`) : text("Not found", 404);
      default: return text("Not found", 404);
    }
  },
};
