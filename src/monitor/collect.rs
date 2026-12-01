use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use serde::Deserialize;

use super::{Event, LIVE_INTERVAL, Reading, Target};
use crate::docker::{self, Container};

#[derive(Default)]
pub struct Collector {
    host: Option<(i64, Host)>,
    containers: HashMap<String, (i64, Stats)>,
    started: HashMap<String, i64>,
}

impl Collector {
    pub async fn collect(
        &mut self,
        client: &reqwest::Client,
        at: i64,
    ) -> (BTreeMap<Target, Reading>, Vec<Event>, bool) {
        let host = tokio::task::spawn_blocking(Host::read);
        let containers = tokio::time::timeout(Duration::from_secs(5), docker::containers()).await;
        let (mut rows, events, docker_ok) = match containers {
            Ok(Ok(containers)) => self.docker(client, containers, at).await,
            _ => (BTreeMap::new(), Vec::new(), false),
        };
        if let Ok(Ok(host)) = host.await {
            rows.insert(Target::default(), host.reading(at, self.host.as_ref()));
            self.host = Some((at, host));
        }
        (rows, events, docker_ok)
    }

    async fn docker(
        &mut self,
        client: &reqwest::Client,
        discovery: Vec<Container>,
        at: i64,
    ) -> (BTreeMap<Target, Reading>, Vec<Event>, bool) {
        let ids: BTreeSet<_> = discovery.iter().map(|c| c.id.as_str()).collect();
        let running = discovery.iter().filter(|c| c.state == "running").collect::<Vec<_>>();
        let (samples, starts) = tokio::join!(
            stream::iter(0..running.len())
                .map(|index| {
                    let id = &running[index].id;
                    async move { (index, Stats::get(client, id).await) }
                })
                .buffer_unordered(8)
                .collect::<Vec<_>>(),
            starts(&running)
        );
        let mut rows = BTreeMap::<Target, Reading>::new();
        let mut events = Vec::new();
        let mut ok = 0;
        self.containers.retain(|id, _| ids.contains(id.as_str()));
        self.started.retain(|id, _| ids.contains(id.as_str()));
        for (index, sample) in samples {
            let container = running[index];
            let Container { app, service, id, name, .. } = container;
            if let Some(start) = starts.get(id).copied() {
                let previous = self.started.insert(id.clone(), start);
                if previous.is_some_and(|old| start > old) {
                    self.containers.remove(id);
                    events.push(Event::restart(start, app, service, id, name));
                }
            }
            let Ok(sample) = sample else { continue };
            ok += 1;
            let reading = sample.reading(at, self.containers.get(id));
            self.containers.insert(id.clone(), (at, sample));
            rows.entry(Target::app(app)).or_default().add(&reading);
            rows.entry(Target::service(app, service)).or_default().add(&reading);
            rows.insert(Target::container(app, service, id), reading);
        }
        (rows, events, ok == running.len())
    }
}

pub fn client() -> Result<reqwest::Client> {
    let socket = match std::env::var("DOCKER_HOST") {
        Ok(host) => PathBuf::from(host.strip_prefix("unix://").context("monitoring requires a local Docker socket")?),
        Err(_) => PathBuf::from("/var/run/docker.sock"),
    };
    Ok(reqwest::Client::builder().unix_socket(socket).timeout(Duration::from_secs(3)).build()?)
}

async fn starts(containers: &[&Container]) -> HashMap<String, i64> {
    if containers.is_empty() {
        return HashMap::new();
    }
    let command = docker::docker(
        ["inspect", "--type=container", "--format", "{{.Id}} {{.State.StartedAt}}"]
            .into_iter()
            .chain(containers.iter().map(|c| c.id.as_str())),
    );
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(5), docker::output(command)).await else {
        return HashMap::new();
    };
    output
        .lines()
        .filter_map(|line| {
            let (id, started) = line.split_once(' ')?;
            let at = chrono::DateTime::parse_from_rfc3339(started).ok()?.timestamp_millis();
            let id = containers.iter().find(|c| id.starts_with(&c.id))?.id.clone();
            Some((id, at))
        })
        .collect()
}

fn elapsed(at: i64, before: i64) -> Option<f64> {
    let millis = at - before;
    (LIVE_INTERVAL / 2..=3 * LIVE_INTERVAL).contains(&millis).then_some(millis as f64 / 1000.0)
}

fn delta(now: u64, before: u64) -> Option<f64> {
    now.checked_sub(before).map(|v| v as f64)
}

fn rates(now: (u64, u64), before: (u64, u64), seconds: f64) -> (Option<f64>, Option<f64>) {
    (delta(now.0, before.0).map(|v| v / seconds), delta(now.1, before.1).map(|v| v / seconds))
}

#[derive(Deserialize)]
struct CpuUsage {
    total_usage: u64,
}

#[derive(Deserialize)]
struct CpuStats {
    cpu_usage: CpuUsage,
    system_cpu_usage: Option<u64>,
}

#[derive(Deserialize)]
struct MemoryStats {
    usage: Option<u64>,
    limit: Option<u64>,
    stats: Option<HashMap<String, u64>>,
}

#[derive(Deserialize)]
struct Network {
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Deserialize)]
struct Stats {
    cpu_stats: CpuStats,
    memory_stats: MemoryStats,
    networks: Option<BTreeMap<String, Network>>,
}

impl Stats {
    async fn get(client: &reqwest::Client, id: &str) -> Result<Self> {
        Ok(client
            .get(format!("http://docker/containers/{id}/stats?stream=false&one-shot=true"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?)
    }

    fn reading(&self, at: i64, before: Option<&(i64, Self)>) -> Reading {
        let mem = &self.memory_stats;
        let cache = mem
            .stats
            .as_ref()
            .and_then(|stats| stats.get("total_inactive_file").or_else(|| stats.get("inactive_file")))
            .copied()
            .unwrap_or(0);
        let mut result = Reading {
            memory: mem.usage.map(|used| if cache < used { used - cache } else { used }).map(|v| v as f64),
            memory_limit: mem.limit.map(|v| v as f64),
            ..Reading::default()
        };
        if let Some((prior_at, prior)) = before {
            if let (Some(a), Some(b)) = (self.cpu_stats.system_cpu_usage, prior.cpu_stats.system_cpu_usage) {
                let usage = delta(self.cpu_stats.cpu_usage.total_usage, prior.cpu_stats.cpu_usage.total_usage);
                result.cpu = delta(a, b)
                    .filter(|total| *total > 0.0)
                    .zip(usage)
                    .filter(|_| elapsed(at, *prior_at).is_some())
                    .map(|(total, used)| (100.0 * used / total).min(100.0));
            }
            if let (Some(now), Some(old), Some(seconds)) = (&self.networks, &prior.networks, elapsed(at, *prior_at)) {
                // A network attachment can reset its counters without replacing the container.
                if now.keys().eq(old.keys()) {
                    let pairs = now.iter().map(|(key, n)| {
                        rates((n.rx_bytes, n.tx_bytes), (old[key].rx_bytes, old[key].tx_bytes), seconds)
                    });
                    (result.rx, result.tx) = pairs.fold((Some(0.0), Some(0.0)), |(a, b), (rx, tx)| {
                        (a.zip(rx).map(|(a, b)| a + b), b.zip(tx).map(|(a, b)| a + b))
                    });
                }
            }
        }
        result
    }
}

struct Host {
    cpu: (u64, u64),
    memory: (u64, u64),
    disk: Option<(u64, u64)>,
    networks: BTreeMap<String, (u64, u64)>,
}

impl Host {
    fn read() -> Result<Self> {
        let stat = std::fs::read_to_string("/proc/stat")?;
        let fields: Vec<u64> = stat
            .lines()
            .next()
            .context("missing CPU counters")?
            .split_whitespace()
            .skip(1)
            .take(8)
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        if fields.len() < 5 {
            bail!("incomplete CPU counters")
        }
        let total = fields.iter().sum::<u64>();
        let mem = std::fs::read_to_string("/proc/meminfo")?;
        let memory = |key| {
            mem.lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    (name == key).then(|| value.split_whitespace().next()?.parse::<u64>().ok()).flatten()
                })
                .map(|kb| kb * 1024)
                .context("missing memory counters")
        };
        let capacity = memory("MemTotal")?;
        Ok(Self {
            cpu: (total - fields[3] - fields[4], total),
            memory: (capacity.saturating_sub(memory("MemAvailable")?), capacity),
            disk: root_disk(),
            networks: network_interfaces().unwrap_or_default(),
        })
    }

    fn reading(&self, at: i64, before: Option<&(i64, Self)>) -> Reading {
        let mut result = Reading {
            memory: Some(self.memory.0 as f64),
            memory_limit: Some(self.memory.1 as f64),
            disk: self.disk.map(|(used, _)| used as f64),
            disk_limit: self.disk.map(|(_, total)| total as f64),
            ..Reading::default()
        };
        if let Some((prior_at, prior)) = before {
            if let Some(seconds) = elapsed(at, *prior_at) {
                result.cpu = delta(self.cpu.0, prior.cpu.0)
                    .zip(delta(self.cpu.1, prior.cpu.1))
                    .filter(|(_, total)| *total > 0.0)
                    .map(|(used, total)| 100.0 * used / total);
                if !self.networks.is_empty() && self.networks.keys().eq(prior.networks.keys()) {
                    let (rx, tx) = self
                        .networks
                        .iter()
                        .map(|(key, &now)| rates(now, prior.networks[key], seconds))
                        .fold((Some(0.0), Some(0.0)), |(a, b), (rx, tx)| {
                            (a.zip(rx).map(|(a, b)| a + b), b.zip(tx).map(|(a, b)| a + b))
                        });
                    (result.rx, result.tx) = (rx, tx);
                }
            }
        }
        result
    }
}

fn root_disk() -> Option<(u64, u64)> {
    let output = std::process::Command::new("df").args(["-Pk", "/"]).env("LC_ALL", "C").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let line = std::str::from_utf8(&output.stdout).ok()?.lines().nth(1)?;
    let mut fields = line.split_whitespace().skip(1);
    let capacity: u64 = fields.next()?.parse().ok()?;
    let used: u64 = fields.next()?.parse().ok()?;
    Some((used * 1024, capacity * 1024))
}

fn network_interfaces() -> Option<BTreeMap<String, (u64, u64)>> {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let ipv6 = std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default();
    let interfaces = routes
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let iface = fields.next()?;
            (fields.next()? == "00000000").then_some(iface)
        })
        .chain(ipv6.lines().filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let iface = *fields.get(9)?;
            (fields[0] == "00000000000000000000000000000000" && fields[1] == "00" && iface != "lo").then_some(iface)
        }))
        .collect::<BTreeSet<_>>();
    let data = std::fs::read_to_string("/proc/net/dev").ok()?;
    Some(
        data.lines()
            .filter_map(|line| {
                let (name, counters) = line.split_once(':')?;
                let name = name.trim();
                if !interfaces.contains(name) {
                    return None;
                }
                let mut fields = counters.split_whitespace();
                let rx = fields.next()?.parse().ok()?;
                let tx = fields.nth(7)?.parse().ok()?;
                Some((name.to_owned(), (rx, tx)))
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_resets_and_missing_intervals_are_gaps() {
        assert_eq!(elapsed(LIVE_INTERVAL, 0), Some(5.0));
        assert_eq!(elapsed(30_000, 0), None);
        assert_eq!(rates((25, 120), (100, 60), 30.0), (None, Some(2.0)));
    }

    #[test]
    fn stats_report_host_cpu_share_and_working_memory() {
        let sample = |usage, total| Stats {
            cpu_stats: CpuStats { cpu_usage: CpuUsage { total_usage: usage }, system_cpu_usage: Some(total) },
            memory_stats: MemoryStats {
                usage: Some(100),
                limit: Some(200),
                stats: Some(HashMap::from([("inactive_file".into(), 40)])),
            },
            networks: None,
        };
        let reading = sample(800, 4000).reading(LIVE_INTERVAL, Some(&(0, sample(200, 1000))));
        assert_eq!(reading.cpu, Some(20.0));
        assert_eq!(reading.memory, Some(60.0));
        assert_eq!(reading.rx, None);
    }
}
