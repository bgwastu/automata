//! Commands for the person, or agent, on the host: everything the dashboard only shows.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::Value;

use crate::secrets;

pub const USAGE: &str = "usage: automata [command]

Without a command, run the service.

On any machine:
  init <dir>                    start a new infra repo
  check [dir|owner/repo]        validate an infra repo before pushing it
  diff <old> <new>              show what a change deploys, removes or reroutes
  encrypt [dir] < secret-file   encrypt a value for env in automata.yml
  keygen                        make an encryption_key, so encrypting needs no password
  reencrypt [dir]               move encrypted values to the encryption_key
  schema root|app               print a config schema

On the server, with sudo:
  status                        apps and anything that needs attention
  sync                          pull the infra repo now and retry failed deploys
  logs <app>                    follow the app's container logs
  deployments <app>             deployment history, with rollback ids
  rollback <app> <deployment>   run a retained deployment and hold automatic deploys
  resume <app>                  resume automatic deploys
  restart <app>                 restart the app
  backup <app>                  back up the app now
  snapshots <app>               list backups
  test-restore <app> <snapshot> check a backup in a disposable volume
  restore <app> <snapshot>      replace the app's volumes with a backup
  jobs <app>                    scheduled jobs and recent runs
  run <app> <job>               run a job now
  cancel <app> <run>            cancel a job run
  notify-test                   send a test alert
  update                        install the newest release
  --version";

/// Commands that need the running service, with how many arguments each takes.
const OPERATIONS: [(&str, usize); 15] = [
    ("status", 0),
    ("sync", 0),
    ("logs", 1),
    ("deployments", 1),
    ("rollback", 2),
    ("resume", 1),
    ("restart", 1),
    ("backup", 1),
    ("snapshots", 1),
    ("test-restore", 2),
    ("restore", 2),
    ("jobs", 1),
    ("run", 2),
    ("cancel", 2),
    ("notify-test", 0),
];

/// Talks to the running service over its root-only socket.
struct Operator {
    http: reqwest::Client,
}

pub fn data_dir() -> PathBuf {
    std::env::var("DATA_DIR").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "/var/lib/automata".into()).into()
}

impl Operator {
    fn connect() -> Result<Self> {
        let socket = data_dir().join("operator.sock");
        std::os::unix::net::UnixStream::connect(&socket).with_context(|| {
            format!("cannot reach Automata at {}; is the service running, and are you using sudo?", socket.display())
        })?;
        Ok(Self { http: reqwest::Client::builder().unix_socket(socket).build()? })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        bail!("{}", if body.is_empty() { status.to_string() } else { body })
    }

    async fn get(&self, path: &str) -> Result<Value> {
        Ok(self.send(self.http.get(format!("http://automata{path}"))).await?.json().await?)
    }

    async fn text(&self, path: &str) -> Result<String> {
        Ok(self.send(self.http.get(format!("http://automata{path}"))).await?.text().await?)
    }

    /// Start an action, wait for it, and print its output.
    async fn act(&self, path: &str) -> Result<()> {
        let accepted: Value = self.send(self.http.post(format!("http://automata{path}"))).await?.json().await?;
        let id = accepted["operation_id"].as_i64().context("the service did not return an operation")?;
        let status = loop {
            let operation = self.get(&format!("/api/operations/{id}")).await?;
            match operation["status"].as_str() {
                Some("queued" | "running" | "cancelling") => tokio::time::sleep(Duration::from_secs(1)).await,
                status => break status.unwrap_or("unknown").to_string(),
            }
        };
        let logs = self.text(&format!("/api/operations/{id}/logs")).await?;
        if !logs.is_empty() {
            println!("{}", logs.trim_end());
        }
        match status.as_str() {
            "succeeded" | "cancelled" => Ok(()),
            status => bail!("{status}"),
        }
    }

    /// Print server-sent log lines until the stream ends or the user interrupts.
    async fn follow(&self, path: &str) -> Result<()> {
        let mut response = self.send(self.http.get(format!("http://automata{path}"))).await?;
        let mut buffer = Vec::new();
        let mut event = String::new();
        let mut out = std::io::stdout();
        while let Some(chunk) = response.chunk().await? {
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = buffer.drain(..=end).collect();
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    event.clear();
                } else if let Some(name) = line.strip_prefix("event: ") {
                    event = name.into();
                } else if let Some(data) = line.strip_prefix("data: ") {
                    match event.as_str() {
                        "end" => return Ok(()),
                        "log-error" => bail!("{data}"),
                        _ => writeln!(out, "{data}")?,
                    }
                }
            }
        }
        Ok(())
    }
}

/// Run an operator command. `args` starts with the command name.
pub async fn operate(args: &[String]) -> Result<()> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Check before connecting, so a typo is not reported as an unreachable service.
    let name = args.first().copied().unwrap_or_default();
    match OPERATIONS.iter().find(|(known, _)| *known == name) {
        None => bail!("unknown command {name:?}\n\n{USAGE}"),
        Some((_, count)) if *count != args.len() - 1 => bail!("{name} takes {count} argument(s)\n\n{USAGE}"),
        _ => {}
    }
    // These end up in request paths. A job goes by its name, which is only compared.
    let safe = |a: &str| !a.is_empty() && a.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./".contains(&b));
    let checked = if name == "run" { &args[1..2] } else { &args[1..] };
    if let Some(bad) = checked.iter().find(|a| !safe(a)) {
        bail!("{bad:?} is not a valid argument for {name}");
    }
    let operator = Operator::connect()?;
    match args[..] {
        ["status"] => print!("{}", status_text(&operator.get("/api/state").await?)),
        ["sync"] => operator.act("/api/sync").await?,
        ["logs", app] => operator.follow(&format!("/api/apps/{app}/logs")).await?,
        ["deployments", app] => {
            for d in operator.get(&format!("/api/apps/{app}/deployments")).await?.as_array().into_iter().flatten() {
                let state = if d["active"] == true {
                    "running"
                } else if !d["error"].is_null() {
                    "failed"
                } else if d["can_rollback"] == true {
                    "can roll back"
                } else {
                    ""
                };
                let subject = d["git"]["subject"].as_str().or_else(|| d["infra_git"]["subject"].as_str());
                println!(
                    "{}  {}  {}  {state}  {}",
                    text(d, "id"),
                    local(&d["at"]),
                    text(d, "rev"),
                    subject.unwrap_or("")
                );
            }
        }
        ["rollback", app, id] => operator.act(&format!("/api/apps/{app}/rollback?deployment={id}")).await?,
        ["resume", app] => operator.act(&format!("/api/apps/{app}/resume")).await?,
        ["restart", app] => operator.act(&format!("/api/apps/{app}/restart")).await?,
        ["backup", app] => operator.act(&format!("/api/apps/{app}/backup")).await?,
        ["snapshots", app] => {
            for s in operator.get(&format!("/api/apps/{app}/snapshots")).await?.as_array().into_iter().flatten() {
                println!("{}  {} MB", text(s, "id"), s["size"].as_u64().unwrap_or(0) / 1_000_000);
            }
        }
        ["test-restore", app, id] => operator.act(&format!("/api/apps/{app}/test-restore?snapshot={id}")).await?,
        ["restore", app, id] => operator.act(&format!("/api/apps/{app}/restore?snapshot={id}")).await?,
        ["jobs", app] => {
            let data = operator.get(&format!("/api/apps/{app}/jobs")).await?;
            for job in data["jobs"].as_array().into_iter().flatten() {
                let paused = if job["paused"] == true { "  paused" } else { "" };
                println!("{}  {}{paused}", text(job, "name"), text(job, "schedule"));
            }
            for run in data["runs"].as_array().into_iter().flatten() {
                println!("run {}  {}  {}", run["id"], text(run, "status"), text(run, "name"));
            }
        }
        ["run", app, job] => {
            let jobs = operator.get(&format!("/api/apps/{app}/jobs")).await?["jobs"].take();
            let id = job_id(&jobs, job).with_context(|| match jobs.as_array().filter(|jobs| !jobs.is_empty()) {
                Some(jobs) => {
                    let names: Vec<_> = jobs.iter().map(|job| text(job, "name")).collect();
                    format!("{app} has no job {job:?}; it has {}", names.join(", "))
                }
                None => format!("{app} has no jobs"),
            })?;
            operator.act(&format!("/api/apps/{app}/jobs/{id}/run")).await?;
        }
        ["cancel", app, id] => operator.act(&format!("/api/apps/{app}/job-runs/{id}/cancel")).await?,
        ["notify-test"] => {
            operator.send(operator.http.post("http://automata/api/notify/test")).await?;
            println!("sent");
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

/// A job's id, given its name or the id itself.
fn job_id(jobs: &Value, wanted: &str) -> Option<i64> {
    let jobs = jobs.as_array()?;
    let named = jobs.iter().find(|job| job["name"] == wanted);
    named.or_else(|| jobs.iter().find(|job| wanted.parse().is_ok_and(|id: i64| job["id"] == id)))?["id"].as_i64()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or("-")
}

fn local(millis: &Value) -> String {
    millis
        .as_i64()
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|at| at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".into())
}

fn status_text(state: &Value) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = writeln!(out, "automata {}", text(state, "version"));
    // The settings come from the infra repo, so without them the apps are not known yet either.
    let starting = state["settings"].is_null();
    if starting {
        let _ = writeln!(out, "Starting: the infra repo is not loaded yet. Apps keep running meanwhile.");
    }
    for app in state["apps"].as_array().into_iter().flatten() {
        let containers: Vec<_> = app["containers"].as_array().into_iter().flatten().collect();
        let running = containers.iter().filter(|c| c["state"] == "running").count();
        let task = app["busy"].as_str().map(|task| format!("  {task}")).unwrap_or_default();
        let held = if app["rollback_hold"] == true { "  held after rollback" } else { "" };
        let _ = writeln!(
            out,
            "{:<24} {running}/{} running  {}{task}{held}",
            text(app, "name"),
            containers.len(),
            app["revision"].as_str().unwrap_or("not deployed"),
        );
    }
    let issues: Vec<_> = state["issues"].as_array().into_iter().flatten().collect();
    if issues.is_empty() {
        if !starting {
            let _ = writeln!(out, "\nNothing needs attention.");
        }
        return out;
    }
    let _ = writeln!(out, "\nNeeds attention:");
    for issue in issues {
        let _ = writeln!(out, "- {}: {}", text(issue, "title"), crate::alerts::summary(text(issue, "detail")));
    }
    out
}

const SCHEMAS: &str = "https://raw.githubusercontent.com/bgwastu/automata/main/schemas";
/// Checks every push and pull request of an infra repo on GitHub.
const WORKFLOW: &str = "\
name: check
on: [push, pull_request]
jobs:
  automata:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: bgwastu/automata@main
";

fn key_yaml(public: &str, private: &str) -> String {
    format!("encryption_key:\n  public: {public}\n  private: {private}\n")
}

/// Print a new key pair as YAML for the root config.
pub fn keygen() -> Result<()> {
    let (public, private) = secrets::generate_key()?;
    println!("# Add to the root automata.yml. The private half needs AUTOMATA_PASSWORD to be used.");
    print!("{}", key_yaml(&public, &private));
    Ok(())
}

/// Encrypt standard input for the infra repo at `dir`: with its public key, or with the password.
pub fn encrypt(dir: &Path) -> Result<()> {
    let mut value = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut value)?;
    let encrypted = match secrets::repo_key(dir)? {
        Some(public) => secrets::encrypt_for(&public, &value)?,
        None => secrets::encrypt(&value).context("this folder has no encryption_key, so the password is needed")?,
    };
    println!("{encrypted}");
    Ok(())
}

/// Write a minimal infra repo with a password-protected dashboard and one app.
pub fn init(dir: &Path) -> Result<()> {
    let root = dir.join("automata.yml");
    if root.exists() {
        bail!("{} already exists", root.display());
    }
    let mut bytes = [0u8; 18];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| anyhow::anyhow!("could not generate a password"))?;
    let password = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let (public, private) = secrets::generate_key()?;
    let encrypted = secrets::encrypt_for(&public, &password)?;
    std::fs::create_dir_all(dir.join("apps/whoami"))?;
    std::fs::create_dir_all(dir.join(".github/workflows"))?;
    std::fs::write(
        &root,
        format!(
            "# yaml-language-server: $schema={SCHEMAS}/root.json\n{}env:\n  DASHBOARD_PASSWORD: {encrypted}\n",
            key_yaml(&public, &private)
        ),
    )?;
    std::fs::write(
        dir.join("apps/whoami/automata.yml"),
        format!("# yaml-language-server: $schema={SCHEMAS}/app.json\nimage: traefik/whoami:latest\n"),
    )?;
    std::fs::write(dir.join(".github/workflows/check.yml"), WORKFLOW)?;
    println!("Wrote {}, apps/whoami and a GitHub workflow that checks each push.", root.display());
    println!("Dashboard password: {password}");
    println!("Save it now. It is stored only as ciphertext.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mistakes_are_explained_without_a_running_service() {
        let fail = async |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            format!("{:#}", operate(&args).await.unwrap_err())
        };
        assert!(fail(&["statsu"]).await.starts_with("unknown command \"statsu\""));
        assert!(fail(&["status", "--json"]).await.starts_with("status takes 0"));
        assert!(fail(&["logs", "a?b"]).await.contains("not a valid argument"));
        // Every operation in the help is known here, and the other way around.
        let help = USAGE.split("On the server, with sudo:").nth(1).unwrap();
        for (name, _) in OPERATIONS {
            assert!(help.contains(&format!("\n  {name} ")), "{name}");
        }
    }

    #[test]
    fn a_starting_service_does_not_claim_that_all_is_well() {
        let state =
            |settings: Value| serde_json::json!({ "version": "1", "settings": settings, "apps": [], "issues": [] });
        let starting = status_text(&state(Value::Null));
        assert!(starting.contains("Starting") && !starting.contains("Nothing needs attention"));
        assert_eq!(status_text(&state(serde_json::json!({}))), "automata 1\n\nNothing needs attention.\n");
    }

    #[test]
    fn jobs_go_by_name_or_id() {
        let jobs = serde_json::json!([{ "id": 7, "name": "Refresh cache" }, { "id": 8, "name": "7" }]);
        assert_eq!(job_id(&jobs, "Refresh cache"), Some(7));
        assert_eq!(job_id(&jobs, "7"), Some(8), "a name wins over an id");
        assert_eq!(job_id(&jobs, "8"), Some(8));
        assert_eq!(job_id(&jobs, "none"), None);
    }
}
