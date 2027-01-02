import cargo from "../Cargo.toml";

const version = cargo.match(/^version = "(.+)"$/m)[1];

const minute = 60_000;
const sampleEvery = 30_000;
let scenarioAt;
const hour = 60 * minute;
const day = 24 * hour;
const infraCommit = "be0d247eab8f026af27fc5f35ecd185981c0a93c";
const nextCommit = "f32b6a1f916f0a278cb86bd00f371f4dfcc9facc";

const samples = [
  {
    name: "studio-api", subject: "Index project updates in the background", repository: "example/studio-api", commit: "43fc731af324d07d5da57187d2eacd62bbb04f22",
    routes: { "api.studio.example": { status: "protected", public_paths: ["/health", "/webhooks", "/webhooks/*"] } },
    managed: ["api.studio.example"], services: { web: "ghcr.io/example/studio-api:1.8.2", db: "postgres:17-alpine", cache: "redis:7-alpine" },
    backup: true, job: "Refresh search index", deployedHours: 3,
  },
  {
    name: "portfolio", subject: "Publish the winter case studies", repository: "example/portfolio", commit: "113db8e0f98c481facf8202dce82bca6ccc11ad9",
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
    name: "queue-worker", subject: "Retry jobs with exponential backoff", repository: "example/queue-worker", commit: "b2a2d55c7aac3c85d8e9c20ba281532e4462e78d",
    routes: {}, services: { worker: "ghcr.io/example/queue-worker:1.4.0" },
    job: "Purge expired jobs", deployedHours: 9, deploying: true,
  },
  {
    name: "notes", image: "ghcr.io/example/notes:0.9.0",
    routes: { "notes.studio.example": { status: "path_scoped", public_paths: [] } },
    services: { web: "ghcr.io/example/notes:0.9.0" }, deployedHours: 32,
    unsaved: true, failure: "The new web container did not pass its health check.",
  },
];

const digest = (image) => `sha256:${[...image].reduce((sum, char) => (sum * 33 + char.charCodeAt(0)) >>> 0, 7).toString(16).padStart(8, "0").repeat(8)}`;
// Images built from a repository say so in their labels.
const byService = (sample, value) => Object.fromEntries(Object.entries(sample.services).map(([service, image]) => [service, value(image)]));
const imageInfo = (sample) => byService(sample, (image) => image.startsWith("ghcr.io/") && sample.commit
  ? { version: null, revision: sample.commit, git: sourceGit(sample) } : { version: null, revision: null, git: null });

const infraGit = (sha = infraCommit, subject = "Refresh service images and backup schedules") =>
  ({ repo: "example/studio-infra", branch: "main", sha, subject });

const sourceGit = (sample, sha = sample.commit, subject = sample.subject) =>
  sample.repository ? { repo: sample.repository, branch: "main", sha, subject } : null;

function appState(sample, now) {
  const deployed = now - sample.deployedHours * hour;
  const containers = Object.entries(sample.services).map(([service, image], index) => ({
    id: `${sample.name}-${service}`, name: `${sample.name}-${service}-1`, service, image,
    state: "running", health: index === 0 || service === "db" ? "healthy" : null,
    status: `Up ${sample.deployedHours} hours${index === 0 ? " (healthy)" : ""}`,
  }));
  return {
    name: sample.name,
    urls: Object.keys(sample.routes), route_access: sample.routes,
    revision: sample.commit?.slice(0, 7) || infraCommit.slice(0, 7), image: sample.image || null, containers, deployed_at: deployed,
    can_retry: !!sample.failure, config: `apps/${sample.name}/automata.yml`,
    failed: sample.failure ? nextCommit : null, busy: sample.deploying ? "deploy" : null,
    deployment_phase: sample.deploying ? "running" : null,
    deployment_activity_at: sample.deploying ? now - 2 * minute : sample.failure ? now - 28 * minute : deployed,
    backup: sample.backup ? { schedule: "0 3 * * *", next: now + 7 * hour, last: { at: now - 17 * hour, ok: true, message: null } } : null,
    no_backup: !!sample.unsaved, jobs: sample.job ? 1 : 0,
    running_deploy: {
      id: "current", kind: sample.image ? "image_update" : "deploy",
      git: sourceGit(sample), infra_git: infraGit(), image_names: sample.services, has_logs: true,
      images: byService(sample, digest), image_info: imageInfo(sample), updated_services: sample.image ? ["web"] : [],
    },
    failed_deploy: sample.failure ? {
      id: "failed", kind: "deploy", at: now - 28 * minute, error: sample.failure, git: null,
      infra_git: infraGit(nextCommit, "Upgrade Notes to 0.10.0"), image_names: sample.services, image_info: imageInfo(sample), updated_services: [],
    } : null,
    history_head: sample.failure ? "failed" : "current", rollback_hold: false,
  };
}

function status(now) {
  return {
    demo: true, version, latest: null, release_repo: "bgwastu/automata",
    auth: { mode: "demo", access: "off", password: false },
    infra: {
      repo: "example/studio-infra", desired_commit: infraCommit, applied_commit: infraCommit, requested: 0, completed: 0, syncing: false,
      access_blocked: false, result: true, synced_at: now - 2 * minute,
    },
    settings: {
      automatic_updates: true, tunnel_name: "studio-edge",
      backup: { bucket: "studio-backups", prefix: "", schedule: "0 3 * * *" },
    },
    apps: samples.map(sample => appState(sample, now)), invalid: [],
    issues: samples.filter(sample => sample.failure).map(sample => ({
      key: `app:${sample.name}:error`, app: sample.name, title: `${sample.name}: deploy failed`, detail: sample.failure,
    })),
    commit_catalog: 0, runtime_error: null, busy: null,
  };
}

function deployments(sample, now) {
  const app = appState(sample, now);
  const current = {
    id: "current", kind: app.running_deploy.kind, active: true, rev: app.revision, at: app.deployed_at,
    commit: sample.commit || null, git: sourceGit(sample), infra_commit: infraCommit, infra_git: infraGit(),
    images: byService(sample, digest), image_names: sample.services, image_info: imageInfo(sample), has_logs: true, image_refs: {},
    updated_services: app.running_deploy.updated_services,
  };
  const previous = {
    ...current, id: "previous", kind: "deploy", active: false, rev: "8fd652a", at: current.at - 3 * day, can_rollback: true,
    git: sourceGit(sample, "8fd652abec0d247eab8f026af27fc5f35ecd185981", "Refresh service configuration"),
    infra_git: infraGit(infraCommit, "Add production route"),
  };
  return sample.failure ? [
    { ...current, id: "failed", kind: "deploy", active: false, rev: nextCommit.slice(0, 7), at: now - 28 * minute, error: sample.failure,
      infra_commit: nextCommit, infra_git: infraGit(nextCommit, "Upgrade Notes to 0.10.0") },
    current, previous,
  ] : [current, previous];
}

function snapshots(sample, now) {
  if (!sample.backup) return [];
  return [["daily", 17 * hour, 88_034_000], ["daily", 41 * hour, 86_662_000], ["weekly", 6 * day, 81_403_000]]
    .map(([tier, age, size]) => {
      const time = new Date(now - age).toISOString();
      return { id: `${tier}/${time.replace(/\.\d+|[-:]/g, "")}`, time, size };
    });
}

const run = (id, name, status, finished_at, message) => ({
  id, job_id: 1, name, status, message, queued_at: finished_at - 2000, started_at: finished_at - 1000, finished_at,
  scheduled_at: finished_at - 2000,
});

function jobs(sample, now) {
  const service = Object.keys(sample.services)[0];
  if (!sample.job) return { jobs: [], runs: [], timezone: "UTC" };
  return {
    jobs: [{
      id: 1, name: sample.job, service, schedule: "15 * * * *", next_at: now + 19 * minute,
      command: ["node", "scripts/refresh.js"], timeout_seconds: 300, paused: false,
    }],
    runs: [
      run(2, sample.job, "succeeded", now - 41 * minute, null),
      run(1, sample.job, "failed", now - 101 * minute, "The upstream request timed out. The next scheduled run succeeded."),
    ],
    timezone: "UTC",
  };
}

function activity(sample, now) {
  const entries = deployments(sample, now).map(entry => ({
    kind: "deployment", label: entry.git?.subject || entry.infra_git.subject, at: entry.at,
    status: entry.error ? "failed" : "succeeded", detail: entry.error, target: "deployments",
  }));
  if (sample.backup) entries.push({ kind: "backup", label: "Backup", at: now - 17 * hour, status: "succeeded", detail: null, target: "backups" });
  if (sample.managed) entries.push({
    kind: "access_apply", label: "Applied Access policy", at: now - 2 * day, status: "succeeded", detail: sample.managed[0],
    target: "overview",
  });
  for (const run of jobs(sample, now).runs) {
    entries.push({ kind: "job", at: run.finished_at, label: run.name, status: run.status, detail: run.message, target: "jobs" });
  }
  return entries.sort((a, b) => b.at - a.at);
}

const horizons = { "1h": [hour, sampleEvery], "24h": [day, 5 * minute], "7d": [7 * day, hour], "30d": [30 * day, 4 * hour] };
const mib = 1024 ** 2;
const gib = 1024 ** 3;

function readings(sample, at) {
  const age = scenarioAt - at;
  const shape = (1 + Math.sin(age / (7.2 * minute)) * Math.cos(age / (42 * minute))) / 2;
  const noise = (1 + Math.sin(at / 130_000)) * 0.5;
  const isStudio = sample?.name === "studio-api";
  const spikes = age > 3 * minute && age < 15 * minute ? Math.sin(Math.PI * (age - 3 * minute) / (12 * minute)) : 0;
  return {
    cpu: sample ? (isStudio ? 9 : 4) * shape + noise + (isStudio ? 60 * spikes : 0) : 28 + shape * 22 + noise * 10 + spikes * 24,
    memory: sample ? ((isStudio ? 725 : 180) + shape * 58 + spikes * 220) * mib : (5.4 + shape * 1.2 + spikes * 2) * gib,
    memory_limit: sample ? null : 16 * gib,
    disk: sample ? null : (71.4 - Math.min(age / day, 29) * 0.16 + shape * 0.35) * gib,
    disk_limit: sample ? null : 96 * gib,
    rx: (sample ? (isStudio ? 45 : 6) + shape * 43 + spikes * 250 : 330 + shape * 430 + spikes * 1450) * 1024,
    tx: (sample ? (isStudio ? 28 : 3) + noise * 37 + spikes * 130 : 215 + noise * 260 + spikes * 520) * 1024,
  };
}

function monitoring(params, now) {
  const horizon = horizons[params.get("range") || "1h"];
  const app = params.get("app");
  const sample = app ? samples.find(item => item.name === app) : undefined;
  if (!horizon) return text("Invalid monitoring range", 400);
  if (app && !sample) return text("App not found", 404);
  const [span, step] = horizon;
  const points = Array.from({ length: Math.floor(span / step) + 1 }, (_, index) => {
    const at = now - index * step;
    return { at, ...readings(sample, at) };
  }).reverse();
  const rows = app ? [] : samples.map(item => ({ app: item.name, ...readings(item, now) }));
  const events = (sample ? [sample] : samples).flatMap(item => deployments(item, scenarioAt).map(entry => ({
    at: entry.at, app: item.name, kind: entry.kind, label: entry.git?.subject || entry.infra_git.subject,
    failed: !!entry.error,
  })));
  return json({
    from: now - span, to: now, step, collected_at: now, docker_ok: true, points, rows,
    latest: readings(sample, now),
    events: events.filter(event => event.at >= now - span).sort((a, b) => b.at - a.at),
  });
}

const text = (body, status = 200) => new Response(body, {
  status, headers: { "Content-Type": "text/plain; charset=utf-8", "Cache-Control": "no-store", "X-Content-Type-Options": "nosniff" },
});
const json = value => Response.json(value, { headers: { "Cache-Control": "no-store" } });
const stream = lines => new Response(lines.map(line => `data: ${line}\n\n`).join("") + "event: end\ndata: 1\n\n", {
  headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-store" },
});

function liveDeployment() {
  const lines = [
    "Starting queue-worker deployment",
    "Pulling ghcr.io/example/queue-worker:1.5.0",
    "Image pulled successfully",
    "Starting worker container",
    "Waiting for the worker health check",
  ];
  const encoder = new TextEncoder();
  let next = 0;
  let timer;
  const body = new ReadableStream({
    start(controller) {
      const send = () => {
        if (next < lines.length) {
          controller.enqueue(encoder.encode(`data: ${lines[next++]}\n\n`));
          timer = setTimeout(send, 230);
        } else {
          controller.enqueue(encoder.encode("event: end\ndata: 1\n\n"));
          controller.close();
        }
      };
      send();
    },
    cancel() { clearTimeout(timer); },
  });
  return new Response(body, { headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-store" } });
}

function containerOutput(sample, selected, now) {
  return Object.keys(sample.services)
    .filter(service => !selected || selected === `${sample.name}-${service}`)
    .flatMap((service, index) => {
      const action = service === "db" ? ["database system is ready to accept connections", "checkpoint complete"] :
        service === "cache" ? ["Ready to accept connections", "Connected clients: 2"] :
        service === "worker" ? ["Connected to queue", "Processed job #1042 in 18ms"] :
        [
          '{"level":"info","msg":"Listening","port":3000}', '{"level":"info","msg":"request","method":"GET","path":"/v1/projects","status":200,"ms":23}',
          "WARN Search index is 4 minutes behind", '{"level":"error","msg":"request failed","method":"POST","path":"/v1/exports","status":502,"ms":5012}',
          '{"level":"info","msg":"request","method":"GET","path":"/v1/projects/42","status":200,"ms":11}'];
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
    const sampledAt = Math.floor(Date.now() / sampleEvery) * sampleEvery;
    scenarioAt ??= sampledAt;
    const now = scenarioAt;
    if (url.pathname === "/api/monitoring") return monitoring(url.searchParams, sampledAt);
    if (url.pathname === "/api/state") return json(status(now));
    if (url.pathname === "/api/activity") {
      const all = samples.flatMap(sample => activity(sample, now).map(entry => ({ app: sample.name, ...entry })));
      return json(all.sort((a, b) => b.at - a.at).slice(0, 10));
    }
    if (url.pathname === "/api/events") return new Response(null, { status: 204 });
    const route = /^\/api\/apps\/([a-z0-9-]+)\/(.+)$/.exec(url.pathname);
    const sample = route && samples.find(item => item.name === route[1]);
    if (!sample) return text("Not found", 404);

    switch (route[2]) {
      case "logs": return stream(containerOutput(sample, url.searchParams.get("container"), now));
      case "task": return sample.deploying ? liveDeployment() : stream(sample.failure ? ["Starting deployment…", sample.failure] :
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
