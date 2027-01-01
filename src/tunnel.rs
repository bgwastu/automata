//! One remotely managed Cloudflare Tunnel for every route, plus the DNS record for Automata's own domain.

use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::{BackupRepo, Config, Keep};
use crate::ctx::{Ctx, DnsRecord, Tunnel};
use crate::docker::{self, docker};

const CONTAINER: &str = "automata-cloudflared";
pub const IMAGE: &str = "cloudflare/cloudflared:latest";
const OWNER: &str = "managed by automata";
/// How often to look for changes made in Cloudflare by hand.
const VERIFY_EVERY: Duration = Duration::from_secs(10 * 60);
const RECORDS_PER_PAGE: usize = 1000;

#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
pub struct Route {
    pub hostname: String,
    pub service: String,
    /// Automata keeps a CNAME for this hostname. Other hostnames are the user's to point at the tunnel.
    pub dns: bool,
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    result: Option<T>,
    #[serde(default)]
    errors: Vec<CfError>,
}

#[derive(Deserialize)]
struct CfError {
    message: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub status: reqwest::StatusCode,
    pub retry_after: Option<Duration>,
    message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

/// The Cloudflare API with the token supplied by the service environment.
pub struct Api<'a> {
    http: &'a reqwest::Client,
    token: &'a str,
    base: &'a str,
}

impl<'a> Api<'a> {
    pub fn new(ctx: &'a Ctx, config: &'a Config) -> Result<Api<'a>> {
        let token = config
            .secrets
            .cloudflare_token
            .as_deref()
            .context("set env.CLOUDFLARE_API_TOKEN in the root automata.yml")?;
        Ok(Self::with_token(ctx, token))
    }

    fn with_token(ctx: &'a Ctx, token: &'a str) -> Self {
        let base = "https://api.cloudflare.com/client/v4";
        #[cfg(test)]
        let base = ctx.cloudflare_test_origin.as_deref().unwrap_or(base);
        Self { http: &ctx.http, token, base }
    }

    pub(crate) async fn call<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        let mut req = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .bearer_auth(self.token)
            .timeout(Duration::from_secs(20));
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().await?;
        let status = res.status();
        let retry_after = res
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .map(Duration::from_secs);
        let failure = |detail: &str| ApiError {
            status,
            retry_after,
            message: format!("Cloudflare {method} {}: HTTP {status} {detail}", path.split('?').next().unwrap_or(path)),
        };
        let env: Envelope<T> = res.json().await.map_err(|_| failure("invalid response"))?;
        if !status.is_success() || !env.success {
            let msg: Vec<_> = env.errors.into_iter().map(|e| e.message).collect();
            return Err(failure(&msg.join("; ")).into());
        }
        env.result.context("cloudflare returned no result")
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.call(reqwest::Method::GET, path, None).await
    }
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

/// The configured account, or the only one the token can see.
pub async fn account(api: &Api<'_>, config: &Config) -> Result<String> {
    if let Some(a) = &config.cloudflare_account {
        return Ok(a.clone());
    }
    let found: Vec<Id> = api.get("/accounts").await?;
    match &found[..] {
        [one] => Ok(one.id.clone()),
        _ => bail!("the token can see {} accounts; set cloudflare_account in automata.yml", found.len()),
    }
}

/// Find or create the tunnel, and keep a cloudflared container running for it.
pub async fn ensure(ctx: &Ctx, api: &Api<'_>, config: &Config, gateway: &str) -> Result<()> {
    let name = config.tunnel.as_str();
    let have = ctx
        .state(|s| s.tunnel.clone())
        .filter(|t| t.name == name && config.cloudflare_account.as_ref().is_none_or(|a| *a == t.account));
    if have.is_none() {
        let account = account(api, config).await?;
        let base = format!("/accounts/{account}/cfd_tunnel");
        let found: Vec<Id> = api.get(&format!("{base}?name={name}&is_deleted=false")).await?;
        let id = match found.into_iter().next() {
            Some(t) => t.id,
            None => {
                let body = json!({ "name": name, "config_src": "cloudflare" });
                api.call::<Id>(reqwest::Method::POST, &base, Some(body)).await?.id
            }
        };
        let token: String = api.get(&format!("{base}/{id}/token")).await?;
        ctx.state(|s| {
            s.tunnel = Some(Tunnel { id, name: name.into(), account, token });
            s.routes = None;
        });
        ctx.save().await;
    }
    let tunnel = ctx.state(|s| s.tunnel.clone()).expect("tunnel was just set");

    // The label records what the container was started with, so a change recreates it.
    let want = format!("{}@{gateway}", tunnel.id);
    // The cleanup job pulls new cloudflared images; a container on an older one is recreated.
    let image = docker::output(docker(["image", "inspect", "-f", "{{.Id}}", IMAGE])).await.unwrap_or_default();
    let format = r#"{{.State.Running}} {{index .Config.Labels "automata.tunnel"}} {{.Image}}"#;
    let have = docker::output(docker(["inspect", "-f", format, CONTAINER])).await.unwrap_or_default();
    if have.trim() == format!("true {want} {}", image.trim()) {
        return Ok(());
    }
    let _ = docker::output(docker(["rm", "-f", CONTAINER])).await;
    let mut run = docker([
        "run",
        "-d",
        "--name",
        CONTAINER,
        "--restart",
        "unless-stopped",
        "--network",
        "automata",
        "--add-host",
        &format!("automata-host:{gateway}"),
        "--label",
        &format!("automata.tunnel={want}"),
        "--log-opt",
        "max-size=10m",
        "--log-opt",
        "max-file=3",
        "-e",
        "TUNNEL_TOKEN",
        IMAGE,
        "tunnel",
        "--no-autoupdate",
        "run",
    ]);
    run.env("TUNNEL_TOKEN", &tunnel.token);
    docker::output(run).await?;
    Ok(())
}

/// Point the tunnel at `routes`, and keep a CNAME to it for the routes that ask for one.
pub async fn sync(ctx: &Ctx, api: &Api<'_>, routes: &[Route]) -> Result<()> {
    let Tunnel { id, account, .. } = ctx.state(|s| s.tunnel.clone()).context("no tunnel")?;
    let hash = hex::encode(Sha256::digest(serde_json::to_vec(&(&id, routes))?));
    if ctx.state(|s| s.routes.as_deref() == Some(hash.as_str())) {
        let seeded = ctx.state(|s| {
            if s.route_specs.is_some() {
                return false;
            }
            s.route_specs = Some(routes.to_vec());
            true
        });
        if seeded {
            ctx.save().await;
        }
        let due = ctx.routes_checked.lock().unwrap().is_none_or(|at| at.elapsed() > VERIFY_EVERY);
        if !due {
            return Ok(());
        }
        *ctx.routes_checked.lock().unwrap() = Some(Instant::now());
        match drift(ctx, api, &account, &id, routes).await {
            Ok(None) => return Ok(()),
            Ok(Some(what)) => tracing::warn!("{what} changed in Cloudflare; applying the routes again"),
            Err(error) => {
                tracing::warn!("checking the routes in Cloudflare: {error:#}");
                return Ok(());
            }
        }
        // Until the push below succeeds, the next sync must try again.
        ctx.state(|s| s.routes = None);
    }
    let mut ingress: Vec<Value> =
        routes.iter().map(|r| json!({ "hostname": r.hostname, "service": r.service })).collect();
    ingress.push(json!({ "service": "http_status:404" }));
    let path = format!("/accounts/{account}/cfd_tunnel/{id}/configurations");
    api.call::<Value>(reqwest::Method::PUT, &path, Some(json!({ "config": { "ingress": ingress } }))).await?;
    ctx.state(|s| s.route_specs = Some(routes.to_vec()));

    let target = format!("{id}.cfargotunnel.com");
    let wanted: BTreeSet<&str> = routes.iter().filter(|r| r.dns).map(|r| r.hostname.as_str()).collect();
    let mut errors = vec![];
    for name in &wanted {
        if let Err(e) = ensure_record(ctx, api, name, &target).await {
            errors.push(format!("{e:#}"));
        }
    }
    let stale: Vec<DnsRecord> =
        ctx.state(|s| s.dns.iter().filter(|d| !wanted.contains(d.name.as_str())).cloned().collect());
    for d in stale {
        let path = format!("/zones/{}/dns_records/{}", d.zone, d.id);
        if let Err(error) = api.call::<Value>(reqwest::Method::DELETE, &path, None).await
            && !error.downcast_ref::<ApiError>().is_some_and(|err| err.status == reqwest::StatusCode::NOT_FOUND)
        {
            errors.push(format!("{error:#}"));
            continue;
        }
        ctx.state(|s| s.dns.retain(|x| *x != d));
    }
    if errors.is_empty() {
        ctx.state(|s| s.routes = Some(hash));
        *ctx.routes_checked.lock().unwrap() = Some(Instant::now());
    }
    ctx.save().await;
    if !errors.is_empty() {
        bail!("{}", errors.join("\n"));
    }
    Ok(())
}

/// What someone changed in Cloudflare since the routes were applied, if anything.
async fn drift(ctx: &Ctx, api: &Api<'_>, account: &str, id: &str, routes: &[Route]) -> Result<Option<String>> {
    let live: Value = api.get(&format!("/accounts/{account}/cfd_tunnel/{id}/configurations")).await?;
    let ingress = live["config"]["ingress"].as_array().map(Vec::as_slice).unwrap_or_default();
    let wanted = routes.iter().map(|r| (r.hostname.as_str(), r.service.as_str())).chain([("", "http_status:404")]);
    let found = ingress.iter().map(|rule| {
        let text = |key: &str| rule[key].as_str().unwrap_or_default();
        // A rule for one path leaves the rest of its hostname out.
        (text("hostname"), if text("path").is_empty() { text("service") } else { "" })
    });
    if !wanted.eq(found) {
        return Ok(Some("The tunnel's routes".into()));
    }
    let target = format!("{id}.cfargotunnel.com");
    let ours: Vec<DnsRecord> =
        ctx.state(|s| s.dns.iter().filter(|d| routes.iter().any(|r| r.dns && r.hostname == d.name)).cloned().collect());
    let zones: BTreeSet<&str> = ours.iter().map(|d| d.zone.as_str()).collect();
    for zone in zones {
        let records: Vec<Record> =
            api.get(&format!("/zones/{zone}/dns_records?type=CNAME&per_page={RECORDS_PER_PAGE}")).await?;
        if records.len() >= RECORDS_PER_PAGE {
            continue;
        }
        let live =
            |d: &DnsRecord| records.iter().any(|r| r.id == d.id && r.content == target && r.proxied != Some(false));
        if let Some(missing) = ours.iter().find(|d| d.zone == zone && !live(d)) {
            return Ok(Some(format!("The DNS record for {}", missing.name)));
        }
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Record {
    id: String,
    proxied: Option<bool>,
    #[serde(rename = "type")]
    kind: String,
    content: String,
    comment: Option<String>,
}

async fn ensure_record(ctx: &Ctx, api: &Api<'_>, name: &str, target: &str) -> Result<()> {
    let zone = zone_of(api, name).await?;
    let found: Vec<Record> = api.get(&format!("/zones/{zone}/dns_records?name={name}")).await?;
    let existing = found.into_iter().next();
    let ours = existing.as_ref().is_some_and(|r| r.comment.as_deref() == Some(OWNER));
    if let Some(r) = &existing {
        if r.kind == "CNAME" && r.content == target && !(ours && r.proxied == Some(false)) {
            if ours {
                remember(ctx, &zone, &r.id, name);
            }
            return Ok(());
        }
        if !ours {
            bail!("{name} already has a {} record; delete it in Cloudflare first", r.kind);
        }
    }
    let body = json!({ "type": "CNAME", "name": name, "content": target, "proxied": true, "comment": OWNER });
    let saved: Id = match existing {
        Some(r) => api.call(reqwest::Method::PUT, &format!("/zones/{zone}/dns_records/{}", r.id), Some(body)).await?,
        None => api.call(reqwest::Method::POST, &format!("/zones/{zone}/dns_records"), Some(body)).await?,
    };
    remember(ctx, &zone, &saved.id, name);
    Ok(())
}

fn remember(ctx: &Ctx, zone: &str, id: &str, name: &str) {
    ctx.state(|s| {
        s.dns.retain(|d| d.id != id);
        s.dns.push(DnsRecord { zone: zone.into(), id: id.into(), name: name.into() });
    });
}

static ZONES: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

async fn zone_of_opt(api: &Api<'_>, hostname: &str) -> Result<Option<(String, String)>> {
    let parts: Vec<&str> = hostname.trim_start_matches("*.").split('.').collect();
    for i in 0..parts.len().saturating_sub(1) {
        let candidate = parts[i..].join(".");
        if let Some(z) = ZONES.lock().unwrap().get_or_insert_default().get(&candidate) {
            return Ok(Some((z.clone(), candidate)));
        }
        let found: Vec<Id> = api.get(&format!("/zones?name={candidate}")).await?;
        if let Some(z) = found.into_iter().next() {
            ZONES.lock().unwrap().get_or_insert_default().insert(candidate.clone(), z.id.clone());
            return Ok(Some((z.id, candidate)));
        }
    }
    Ok(None)
}

async fn zone_of(api: &Api<'_>, hostname: &str) -> Result<String> {
    zone_of_opt(api, hostname)
        .await?
        .map(|(id, _)| id)
        .with_context(|| format!("{hostname}: no Cloudflare zone for this domain in the account"))
}

/// Confirm that both the tunnel route and DNS record (exact or wildcard) for `host` are gone.
pub(crate) async fn route_and_dns_gone(ctx: &Ctx, api: &Api<'_>, account: &str, host: &str) -> Result<bool> {
    let (route_present, dns_present, tunnel) = ctx.state(|s| {
        let route_present = s
            .route_specs
            .as_ref()
            .is_some_and(|specs| specs.iter().any(|r| crate::access::overlaps(&r.hostname, host)));
        let dns_present = s.dns.iter().any(|d| crate::access::overlaps(&d.name, host));
        (route_present, dns_present, s.tunnel.clone())
    });
    if route_present || dns_present {
        return Ok(false);
    }
    if let Some(tunnel) = tunnel {
        if tunnel.account != account {
            return Ok(false);
        }
        let live: Value = api.get(&format!("/accounts/{account}/cfd_tunnel/{}/configurations", tunnel.id)).await?;
        let ingress = live["config"]["ingress"].as_array().context("missing tunnel ingress")?;
        if ingress.iter().any(|rule| rule["hostname"].as_str().is_some_and(|h| crate::access::overlaps(h, host))) {
            return Ok(false);
        }
    }
    if let Some((zone, zone_name)) = zone_of_opt(api, host).await? {
        let mut names = vec![host.to_string()];
        let parts: Vec<&str> = host.trim_start_matches("*.").split('.').collect();
        for i in 1..parts.len() {
            let parent = parts[i..].join(".");
            if parent.len() < zone_name.len() {
                break;
            }
            let wildcard = format!("*.{parent}");
            if wildcard != host {
                names.push(wildcard);
            }
            if parent == zone_name {
                break;
            }
        }
        for name in names {
            let found: Vec<Record> = api.get(&format!("/zones/{zone}/dns_records?name={name}")).await?;
            if !found.is_empty() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// The backup bucket, signed with S3 credentials derived from the Cloudflare token.
#[derive(Clone)]
pub struct R2 {
    pub bucket: rusty_s3::Bucket,
    pub creds: rusty_s3::Credentials,
    managed: bool,
}

/// R2's S3 API takes the Cloudflare token itself: its id is the access key, its SHA-256 the secret.
/// Creates the bucket the first time and keeps its expiry rules in line with `keep`.
pub async fn r2(ctx: &Ctx, config: &Config, repo: &BackupRepo, manage: bool) -> Result<R2> {
    let api = Api::new(ctx, config)?;
    let cache_key =
        hex::encode(Sha256::digest(format!("{}\0{}\0{}\0{:?}", api.token, repo.bucket, repo.prefix, repo.keep)));
    let mut cached = ctx.r2.lock().await;
    if let Some((k, r2)) = cached.as_ref()
        && *k == cache_key
        && (!manage || r2.managed)
    {
        return Ok(r2.clone());
    }
    let account = match ctx.state(|s| s.tunnel.as_ref().map(|t| t.account.clone())).filter(|a| !a.is_empty()) {
        Some(a) => a,
        None => account(&api, config).await?,
    };
    // Account-owned tokens verify under the account, user tokens under the user.
    let verified = match api.get::<Id>(&format!("/accounts/{account}/tokens/verify")).await {
        Ok(t) => t,
        Err(_) => api.get::<Id>("/user/tokens/verify").await?,
    };
    if manage {
        let path = format!("/accounts/{account}/r2/buckets/{}", repo.bucket);
        if api.get::<Value>(&path).await.is_err() {
            let body = json!({ "name": repo.bucket });
            api.call::<Value>(reqwest::Method::POST, &format!("/accounts/{account}/r2/buckets"), Some(body))
                .await
                .context("creating the R2 bucket; the token needs Account > Workers R2 Storage > Edit")?;
        }
        let lifecycle = format!("{path}/lifecycle");
        let existing: Lifecycle = api.get(&lifecycle).await.context("reading the bucket’s expiry rules")?;
        let rules = lifecycle_rules(&existing.rules, &repo.prefix, &repo.keep);
        if rules.len() != existing.rules.len() || rules.iter().any(|rule| !existing.rules.contains(rule)) {
            api.call::<Value>(reqwest::Method::PUT, &lifecycle, Some(json!({ "rules": rules })))
                .await
                .context("setting the bucket’s expiry rules")?;
        }
    }
    let endpoint = format!("https://{account}.r2.cloudflarestorage.com").parse()?;
    let r2 = R2 {
        bucket: rusty_s3::Bucket::new(endpoint, rusty_s3::UrlStyle::Path, repo.bucket.clone(), "auto")?,
        creds: rusty_s3::Credentials::new(verified.id, hex::encode(Sha256::digest(api.token))),
        managed: manage,
    };
    *cached = Some((cache_key, r2.clone()));
    Ok(r2)
}

#[derive(Deserialize)]
struct Lifecycle {
    #[serde(default)]
    rules: Vec<Value>,
}

/// Replace only the rules owned by this object prefix. Other prefixes may share the bucket.
fn lifecycle_rules(existing: &[Value], prefix: &str, keep: &Keep) -> Vec<Value> {
    const DAY: u64 = 86400;
    let hash = hex::encode(Sha256::digest(prefix));
    let owner = format!("automata:{}:", &hash[..16]);
    let mut rules: Vec<_> = existing
        .iter()
        .filter(|rule| {
            let id = rule["id"].as_str().unwrap_or("");
            !id.starts_with(&owner)
        })
        .cloned()
        .collect();
    rules.push(json!({
        "id": format!("{owner}abort"),
        "enabled": true,
        "conditions": { "prefix": prefix },
        "abortMultipartUploadsTransition": { "condition": { "type": "Age", "maxAge": DAY } },
    }));
    for (tier, n, days) in [("daily", keep.daily, 1), ("weekly", keep.weekly, 7), ("monthly", keep.monthly, 31)] {
        if n > 0 {
            rules.push(json!({
                "id": format!("{owner}{tier}"),
                "enabled": true,
                "conditions": { "prefix": format!("{prefix}{tier}/") },
                "deleteObjectsTransition": { "condition": { "type": "Age", "maxAge": u64::from(n) * days * DAY } },
            }));
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_keeps_other_rules_and_uses_the_full_object_prefix() {
        let custom = json!({"id":"photos","conditions":{"prefix":"photos/"},"enabled":false});
        let first = lifecycle_rules(std::slice::from_ref(&custom), "apollo/", &Keep::default());
        assert_eq!(first[0], custom);
        assert_eq!(first[2]["conditions"]["prefix"], "apollo/daily/");
        assert_eq!(lifecycle_rules(&first, "apollo/", &Keep::default()), first);
        let second = lifecycle_rules(&first, "mars/", &Keep::default());
        assert_eq!(&second[..first.len()], first.as_slice());
        assert_eq!(second[first.len() + 1]["conditions"]["prefix"], "mars/daily/");
        let root = lifecycle_rules(&second, "", &Keep::default());
        assert!(root.contains(&custom));
        assert!(root.iter().any(|r| r["conditions"]["prefix"] == "apollo/monthly/"));
    }
}
