//! Bounded host and Compose metrics. Collection is independent of dashboard traffic.
mod collect;
mod store;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::ctx::{Ctx, now_ms};

const LIVE_INTERVAL: i64 = 5_000;
const LIVE_WINDOW: i64 = 300_000;
const INTERVAL: i64 = 30_000;
const FIVE_MINUTES: i64 = 300_000;
const DAY: i64 = 86_400_000;
const FILE: &str = "monitoring.sqlite";

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub enum Range {
    #[default]
    #[serde(rename = "live")]
    Live,
    #[serde(rename = "1h")]
    Hour,
    #[serde(rename = "6h")]
    SixHours,
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl Range {
    fn duration(self) -> i64 {
        match self {
            Self::Live => LIVE_WINDOW,
            Self::Hour => DAY / 24,
            Self::SixHours => DAY / 4,
            Self::Day => DAY,
            Self::Week => 7 * DAY,
            Self::Month => 30 * DAY,
        }
    }

    fn step(self) -> i64 {
        match self {
            Self::Live => LIVE_INTERVAL,
            Self::Hour => INTERVAL,
            Self::SixHours => 120_000,
            Self::Day => FIVE_MINUTES,
            Self::Week => 3_600_000,
            Self::Month => 4 * 3_600_000,
        }
    }

    fn resolution(self) -> i64 {
        match self {
            Self::Live => LIVE_INTERVAL,
            Self::Hour | Self::SixHours | Self::Day => INTERVAL,
            Self::Week | Self::Month => FIVE_MINUTES,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Target {
    pub app: String,
    pub service: String,
    pub container: String,
}

impl Target {
    pub fn app(app: &str) -> Self {
        Self { app: app.into(), ..Self::default() }
    }

    pub fn service(app: &str, service: &str) -> Self {
        Self { service: service.into(), ..Self::app(app) }
    }

    pub fn container(app: &str, service: &str, container: &str) -> Self {
        Self { container: container.into(), ..Self::service(app, service) }
    }
}

#[derive(Debug, Default, Serialize)]
pub struct Reading {
    cpu: Option<f64>,
    memory: Option<f64>,
    memory_limit: Option<f64>,
    disk: Option<f64>,
    disk_limit: Option<f64>,
    rx: Option<f64>,
    tx: Option<f64>,
}

impl Reading {
    fn add(&mut self, sample: &Self) {
        fn sum(total: &mut Option<f64>, value: Option<f64>) {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0.0) + value);
            }
        }
        // CPU is a share of the host. Memory limits can overlap, so only working bytes add up.
        sum(&mut self.cpu, sample.cpu);
        sum(&mut self.memory, sample.memory);
        sum(&mut self.rx, sample.rx);
        sum(&mut self.tx, sample.tx);
    }
}

#[derive(Serialize)]
pub struct Point {
    at: i64,
    #[serde(flatten)]
    reading: Reading,
}

#[derive(Serialize)]
pub struct Row {
    #[serde(flatten)]
    target: Target,
    #[serde(flatten)]
    reading: Reading,
}

#[derive(Serialize)]
pub struct Event {
    at: i64,
    app: String,
    service: Option<String>,
    container: Option<String>,
    kind: &'static str,
    label: String,
    failed: bool,
}

impl Event {
    fn restart(at: i64, app: &str, service: &str, id: &str, name: &str) -> Self {
        Self {
            at,
            app: app.into(),
            service: Some(service.into()),
            container: Some(id.into()),
            kind: "restart",
            label: format!("{name} restarted"),
            failed: false,
        }
    }
}

#[derive(Serialize)]
pub struct Report {
    from: i64,
    to: i64,
    step: i64,
    collected_at: Option<i64>,
    docker_ok: Option<bool>,
    latest: Option<Reading>,
    points: Vec<Point>,
    rows: Vec<Row>,
    events: Vec<Event>,
}

impl Report {
    fn new(range: Range, to: i64) -> Self {
        Self {
            from: to - range.duration(),
            to,
            step: range.step(),
            collected_at: None,
            docker_ok: None,
            latest: None,
            points: Vec::new(),
            rows: Vec::new(),
            events: Vec::new(),
        }
    }
}

pub async fn run(ctx: Arc<Ctx>) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let client = match collect::client() {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!("monitoring: {error:#}");
            return;
        }
    };
    let path = ctx.data().join(FILE);
    let mut collector = collect::Collector::default();
    let mut interval = tokio::time::interval(Duration::from_millis(LIVE_INTERVAL as u64));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rollup = None;
    let mut warned = false;
    loop {
        interval.tick().await;
        let at = now_ms();
        let (rows, events, docker_ok) = collector.collect(&client, at).await;
        let path = path.clone();
        let boundary = at / FIVE_MINUTES * FIVE_MINUTES;
        let rollup =
            last_rollup.filter(|&last| last < boundary).or_else(|| last_rollup.is_none().then_some(at - 2 * DAY));
        match tokio::task::spawn_blocking(move || store::write(&path, at, rows, events, docker_ok, rollup)).await {
            Ok(Ok(())) => {
                if rollup.is_some() {
                    last_rollup = Some(boundary);
                }
                ctx.metric_samples.send_replace(at);
                warned = false;
            }
            error if !warned => {
                tracing::warn!("saving metrics: {error:?}");
                warned = true;
            }
            _ => {}
        }
    }
}

pub async fn report(ctx: &Ctx, range: Range, target: Target) -> Result<Report> {
    let path = ctx.data().join(FILE);
    let mut report = tokio::task::spawn_blocking({
        let target = target.clone();
        move || read(&path, range, &target)
    })
    .await??;
    // Deployment markers come from the same history shown on each app page.
    let config = ctx.config();
    ctx.state(|state| {
        let configured = config.iter().flat_map(|c| &c.apps);
        for app in configured.filter(|app| target.app.is_empty() || target.app == app.name) {
            let Some(state) = state.apps.get(&app.name) else { continue };
            let source = crate::commits::Repository::app(app);
            let infra = crate::commits::Repository::infra(&ctx.env.infra);
            for entry in state.deployments.iter().filter(|d| d.at >= report.from && d.at <= report.to) {
                let kind = match entry.kind {
                    crate::history::Kind::Deploy => "deploy",
                    crate::history::Kind::ImageUpdate => "image_update",
                    crate::history::Kind::Rollback => "rollback",
                    crate::history::Kind::Imported => continue,
                };
                let label = ctx
                    .commits
                    .describe(entry.source.as_ref().or(source.as_ref()), entry.commit.as_deref())
                    .or_else(|| ctx.commits.describe(infra.as_ref(), entry.infra.as_deref()))
                    .and_then(|commit| commit.subject)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| match kind {
                        "rollback" => "Rollback".into(),
                        "image_update" => "Image update".into(),
                        _ => "Deployment".into(),
                    });
                report.events.push(Event {
                    at: entry.at,
                    app: app.name.clone(),
                    service: None,
                    container: None,
                    kind,
                    label,
                    failed: entry.error.is_some(),
                });
            }
        }
    });
    report.events.sort_unstable_by_key(|event| std::cmp::Reverse(event.at));
    report.events.truncate(80);
    Ok(report)
}

fn read(path: &Path, range: Range, target: &Target) -> Result<Report> {
    let mut report = Report::new(range, now_ms());
    if path.try_exists()? {
        store::read(path, &mut report, range.resolution(), target)?;
    }
    Ok(report)
}
