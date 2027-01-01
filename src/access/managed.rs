//! Cloudflare Access applications owned by Automata.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Application, check_existing, inventory, inventory_in_account, location_parts, overlaps};
use crate::config::{AccessSpec, Auth, Config, access_uuid};
use crate::ctx::{Ctx, Outcome, now_ms};
use crate::tunnel::{Api, ApiError, Route};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Owned {
    account: String,
    owner: String,
    id: Option<String>,
    imported_id: Option<String>,
    name: String,
    policy: AccessSpec,
    profile: Profile,
    #[serde(default)]
    retired: bool,
}

impl Owned {
    pub fn active(&self) -> bool {
        !self.retired && self.id.is_some()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Profile {
    launcher: bool,
    idps: Vec<String>,
    warp: bool,
    redirect: bool,
    session: Option<String>,
}

impl Profile {
    fn observed(app: &Application) -> Self {
        let mut idps = app.allowed_idps.clone().unwrap_or_default();
        idps.sort();
        Self {
            launcher: app.app_launcher_visible.unwrap_or(true),
            idps,
            warp: app.allow_authenticate_via_warp.unwrap_or_default(),
            redirect: app.auto_redirect_to_identity.unwrap_or_default(),
            session: app.session_duration.clone(),
        }
    }

    fn new_app() -> Self {
        Self { session: Some("24h".into()), ..Self::default() }
    }
}

#[derive(Clone, Default, Serialize)]
pub struct Status {
    pub checked_at: Option<i64>,
    pub problem: Option<String>,
}

#[derive(Default)]
pub struct Plan {
    account: String,
    managed: bool,
    /// Why nothing can be applied.
    problem: Option<String>,
    /// Hostnames that belong to one app, by that app. A conflict on one holds only its app.
    owners: BTreeMap<String, String>,
    /// Why one app's hostname cannot be applied.
    conflicts: BTreeMap<String, String>,
    observed_apps: BTreeMap<String, Application>,
    shared_policies: BTreeMap<String, SharedPolicy>,
    missing_policies: BTreeSet<String>,
    steps: Vec<Step>,
}

struct Step {
    host: String,
    owned: Owned,
    op: Operation,
    repair: bool,
}

#[derive(PartialEq)]
enum Operation {
    Create,
    Adopt,
    Update,
    Recover,
    Retire,
    Delete,
}

pub enum Phase {
    RepairsOnly,
    BeforeRoutes,
    AfterRoutes,
}

#[derive(Deserialize, PartialEq)]
struct SharedPolicy {
    id: String,
    decision: String,
    account_id: Option<String>,
    reusable: Option<bool>,
    updated_at: Option<String>,
    #[serde(default)]
    include: Vec<Value>,
    #[serde(default)]
    require: Vec<Value>,
    #[serde(default)]
    exclude: Vec<Value>,
}

async fn shared_policy(api: &Api<'_>, account: &str, id: &str) -> Result<Option<SharedPolicy>> {
    ensure!(access_uuid(id), "invalid reusable Access policy ID");
    let policy: SharedPolicy = match api.get(&format!("/accounts/{account}/access/policies/{id}")).await {
        Ok(policy) => policy,
        Err(e) if e.downcast_ref::<ApiError>().is_some_and(|e| e.status == StatusCode::NOT_FOUND) => return Ok(None),
        Err(e) => return Err(e.context(format!("reading reusable Access policy {id}"))),
    };
    Ok((policy.id.eq_ignore_ascii_case(id)
        && policy.decision == "allow"
        && policy.reusable != Some(false)
        && policy.account_id.as_deref().is_none_or(|owner| owner == account))
    .then_some(policy))
}

impl Plan {
    pub fn blocked(&self) -> bool {
        self.problem.is_some()
    }

    /// Whether this hostname must stay as it is.
    pub fn held(&self, host: &str) -> bool {
        self.conflicts.contains_key(host)
    }

    /// What holds each app, by app.
    pub fn held_apps(&self) -> BTreeMap<&str, String> {
        let mut apps = BTreeMap::<&str, String>::new();
        for (host, detail) in &self.conflicts {
            let text = apps.entry(self.owners[host].as_str()).or_default();
            text.push_str(&format!(
                "{}Cloudflare Access for {host}: {detail}",
                if text.is_empty() { "" } else { "\n" }
            ));
        }
        apps
    }

    fn conflict(&mut self, host: &str, detail: impl std::fmt::Display) {
        if self.owners.contains_key(host) {
            self.conflicts.entry(host.into()).or_insert_with(|| detail.to_string());
        } else {
            self.problem.get_or_insert_with(|| format!("{host}: {detail}"));
        }
    }

    fn step(&mut self, host: &str, owned: Owned, op: Operation, repair: bool) {
        self.steps.push(Step { host: host.into(), owned, op, repair });
    }
}

fn plain(spec: &AccessSpec) -> AccessSpec {
    AccessSpec { application_id: None, ..spec.clone() }
}

fn safe_account(account: &str) -> bool {
    account.len() == 32 && account.bytes().all(|b| b.is_ascii_hexdigit())
}

fn dedicated(host: &str, app: &Application) -> bool {
    app.kind.as_deref() == Some("self_hosted")
        && app.locations().next().is_some()
        && app.locations().all(|uri| location_parts(uri).0.eq_ignore_ascii_case(host))
        && app.destinations.iter().flatten().all(|d| d.uri.is_some())
}

fn live_matches(host: &str, owned: &Owned, app: &Application) -> bool {
    let spec = &owned.policy;
    matches!(&app.id, Some(id) if access_uuid(id))
        && dedicated(host, app)
        && app.name.as_deref() == Some(&owned.name)
        && check_existing(host, spec, app).is_ok()
        && app.destinations.iter().flatten().all(|dest| {
            let (_, path) = location_parts(dest.uri.as_deref().unwrap_or_default());
            dest.overrides.iter().all(|rule| rule.behavior == "public" && within(&rule.path_pattern, path))
        })
        && app.options_preflight_bypass != Some(true)
        && app.mfa_config.is_none()
        && app.oauth_configuration.is_none()
        && app.scim_config.is_none()
        && app.enable_binding_cookie != Some(true)
        && app.http_only_cookie_attribute != Some(false)
        && app.eager_redirect_cookie_setting != Some(false)
        && app.same_site_cookie_attribute.as_deref().is_none_or(str::is_empty)
        && app.policies.iter().all(|policy| policy.account_id.as_deref().is_none_or(|account| account == owned.account))
        && Profile::observed(app) == owned.profile
}

fn within(path: &str, destination_path: &str) -> bool {
    destination_path.is_empty()
        || destination_path == "*"
        || path
            .strip_prefix('/')
            .and_then(|path| path.strip_prefix(destination_path))
            .is_some_and(|rest| rest.starts_with('/'))
}

fn payload(host: &str, owned: &Owned) -> Value {
    let destinations: Vec<_> = owned
        .policy
        .protect
        .iter()
        .map(|path| {
            let subpath = if path == "/" { "" } else { path };
            let overrides: Vec<_> = owned
                .policy
                .public_paths
                .iter()
                .filter(|p| within(p, subpath.trim_start_matches('/')))
                .map(|path| json!({"behavior":"public","path_pattern":path}))
                .collect();
            json!({"type":"public","uri":format!("{host}{subpath}"),"overrides":overrides})
        })
        .collect();
    let policies = json!([{"id":owned.policy.policy_id,"account_id":owned.account,"precedence":1}]);
    let mut body = json!({
        "type":"self_hosted", "name":owned.name, "domain":destinations[0]["uri"], "destinations":destinations,
        "app_launcher_visible":owned.profile.launcher, "allowed_idps":owned.profile.idps,
        "allow_authenticate_via_warp":owned.profile.warp, "auto_redirect_to_identity":owned.profile.redirect,
        "options_preflight_bypass":false,
        "policies":policies
    });
    if let Some(session) = &owned.profile.session {
        body["session_duration"] = json!(session);
    }
    body
}

fn evaluate(
    plan: &mut Plan,
    host: &str,
    owner: &str,
    desired: &AccessSpec,
    owned: Option<&Owned>,
    apps: &[Application],
) {
    let covering: Vec<_> =
        apps.iter().filter(|app| app.locations().any(|loc| overlaps(location_parts(loc).0, host))).collect();
    let live = match covering.as_slice() {
        [] => None,
        [app] if dedicated(host, app) => Some(*app),
        _ => {
            return plan.conflict(host, "An overlapping or shared Cloudflare application covers this hostname.");
        }
    };
    let target = plain(desired);
    if let Some(owned) = owned {
        if owned.account != plan.account
            || owned.owner != owner
            || (desired.application_id.is_some()
                && desired.application_id != owned.id
                && desired.application_id != owned.imported_id)
        {
            return plan
                .conflict(host, "The configured account, app, or application ID differs from the ownership record.");
        }
        if let Some(app) = live {
            if owned.id.is_none() {
                if live_matches(host, owned, app) {
                    let found = Owned { id: app.id.clone(), ..owned.clone() };
                    plan.step(host, found, Operation::Recover, true);
                } else {
                    plan.conflict(host, "The pending creation does not match the application found in Cloudflare.");
                }
                return;
            }
            if owned.id != app.id {
                return plan.conflict(host, "Cloudflare returned a different application ID for this hostname.");
            }
        } else if owned.id.is_none() {
            return plan.conflict(host, "Cloudflare did not confirm the previous create attempt. Verify it in Cloudflare before clearing the pending record.");
        } else if apps.iter().any(|app| app.id == owned.id) {
            return plan.conflict(host, "The owned application now covers a different hostname.");
        }

        // A record without a policy predates shared policies, so there is nothing to restore first.
        let replacing_missing_policy = owned.policy.policy_id != target.policy_id
            && (owned.policy.policy_id.is_empty() || plan.missing_policies.contains(&owned.policy.policy_id));
        if !owned.retired && !replacing_missing_policy {
            match live {
                Some(app) if !live_matches(host, owned, app) => {
                    plan.step(host, owned.clone(), Operation::Update, true);
                    return;
                }
                None => {
                    plan.step(host, owned.clone(), Operation::Create, true);
                    return;
                }
                _ => {}
            }
        }
        if owned.retired || owned.policy != target {
            if let Some(app) = live {
                plan.observed_apps.insert(host.into(), app.clone());
            }
            let next = Owned { policy: target, retired: false, ..owned.clone() };
            let op = if live.is_some() { Operation::Update } else { Operation::Create };
            plan.step(host, next, op, false);
        }
        return;
    }

    let record = Owned {
        account: plan.account.clone(),
        owner: owner.into(),
        id: None,
        imported_id: desired.application_id.clone(),
        name: String::new(),
        policy: target,
        profile: Profile::new_app(),
        retired: false,
    };
    match (live, &desired.application_id) {
        (None, None) => plan.step(host, record, Operation::Create, false),
        (Some(app), Some(id)) if app.id.as_ref() == Some(id) => {
            if app.options_preflight_bypass == Some(true) {
                return plan
                    .conflict(host, "Disable the existing CORS preflight bypass before adopting this application.");
            }
            if let Err(difference) = check_existing(host, desired, app) {
                return plan.conflict(host, difference);
            }
            let Some(name) = app.name.clone() else {
                return plan.conflict(host, "The existing application has no name.");
            };
            let record = Owned { name, id: Some(id.clone()), profile: Profile::observed(app), ..record };
            if !live_matches(host, &record, app) {
                return plan.conflict(host, "The existing application uses settings this release cannot reconcile.");
            }
            plan.observed_apps.insert(host.into(), app.clone());
            plan.step(host, record, Operation::Adopt, false);
        }
        (Some(_), Some(_)) => {
            plan.conflict(host, "The application ID differs from the application that covers this hostname.");
        }
        (Some(app), None) => match &app.id {
            Some(found) => plan.conflict(host, format!("Set application_id to {found} to adopt it.")),
            None => plan.conflict(host, "An existing Cloudflare application without an ID covers this hostname."),
        },
        (None, Some(_)) => plan.conflict(host, "The application ID was not found for this hostname."),
    }
}

pub async fn hold_unverified_routes(ctx: &Ctx, config: &Config) -> Result<()> {
    if rate_limited(ctx) {
        return Ok(());
    }
    let (owned, routes) = ctx.state(|s| (s.managed_access.clone(), s.route_specs.clone()));
    let Some(mut routes) = routes else {
        return Ok(());
    };
    if owned.values().all(|record| !record.active()) {
        return Ok(());
    }
    let (account, apps) = inventory(ctx, config).await?;
    ensure!(safe_account(&account), "invalid Cloudflare account ID");
    let api = Api::new(ctx, config)?;
    let mut verified_policies = BTreeMap::new();
    let mut changed = false;
    for route in &mut routes {
        if config.dashboard.domain.as_deref() == Some(&route.hostname) {
            continue;
        }
        let Some(record) = owned
            .get(&route.hostname)
            .filter(|record| record.active() && record.account == account && !record.policy.policy_id.is_empty())
        else {
            continue;
        };
        let covering: Vec<_> = apps
            .iter()
            .filter(|app| app.locations().any(|loc| overlaps(location_parts(loc).0, &route.hostname)))
            .collect();
        let mut verified =
            matches!(covering.as_slice(), [app] if app.id == record.id && live_matches(&route.hostname, record, app));
        if verified {
            let id = record.policy.policy_id.as_str();
            if let std::collections::btree_map::Entry::Vacant(entry) = verified_policies.entry(id) {
                let verified = match shared_policy(&api, &account, id).await {
                    Ok(policy) => policy.is_some(),
                    Err(error) => {
                        backoff(ctx, &error);
                        tracing::warn!("checking Access for {}: {error:#}", route.hostname);
                        continue;
                    }
                };
                entry.insert(verified);
            }
            verified = verified_policies[id];
        }
        if !verified && route.service != "http_status:503" {
            route.service = "http_status:503".into();
            changed = true;
        }
    }
    if changed {
        crate::tunnel::sync(ctx, &api, &routes).await.context("pausing routes with unverified Access protection")?;
    }
    Ok(())
}

pub async fn plan(ctx: &Ctx, config: &Config, routes: &[Route]) -> Plan {
    let proposals: BTreeMap<_, _> = config
        .apps
        .iter()
        .flat_map(|app| app.access.iter().map(|(host, spec)| (host.as_str(), (app.name.as_str(), spec))))
        .collect();
    let owned = ctx.state(|s| s.managed_access.clone());
    let mut plan = Plan::default();
    if proposals.is_empty() && owned.values().all(|r| r.retired) {
        return plan;
    }
    plan.managed = true;
    let read = if rate_limited(ctx) {
        Err(anyhow::anyhow!("Cloudflare rate limited Access reconciliation. Waiting to retry."))
    } else {
        inventory(ctx, config).await
    };
    let (account, apps) = match read {
        Ok(value) => value,
        Err(error) => {
            backoff(ctx, &error);
            plan.problem = Some(format!("{error:#}"));
            return plan;
        }
    };
    let previous = ctx.config();
    let is_dashboard = |host: &str| {
        config.dashboard.domain.as_deref() == Some(host)
            || previous.as_ref().and_then(|c| c.dashboard.domain.as_deref()) == Some(host)
    };
    if !safe_account(&account) {
        plan.problem = Some("Invalid Cloudflare account ID.".into());
        return plan;
    }
    plan.account = account;
    // A hostname that only one app has anything to do with. The dashboard's is shared by all.
    let routed = config.apps.iter().flat_map(|app| app.domains.iter().map(|d| (d.host.clone(), app.name.clone())));
    let invalid = owned.iter().filter(|(_, record)| config.invalid.contains_key(&record.owner));
    plan.owners = routed
        .chain(invalid.map(|(host, record)| (host.clone(), record.owner.clone())))
        .filter(|(host, _)| !is_dashboard(host))
        .collect();
    let released: BTreeSet<_> = config.apps.iter().flat_map(|app| &app.unmanaged).collect();
    let ids: BTreeSet<_> = proposals
        .iter()
        .flat_map(|(host, (_, spec))| {
            [Some(spec.policy_id.as_str()), owned.get(*host).map(|record| record.policy.policy_id.as_str())]
        })
        .flatten()
        .filter(|id| !id.is_empty())
        .collect();
    let mut errors = BTreeMap::new();
    if !ids.is_empty() {
        let api = Api::new(ctx, config);
        for id in ids {
            let policy = match &api {
                Ok(api) => shared_policy(api, &plan.account, id).await,
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            match policy {
                Ok(Some(policy)) => {
                    plan.shared_policies.insert(id.to_string(), policy);
                }
                Ok(None) => {
                    plan.missing_policies.insert(id.to_string());
                }
                Err(error) => {
                    backoff(ctx, &error);
                    errors.insert(id, format!("{error:#}"));
                }
            }
        }
    }
    for (host, (owner, spec)) in &proposals {
        if is_dashboard(host) {
            plan.conflict(host, "Access management excludes the Automata dashboard hostname.");
        } else if plan.missing_policies.contains(&spec.policy_id) {
            let id = &spec.policy_id;
            plan.conflict(host, format!("Reusable Allow policy {id} was not found in this Cloudflare account."));
        } else if let Some(error) = errors.get(spec.policy_id.as_str()) {
            plan.conflict(host, error);
        } else {
            evaluate(&mut plan, host, owner, spec, owned.get(*host), &apps);
        }
    }
    for (host, record) in owned.iter().filter(|(host, r)| !r.retired && !proposals.contains_key(host.as_str())) {
        if is_dashboard(host) {
            plan.conflict(host, "Access management excludes the Automata dashboard hostname.");
        } else if released.contains(host) {
            plan.step(host, record.clone(), Operation::Retire, false);
        } else if config.invalid.contains_key(&record.owner) {
            // The app keeps its running routes, and their protection, until its config is fixed.
            evaluate(&mut plan, host, &record.owner, &record.policy, Some(record), &apps);
        } else if routes.iter().any(|route| overlaps(&route.hostname, host)) {
            evaluate(&mut plan, host, &record.owner, &record.policy, Some(record), &apps);
            plan.conflict(
                host,
                "This route lost its access settings. Restore them, or write `access: false` to stop managing the Access application.",
            );
        } else if record.account != plan.account {
            plan.conflict(
                host,
                "The Cloudflare account has changed. Restore the original account before retiring this route.",
            );
        } else if !config.invalid.is_empty() {
            // An incomplete config read must never delete Access applications.
        } else {
            let created_by_automata = record.imported_id.is_none()
                && record.id.is_some()
                && record.name.starts_with(&format!("Automata {host} "));
            let live_app = record.id.as_ref().and_then(|id| apps.iter().find(|app| app.id.as_ref() == Some(id)));
            match (created_by_automata, live_app) {
                (true, Some(app)) if live_matches(host, record, app) => {
                    plan.observed_apps.insert(host.into(), app.clone());
                    plan.step(host, record.clone(), Operation::Delete, false);
                }
                (true, Some(_)) => {
                    tracing::warn!(
                        "keeping Cloudflare Access application for {host}: it no longer matches the ownership record"
                    );
                    plan.step(host, record.clone(), Operation::Retire, false);
                }
                _ => {
                    plan.step(host, record.clone(), Operation::Retire, false);
                }
            }
        }
    }
    if config.dashboard.auth == Auth::Open && config.dashboard.domain.is_some() {
        plan.problem.get_or_insert_with(|| {
            "Access changes require a signed-in dashboard when it has a public hostname.".into()
        });
    }
    plan
}

impl Plan {
    pub fn publish(&self, ctx: &Ctx, problem: Option<String>) {
        let mut status = ctx.access.management.lock().unwrap();
        if !self.managed && problem.is_none() {
            *status = Status::default();
            return;
        }
        let problem = problem.or_else(|| self.problem.clone());
        if problem.is_none() {
            status.checked_at = Some(now_ms());
        }
        status.problem = problem;
    }

    /// Apply the steps of one phase. A step that fails holds its app and leaves the others alone.
    pub async fn apply(&mut self, ctx: &Ctx, config: &Config, phase: Phase) -> Result<()> {
        let steps = std::mem::take(&mut self.steps);
        let mut result = Ok(());
        for step in &steps {
            let wanted = match phase {
                Phase::RepairsOnly => step.repair,
                Phase::BeforeRoutes => {
                    step.repair || (!matches!(step.op, Operation::Retire | Operation::Delete) && !self.held(&step.host))
                }
                Phase::AfterRoutes => matches!(step.op, Operation::Retire | Operation::Delete),
            };
            if !wanted {
                continue;
            }
            let applied = async {
                ensure!(!rate_limited(ctx), "Cloudflare rate limited Access changes. Waiting to retry.");
                let expected = self.observed_apps.get(&step.host);
                let policy = self.shared_policies.get(&step.owned.policy.policy_id);
                apply_step(ctx, &Api::new(ctx, config)?, step, expected, policy).await
            };
            if let Err(error) = applied.await {
                backoff(ctx, &error);
                self.conflict(&step.host, format!("{error:#}"));
                if result.is_ok() {
                    result = Err(error.context(format!("Access {}", step.host)));
                }
            }
        }
        self.steps = steps;
        result
    }
}

fn rate_limited(ctx: &Ctx) -> bool {
    ctx.access.retry_at.lock().unwrap().is_some_and(|at| at > std::time::Instant::now())
}

pub async fn repair_last(ctx: &Ctx, config: &Config) {
    if config.secrets.cloudflare_token.is_none() || rate_limited(ctx) {
        return;
    }
    let owned = ctx.state(|s| s.managed_access.clone());
    if owned.values().all(|record| record.retired) {
        return;
    }
    let (account, apps) = match inventory(ctx, config).await {
        Ok(value) => value,
        Err(error) => {
            backoff(ctx, &error);
            ctx.access.management.lock().unwrap().problem = Some(format!("{error:#}"));
            return;
        }
    };
    let mut plan = Plan { account, managed: true, ..Plan::default() };
    for (host, record) in owned.iter().filter(|(_, record)| !record.retired) {
        if config.dashboard.domain.as_deref() == Some(host) {
            plan.conflict(host, "Access management excludes the Automata dashboard hostname.");
            continue;
        }
        evaluate(&mut plan, host, &record.owner, &record.policy, Some(record), &apps);
    }
    let result = plan.apply(ctx, config, Phase::RepairsOnly).await;
    plan.publish(ctx, result.err().map(|error| format!("{error:#}")));
}

async fn persist(ctx: &Ctx, host: &str, next: Option<Owned>) -> Result<()> {
    let previous = ctx.state(|s| match next {
        Some(record) => s.managed_access.insert(host.into(), record),
        None => s.managed_access.remove(host),
    });
    if ctx.save_state().await {
        return Ok(());
    }
    ctx.state(|s| match previous {
        Some(record) => {
            s.managed_access.insert(host.into(), record);
        }
        None => {
            s.managed_access.remove(host);
        }
    });
    bail!("could not save Access ownership");
}

async fn apply_step(
    ctx: &Ctx,
    api: &Api<'_>,
    step: &Step,
    expected: Option<&Application>,
    expected_policy: Option<&SharedPolicy>,
) -> Result<()> {
    let host = &step.host;
    let mut owned = step.owned.clone();
    ensure!(safe_account(&owned.account), "invalid Cloudflare account ID");
    let path = format!("/accounts/{}/access/apps", owned.account);
    if !matches!(step.op, Operation::Retire | Operation::Delete) {
        let apps = inventory_in_account(api, &owned.account).await?;
        let covers_host = |app: &Application| app.locations().any(|loc| overlaps(location_parts(loc).0, host));
        let covering: Vec<_> = apps.iter().filter(|app| covers_host(app)).collect();
        if step.op == Operation::Create {
            ensure!(
                covering.is_empty()
                    && owned.id.as_ref().is_none_or(|id| !apps.iter().any(|app| app.id.as_ref() == Some(id))),
                "a Cloudflare application appeared or moved after planning"
            );
        } else {
            ensure!(
                matches!(covering.as_slice(), [app] if app.id == owned.id && dedicated(host, app)),
                "Cloudflare application ownership changed after planning"
            );
            if let Some(expected) = expected {
                ensure!(
                    serde_json::to_value(expected)? == serde_json::to_value(covering[0])?,
                    "Access changed after planning"
                );
            }
        }
        if !owned.policy.policy_id.is_empty() {
            let id = owned.policy.policy_id.as_str();
            let current = shared_policy(api, &owned.account, id)
                .await?
                .with_context(|| format!("reusable Allow policy {id} is unavailable"))?;
            ensure!(
                expected_policy.is_none_or(|expected| expected == &current),
                "reusable Access policy changed after planning"
            );
        }
    }
    let activity = match step.op {
        Operation::Adopt | Operation::Recover => {
            let id = owned.id.as_deref().context("missing application ID")?;
            let found: Application = api.get(&format!("{path}/{id}")).await?;
            ensure!(live_matches(host, &owned, &found), "Access changed after planning");
            persist(ctx, host, Some(owned.clone())).await?;
            "access_adopt"
        }
        Operation::Create => {
            let previous = ctx.state(|s| s.managed_access.get(host).cloned());
            let mut nonce = [0; 12];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut nonce)
                .map_err(|_| anyhow::anyhow!("could not generate Access ownership marker"))?;
            owned.name = format!("Automata {host} {}", hex::encode(nonce));
            owned.id = None;
            persist(ctx, host, Some(owned.clone())).await?;
            let response: Result<Application> = api.call(Method::POST, &path, Some(payload(host, &owned))).await;
            let app = match response {
                Ok(app) => app,
                Err(error) => {
                    if error.downcast_ref::<ApiError>().is_some_and(|e| {
                        e.status.is_client_error()
                            && !matches!(e.status, StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT)
                    }) {
                        persist(ctx, host, previous).await?;
                    }
                    return Err(error);
                }
            };
            owned.id = app.id.filter(|id| access_uuid(id));
            let id = owned.id.as_deref().context("Cloudflare did not return the created application ID")?;
            let found: Application = api.get(&format!("{path}/{id}")).await?;
            ensure!(live_matches(host, &owned, &found), "Cloudflare did not confirm created policy");
            persist(ctx, host, Some(owned.clone())).await?;
            if step.repair { "access_repair" } else { "access_apply" }
        }
        Operation::Update => {
            let id = owned.id.as_ref().context("missing application ID")?;
            let endpoint = format!("{path}/{id}");
            let current: Application = api.get(&endpoint).await?;
            ensure!(current.id.as_ref() == Some(id) && dedicated(host, &current), "application ownership changed");
            if let Some(expected) = expected {
                ensure!(
                    serde_json::to_value(expected)? == serde_json::to_value(&current)?,
                    "Access changed after planning"
                );
            }
            let _: Application = api.call(Method::PUT, &endpoint, Some(payload(host, &owned))).await?;
            let verified: Application = api.get(&endpoint).await?;
            ensure!(live_matches(host, &owned, &verified), "Cloudflare did not confirm updated policy");
            persist(ctx, host, Some(owned.clone())).await?;
            if step.repair { "access_repair" } else { "access_apply" }
        }
        Operation::Retire => {
            owned.retired = true;
            persist(ctx, host, Some(owned.clone())).await?;
            "access_retire"
        }
        Operation::Delete => {
            ensure!(
                owned.imported_id.is_none() && owned.name.starts_with(&format!("Automata {host} ")),
                "refusing to delete an Access application Automata did not create"
            );
            let id = owned.id.as_deref().context("missing application ID")?;
            if !crate::tunnel::route_and_dns_gone(ctx, api, &owned.account, host).await? {
                tracing::warn!(
                    "keeping Cloudflare Access application for {host}: a route or DNS record is still present"
                );
                owned.retired = true;
                persist(ctx, host, Some(owned.clone())).await?;
                "access_retire"
            } else {
                let endpoint = format!("{path}/{id}");
                match api.get::<Application>(&endpoint).await {
                    Ok(current) => {
                        ensure!(current.id.as_deref() == Some(id), "application ID mismatch");
                        ensure!(
                            live_matches(host, &owned, &current),
                            "Access application no longer matches ownership record"
                        );
                        if let Some(expected) = expected {
                            ensure!(
                                serde_json::to_value(expected)? == serde_json::to_value(&current)?,
                                "Access changed after planning"
                            );
                        }
                        match api.call::<Value>(Method::DELETE, &endpoint, None).await {
                            Ok(_) => {}
                            Err(error)
                                if error
                                    .downcast_ref::<ApiError>()
                                    .is_some_and(|e| e.status == StatusCode::NOT_FOUND) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    Err(error)
                        if error.downcast_ref::<ApiError>().is_some_and(|e| e.status == StatusCode::NOT_FOUND) => {}
                    Err(error) => return Err(error),
                }
                persist(ctx, host, None).await?;
                "access_delete"
            }
        }
    };
    let outcome = Outcome { at: now_ms(), ok: true, message: Some(host.clone()) };
    if let Err(error) = ctx.operations.record_activity(&owned.owner, activity, &outcome) {
        tracing::warn!("recording Access activity: {error:#}");
    }
    *ctx.access.checked.lock().unwrap() = None;
    Ok(())
}

fn backoff(ctx: &Ctx, error: &anyhow::Error) {
    if let Some(error) = error.downcast_ref::<ApiError>()
        && error.status == StatusCode::TOO_MANY_REQUESTS
    {
        let delay = error.retry_after.unwrap_or(Duration::from_secs(60));
        *ctx.access.retry_at.lock().unwrap() = std::time::Instant::now().checked_add(delay);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, body::to_bytes, extract::Request, response::IntoResponse};

    use super::*;
    use crate::config::Env;

    const HOST: &str = "app.example.com";
    const ID: &str = "11111111-1234-1234-1234-123456789012";
    const SHARED: &str = "22222222-1234-1234-1234-123456789012";
    const OTHER: &str = "33333333-1234-1234-1234-123456789012";

    struct TestDir(std::path::PathBuf);

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Default)]
    struct Mock {
        apps: Vec<Value>,
        policies: BTreeMap<String, Value>,
        writes: Vec<Method>,
        lost_create_response: bool,
        deny_updates: bool,
        deny_dns_delete: bool,
        deny_app_delete: bool,
        deny_tunnel_read: bool,
        tunnel: Option<Value>,
        dns: Vec<Value>,
    }

    async fn request(cloud: Arc<Mutex<Mock>>, request: Request) -> axum::response::Response {
        let method = request.method().clone();
        let path = request.uri().path().to_string();
        let query = request.uri().query().map(str::to_string);
        let data = to_bytes(request.into_body(), 100_000).await.unwrap();
        let mut cloud = cloud.lock().unwrap();
        let ok = |result: Value| Json(json!({"success":true,"result":result})).into_response();
        let failed = |status| (status, Json(json!({"success":false,"errors":[{"message":"fixture"}]}))).into_response();
        match (method.clone(), path.as_str()) {
            (Method::GET, p) if p.ends_with("/apps") => ok(json!(cloud.apps)),
            (Method::GET, p) if p.contains("/access/policies/") => cloud
                .policies
                .get(p.rsplit('/').next().unwrap())
                .cloned()
                .map(ok)
                .unwrap_or_else(|| failed(StatusCode::NOT_FOUND)),
            (Method::GET, p) if p.ends_with(ID) => {
                cloud.apps.first().cloned().map(ok).unwrap_or_else(|| failed(StatusCode::NOT_FOUND))
            }
            (Method::POST, p) if p.ends_with("/apps") => {
                cloud.writes.push(Method::POST);
                let app = stored_app(&data, &cloud.policies);
                cloud.apps.push(app.clone());
                if cloud.lost_create_response { failed(StatusCode::BAD_GATEWAY) } else { ok(app) }
            }
            (Method::PUT, p) if p.ends_with(ID) => {
                cloud.writes.push(Method::PUT);
                if cloud.deny_updates {
                    return failed(StatusCode::FORBIDDEN);
                }
                let app = stored_app(&data, &cloud.policies);
                cloud.apps[0] = app.clone();
                ok(app)
            }
            (Method::PUT, p) if p.ends_with("/configurations") => {
                cloud.tunnel = Some(serde_json::from_slice(&data).unwrap());
                ok(json!({}))
            }
            (Method::GET, p) if p.ends_with("/configurations") => {
                if cloud.deny_tunnel_read {
                    failed(StatusCode::INTERNAL_SERVER_ERROR)
                } else {
                    cloud.tunnel.clone().map(ok).unwrap_or_else(|| failed(StatusCode::NOT_FOUND))
                }
            }
            (Method::GET, "/zones") => {
                let name = query.as_deref().and_then(|q| q.split('&').find_map(|p| p.strip_prefix("name=")));
                if name.is_none_or(|n| n == "example.com") { ok(json!([{ "id": "zone" }])) } else { ok(json!([])) }
            }
            (Method::GET, "/zones/zone/dns_records") => {
                let name = query.as_deref().and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("name=")));
                let records: Vec<_> = match name {
                    Some(name) => cloud.dns.iter().filter(|r| r["name"].as_str() == Some(name)).cloned().collect(),
                    None => cloud.dns.clone(),
                };
                ok(json!(records))
            }
            (Method::POST | Method::PUT, p) if p.contains("/dns_records") => {
                cloud.writes.push(method);
                let mut record: Value = serde_json::from_slice(&data).unwrap();
                record["id"] = json!("dns");
                cloud.dns = vec![record.clone()];
                ok(record)
            }
            (Method::DELETE, p) if p.contains("/access/apps/") => {
                cloud.writes.push(Method::DELETE);
                if cloud.deny_app_delete {
                    return failed(StatusCode::FORBIDDEN);
                }
                let id = p.rsplit('/').next().unwrap();
                let before = cloud.apps.len();
                cloud.apps.retain(|app| app["id"].as_str() != Some(id));
                if cloud.apps.len() == before { failed(StatusCode::NOT_FOUND) } else { ok(json!({ "id": id })) }
            }
            (Method::DELETE, p) if p.contains("/dns_records/") => {
                if cloud.deny_dns_delete {
                    failed(StatusCode::FORBIDDEN)
                } else {
                    let id = p.rsplit('/').next().unwrap();
                    cloud.dns.retain(|r| r["id"].as_str() != Some(id));
                    ok(json!({}))
                }
            }
            _ => failed(StatusCode::NOT_FOUND),
        }
    }

    fn stored_app(data: &[u8], policies: &BTreeMap<String, Value>) -> Value {
        let mut app: Value = serde_json::from_slice(data).unwrap();
        app["id"] = json!(ID);
        if let Some(policy) = app["policies"][0]["id"].as_str() {
            assert_eq!(
                app["policies"][0],
                json!({
                    "id":policy, "account_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "precedence":1
                })
            );
            app["policies"] = json!([policies[policy]]);
        }
        app
    }

    /// A config whose one route uses the named policy: `staff` or `admins`.
    fn config(root: &std::path::Path, policy: &str) -> Config {
        let app = root.join("apps/web");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            root.join("automata.yml"),
            format!("tunnel: automata\naccess_policies: {{staff: {SHARED}, admins: {OTHER}}}\n"),
        )
        .unwrap();
        std::fs::write(app.join("automata.yml"), format!(
            "routes:\n  {HOST}:\n   to: web:80\n   access:\n     policy: {policy}\n     protect: [\"/\"]\n     public: [\"/api\", \"/api/*\"]\n"
        )).unwrap();
        let mut config = crate::config::load(root).unwrap();
        config.cloudflare_account = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
        config.secrets.cloudflare_token = Some("fixture-read".into());
        config
    }

    fn allow(cloud: &Mutex<Mock>, id: &str) {
        let policy = json!({"id":id, "name":"Staff", "decision":"allow", "reusable":true});
        cloud.lock().unwrap().policies.insert(id.into(), policy);
    }

    async fn fixture() -> (TestDir, Arc<Ctx>, Arc<Mutex<Mock>>, tokio::task::JoinHandle<()>) {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = TestDir(std::env::temp_dir().join(format!("automata-access-{}-{index}", std::process::id())));
        let mut ctx = Ctx::new(Env {
            data: dir.0.join("data"),
            infra: dir.0.display().to_string(),
            port: 0,
            github_token: None,
            release_repo: String::new(),
        })
        .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Arc::get_mut(&mut ctx).unwrap().cloudflare_test_origin =
            Some(format!("http://{}", listener.local_addr().unwrap()));
        let mock = Arc::new(Mutex::new(Mock::default()));
        let cloud = mock.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().fallback(move |req| request(cloud.clone(), req))).await.unwrap();
        });
        (dir, ctx, mock, task)
    }

    #[tokio::test]
    async fn access_changes_apply_before_routes_and_retire_afterward() {
        let (dir, ctx, cloud, task) = fixture().await;
        allow(&cloud, SHARED);
        allow(&cloud, OTHER);
        let original = config(&dir.0, "staff");
        let routes = [Route { hostname: HOST.into(), service: "http://web:80".into(), dns: false }];
        let mut proposal = plan(&ctx, &original, &routes).await;
        assert!(!proposal.held(HOST));
        proposal.apply(&ctx, &original, Phase::RepairsOnly).await.unwrap();
        assert!(cloud.lock().unwrap().writes.is_empty());
        proposal.apply(&ctx, &original, Phase::BeforeRoutes).await.unwrap();
        let state = std::fs::read(dir.0.join("data/state.json")).unwrap();
        let stored: crate::ctx::State = serde_json::from_slice(&state).unwrap();
        assert_eq!(stored.managed_access[HOST].id.as_deref(), Some(ID));

        let changed = config(&dir.0, "admins");
        let mut proposed = plan(&ctx, &changed, &routes).await;
        cloud.lock().unwrap().apps[0]["policies"] = json!([{"decision":"bypass"}]);
        assert!(proposed.apply(&ctx, &changed, Phase::BeforeRoutes).await.is_err());
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST]);
        let mut repairs = plan(&ctx, &changed, &routes).await;
        assert!(repairs.steps.iter().any(|step| step.repair));
        repairs.apply(&ctx, &changed, Phase::RepairsOnly).await.unwrap();
        let mut proposed = plan(&ctx, &changed, &routes).await;
        proposed.apply(&ctx, &changed, Phase::BeforeRoutes).await.unwrap();
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST, Method::PUT, Method::PUT]);
        let settled = plan(&ctx, &changed, &routes).await;
        assert!(settled.steps.is_empty() && !settled.blocked() && !settled.held(HOST));

        let mut remove = changed;
        remove.apps.clear();
        assert!(plan(&ctx, &remove, &routes).await.blocked(), "keep Access when the route is still live");
        let mut retire = plan(&ctx, &remove, &[]).await;
        assert!(!retire.blocked());
        retire.apply(&ctx, &remove, Phase::BeforeRoutes).await.unwrap();
        assert!(ctx.state(|s| s.managed_access[HOST].active()));
        ctx.state(|state| {
            state.tunnel = Some(crate::ctx::Tunnel {
                id: "fixture".into(),
                account: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "fixture".into(),
                token: String::new(),
            });
            state.route_specs = Some(routes.to_vec());
            state.dns.push(crate::ctx::DnsRecord { zone: "zone".into(), id: "dns".into(), name: HOST.into() });
        });
        let api = Api::new(&ctx, &remove).unwrap();
        cloud.lock().unwrap().deny_dns_delete = true;
        assert!(crate::tunnel::sync(&ctx, &api, &[]).await.is_err());
        assert_eq!(ctx.state(|s| s.dns.len()), 1);
        cloud.lock().unwrap().deny_dns_delete = false;
        crate::tunnel::sync(&ctx, &api, &[]).await.unwrap();
        assert!(ctx.state(|s| s.dns.is_empty()));
        assert_eq!(
            cloud.lock().unwrap().tunnel.as_ref().unwrap()["config"]["ingress"],
            json!([{"service":"http_status:404"}])
        );
        retire.apply(&ctx, &remove, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access.contains_key(HOST)));
        assert!(cloud.lock().unwrap().apps.is_empty(), "removing the app deletes its Automata-created Access app");
        task.abort();
    }

    #[tokio::test]
    async fn delete_guards_keep_adopted_modified_invalid_and_live_apps() {
        let (dir, ctx, cloud, task) = fixture().await;
        allow(&cloud, SHARED);

        // 1. Adopted application_id is never deleted when the app is removed.
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.apps = vec![json!({
                "id": ID,
                "type": "self_hosted",
                "name": "Existing App",
                "domain": HOST,
                "destinations": [{"type":"public","uri":HOST,"overrides":[{"behavior":"public","path_pattern":"/api"},{"behavior":"public","path_pattern":"/api/*"}]}],
                "app_launcher_visible": true,
                "allowed_idps": [],
                "allow_authenticate_via_warp": false,
                "auto_redirect_to_identity": false,
                "options_preflight_bypass": false,
                "policies": [cloud.policies[SHARED]]
            })];
        }
        let mut adopted = config(&dir.0, "staff");
        adopted.apps[0].access.get_mut(HOST).unwrap().application_id = Some(ID.into());
        let routes = [Route { hostname: HOST.into(), service: "http://web:80".into(), dns: false }];
        let mut adopt = plan(&ctx, &adopted, &routes).await;
        adopt.apply(&ctx, &adopted, Phase::BeforeRoutes).await.unwrap();

        let mut remove = adopted.clone();
        remove.apps.clear();
        let mut retire = plan(&ctx, &remove, &[]).await;
        retire.apply(&ctx, &remove, Phase::AfterRoutes).await.unwrap();
        assert_eq!(cloud.lock().unwrap().apps.len(), 1, "adopted app must stay in Cloudflare");
        assert!(!ctx.state(|s| s.managed_access[HOST].active()));

        // Reset state for Automata-created app guard tests.
        ctx.state(|s| s.managed_access.clear());
        cloud.lock().unwrap().apps.clear();
        let created_cfg = config(&dir.0, "staff");
        let mut create = plan(&ctx, &created_cfg, &routes).await;
        create.apply(&ctx, &created_cfg, Phase::BeforeRoutes).await.unwrap();
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);

        // 2. An incomplete config read (any invalid app) must delete nothing,
        //    but must not suppress route-lost or account-changed conflicts.
        let mut invalid = created_cfg.clone();
        invalid.apps.clear();
        invalid.invalid.insert("other".into(), "bad yaml".into());
        let mut blocked_by_invalid = plan(&ctx, &invalid, &[]).await;
        assert!(blocked_by_invalid.steps.is_empty());
        blocked_by_invalid.apply(&ctx, &invalid, Phase::AfterRoutes).await.unwrap();
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);

        let lost_access_with_invalid = plan(&ctx, &invalid, &routes).await;
        assert!(lost_access_with_invalid.blocked(), "unrelated invalid app must not silence lost-access conflict");

        let mut wrong_account_with_invalid = invalid.clone();
        wrong_account_with_invalid.cloudflare_account = Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into());
        let account_conflict_with_invalid = plan(&ctx, &wrong_account_with_invalid, &[]).await;
        assert!(
            account_conflict_with_invalid.blocked(),
            "unrelated invalid app must not silence account-changed conflict"
        );

        // 3. A failed API read returns an error (and keeps the record active to retry),
        //    while a confirmed remaining route, DNS record (exact or wildcard), or differing
        //    tunnel account retires the record and keeps the app without failing.
        let mut clean_remove = created_cfg.clone();
        clean_remove.apps.clear();
        ctx.state(|s| {
            s.tunnel = Some(crate::ctx::Tunnel {
                id: "fixture".into(),
                account: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "fixture".into(),
                token: String::new(),
            });
            s.route_specs = Some(vec![]);
        });
        cloud.lock().unwrap().deny_tunnel_read = true;
        let mut api_err = plan(&ctx, &clean_remove, &[]).await;
        assert!(api_err.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.is_err());
        assert!(ctx.state(|s| s.managed_access[HOST].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);
        cloud.lock().unwrap().deny_tunnel_read = false;

        cloud.lock().unwrap().tunnel = Some(
            json!({"config":{"ingress":[{"hostname":HOST,"service":"http://web:80"},{"service":"http_status:404"}]}}),
        );
        let mut still_routed = plan(&ctx, &clean_remove, &[]).await;
        still_routed.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access[HOST].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);

        // Re-activate ownership for wildcard DNS and tunnel-account checks.
        ctx.state(|s| s.managed_access.get_mut(HOST).unwrap().retired = false);
        cloud.lock().unwrap().tunnel = Some(json!({"config":{"ingress":[{"service":"http_status:404"}]}}));
        cloud.lock().unwrap().dns =
            vec![json!({"id":"dns","type":"CNAME","name":"*.example.com","content":"other.example.net"})];
        let mut wildcard_dns = plan(&ctx, &clean_remove, &[]).await;
        wildcard_dns.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access[HOST].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1, "wildcard DNS keeps the Access app");

        // Deeper wildcard DNS (*.b.example.com) for a.b.example.com also keeps the app.
        let deep_host = "a.b.example.com";
        ctx.state(|s| {
            let mut deep = s.managed_access[HOST].clone();
            deep.retired = false;
            deep.name = format!("Automata {deep_host} 00112233445566778899aabb");
            deep.policy.protect = vec!["/".into()];
            deep.policy.public_paths.clear();
            s.managed_access.insert(deep_host.into(), deep);
        });
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.apps = vec![json!({
                "id": ID,
                "type": "self_hosted",
                "name": format!("Automata {deep_host} 00112233445566778899aabb"),
                "domain": deep_host,
                "destinations": [{"type":"public","uri":deep_host,"overrides":[]}],
                "app_launcher_visible": false,
                "allowed_idps": [],
                "allow_authenticate_via_warp": false,
                "auto_redirect_to_identity": false,
                "options_preflight_bypass": false,
                "session_duration": "24h",
                "policies": [cloud.policies[SHARED]]
            })];
            cloud.dns = vec![json!({"id":"dns","type":"CNAME","name":"*.b.example.com","content":"other.example.net"})];
        }
        let mut deep_wildcard = plan(&ctx, &clean_remove, &[]).await;
        deep_wildcard.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access[deep_host].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1, "deeper wildcard DNS keeps the Access app");

        // Differing tunnel account also retires and keeps the app.
        cloud.lock().unwrap().dns.clear();
        ctx.state(|s| {
            s.managed_access.get_mut(deep_host).unwrap().retired = false;
            s.tunnel.as_mut().unwrap().account = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
        });
        let mut diff_tunnel_acct = plan(&ctx, &clean_remove, &[]).await;
        diff_tunnel_acct.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access[deep_host].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);
        ctx.state(|s| {
            s.managed_access.remove(deep_host);
            s.tunnel.as_mut().unwrap().account = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into();
        });

        // Restore HOST app in mock for steps 4 and 5.
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.apps.clear();
        }
        ctx.state(|s| s.managed_access.remove(HOST));
        let mut recreate = plan(&ctx, &created_cfg, &routes).await;
        recreate.apply(&ctx, &created_cfg, Phase::BeforeRoutes).await.unwrap();

        // 4. Changing the app in Cloudflare between plan and apply aborts deletion.
        cloud.lock().unwrap().dns.clear();
        let mut planned = plan(&ctx, &clean_remove, &[]).await;
        cloud.lock().unwrap().apps[0]["name"] = json!("Changed in Cloudflare");
        assert!(planned.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.is_err());
        assert_eq!(cloud.lock().unwrap().apps.len(), 1);

        // 5. Re-planning when the app no longer matches ownership retires without deleting.
        let mut modified = plan(&ctx, &clean_remove, &[]).await;
        modified.apply(&ctx, &clean_remove, Phase::AfterRoutes).await.unwrap();
        assert_eq!(cloud.lock().unwrap().apps.len(), 1, "modified app is kept in Cloudflare");
        assert!(!ctx.state(|s| s.managed_access[HOST].active()));
        task.abort();
    }

    #[tokio::test]
    async fn a_conflict_holds_only_its_own_app_and_access_false_releases_the_hostname() {
        let (dir, ctx, cloud, task) = fixture().await;
        let write = |app: &str, text: &str| {
            std::fs::create_dir_all(dir.0.join("apps").join(app)).unwrap();
            std::fs::write(dir.0.join("apps").join(app).join("automata.yml"), text).unwrap();
        };
        let load = || {
            let mut config = crate::config::load(&dir.0).unwrap();
            config.cloudflare_account = Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into());
            config.secrets.cloudflare_token = Some("fixture-read".into());
            config
        };
        // The policy of one app does not exist. The other app has nothing to do with it.
        write("api", "routes: {api.example.com: {to: 'api:80', access: admins}}\n");
        config(&dir.0, "staff");
        allow(&cloud, SHARED);
        let config = load();
        let routes = [Route { hostname: HOST.into(), service: "http://web:80".into(), dns: false }];
        let mut first = plan(&ctx, &config, &routes).await;
        assert!(!first.blocked() && !first.held(HOST) && first.held("api.example.com"));
        assert!(first.held_apps()["api"].contains("was not found"));
        first.apply(&ctx, &config, Phase::BeforeRoutes).await.unwrap();
        assert!(ctx.state(|s| s.managed_access[HOST].active()));

        // Leaving `access` out holds the app. An app that no longer loads keeps its protection.
        write("web", &format!("routes: {{{HOST}: 'web:80'}}\n"));
        assert!(plan(&ctx, &load(), &routes).await.held_apps()["web"].contains("access: false"));
        write("web", "nonsense: 1\n");
        let broken = plan(&ctx, &load(), &routes).await;
        assert!(!broken.blocked() && !broken.held(HOST) && broken.steps.is_empty());

        write("web", &format!("routes: {{{HOST}: {{to: 'web:80', access: false}}}}\n"));
        let config = load();
        let mut release = plan(&ctx, &config, &routes).await;
        assert!(!release.blocked() && !release.held(HOST));
        release.apply(&ctx, &config, Phase::AfterRoutes).await.unwrap();
        assert!(!ctx.state(|s| s.managed_access[HOST].active()));
        assert_eq!(cloud.lock().unwrap().apps.len(), 1, "the Cloudflare application itself stays");
        task.abort();
    }

    #[tokio::test]
    async fn shared_policy_applies_by_reference() {
        let (dir, ctx, cloud, task) = fixture().await;
        let mut config = config(&dir.0, "staff");
        let routes = [Route { hostname: HOST.into(), service: "http://web:80".into(), dns: false }];

        assert!(plan(&ctx, &config, &routes).await.held(HOST));
        cloud.lock().unwrap().policies.insert(
            SHARED.into(),
            json!({
                "id":SHARED, "name":"Staff", "decision":"bypass", "reusable":true
            }),
        );
        assert!(plan(&ctx, &config, &routes).await.held(HOST));
        cloud.lock().unwrap().policies.get_mut(SHARED).unwrap()["decision"] = json!("allow");
        let mut proposed = plan(&ctx, &config, &routes).await;
        assert!(!proposed.held(HOST));
        cloud.lock().unwrap().policies.get_mut(SHARED).unwrap()["updated_at"] = json!("2026-12-01T00:00:00Z");
        assert!(proposed.apply(&ctx, &config, Phase::BeforeRoutes).await.is_err());
        assert!(cloud.lock().unwrap().writes.is_empty());

        let mut fresh = plan(&ctx, &config, &routes).await;
        fresh.apply(&ctx, &config, Phase::BeforeRoutes).await.unwrap();
        let settled = plan(&ctx, &config, &routes).await;
        assert!(settled.steps.is_empty() && !settled.blocked() && !settled.held(HOST));

        // Membership is managed in Cloudflare. It does not require another Automata write.
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.policies.get_mut(SHARED).unwrap()["include"] = json!([{"email":{"email":"staff@example.com"}}]);
            cloud.apps[0]["policies"] = json!([cloud.policies[SHARED]]);
        }
        let current = plan(&ctx, &config, &routes).await;
        assert!(current.steps.is_empty() && !current.held(HOST));

        cloud.lock().unwrap().apps[0]["policies"] = json!([{"decision":"allow"}]);
        let mut repair = plan(&ctx, &config, &routes).await;
        assert!(repair.steps.iter().any(|step| step.repair));
        repair.apply(&ctx, &config, Phase::RepairsOnly).await.unwrap();
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST, Method::PUT]);

        ctx.state(|state| {
            state.tunnel = Some(crate::ctx::Tunnel {
                id: "fixture".into(),
                account: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "fixture".into(),
                token: String::new(),
            });
            state.route_specs = Some(routes.to_vec());
        });
        let replacement = OTHER;
        {
            let mut cloud = cloud.lock().unwrap();
            cloud.policies.remove(SHARED);
            cloud.policies.insert(
                replacement.into(),
                json!({"id":replacement, "name":"New staff", "decision":"allow", "reusable":true}),
            );
            cloud.apps[0]["policies"] = json!([]);
        }
        assert!(plan(&ctx, &config, &routes).await.held(HOST));
        hold_unverified_routes(&ctx, &config).await.unwrap();
        assert_eq!(
            cloud.lock().unwrap().tunnel.as_ref().unwrap()["config"]["ingress"][0]["service"],
            "http_status:503"
        );

        config.apps[0].access.get_mut(HOST).unwrap().policy_id = replacement.into();
        let mut update = plan(&ctx, &config, &routes).await;
        assert!(!update.held(HOST));
        update.apply(&ctx, &config, Phase::BeforeRoutes).await.unwrap();
        let settled = plan(&ctx, &config, &routes).await;
        assert!(settled.steps.is_empty() && !settled.blocked() && !settled.held(HOST));
        task.abort();
    }

    #[tokio::test]
    async fn routes_changed_in_cloudflare_are_put_back() {
        let (dir, ctx, cloud, task) = fixture().await;
        let config = config(&dir.0, "staff");
        ctx.state(|s| {
            s.tunnel = Some(crate::ctx::Tunnel {
                id: "fixture".into(),
                account: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "fixture".into(),
                token: String::new(),
            });
        });
        let api = Api::new(&ctx, &config).unwrap();
        let routes = [Route { hostname: HOST.into(), service: "http://web:80".into(), dns: true }];
        let sync = async |due: bool| {
            if due {
                *ctx.routes_checked.lock().unwrap() = None;
            }
            crate::tunnel::sync(&ctx, &api, &routes).await.unwrap();
        };
        sync(false).await;
        let applied = cloud.lock().unwrap().tunnel.clone();
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST]);
        // What Cloudflare adds to a rule on its own is not a change.
        cloud.lock().unwrap().tunnel.as_mut().unwrap()["config"]["ingress"][0]["originRequest"] = json!({});
        sync(true).await;
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST], "nothing to repair");

        cloud.lock().unwrap().dns.clear();
        sync(false).await;
        assert!(cloud.lock().unwrap().dns.is_empty(), "not looked at again yet");
        sync(true).await;
        assert_eq!(cloud.lock().unwrap().dns[0]["content"], "fixture.cfargotunnel.com");
        cloud.lock().unwrap().dns[0]["proxied"] = json!(false);
        sync(true).await;
        assert_eq!(cloud.lock().unwrap().dns[0]["proxied"], true);

        cloud.lock().unwrap().tunnel = Some(json!({ "config": { "ingress": [{ "service": "http_status:404" }] } }));
        sync(true).await;
        assert_eq!(cloud.lock().unwrap().tunnel, applied);
        // An answer that cannot be read is not a reason to change anything.
        cloud.lock().unwrap().tunnel = None;
        sync(true).await;
        assert!(cloud.lock().unwrap().tunnel.is_none());
        task.abort();
    }

    #[tokio::test]
    async fn recovery_uses_the_persisted_creation_marker_and_holds_unprotected_routes() {
        let (dir, ctx, cloud, task) = fixture().await;
        allow(&cloud, SHARED);
        let config = config(&dir.0, "staff");
        let routes = [
            Route { hostname: HOST.into(), service: "http://web:80".into(), dns: false },
            Route { hostname: "unrelated.example.com".into(), service: "http://other:80".into(), dns: false },
        ];
        cloud.lock().unwrap().lost_create_response = true;
        let mut create = plan(&ctx, &config, &routes).await;
        assert!(create.apply(&ctx, &config, Phase::BeforeRoutes).await.is_err());
        assert!(ctx.state(|s| s.managed_access[HOST].id.is_none()));
        let mut recovered = plan(&ctx, &config, &routes).await;
        assert!(recovered.steps.iter().any(|step| step.op == Operation::Recover));
        recovered.apply(&ctx, &config, Phase::RepairsOnly).await.unwrap();
        assert_eq!(cloud.lock().unwrap().writes, [Method::POST]);
        ctx.state(|s| {
            s.tunnel = Some(crate::ctx::Tunnel {
                id: "fixture".into(),
                account: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                name: "fixture".into(),
                token: String::new(),
            });
            s.route_specs = Some(routes.to_vec());
        });
        cloud.lock().unwrap().apps[0]["policies"] = json!([{"id":OTHER, "decision":"allow"}]);
        cloud.lock().unwrap().deny_updates = true;
        assert!(plan(&ctx, &config, &routes).await.apply(&ctx, &config, Phase::RepairsOnly).await.is_err());
        hold_unverified_routes(&ctx, &config).await.unwrap();
        let cloud = cloud.lock().unwrap();
        let ingress = &cloud.tunnel.as_ref().unwrap()["config"]["ingress"];
        assert_eq!(ingress[0]["service"], "http_status:503");
        assert_eq!(ingress[1]["service"], "http://other:80");
        task.abort();
    }
}
