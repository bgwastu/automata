//! Host and app metrics. Collection is independent of dashboard traffic.
mod collect;
mod store;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::ctx::{Ctx, now_ms};

/// How often to sample, and the finest resolution kept, for two days.
const INTERVAL: i64 = 30_000;
/// The resolution kept for thirty days.
const FIVE_MINUTES: i64 = 300_000;
const DAY: i64 = 86_400_000;
const FILE: &str = "monitoring.sqlite";

#[derive(Clone, Copy, Debug, Default, Deserialize)]
pub enum Range {
    #[default]
    #[serde(rename = "1h")]
    Hour,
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
            Self::Hour => DAY / 24,
            Self::Day => DAY,
            Self::Week => 7 * DAY,
            Self::Month => 30 * DAY,
        }
    }

    fn step(self) -> i64 {
        match self {
            Self::Hour => INTERVAL,
            Self::Day => FIVE_MINUTES,
            Self::Week => 3_600_000,
            Self::Month => 4 * 3_600_000,
        }
    }

    fn resolution(self) -> i64 {
        match self {
            Self::Hour | Self::Day => INTERVAL,
            Self::Week | Self::Month => FIVE_MINUTES,
        }
    }
}

/// One measurement of the host, or of an app. Apps have no disk or capacity figures.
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
    /// Add one container to its app.
    fn add(&mut self, sample: &Self) {
        fn sum(total: &mut Option<f64>, value: Option<f64>) {
            if let Some(value) = value {
                *total = Some(total.unwrap_or(0.0) + value);
            }
        }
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
    app: String,
    #[serde(flatten)]
    reading: Reading,
}

/// A deployment, marked on the charts.
#[derive(Serialize)]
pub struct Event {
    at: i64,
    app: String,
    kind: &'static str,
    label: String,
    failed: bool,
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
    let trim = path.clone();
    if let Ok(Err(error)) = tokio::task::spawn_blocking(move || store::drop_unused(&trim)).await {
        tracing::warn!("removing unused metrics: {error:#}");
    }
    let mut collector = collect::Collector::default();
    let mut interval = tokio::time::interval(Duration::from_millis(INTERVAL as u64));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_rollup = None;
    let mut warned = false;
    loop {
        interval.tick().await;
        let at = now_ms();
        let (rows, docker_ok) = collector.collect(&client, at).await;
        let path = path.clone();
        let boundary = at / FIVE_MINUTES * FIVE_MINUTES;
        let rollup =
            last_rollup.filter(|&last| last < boundary).or_else(|| last_rollup.is_none().then_some(at - 2 * DAY));
        match tokio::task::spawn_blocking(move || store::write(&path, at, rows, docker_ok, rollup)).await {
            Ok(Ok(())) => {
                if rollup.is_some() {
                    last_rollup = Some(boundary);
                }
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

/// Metrics for one app, or for the host when `app` is empty.
pub async fn report(ctx: &Ctx, range: Range, app: String) -> Result<Report> {
    let path = ctx.data().join(FILE);
    let mut report = tokio::task::spawn_blocking({
        let app = app.clone();
        move || read(&path, range, &app)
    })
    .await??;
    // Deployment markers come from the same history shown on each app page.
    let config = ctx.config();
    let infra = crate::commits::Repository::infra(&ctx.env.infra);
    for configured in config.iter().flat_map(|c| &c.apps).filter(|a| app.is_empty() || app == a.name) {
        let source = crate::commits::Repository::app(configured);
        for entry in crate::history::list(ctx, &configured.name) {
            if entry.at < report.from || entry.at > report.to {
                continue;
            }
            let (kind, fallback) = match entry.kind {
                crate::history::Kind::Deploy => ("deploy", "Deployment"),
                crate::history::Kind::ImageUpdate => ("image_update", "Image update"),
                crate::history::Kind::Rollback => ("rollback", "Rollback"),
                crate::history::Kind::Imported => continue,
            };
            let label = ctx
                .commits
                .describe(entry.source.as_ref().or(source.as_ref()), entry.commit.as_deref())
                .or_else(|| ctx.commits.describe(infra.as_ref(), entry.infra.as_deref()))
                .and_then(|commit| commit.subject)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| fallback.into());
            report.events.push(Event {
                at: entry.at,
                app: configured.name.clone(),
                kind,
                label,
                failed: entry.error.is_some(),
            });
        }
    }
    report.events.sort_unstable_by_key(|event| std::cmp::Reverse(event.at));
    report.events.truncate(80);
    Ok(report)
}

fn read(path: &Path, range: Range, app: &str) -> Result<Report> {
    let mut report = Report::new(range, now_ms());
    if path.try_exists()? {
        store::read(path, &mut report, range.resolution(), app)?;
    }
    Ok(report)
}

/// One host and app sample, for tests of the API.
#[cfg(test)]
pub fn write_sample(data: &Path, app: &str) {
    let reading = || Reading { cpu: Some(1.0), memory: Some(1.0), ..Reading::default() };
    let rows = std::collections::BTreeMap::from([(String::new(), reading()), (app.into(), reading())]);
    store::write(&data.join(FILE), now_ms(), rows, true, None).unwrap();
}
