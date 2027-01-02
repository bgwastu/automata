//! The read-only dashboard and the host-only operations API.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileTypeExt;
use std::path::Path as FsPath;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Form, Path, Query, Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Json, Redirect, Response};
use axum::routing::{get, post};
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast::error::RecvError;

use crate::commits::Repository;
use crate::config::Auth;
use crate::ctx::{Ctx, LogEvent, Outcome};
use crate::deploy::{self, compose};
use crate::docker::{self, Container};
use crate::{access, alerts, backup, history, session};

type Ctxt = State<Arc<Ctx>>;

pub fn router(ctx: Arc<Ctx>) -> Router {
    Router::new()
        .route("/", get(|| async { asset("text/html; charset=utf-8", include_str!("../ui/index.html")) }))
        .route("/style.css", get(|| async { asset("text/css", include_str!("../ui/style.css")) }))
        .route("/app.js", get(|| async { asset("text/javascript", include_str!("../ui/app.js")) }))
        .route("/api/dashboard/view.js", get(|| async { asset("text/javascript", include_str!("../ui/view.js")) }))
        .route("/api/dashboard/pages.js", get(|| async { asset("text/javascript", include_str!("../ui/pages.js")) }))
        .route(
            "/api/dashboard/monitor.js",
            get(|| async { asset("text/javascript", include_str!("../ui/monitor.js")) }),
        )
        .route("/api/dashboard/logs.js", get(|| async { asset("text/javascript", include_str!("../ui/logs.js")) }))
        .route("/api/state", get(state))
        .route("/api/monitoring", get(monitoring))
        .route("/api/events", get(events))
        .merge(app_reads())
        .route("/api/sync", post(sync))
        .route("/api/self-update", post(self_update))
        .route("/api/apps/{name}/restart", post(restart))
        .route("/api/apps/{name}/retry", post(retry))
        .route("/api/apps/{name}/rollback", post(rollback))
        .merge(crate::jobs_api::dashboard_write_routes())
        .route("/login", get(login_page).post(login))
        .route("/logout", post(logout))
        .layer(middleware::from_fn_with_state(ctx.clone(), auth))
        .route(
            "/favicon.png",
            get(|| async { asset("image/png", include_bytes!("../ui/automata-icon.png").as_slice()) }),
        )
        .with_state(ctx)
}

pub fn operator_router(ctx: Arc<Ctx>) -> Router {
    app_reads()
        .route("/api/state", get(state))
        .route("/api/monitoring", get(monitoring))
        .route("/api/sync", post(sync))
        .route("/api/notify/test", post(notify_test))
        .route("/api/operations/{id}", get(operation))
        .route("/api/operations/{id}/logs", get(operation_logs))
        .route("/api/apps/{name}/{action}", post(action))
        .merge(crate::jobs_api::write_routes())
        .with_state(ctx)
}

fn app_reads() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/apps/{name}/task", get(task))
        .route("/api/apps/{name}/logs", get(logs))
        .route("/api/apps/{name}/snapshots", get(snapshots))
        .route("/api/apps/{name}/deployments", get(deployments))
        .route("/api/apps/{name}/deployments/{id}/logs", get(deployment_logs))
        .merge(crate::jobs_api::read_routes())
}

/// Bind inside DATA_DIR, which Ctx makes accessible only to the service user.
pub async fn operator_listener(path: &FsPath) -> io::Result<UnixListener> {
    let error = match UnixListener::bind(path) {
        Err(error) if error.kind() == ErrorKind::AddrInUse => error,
        result => return result,
    };
    // An unclean shutdown can leave the socket file behind.
    if std::fs::symlink_metadata(path)?.file_type().is_socket()
        && UnixStream::connect(path).await.is_err_and(|error| error.kind() == ErrorKind::ConnectionRefused)
    {
        std::fs::remove_file(path)?;
        return UnixListener::bind(path);
    }
    Err(error)
}

fn asset(kind: &'static str, body: impl IntoResponse) -> Response {
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache")], body).into_response()
}

/// Who is signed in, from the Cloudflare Access token. `None` with a password.
#[derive(Clone)]
struct User(Option<String>);

/// `dashboard.auth` picks exactly one lock, and a lock that cannot be checked keeps the door shut:
///
/// - `access`: every request needs a token from the Cloudflare Access application covering the
///   dashboard domain. Without such an application nothing opens.
/// - `password`: everything but the login page needs a session from DASHBOARD_PASSWORD.
/// - `open`: anyone who can reach the dashboard. Only on purpose.
///
/// Every change needs a header that another website cannot make a browser send, and a dashboard
/// that is open to anyone accepts none.
async fn auth(State(ctx): Ctxt, mut req: Request, next: Next) -> Response {
    // The pages that say why the dashboard is not shown need it too.
    if req.uri().path() == "/style.css" {
        return next.run(req).await;
    }
    // Until the infra repo is read there is no way to know what is required.
    let Some(config) = ctx.config() else {
        let api = req.uri().path() != "/";
        return page(StatusCode::SERVICE_UNAVAILABLE, api, "Starting", "Ready in a moment.");
    };
    let path = req.uri().path();
    let api = path.starts_with("/api/") || req.method() != Method::GET;
    let user = match config.dashboard.auth {
        Auth::Open => None,
        Auth::Password => {
            let password = config.secrets.password.as_deref().unwrap_or_default();
            if path != "/login" && !session::signed_in(req.headers(), password) {
                if api {
                    return (StatusCode::UNAUTHORIZED, "sign in first").into_response();
                }
                return Redirect::to("/login").into_response();
            }
            None
        }
        Auth::Access => match ctx.access.mode() {
            access::Mode::On { team, aud } => {
                let Some(token) = access::token(req.headers()) else {
                    return denied(
                        api,
                        "This request did not come through Cloudflare Access. Open the dashboard at its domain to sign in.",
                    );
                };
                match access::verify(&ctx, &team, &aud, token).await {
                    Ok(user) => Some(user),
                    Err(e) => {
                        tracing::warn!(
                            "cloudflare access token from {} rejected: {e:#}",
                            session::client(req.headers())
                        );
                        return denied(
                            api,
                            &format!(
                                "Cloudflare Access did not sign you in for this dashboard ({e}). Open the dashboard again to sign in."
                            ),
                        );
                    }
                }
            }
            mode => {
                let why = match (mode, &config.dashboard.domain) {
                    (access::Mode::Failed(e), _) => {
                        format!("Could not check whether Cloudflare Access protects the dashboard: {e}")
                    }
                    (access::Mode::Unknown, _) => {
                        "Checking whether Cloudflare Access protects the dashboard. Try again in a few seconds.".into()
                    }
                    (_, None) => "dashboard.auth is access, which needs dashboard.domain in automata.yml.".into(),
                    (_, Some(d)) => format!(
                        "dashboard.auth is access, but no Cloudflare Access application covers {d}. Add one, or set dashboard.auth to password."
                    ),
                };
                return page(StatusCode::SERVICE_UNAVAILABLE, api, "Not available", &why);
            }
        },
    };
    if req.method() != Method::GET && req.method() != Method::HEAD && path != "/login" {
        if !req.headers().contains_key("x-automata") {
            return (StatusCode::FORBIDDEN, "this request did not come from the dashboard").into_response();
        }
        if config.dashboard.auth == Auth::Open && path != "/logout" {
            return (StatusCode::FORBIDDEN, "turn on dashboard sign-in to use this").into_response();
        }
    }
    req.extensions_mut().insert(User(user));
    next.run(req).await
}

/// DASHBOARD_PASSWORD, when it is the dashboard's lock.
fn password(ctx: &Ctx) -> Option<String> {
    ctx.config().filter(|c| c.dashboard.auth == Auth::Password).and_then(|c| c.secrets.password.clone())
}

fn denied(api: bool, why: &str) -> Response {
    if api {
        return (StatusCode::UNAUTHORIZED, why.to_string()).into_response();
    }
    page(StatusCode::FORBIDDEN, false, "Not signed in", why)
}

/// A short page explaining why the dashboard is not shown, or plain text for API calls.
fn page(status: StatusCode, api: bool, title: &str, why: &str) -> Response {
    if api {
        return (status, why.to_string()).into_response();
    }
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let page =
        include_str!("../ui/notice.html").replace("<!--title-->", &esc(title)).replace("<!--message-->", &esc(why));
    (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], page)
        .into_response()
}

fn login_html(status: StatusCode, message: &str) -> Response {
    let message = if message.is_empty() { String::new() } else { format!("<p class=\"bad\">{message}</p>") };
    let page = include_str!("../ui/login.html").replace("<!--message-->", &message);
    (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], page)
        .into_response()
}

async fn login_page(State(ctx): Ctxt, headers: HeaderMap) -> Response {
    match password(&ctx) {
        Some(p) if !session::signed_in(&headers, &p) => login_html(StatusCode::OK, ""),
        _ => Redirect::to("/").into_response(),
    }
}

#[derive(Deserialize)]
struct LoginForm {
    password: String,
}

async fn login(State(ctx): Ctxt, headers: HeaderMap, Form(form): Form<LoginForm>) -> Response {
    let Some(password) = password(&ctx) else {
        return Redirect::to("/").into_response();
    };
    let client = session::client(&headers);
    if let Some(wait) = session::locked(&client) {
        let minutes = wait.as_secs().div_ceil(60);
        let message =
            format!("Too many wrong passwords. Try again in {minutes} minute{}.", if minutes == 1 { "" } else { "s" });
        return login_html(StatusCode::TOO_MANY_REQUESTS, &message);
    }
    if !session::password_matches(&form.password, &password) {
        session::failed(&client);
        tracing::warn!("wrong dashboard password from {client}");
        // Slows down guessing without making the owner wait long.
        tokio::time::sleep(Duration::from_millis(500)).await;
        return login_html(StatusCode::UNAUTHORIZED, "Wrong password.");
    }
    session::succeeded(&client);
    let cookie = session::set_cookie(&headers, Some(&session::issue(&password)));
    ([(header::SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

async fn logout(headers: HeaderMap) -> Response {
    ([(header::SET_COOKIE, session::set_cookie(&headers, None))], StatusCode::NO_CONTENT).into_response()
}

#[derive(Serialize)]
struct AppView {
    name: String,
    /// Where the app is reachable, without the scheme.
    urls: Vec<String>,
    route_access: BTreeMap<String, access::RouteStatus>,
    revision: Option<String>,
    image: Option<String>,
    deployed_at: Option<i64>,
    deployment_activity_at: Option<i64>,
    deployment_phase: Option<&'static str>,
    running_deploy: Option<Value>,
    /// The latest attempt, when it failed.
    failed_deploy: Option<Value>,
    failed: Option<String>,
    busy: Option<String>,
    containers: Vec<ContainerView>,
    backup: Option<BackupView>,
    /// It has volumes, and nothing in Git says whether they need a backup.
    no_backup: bool,
    /// How many recurring jobs the app defines.
    jobs: usize,
    history_head: Option<String>,
    rollback_hold: bool,
    can_retry: bool,
    /// The app's `automata.yml` in the infra repo, or its folder when it has none.
    config: String,
}

#[derive(Serialize)]
struct ContainerView {
    id: String,
    name: String,
    service: String,
    state: String,
    health: Option<String>,
    status: String,
    image: String,
}

#[derive(Serialize)]
struct BackupView {
    schedule: String,
    next: Option<i64>,
    last: Option<Outcome>,
}

/// What the images of a deployment say they were built from.
fn image_info(ctx: &Ctx, entry: &history::Deployment) -> Value {
    let info = entry.image_info.iter().map(|(service, info)| {
        let git = ctx.commits.describe(info.source.as_ref(), info.revision.as_deref());
        (service.clone(), json!({ "version": info.version, "revision": info.revision, "git": git }))
    });
    Value::Object(info.collect())
}

async fn state(State(ctx): Ctxt) -> Json<Value> {
    let (containers, volumes) = tokio::join!(docker::containers(), docker::projects_with_volumes());
    let volumes = volumes.unwrap_or_default();
    let (containers, runtime_error) = match containers {
        Ok(containers) => (containers, None),
        Err(e) => (Vec::new(), Some(format!("{e:#}"))),
    };
    let config = ctx.config();
    let view = |c: &Container| ContainerView {
        id: c.id.clone(),
        name: c.name.clone(),
        service: c.service.clone(),
        state: c.state.clone(),
        health: c.health.clone(),
        status: c.status.clone(),
        image: c.image.clone(),
    };
    let infra_repo = Repository::infra(&ctx.env.infra);
    let mut apps: Vec<AppView> = vec![];
    for app in config.iter().flat_map(|c| &c.apps) {
        let urls: Vec<_> = history::domains(&ctx, app).into_iter().map(|d| d.host).collect();
        let route_access = urls.iter().map(|host| (host.clone(), ctx.access.route(host))).collect();
        let task = ctx.busy_task(&app.name);
        let configured_source = Repository::app(app);
        let history = history::list(&ctx, &app.name);
        apps.push(ctx.app(&app.name, |s| {
            let label = task.as_ref().map(|(label, _)| label.as_str());
            let pending = s.pending_deployment.as_ref();
            let deployment_phase = match (label, pending) {
                (Some("deploy queued" | "rollback queued"), _) => Some("queued"),
                (Some("deploy" | "rollback"), _) | (_, Some(_)) => Some("running"),
                _ => None,
            };
            let deployment_activity_at = [
                s.current.as_ref().map(|c| c.at),
                history.first().map(|d| d.at),
                pending.map(|d| d.at),
                deployment_phase.and_then(|_| task.as_ref().map(|(_, at)| *at)),
            ]
            .into_iter()
            .flatten()
            .max();
            let busy = task
                .map(|(label, _)| label)
                .or_else(|| s.pending_restore.is_some().then(|| "Restore recovery required".into()));
            AppView {
            name: app.name.clone(),
            urls,
            route_access,
            revision: s.current.as_ref().map(|c| c.rev.clone()),
            image: app.image.clone(),
            deployed_at: s.current.as_ref().map(|c| c.at),
            deployment_activity_at,
            deployment_phase,
            running_deploy: s.current.as_ref().map(|c| {
                let active = history.iter().find(|d| Some(&d.id) == s.active_deployment.as_ref());
                json!({
                    "id": active.map(|d| &d.id),
                    "kind": active.map(|d| d.kind),
                    "git": ctx.commits.describe(c.source.as_ref().or(configured_source.as_ref()), c.commit.as_deref()),
                    "infra_git": ctx.commits.describe_app(infra_repo.as_ref(), c.infra.as_deref(), &app.name),
                    "images": active.map(|d| &d.images),
                    "image_info": active.map(|d| image_info(&ctx, d)),
                    "image_names": active.map(|d| &d.image_names),
                    "updated_services": active.map(|d| &d.updated_services),
                    "has_logs": active.is_some_and(|d| d.has_logs),
                })
            }),
            failed_deploy: history.first().filter(|d| d.error.is_some()).map(|d| {
                json!({
                    "id": d.id, "kind": d.kind, "at": d.at, "error": d.error,
                    "git": ctx.commits.describe(d.source.as_ref().or(configured_source.as_ref()), d.commit.as_deref()),
                    "infra_git": ctx.commits.describe_app(infra_repo.as_ref(), d.infra.as_deref(), &app.name),
                    "image_info": image_info(&ctx, d),
                    "image_names": d.image_names, "updated_services": d.updated_services,
                })
            }),
            failed: s.failed.clone(),
            busy,
            containers: containers.iter().filter(|c| c.app == app.name).map(view).collect(),
            backup: app.backup.as_ref().map(|b| BackupView {
                schedule: b.schedule.clone(),
                next: crate::sched::next(&b.schedule).map(|t| t.timestamp_millis()),
                last: s.backup.clone(),
            }),
            no_backup: app.backup.is_none() && !app.backup_declined && volumes.contains(&app.name),
            jobs: app.jobs.len(),
            history_head: history.first().map(|d| d.id.clone()),
            rollback_hold: s.rollback_hold,
            can_retry: can_retry(s),
            config: match app.dir.join("automata.yml").is_file() {
                true => format!("apps/{}/automata.yml", app.name),
                false => format!("apps/{}", app.name),
            },
            }
        }));
    }
    let invalid: Vec<Value> =
        config.iter().flat_map(|c| &c.invalid).map(|(name, error)| json!({ "name": name, "error": error })).collect();
    let infra = ctx.infra.lock().unwrap().clone();
    let (applied, tunnel_name) = ctx.state(|s| (s.infra_applied.clone(), s.tunnel.as_ref().map(|t| t.name.clone())));
    let me = ctx.self_status.lock().unwrap().clone();
    // Expose only the effective settings needed by the dashboard.
    let settings = config.as_ref().map(|c| {
        json!({
            "automatic_updates": c.self_update,
            "tunnel_name": tunnel_name,
            "backup": c.backup.as_ref().map(|backup| json!({
                "bucket": backup.bucket, "prefix": backup.prefix, "schedule": backup.schedule,
            })),
        })
    });
    let data = ctx.data().to_path_buf();
    let disk = tokio::task::spawn_blocking(move || alerts::disk_usage(&data)).await.ok().flatten();
    let known = runtime_error.as_deref().map_or(Ok(containers.as_slice()), Err);
    Json(json!({
        "issues": alerts::issues(&ctx, known, disk),
        "version": me.version,
        "commit_catalog": ctx.commits.revision(),
        "latest": me.latest,
        "release_repo": ctx.env.release_repo,
        "infra": {
            "desired_commit": infra.commit,
            "applied_commit": applied.as_ref().and_then(|a| a.commit.as_ref()),
            "repo": ctx.env.infra, "synced_at": infra.synced_at,
            "syncing": infra.syncing, "requested": infra.requested, "completed": infra.completed,
            "result": infra.result,
            "access_blocked": infra.access_blocked,
        },
        "runtime_error": runtime_error,
        "settings": settings,
        "auth": {
            "mode": config.as_ref().map(|c| c.dashboard.auth),
            "password": config.as_ref().is_some_and(|c| c.dashboard.auth == Auth::Password),
            "access": match ctx.access.mode() {
                access::Mode::On { .. } => "on",
                access::Mode::Off => "off",
                access::Mode::Unknown => "checking",
                access::Mode::Failed(_) => "failed",
            },
        },
        "busy": ctx.busy("automata"),
        "apps": apps,
        "invalid": invalid,
    }))
}

#[derive(Deserialize)]
struct MonitorQuery {
    #[serde(default)]
    range: crate::monitor::Range,
    app: Option<String>,
}

async fn monitoring(State(ctx): Ctxt, Query(query): Query<MonitorQuery>) -> Response {
    let app = query.app.unwrap_or_default();
    if !app.is_empty() && !ctx.config().is_some_and(|c| c.apps.iter().any(|item| item.name == app)) {
        return (StatusCode::NOT_FOUND, "App not found").into_response();
    }
    match crate::monitor::report(&ctx, query.range, app).await {
        Ok(report) => Json(report).into_response(),
        Err(error) => {
            tracing::warn!("reading monitoring: {error:#}");
            (StatusCode::SERVICE_UNAVAILABLE, "Monitoring data is temporarily unavailable").into_response()
        }
    }
}

/// Send a test message to the alert webhook.
async fn notify_test(State(ctx): Ctxt) -> Response {
    let Some(url) = ctx.config().and_then(|c| c.secrets.notify_url.clone()) else {
        return (StatusCode::CONFLICT, "set env.NOTIFY_WEBHOOK_URL in the root automata.yml").into_response();
    };
    match alerts::send(&ctx, &url, "test", "Automata test alert", "Alerts are working.", None).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, format!("{error:#}")).into_response(),
    }
}

/// A "change" event whenever anything the dashboard shows may have changed, at most four a second.
async fn events(State(ctx): Ctxt) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let mut rx = ctx.changed.subscribe();
    let stream = async_stream::stream! {
        yield Ok(Event::default().event("change").data("1"));
        while rx.changed().await.is_ok() {
            tokio::time::sleep(Duration::from_millis(250)).await;
            rx.borrow_and_update();
            yield Ok(Event::default().event("change").data("1"));
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Pull now, and retry deploys that failed.
async fn sync(State(ctx): Ctxt, user: Option<axum::Extension<User>>) -> Response {
    if let Some(axum::Extension(user)) = user {
        let who = user.0.unwrap_or_else(|| "someone with the password".into());
        tracing::info!("automata: sync from the dashboard by {who}");
    }
    let (request, id) = {
        let mut infra = ctx.infra.lock().unwrap();
        let request = infra.requested + 1;
        let id = match ctx.operations.start_operation("sync", None, Some(request as i64)) {
            Ok(id) => id,
            Err(error) => return operation_error(error),
        };
        infra.requested = request;
        (request, id)
    };
    ctx.reconcile();
    ctx.changed();
    accepted_operation(id, json!({ "request": request }))
}

pub(crate) fn accepted_operation(id: i64, mut body: Value) -> Response {
    body["operation_id"] = json!(id);
    (StatusCode::ACCEPTED, [(header::LOCATION, format!("/api/operations/{id}"))], Json(body)).into_response()
}

fn operation_error(error: anyhow::Error) -> Response {
    tracing::error!("operator operation: {error:#}");
    (StatusCode::INTERNAL_SERVER_ERROR, "could not read or record the operation").into_response()
}

async fn operation(State(ctx): Ctxt, Path(id): Path<i64>) -> Response {
    match ctx.operations.operation(id) {
        Ok(Some(operation)) => Json(operation).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => operation_error(error),
    }
}

async fn operation_logs(State(ctx): Ctxt, Path(id): Path<i64>) -> Response {
    match ctx.operations.operation(id) {
        Ok(Some(operation)) => {
            let logs = match (operation.status.as_str(), operation.kind.as_str(), operation.app) {
                ("running", kind, Some(app)) if kind != "job_run" && kind != "job_cancel" => {
                    ctx.log_tail(&app, 48 * 1024).join("\n")
                }
                _ => operation.logs,
            };
            ([(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], logs).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => operation_error(error),
    }
}

/// Output of the app's last or current task, then new lines as they come.
async fn task(State(ctx): Ctxt, Path(name): Path<String>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (lines, mut rx) = ctx.log_follow(&name);
    let stream = async_stream::stream! {
        for l in lines {
            yield Ok(Event::default().data(l));
        }
        loop {
            match rx.recv().await {
                Ok(LogEvent::Line(l)) => yield Ok(Event::default().data(l)),
                Ok(LogEvent::Clear) => yield Ok(Event::default().event("clear").data("1")),
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// The app's container logs, followed until the browser disconnects.
async fn logs(State(ctx): Ctxt, Path(name): Path<String>, Query(query): Query<LogQuery>) -> Response {
    let report_end = query.details || query.container.is_some();
    let cmd = if let Some(container) = query.container {
        let Some(id) = docker::app_container_id(&name, &container).await else {
            return (StatusCode::NOT_FOUND, "container not available for this app").into_response();
        };
        docker::docker(["logs", "--follow", "--tail", "300", "--timestamps", &id])
    } else {
        let Some(cur) = ctx.state(|s| s.apps.get(&name).and_then(|a| a.current.clone())) else {
            return (StatusCode::NOT_FOUND, "not deployed").into_response();
        };
        let format = if query.details { "--timestamps" } else { "--no-log-prefix" };
        match compose(&name, &cur, &["logs", "-f", "--tail", "300", "--no-color", format]) {
            Ok(cmd) => cmd,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "release environment is unavailable").into_response(),
        }
    };
    let stream = async_stream::stream! {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let mut cmd = cmd;
        let Ok(mut child) = cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn() else {
            if report_end {
                yield Ok::<_, Infallible>(Event::default().event("log-error").data("Could not start Docker logs."));
            }
            return;
        };
        docker::forward(child.stdout.take().unwrap(), tx.clone());
        docker::forward(child.stderr.take().unwrap(), tx);
        while let Some(line) = rx.recv().await {
            yield Ok::<_, Infallible>(Event::default().data(line));
        }
        let success = child.wait().await.is_ok_and(|status| status.success());
        if report_end {
            yield Ok::<_, Infallible>(if success {
                Event::default().event("end").data("1")
            } else {
                Event::default().event("log-error").data("Docker could not read or follow these logs.")
            });
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

#[derive(Deserialize)]
struct LogQuery {
    container: Option<String>,
    #[serde(default)]
    details: bool,
}

async fn snapshots(State(ctx): Ctxt, Path(name): Path<String>) -> Response {
    let Some(repo) = ctx.config().and_then(|c| c.backup.clone()) else {
        return Json(json!([])).into_response();
    };
    match backup::snapshots(&ctx, &repo, &name).await {
        Ok(s) => Json(s).into_response(),
        Err(e) => (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response(),
    }
}

async fn deployments(State(ctx): Ctxt, Path(name): Path<String>) -> Response {
    let configured = ctx.config().and_then(|c| c.apps.iter().find(|a| a.name == name).and_then(Repository::app));
    let infra_repo = Repository::infra(&ctx.env.infra);
    let history = history::list(&ctx, &name);
    let active = ctx.state(|s| s.apps.get(&name).and_then(|app| app.active_deployment.clone()));
    let entries: Vec<_> = history
        .iter()
        .map(|d| {
            json!({
                "id": d.id, "kind": d.kind, "at": d.at, "rev": d.rev, "commit": d.commit, "infra_commit": d.infra,
                "images": d.images, "image_names": d.image_names, "image_refs": d.image_refs,
                "updated_services": d.updated_services, "error": d.error, "has_logs": d.has_logs,
                "git": ctx.commits.describe(d.source.as_ref().or(configured.as_ref()), d.commit.as_deref()),
                "infra_git": ctx.commits.describe_app(infra_repo.as_ref(), d.infra.as_deref(), &name),
                "image_info": image_info(&ctx, d),
                "active": Some(&d.id) == active.as_ref(),
                "can_rollback": history::can_rollback(&history, active.as_deref(), d),
            })
        })
        .collect();
    Json(entries).into_response()
}

async fn deployment_logs(State(ctx): Ctxt, Path((name, id)): Path<(String, String)>) -> Response {
    match ctx.operations.deployment_logs(&name, &id) {
        Ok(Some(logs)) => {
            ([(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], logs).into_response()
        }
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => operation_error(error),
    }
}

#[derive(Deserialize)]
struct ActionQuery {
    snapshot: Option<String>,
    deployment: Option<String>,
}

/// Note who did something, in the service log and the app's activity.
fn record_use(ctx: &Ctx, name: &str, kind: &'static str, user: Option<String>) {
    let user = user.unwrap_or_else(|| "someone with the password".into());
    tracing::info!("{name}: {kind} from the dashboard by {user}");
    let outcome = Outcome { at: crate::ctx::now_ms(), ok: true, message: Some(format!("by {user}")) };
    backup::record_activity(ctx, name, kind, &outcome);
}

/// Check for and install a new Automata release immediately.
async fn self_update(State(ctx): Ctxt, user: axum::Extension<User>) -> Response {
    if ctx.config().is_some_and(|c| !c.self_update) {
        return (StatusCode::CONFLICT, "automatic updates are disabled in automata.yml").into_response();
    }
    if let Some(busy) = ctx.busy("automata") {
        return (StatusCode::CONFLICT, busy).into_response();
    }
    if ctx.self_update_check.try_lock().is_err() {
        return (StatusCode::CONFLICT, "update check already in progress").into_response();
    }
    let who = user.0.0.unwrap_or_else(|| "someone with the password".into());
    tracing::info!("automata: update check from the dashboard by {who}");
    let bg = ctx.clone();
    tokio::spawn(async move { crate::selfupdate::run(&bg).await });
    StatusCode::ACCEPTED.into_response()
}

async fn rollback(
    State(ctx): Ctxt,
    Path(name): Path<String>,
    Query(q): Query<ActionQuery>,
    user: axum::Extension<User>,
) -> Response {
    let response = action(State(ctx.clone()), Path((name.clone(), "rollback".into())), Query(q)).await;
    if response.status().is_success() {
        record_use(&ctx, &name, "rollback", user.0.0);
    }
    response
}

async fn restart(State(ctx): Ctxt, Path(name): Path<String>, user: axum::Extension<User>) -> Response {
    let query = ActionQuery { snapshot: None, deployment: None };
    let response = action(State(ctx.clone()), Path((name.clone(), "restart".into())), Query(query)).await;
    if response.status().is_success() {
        record_use(&ctx, &name, "restart", user.0.0);
    }
    response
}

/// Try a failed deploy or image update again.
async fn retry(State(ctx): Ctxt, Path(name): Path<String>, user: axum::Extension<User>) -> Response {
    let known = ctx.config().is_some_and(|c| c.apps.iter().any(|a| a.name == name));
    if !known {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    }
    if !ctx.app(&name, |s| can_retry(s)) {
        return (StatusCode::CONFLICT, "nothing to retry").into_response();
    }
    ctx.app(&name, |s| {
        s.failed = None;
        s.retry = None;
        s.error = None;
        s.bad_images.clear();
        s.images = None;
    });
    ctx.registry.lock().unwrap().forget(&name);
    ctx.save().await;
    record_use(&ctx, &name, "retry", user.0.0);
    ctx.reconcile();
    let images = ctx.clone();
    tokio::spawn(async move { crate::reconcile::check_images(&images).await });
    StatusCode::ACCEPTED.into_response()
}

fn can_retry(state: &crate::ctx::AppState) -> bool {
    !state.rollback_hold && (state.failed.is_some() || !state.bad_images.is_empty())
}

/// Start a task in the background. Its output shows up on the task stream.
async fn action(
    State(ctx): Ctxt,
    Path((name, action)): Path<(String, String)>,
    Query(q): Query<ActionQuery>,
) -> Response {
    let config = ctx.config();
    let Some(app) = config.as_ref().and_then(|c| c.apps.iter().find(|a| a.name == name)).cloned() else {
        return (StatusCode::NOT_FOUND, "no such app").into_response();
    };
    enum Task {
        Restart,
        Backup(crate::config::BackupRepo),
        Restore(crate::config::BackupRepo, String, bool),
        Rollback(String),
        Resume,
    }
    let repo = config.as_ref().and_then(|c| c.backup.clone());
    let (label, task) = match (action.as_str(), repo) {
        ("restart", _) => ("restart", Task::Restart),
        ("backup", Some(repo)) if app.backup.is_some() => ("backup", Task::Backup(repo)),
        ("restore" | "test-restore", Some(repo)) => {
            let Some(id) = q.snapshot else { return (StatusCode::BAD_REQUEST, "snapshot is required").into_response() };
            let test = action == "test-restore";
            (if test { "test restore" } else { "restore" }, Task::Restore(repo, id, test))
        }
        ("rollback", _) => {
            let Some(id) = q.deployment else {
                return (StatusCode::BAD_REQUEST, "deployment is required").into_response();
            };
            let history = history::list(&ctx, &name);
            let active = ctx.app(&name, |s| s.active_deployment.clone());
            let eligible =
                history.iter().find(|d| d.id == id).map(|d| history::can_rollback(&history, active.as_deref(), d));
            match eligible {
                Some(true) => ("rollback", Task::Rollback(id)),
                Some(false) => {
                    return (StatusCode::CONFLICT, "that deployment is unavailable for rollback").into_response();
                }
                None => return StatusCode::NOT_FOUND.into_response(),
            }
        }
        ("resume", _) if ctx.app(&name, |s| s.rollback_hold) => ("resuming deploys", Task::Resume),
        ("resume", _) => return (StatusCode::CONFLICT, "deploys are already active").into_response(),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let dispatch = ctx.dispatch(name.clone(), &action, label, move |ctx, name| async move {
        match task {
            Task::Restart => deploy::restart(&ctx, &name).await,
            Task::Backup(repo) => {
                backup::backup(&ctx, &repo, &app).await;
                match ctx.app(&name, |state| state.backup.clone()) {
                    Some(outcome) if outcome.ok => Ok(()),
                    Some(outcome) => {
                        Err(anyhow::anyhow!("{}", outcome.message.unwrap_or_else(|| "backup failed".into())))
                    }
                    None => Err(anyhow::anyhow!("backup did not run")),
                }
            }
            Task::Restore(repo, id, test) => {
                let result = backup::restore(&ctx, &repo, &name, &id, test).await;
                backup::record_activity(
                    &ctx,
                    &name,
                    if test { "restore_test" } else { "restore" },
                    &Outcome {
                        at: crate::ctx::now_ms(),
                        ok: result.is_ok(),
                        message: result.as_ref().err().map(|e| format!("{e:#}")),
                    },
                );
                result
            }
            Task::Rollback(id) => history::rollback(&ctx, &name, &id).await,
            Task::Resume => {
                ctx.app(&name, |s| {
                    s.rollback_hold = false;
                    s.failed = None;
                    s.retry = None;
                    s.error = None;
                });
                ctx.save().await;
                ctx.reconcile();
                Ok(())
            }
        }
    });
    match dispatch {
        Ok(Some(id)) => accepted_operation(id, json!({})),
        Ok(None) => {
            (StatusCode::CONFLICT, ctx.busy(&name).unwrap_or_else(|| "app has a task queued".into())).into_response()
        }
        Err(error) => operation_error(error),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::config::{self, Env};

    struct TestDir(PathBuf);

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn dashboard_reads_and_host_only_writes() {
        let dir = TestDir(std::env::temp_dir().join(format!("automata-http-{}", std::process::id())));
        fs::create_dir(&dir.0).unwrap();
        fs::create_dir_all(dir.0.join("apps/sample")).unwrap();
        fs::write(dir.0.join("automata.yml"), "tunnel: automata\ndashboard: { auth: open }\n").unwrap();
        fs::write(dir.0.join("apps/sample/automata.yml"), "image: traefik/whoami:latest\n").unwrap();
        let ctx = Ctx::new(Env {
            data: dir.0.join("data"),
            infra: dir.0.display().to_string(),
            port: 0,
            github_token: None,
            release_repo: String::new(),
        })
        .unwrap();
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", tcp.local_addr().unwrap());
        let dashboard = router(ctx.clone());
        let web_task = tokio::spawn(async move { axum::serve(tcp, dashboard).await.unwrap() });
        let web = reqwest::Client::builder().no_proxy().build().unwrap();
        let early = web.get(&origin).send().await.unwrap();
        assert_eq!(early.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(early.text().await.unwrap().contains("Starting"));
        assert_eq!(web.get(format!("{origin}/style.css")).send().await.unwrap().status(), StatusCode::OK);
        *ctx.config.write().unwrap() = Some(Arc::new(config::load(&dir.0).unwrap()));
        let jobs = "/api/apps/sample/jobs";
        assert_eq!(web.get(format!("{origin}{jobs}")).send().await.unwrap().status(), StatusCode::OK);

        for (method, path) in [
            (Method::GET, "/api/sync/preview"),
            (Method::POST, "/api/sync"),
            (Method::POST, "/api/notify/test"),
            (Method::POST, "/api/apps/sample/backup"),
            (Method::POST, "/api/apps/sample/restore?snapshot=example"),
            (Method::POST, "/api/apps/sample/test-restore?snapshot=example"),
            (Method::POST, "/api/apps/sample/rollback?deployment=example"),
            (Method::POST, "/api/apps/sample/resume"),
            (Method::POST, jobs),
            (Method::PATCH, "/api/apps/sample/jobs/1"),
            (Method::DELETE, "/api/apps/sample/jobs/1"),
            (Method::POST, "/api/apps/sample/jobs/1/run"),
            (Method::POST, "/api/apps/sample/job-runs/1/cancel"),
        ] {
            let response =
                web.request(method, format!("{origin}{path}")).header("x-automata", "1").send().await.unwrap();
            let refused = [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED, StatusCode::FORBIDDEN];
            assert!(refused.contains(&response.status()), "{path}");
        }
        assert_eq!(ctx.infra.lock().unwrap().requested, 0);

        // The two actions need sign-in, and a header no other website can send.
        let act = async |path: &str, header: bool| {
            let mut request = web.post(format!("{origin}/api/apps/{path}"));
            if header {
                request = request.header("x-automata", "1");
            }
            request.send().await.unwrap()
        };
        assert!(act("sample/retry", true).await.text().await.unwrap().contains("sign-in"));
        let mut signed_in = (*ctx.config().unwrap()).clone();
        signed_in.dashboard.auth = Auth::Password;
        signed_in.secrets.password = Some("pw".into());
        let open = ctx.config().unwrap();
        *ctx.config.write().unwrap() = Some(Arc::new(signed_in));
        assert_eq!(act("sample/retry", true).await.status(), StatusCode::UNAUTHORIZED);
        session::init(ctx.data()).unwrap();
        let web_in = |path: &str| {
            let cookie = format!("{}={}", session::PLAIN_NAME, session::issue("pw"));
            web.post(format!("{origin}/api/apps/{path}")).header("cookie", cookie)
        };
        for path in ["sample/backup", "sample/restore?snapshot=x", "sample/rollback?deployment=x", "sample/resume"] {
            let status = web_in(path).header("x-automata", "1").send().await.unwrap().status();
            assert!(matches!(status, StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED), "{path}: {status}");
        }
        assert_eq!(web_in("sample/retry").send().await.unwrap().status(), StatusCode::FORBIDDEN);
        let retry = async || web_in("sample/retry").header("x-automata", "1").send().await.unwrap().status();
        assert_eq!(retry().await, StatusCode::CONFLICT, "nothing failed");
        ctx.app("sample", |s| s.failed = Some("rev".into()));
        assert_eq!(retry().await, StatusCode::ACCEPTED);
        assert!(ctx.app("sample", |s| s.failed.is_none()));

        let cookie = format!("{}={}", session::PLAIN_NAME, session::issue("pw"));
        let post_signed =
            |path: &str| web.post(format!("{origin}{path}")).header("cookie", &cookie).header("x-automata", "1").send();
        assert_eq!(post_signed("/api/self-update").await.unwrap().status(), StatusCode::ACCEPTED);
        let mut disabled = (*ctx.config().unwrap()).clone();
        disabled.self_update = false;
        *ctx.config.write().unwrap() = Some(Arc::new(disabled));
        assert_eq!(post_signed("/api/self-update").await.unwrap().status(), StatusCode::CONFLICT);
        assert_eq!(
            web.get(format!("{origin}/api/activity")).header("cookie", &cookie).send().await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(ctx.operations.activity("sample").unwrap().len(), 1);
        *ctx.config.write().unwrap() = Some(open);

        let socket = ctx.data().join("operator.sock");
        drop(operator_listener(&socket).await.unwrap());
        let unix = operator_listener(&socket).await.unwrap();
        assert_eq!(operator_listener(&socket).await.unwrap_err().kind(), ErrorKind::AddrInUse);
        let operator = operator_router(ctx.clone());
        let operator_task = tokio::spawn(async move { axum::serve(unix, operator).await.unwrap() });
        let host = reqwest::Client::builder().unix_socket(socket).build().unwrap();
        let removed = host.get("http://localhost/api/sync/preview").send().await.unwrap();
        assert_eq!(removed.status(), StatusCode::NOT_FOUND);
        let sync = host.post("http://localhost/api/sync").send().await.unwrap();
        assert_eq!(sync.status(), StatusCode::ACCEPTED);
        let location = sync.headers()[header::LOCATION].to_str().unwrap().to_owned();
        let accepted: Value = sync.json().await.unwrap();
        let id = accepted["operation_id"].as_i64().unwrap();
        assert_eq!(location, format!("/api/operations/{id}"));
        assert_eq!(ctx.infra.lock().unwrap().requested, 1);
        let url = format!("http://localhost{location}");
        let pending: Value = host.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(pending["status"], "queued");
        ctx.operations.mark_sync_operations_running(1).unwrap();
        let running: Value = host.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(running["status"], "running");
        ctx.operations.finish_sync_operations(1, true, "synced").unwrap();
        let completed: Value = host.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(completed["status"], "succeeded");
        let logs = host.get(format!("{url}/logs")).send().await.unwrap().text().await.unwrap();
        assert_eq!(logs, "synced");
        assert_eq!(web.get(format!("{origin}{location}")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
        assert_eq!(post_signed("/api/sync").await.unwrap().status(), StatusCode::FORBIDDEN);

        let spec = json!({ "name": "sample job", "service": "web", "schedule": "0 * * * *", "command": ["true"] });
        let create = host.post(format!("http://localhost{jobs}")).json(&spec).send().await.unwrap();
        assert_eq!(create.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(ctx.operations.jobs("sample").unwrap().is_empty());

        operator_task.abort();
        web_task.abort();
    }

    /// Every key path in a response. Maps keyed by service or host names count as one key.
    fn shape(value: &Value, path: &str, out: &mut std::collections::BTreeSet<String>) {
        match value {
            Value::Object(object) => {
                let dynamic = ["images", "image_names", "image_refs", "image_info", "route_access"]
                    .iter()
                    .any(|name| path.ends_with(&format!(".{name}")));
                for (key, value) in object {
                    let path = format!("{path}.{}", if dynamic { "*" } else { key });
                    out.insert(path.clone());
                    shape(value, &path, out);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| shape(item, &format!("{path}[]"), out)),
            _ => {}
        }
    }

    /// The demo worker fakes this API. `demo/contract.json` is what it is checked against; after
    /// an intended change, run the tests once with UPDATE_CONTRACT=1.
    #[tokio::test]
    async fn the_demo_contract_matches_the_api() {
        let dir = TestDir(std::env::temp_dir().join(format!("automata-contract-{}", std::process::id())));
        let name = "contract-fixture";
        fs::create_dir_all(dir.0.join("apps").join(name)).unwrap();
        fs::create_dir_all(dir.0.join("apps/broken")).unwrap();
        fs::write(dir.0.join("automata.yml"), "tunnel: automata\ndashboard: { auth: open }\nbackup: {bucket: bkp}\n")
            .unwrap();
        fs::write(
            dir.0.join("apps").join(name).join("automata.yml"),
            "source: {github: example/app}\nbackup: {}\nroutes: {a.example.com: web:80}\n\
             jobs: {tidy: {service: web, schedule: '0 * * * *', command: ls}}\n",
        )
        .unwrap();
        fs::write(dir.0.join("apps/broken/automata.yml"), "unknown: 1\n").unwrap();
        let ctx = Ctx::new(Env {
            data: dir.0.join("data"),
            infra: dir.0.display().to_string(),
            port: 0,
            github_token: None,
            release_repo: String::new(),
        })
        .unwrap();
        let config = config::load(&dir.0).unwrap();
        ctx.operations.reconcile_jobs(name, &config.apps[0].jobs).unwrap();
        let job: Value = serde_json::to_value(ctx.operations.jobs(name).unwrap()).unwrap();
        ctx.operations.enqueue(name, job[0]["id"].as_i64().unwrap()).unwrap();
        *ctx.config.write().unwrap() = Some(Arc::new(config));
        let release = crate::ctx::Release {
            rev: "rev".into(),
            commit: Some("a".repeat(40)),
            source: None,
            infra: Some("b".repeat(40)),
            dir: dir.0.clone(),
            compose: dir.0.join("compose.yaml"),
            at: 1,
            domains: None,
        };
        let mut entry = history::Deployment::from_release(history::Kind::Deploy, &release);
        entry.release = Some(release.clone());
        entry.images = BTreeMap::from([("web".into(), "sha256:one".into())]);
        entry.image_names = BTreeMap::from([("web".into(), "nginx".into())]);
        entry.image_info = BTreeMap::from([(
            "web".into(),
            history::ImageInfo {
                version: Some("1.0".into()),
                revision: Some("c".repeat(40)),
                source: Repository::from_url("https://github.com/example/web"),
            },
        )]);
        entry.logs = vec!["done".into()];
        history::finish(&ctx, name, entry, Some(release), false).await;
        ctx.app(name, |s| {
            s.error = Some("broke".into());
            s.backup = Some(Outcome { at: 1, ok: true, message: None });
        });
        crate::monitor::write_sample(ctx.data(), name);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = router(ctx.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut paths = std::collections::BTreeSet::new();
        for (label, path) in [
            ("state", "/api/state".to_string()),
            ("monitoring", "/api/monitoring".to_string()),
            ("deployments", format!("/api/apps/{name}/deployments")),
            ("jobs", format!("/api/apps/{name}/jobs")),
            ("activity", format!("/api/apps/{name}/activity")),
        ] {
            let value: Value = client.get(format!("{origin}{path}")).send().await.unwrap().json().await.unwrap();
            shape(&value, label, &mut paths);
        }
        server.abort();

        let file = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("demo/contract.json");
        let current = serde_json::to_string_pretty(&paths).unwrap() + "\n";
        if std::env::var_os("UPDATE_CONTRACT").is_some() {
            fs::write(&file, &current).unwrap();
        }
        assert_eq!(fs::read_to_string(&file).unwrap_or_default(), current, "run with UPDATE_CONTRACT=1");
    }
}
