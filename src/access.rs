//! Cloudflare Access in front of the dashboard.
//!
//! With `dashboard.auth: access`, every dashboard request must carry a token signed for the Access
//! application that covers the dashboard domain. The token is checked here on every request, not
//! just at the edge, so a request that reaches Automata some other way (the docker network, a
//! misconfigured bypass rule) is still refused.
//! The browser sends it as the `CF_Authorization` cookie, and Access adds the
//! `Cf-Access-Jwt-Assertion` header on requests it handled itself.
//!
//! Nothing is configured by hand: the team domain and the application's audience tag come from
//! the Cloudflare API with the same token Automata uses for the tunnel.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use axum::http::HeaderMap;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{AccessSpec, Config};
use crate::ctx::Ctx;
use crate::session;
use crate::tunnel::{self, Api};

pub mod managed;

pub const COOKIE: &str = "CF_Authorization";
pub const HEADER: &str = "cf-access-jwt-assertion";

/// How often to look again for an Access application.
const RECHECK: Duration = Duration::from_secs(10 * 60);
/// How long to keep Access's signing keys before fetching them again.
const KEYS_FOR: Duration = Duration::from_secs(3600);
/// The fastest a token signed with an unknown key may trigger a refetch.
const REFETCH_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Mode {
    /// Not looked yet.
    #[default]
    Unknown,
    /// No domain, no Cloudflare token, or no Access application for the domain.
    Off,
    On {
        /// Like `team.cloudflareaccess.com`.
        team: String,
        /// Audience tags of the applications covering the domain.
        aud: Vec<String>,
    },
    /// The lookup failed, so it is not known whether Access is on.
    Failed(String),
}

#[derive(Default)]
pub struct Access {
    mode: Mutex<Mode>,
    /// What the mode was worked out from, and when.
    checked: Mutex<Option<(String, Instant)>>,
    keys: tokio::sync::Mutex<Keys>,
    applications: Mutex<Option<Vec<Application>>>,
    pub management: Mutex<managed::Status>,
    retry_at: Mutex<Option<Instant>>,
}

#[derive(Default)]
struct Keys {
    team: String,
    by_kid: HashMap<String, (Vec<u8>, Vec<u8>)>,
    fetched: Option<Instant>,
}

impl Access {
    pub fn mode(&self) -> Mode {
        self.mode.lock().unwrap().clone()
    }
}

/// Refresh the Access inventory once per account lookup, for the dashboard and app routes.
pub async fn refresh(ctx: &Ctx, config: &Config) {
    let Some(token) = config.secrets.cloudflare_token.as_ref() else {
        *ctx.access.mode.lock().unwrap() = Mode::Off;
        *ctx.access.applications.lock().unwrap() = None;
        return;
    };
    let domain = config.dashboard.domain.as_deref();
    let key = format!(
        "{domain:?}\0{:?}\0{}",
        config.cloudflare_account,
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(token.as_bytes()))
    );
    let recent = ctx.access.checked.lock().unwrap().as_ref().is_some_and(|(k, at)| {
        let interval = if matches!(ctx.access.mode(), Mode::Failed(_)) { Duration::from_secs(60) } else { RECHECK };
        *k == key && at.elapsed() < interval
    });
    if recent {
        return;
    }
    let (mode, apps) = match inventory(ctx, config).await {
        Ok((account, apps)) => {
            let aud: Vec<_> = apps
                .iter()
                .filter(|app| domain.is_some_and(|domain| app.locations().any(|d| covers(d, domain))))
                .filter_map(|a| a.aud.clone())
                .collect();
            let mode = if aud.is_empty() {
                Mode::Off
            } else {
                match team(ctx, config, &account).await {
                    Ok(team) => Mode::On { team, aud },
                    Err(e) => Mode::Failed(format!("{e:#}")),
                }
            };
            (mode, Some(apps))
        }
        Err(e) => (Mode::Failed(format!("{e:#}")), None),
    };
    if let Mode::Failed(e) = &mode {
        tracing::warn!("cloudflare access: {e}");
    }
    *ctx.access.mode.lock().unwrap() = mode;
    *ctx.access.applications.lock().unwrap() = apps;
    *ctx.access.checked.lock().unwrap() = Some((key, Instant::now()));
    ctx.changed();
}

#[derive(Deserialize)]
struct Org {
    auth_domain: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Application {
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    aud: Option<String>,
    domain: Option<String>,
    #[serde(default)]
    self_hosted_domains: Vec<String>,
    destinations: Option<Vec<Destination>>,
    #[serde(default)]
    policies: Vec<Policy>,
    name: Option<String>,
    app_launcher_visible: Option<bool>,
    allowed_idps: Option<Vec<String>>,
    allow_authenticate_via_warp: Option<bool>,
    auto_redirect_to_identity: Option<bool>,
    options_preflight_bypass: Option<bool>,
    session_duration: Option<String>,
    mfa_config: Option<Value>,
    oauth_configuration: Option<Value>,
    scim_config: Option<Value>,
    enable_binding_cookie: Option<bool>,
    http_only_cookie_attribute: Option<bool>,
    eager_redirect_cookie_setting: Option<bool>,
    same_site_cookie_attribute: Option<String>,
}

#[derive(Serialize)]
pub struct AccessPreview {
    hostname: String,
    protect: Vec<String>,
    public_paths: Vec<String>,
    allowed_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_policy: Option<String>,
    status: &'static str,
    detail: String,
}

fn location_parts(location: &str) -> (&str, &str) {
    let uri = location.trim_start_matches("https://").trim_start_matches("http://");
    uri.split_once('/').unwrap_or((uri, ""))
}

fn overlaps(pattern: &str, host: &str) -> bool {
    let mut pattern = pattern.split('.');
    let mut host = host.split('.');
    loop {
        match (pattern.next(), host.next()) {
            (None, None) => return true,
            (Some(pattern), Some(host)) => {
                let pattern = pattern.to_ascii_lowercase();
                let Some((prefix, suffix)) = pattern.split_once('*') else {
                    if pattern == host {
                        continue;
                    }
                    return false;
                };
                if host.strip_prefix(prefix).is_none_or(|tail| !tail.ends_with(suffix)) {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

fn compare_policy(host: &str, spec: &AccessSpec, apps: &[Application]) -> (&'static str, String) {
    let found: Vec<_> =
        apps.iter().filter(|app| app.locations().any(|location| overlaps(location_parts(location).0, host))).collect();
    let Some(id) = &spec.application_id else {
        return match found.as_slice() {
            [] => ("Proposed application", "No existing Cloudflare application covers this hostname.".into()),
            [app] if app.id.is_some() => (
                "Existing application",
                format!("Set application_id to {} to preview adoption.", app.id.as_deref().unwrap_or_default()),
            ),
            _ => ("Conflict", "Overlapping Cloudflare applications need to be resolved before adoption.".into()),
        };
    };
    let [app] = found.as_slice() else {
        return (
            "Conflict",
            "The specified application must be the only Cloudflare application covering this hostname.".into(),
        );
    };
    if app.id.as_ref() != Some(id)
        || app.kind.as_deref() != Some("self_hosted")
        || app.locations().any(|location| !location_parts(location).0.eq_ignore_ascii_case(host))
    {
        return (
            "Conflict",
            "The application ID must refer to a self-hosted application dedicated to this hostname.".into(),
        );
    }
    let [rule] = app.policies.as_slice() else {
        return ("Needs review", "The existing application needs a single Allow policy for comparison.".into());
    };
    let policy_difference = if let Some(id) = spec.policy_id.as_deref() {
        (!rule.id.as_deref().is_some_and(|observed| observed.eq_ignore_ascii_case(id))
            || rule.reusable == Some(false)
            || rule.decision.as_deref() != Some("allow"))
        .then(|| format!("Expected reusable Allow policy {id}."))
    } else {
        inline_policy_difference(rule, &spec.allow_emails)
    };
    let mut protect: Vec<_> = app
        .locations()
        .map(|location| match location_parts(location).1 {
            "" | "*" => "/".to_string(),
            path => format!("/{path}"),
        })
        .collect();
    protect.sort();
    protect.dedup();
    let mut public_paths: Vec<_> = app
        .destinations
        .iter()
        .flatten()
        .flat_map(|dest| dest.overrides.iter())
        .filter(|rule| rule.behavior == "public")
        .map(|rule| rule.path_pattern.as_str())
        .collect();
    public_paths.sort_unstable();
    public_paths.dedup();
    if protect == spec.protect && public_paths == spec.public_paths && policy_difference.is_none() {
        ("Rules match", "The observed paths and policy match this proposal.".into())
    } else {
        (
            "Rules differ",
            format!(
                "Cloudflare currently protects {}. Public paths: {}. {}",
                protect.join(", "),
                if public_paths.is_empty() { "none".into() } else { public_paths.join(", ") },
                policy_difference.as_deref().unwrap_or("The policy matches."),
            ),
        )
    }
}

fn inline_policy_difference(rule: &Policy, allowed: &[String]) -> Option<String> {
    let emails: Option<Vec<_>> = rule
        .include
        .iter()
        .map(|entry| {
            if entry.as_object()?.len() != 1 {
                return None;
            }
            entry.get("email")?.get("email")?.as_str()
        })
        .collect();
    let Some(mut emails) = emails.filter(|emails| {
        !emails.is_empty()
            && rule.reusable != Some(true)
            && rule.decision.as_deref() == Some("allow")
            && rule.require.is_empty()
            && rule.exclude.is_empty()
    }) else {
        return Some("The existing application uses rules beyond an email allowlist.".into());
    };
    emails.sort_unstable();
    if emails == allowed {
        return None;
    }
    let added = allowed.iter().filter(|email| !emails.contains(&email.as_str())).count();
    let removed = emails.iter().filter(|email| !allowed.iter().any(|allowed| allowed == **email)).count();
    Some(format!("Email allowlist: {added} added, {removed} removed."))
}

#[derive(Clone, Deserialize, Serialize)]
struct Destination {
    uri: Option<String>,
    #[serde(default)]
    overrides: Vec<PathOverride>,
}

#[derive(Clone, Deserialize, Serialize)]
struct PathOverride {
    behavior: String,
    path_pattern: String,
}

#[derive(Clone, Deserialize, Serialize)]
struct Policy {
    id: Option<String>,
    account_id: Option<String>,
    decision: Option<String>,
    #[serde(default)]
    include: Vec<Value>,
    #[serde(default)]
    exclude: Vec<Value>,
    #[serde(default)]
    require: Vec<Value>,
    reusable: Option<bool>,
    approval_required: Option<bool>,
    isolation_required: Option<bool>,
    purpose_justification_required: Option<bool>,
    session_duration: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Protection {
    Protected,
    PublicBypass,
    PathScoped,
    NoApplication,
    Unknown,
}

#[derive(Debug, Serialize)]
pub struct RouteStatus {
    status: Protection,
    public_paths: Vec<String>,
}

impl Application {
    fn locations(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match &self.destinations {
            Some(destinations) => Box::new(destinations.iter().filter_map(|d| d.uri.as_deref())),
            None => Box::new(self.domain.iter().chain(&self.self_hosted_domains).map(String::as_str)),
        }
    }

    fn protection(&self) -> Protection {
        if self.policies.iter().any(|p| {
            p.decision.as_deref() == Some("bypass")
                && p.include.iter().any(|r| r.get("everyone").is_some())
                && p.exclude.is_empty()
                && p.require.is_empty()
        }) {
            return Protection::PublicBypass;
        }
        if self.policies.is_empty()
            || self
                .policies
                .iter()
                .any(|p| !matches!(p.decision.as_deref(), Some("allow" | "deny" | "non_identity" | "service_auth")))
        {
            return Protection::Unknown;
        }
        Protection::Protected
    }
}

impl Access {
    pub fn route(&self, host: &str) -> RouteStatus {
        observe(self.applications.lock().unwrap().as_deref(), host)
    }
}

fn host_specificity(matcher: &str, host: &str) -> Option<bool> {
    if matcher.eq_ignore_ascii_case(host) {
        return Some(true);
    }
    let suffix = matcher.strip_prefix("*.")?;
    let label = host.strip_suffix(suffix)?.strip_suffix('.')?;
    (!label.is_empty() && !label.contains('.') && !label.contains('*')).then_some(false)
}

fn observe(apps: Option<&[Application]>, host: &str) -> RouteStatus {
    let Some(apps) = apps else { return RouteStatus { status: Protection::Unknown, public_paths: Vec::new() } };
    let mut matches = BTreeMap::new();
    for app in apps {
        for location in app.locations() {
            let (pattern, path) = location_parts(location);
            let Some(exact) = host_specificity(pattern, host) else { continue };
            let path = match path {
                "" | "*" => "/".to_string(),
                path => format!("/{path}"),
            };
            add_match(&mut matches, path.clone(), exact, app.protection());
            if let Some(dest) = app.destinations.iter().flatten().find(|d| d.uri.as_deref() == Some(location)) {
                for rule in &dest.overrides {
                    if rule.behavior == "public"
                        && rule.path_pattern.starts_with('/')
                        && (path == "/" || rule.path_pattern.starts_with(&format!("{}/", path.trim_end_matches('/'))))
                    {
                        add_match(&mut matches, rule.path_pattern.clone(), exact, Protection::PublicBypass);
                    }
                }
            }
        }
    }
    let root = matches.remove("/").map(|(_, status)| status);
    let status = root.unwrap_or(if matches.is_empty() { Protection::NoApplication } else { Protection::PathScoped });
    let public_paths = matches
        .into_iter()
        .filter_map(|(path, (_, status))| (status == Protection::PublicBypass).then_some(path))
        .collect();
    RouteStatus { status, public_paths }
}

fn add_match(matches: &mut BTreeMap<String, (bool, Protection)>, path: String, exact: bool, protection: Protection) {
    use std::collections::btree_map::Entry;
    match matches.entry(path) {
        Entry::Vacant(e) => {
            e.insert((exact, protection));
        }
        Entry::Occupied(mut e) => {
            let (old_exact, old) = *e.get();
            if exact && !old_exact {
                e.insert((exact, protection));
            } else if exact == old_exact && protection != old {
                e.insert((exact, Protection::Unknown));
            }
        }
    }
}

async fn inventory(ctx: &Ctx, config: &Config) -> Result<(String, Vec<Application>)> {
    let api = Api::new(ctx, config)?;
    let account = match config
        .cloudflare_account
        .clone()
        .or_else(|| ctx.state(|s| s.tunnel.as_ref().map(|t| t.account.clone())))
        .filter(|a| !a.is_empty())
    {
        Some(a) => a,
        None => tunnel::account(&api, config).await?,
    };
    let apps = inventory_in_account(&api, &account).await?;
    Ok((account, apps))
}

async fn inventory_in_account(api: &Api<'_>, account: &str) -> Result<Vec<Application>> {
    let mut apps = Vec::new();
    for page in 1..=100 {
        let batch: Vec<Application> = api
            .get(&format!("/accounts/{account}/access/apps?per_page=100&page={page}"))
            .await
            .context("listing Access applications (the token needs Access: Apps and Policies Read)")?;
        let last = batch.len() < 100;
        apps.extend(batch);
        if last {
            return Ok(apps);
        }
    }
    bail!("the Access application inventory exceeded 100 pages")
}

async fn team(ctx: &Ctx, config: &Config, account: &str) -> Result<String> {
    let org: Org = Api::new(ctx, config)?.get(&format!("/accounts/{account}/access/organizations")).await.context(
        "reading the Access team (the token needs Access: Organizations, Identity Providers, and Groups Read)",
    )?;
    Ok(org.auth_domain)
}

/// Whether an Access application domain covers the dashboard at `/`. Path-scoped applications,
/// like the bypass ones for path apps, do not.
fn covers(app_domain: &str, domain: &str) -> bool {
    let d = app_domain.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/');
    d.eq_ignore_ascii_case(domain) || d.strip_suffix("/*").is_some_and(|d| d.eq_ignore_ascii_case(domain))
}

/// The Access token on a request, if any.
pub fn token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(HEADER)
        .and_then(|h| h.to_str().ok())
        .or_else(|| session::cookies(headers).find(|(n, _)| *n == COOKIE).map(|(_, v)| v))
}

/// Check a token and return who it was issued to.
pub async fn verify(ctx: &Ctx, team: &str, aud: &[String], token: &str) -> Result<String> {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        bail!("not a JWT");
    };
    let header: Value = serde_json::from_slice(&b64.decode(h)?)?;
    if header["alg"] != "RS256" {
        bail!("unexpected algorithm {}", header["alg"]);
    }
    let kid = header["kid"].as_str().context("no key id")?;
    let (n, e) = key(ctx, team, kid).await?;
    let sig = b64.decode(s)?;
    ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, format!("{h}.{p}").as_bytes(), &sig)
        .map_err(|_| anyhow::anyhow!("bad signature"))?;
    let claims: Value = serde_json::from_slice(&b64.decode(p)?)?;
    check_claims(&claims, team, aud, now())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

fn check_claims(claims: &Value, team: &str, aud: &[String], now: u64) -> Result<String> {
    if claims["iss"].as_str() != Some(&format!("https://{team}")) {
        bail!("issued by {}", claims["iss"]);
    }
    let auds: Vec<&str> = match &claims["aud"] {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if !auds.iter().any(|a| aud.iter().any(|w| w == a)) {
        bail!("issued for another application");
    }
    // A minute of leeway for clock drift.
    if claims["exp"].as_u64().is_none_or(|exp| exp + 60 < now) {
        bail!("expired");
    }
    if claims["nbf"].as_u64().is_some_and(|nbf| nbf > now + 60) {
        bail!("not valid yet");
    }
    claims["email"]
        .as_str()
        .filter(|e| !e.is_empty())
        .or_else(|| claims["common_name"].as_str())
        .map(str::to_string)
        .context("no email or service token name")
}

async fn key(ctx: &Ctx, team: &str, kid: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let mut keys = ctx.access.keys.lock().await;
    let stale = keys.team != team || keys.fetched.is_none_or(|t| t.elapsed() > KEYS_FOR);
    let unknown = !keys.by_kid.contains_key(kid) && keys.fetched.is_none_or(|t| t.elapsed() > REFETCH_AFTER);
    if stale || unknown {
        *keys = fetch_keys(ctx, team).await?;
    }
    keys.by_kid.get(kid).cloned().context("signed with an unknown key")
}

async fn fetch_keys(ctx: &Ctx, team: &str) -> Result<Keys> {
    #[derive(Deserialize)]
    struct Jwks {
        keys: Vec<Jwk>,
    }
    #[derive(Deserialize)]
    struct Jwk {
        kid: String,
        kty: String,
        n: String,
        e: String,
    }
    let jwks: Jwks = ctx
        .http
        .get(format!("https://{team}/cdn-cgi/access/certs"))
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
        .context("Access signing keys")?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let by_kid = jwks
        .keys
        .into_iter()
        .filter(|k| k.kty == "RSA")
        .filter_map(|k| Some((k.kid, (b64.decode(k.n).ok()?, b64.decode(k.e).ok()?))))
        .collect();
    Ok(Keys { team: team.into(), by_kid, fetched: Some(Instant::now()) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::{Application, Protection, observe};
    use serde_json::json;

    #[test]
    fn domains() {
        assert!(covers("automata.example.com", "automata.example.com"));
        assert!(covers("Automata.example.com/", "automata.example.com"));
        assert!(covers("automata.example.com/*", "automata.example.com"));
        assert!(!covers("automata.example.com/a*", "automata.example.com"));
        assert!(!covers("other.example.com", "automata.example.com"));
    }

    #[test]
    fn observing_a_protected_route_keeps_public_exceptions() {
        let apps: Vec<Application> = serde_json::from_value(json!([
            {"destinations":[{"uri":"usagi.example.org","overrides":[{"behavior":"public","path_pattern":"/icon.svg"}]}],
             "domain":"stale.example.org","policies":[{"decision":"allow"}]},
            {"domain":"usagi.example.org/api","policies":[{"decision":"bypass","include":[{"everyone":{}}]}]},
            {"domain":"usagi.example.org/providers","policies":[{"decision":"bypass","include":[{"everyone":{}}]}]},
            {"domain":"*.example.org","policies":[{"decision":"non_identity"}]},
        ])).unwrap();
        let result = observe(Some(&apps), "usagi.example.org");
        assert_eq!(result.status, Protection::Protected);
        assert_eq!(result.public_paths, ["/api", "/icon.svg", "/providers"]);
        assert_eq!(observe(Some(&apps), "deep.a.example.org").status, Protection::NoApplication);
        assert_eq!(observe(None, "usagi.example.org").status, Protection::Unknown);
        assert_eq!(observe(Some(&apps), "another.example.org").status, Protection::Protected);
    }

    #[test]
    fn preview_requires_an_explicit_id_and_flags_overlapping_apps() {
        let id = "12f3c9a0-3333-4444-5555-000000000001";
        let mut proposal = AccessSpec {
            allow_emails: vec!["owner@example.org".into()],
            policy_id: None,
            protect: vec!["/".into()],
            public_paths: vec!["/api".into(), "/api/*".into()],
            application_id: None,
        };
        let apps: Vec<Application> = serde_json::from_value(json!([
            {"id":id,"type":"self_hosted","destinations":[{"uri":"usagi.example.org",
                "overrides":[{"behavior":"public","path_pattern":"/api/*"},{"behavior":"public","path_pattern":"/api"}]}],
             "policies":[{"decision":"allow","include":[{"email":{"email":"owner@example.org"}}]}]},
            {"domain":"u*.example.org/admin","policies":[{"decision":"allow"}]}
        ])).unwrap();
        assert_eq!(compare_policy("usagi.example.org", &proposal, &[]).0, "Proposed application");
        assert_eq!(compare_policy("usagi.example.org", &proposal, &apps[..1]).0, "Existing application");
        assert_eq!(compare_policy("usagi.example.org", &proposal, &apps).0, "Conflict");
        proposal.application_id = Some(id.into());
        assert_eq!(compare_policy("usagi.example.org", &proposal, &apps[..1]).0, "Rules match");
        proposal.public_paths.pop();
        let (status, detail) = compare_policy("usagi.example.org", &proposal, &apps[..1]);
        assert_eq!(status, "Rules differ");
        assert!(detail.contains("/api/*"));
        proposal.application_id = Some("12f3c9a0-3333-4444-5555-000000000002".into());
        assert_eq!(compare_policy("usagi.example.org", &proposal, &apps[..1]).0, "Conflict");
    }

    #[test]
    fn claims() {
        let aud = vec!["abc".to_string()];
        let good = json!({ "iss": "https://t.cloudflareaccess.com", "aud": ["abc"], "exp": 2000, "email": "a@b.c" });
        assert_eq!(check_claims(&good, "t.cloudflareaccess.com", &aud, 1000).unwrap(), "a@b.c");
        assert!(check_claims(&good, "t.cloudflareaccess.com", &aud, 2100).is_err(), "expired");
        assert!(check_claims(&good, "evil.cloudflareaccess.com", &aud, 1000).is_err(), "issuer");
        assert!(check_claims(&good, "t.cloudflareaccess.com", &["x".into()], 1000).is_err(), "audience");
        let service = json!({ "iss": "https://t.cloudflareaccess.com", "aud": "abc", "exp": 2000, "email": "", "common_name": "ci" });
        assert_eq!(check_claims(&service, "t.cloudflareaccess.com", &aud, 1000).unwrap(), "ci");
        let early =
            json!({ "iss": "https://t.cloudflareaccess.com", "aud": "abc", "exp": 2000, "nbf": 1500, "email": "a" });
        assert!(check_claims(&early, "t.cloudflareaccess.com", &aud, 1000).is_err(), "not before");
    }
}
