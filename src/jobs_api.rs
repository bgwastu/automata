//! Job and activity endpoints for the dashboard and host operator API.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;

use crate::ctx::Ctx;
use crate::history::{self, Kind};
use crate::operations::{Activity, Edit};

type Ctxt = State<Arc<Ctx>>;

pub fn read_routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/activity", get(global_activity))
        .route("/api/apps/{app}/activity", get(activity))
        .route("/api/apps/{app}/jobs", get(list))
        .route("/api/apps/{app}/job-runs/{id}/logs", get(logs))
}

pub fn dashboard_write_routes() -> Router<Arc<Ctx>> {
    Router::new().route("/api/apps/{app}/jobs/{id}/run", post(run))
}

pub fn write_routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/apps/{app}/jobs/{id}/run", post(run))
        .route("/api/apps/{app}/job-runs/{id}/cancel", post(cancel))
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        tracing::error!("job or activity request: {err:#}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Could not read or save app operations".into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

type Reply = Result<Response, ApiError>;

fn missing() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "Not found".into())
}

fn check_app(ctx: &Ctx, app: &str) -> Result<(), ApiError> {
    if ctx.config().is_some_and(|c| c.apps.iter().any(|a| a.name == app)) { Ok(()) } else { Err(missing()) }
}

fn edit<T>(ctx: &Ctx, result: Edit<T>, render: impl FnOnce(T) -> Response) -> Reply {
    match result {
        Edit::Done(value) => {
            ctx.changed();
            Ok(render(value))
        }
        Edit::Missing => Err(missing()),
        Edit::Conflict(message) => Err(ApiError(StatusCode::CONFLICT, message.into())),
    }
}

async fn list(State(ctx): Ctxt, Path(app): Path<String>) -> Reply {
    check_app(&ctx, &app)?;
    let images = history::active(&ctx, &app).map(|d| d.images).unwrap_or_default();
    let mut jobs = serde_json::to_value(ctx.operations.jobs(&app)?).map_err(anyhow::Error::from)?;
    for job in jobs.as_array_mut().into_iter().flatten().filter(|job| job["service"] == "") {
        job["service"] = json!(crate::jobs::only_service(&images));
    }
    Ok(Json(json!({
        "jobs": jobs,
        "runs": ctx.operations.runs(&app)?,
        "timezone": chrono::Local::now().format("%Z").to_string(),
    }))
    .into_response())
}

async fn run(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    edit(&ctx, ctx.operations.enqueue(&app, id)?, |(run, operation)| {
        crate::server::accepted_operation(operation, json!({ "id": run }))
    })
}

async fn cancel(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    edit(&ctx, ctx.operations.cancel(&app, id)?, |op| crate::server::accepted_operation(op, json!({ "id": id })))
}

async fn logs(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    let body = ctx.operations.logs(&app, id)?.ok_or_else(missing)?;
    Ok(([(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response())
}

#[derive(serde::Serialize)]
struct GlobalActivity {
    app: String,
    #[serde(flatten)]
    entry: Activity,
}

async fn global_activity(State(ctx): Ctxt) -> Reply {
    let apps: Vec<String> = ctx.config().map(|c| c.apps.iter().map(|a| a.name.clone()).collect()).unwrap_or_default();
    let mut all = Vec::new();
    for app in apps {
        for entry in app_activity(&ctx, &app)? {
            all.push(GlobalActivity { app: app.clone(), entry });
        }
    }
    all.sort_by_key(|item| std::cmp::Reverse(item.entry.at));
    all.truncate(10);
    Ok(Json(all).into_response())
}

async fn activity(State(ctx): Ctxt, Path(app): Path<String>) -> Reply {
    check_app(&ctx, &app)?;
    Ok(Json(app_activity(&ctx, &app)?).into_response())
}

fn app_activity(ctx: &Ctx, app: &str) -> Result<Vec<Activity>, ApiError> {
    let mut entries = ctx.operations.activity(app)?;
    let source = ctx
        .config()
        .and_then(|c| c.apps.iter().find(|item| item.name == app).and_then(crate::commits::Repository::app));
    let infra = crate::commits::Repository::infra(&ctx.env.infra);
    let deployments = history::list(ctx, app);
    ctx.app(app, |state| {
        if !entries.iter().any(|e| e.kind == "backup")
            && let Some(last) = &state.backup
        {
            entries.push(Activity {
                at: last.at,
                kind: "backup",
                label: "Backup".into(),
                detail: last.message.clone(),
                status: if last.ok { "succeeded" } else { "failed" }.into(),
                target: "backups",
            });
        }
        entries.extend(deployments.iter().map(|d| {
            let label = match d.kind {
                Kind::Imported => "Existing release",
                Kind::Deploy => "Deploy",
                Kind::ImageUpdate => "Image update",
                Kind::Rollback => "Rollback",
            };
            Activity {
                at: d.at,
                kind: "deployment",
                label: ctx
                    .commits
                    .describe(d.source.as_ref().or(source.as_ref()), d.commit.as_deref())
                    .or_else(|| ctx.commits.describe_app(infra.as_ref(), d.infra.as_deref(), app))
                    .and_then(|c| c.subject)
                    .filter(|subject| !subject.is_empty())
                    .unwrap_or_else(|| label.into()),
                detail: d.error.clone(),
                status: if d.error.is_some() { "failed" } else { "succeeded" }.into(),
                target: "deployments",
            }
        }));
    });
    entries.extend(ctx.operations.runs(app)?.into_iter().map(|r| Activity {
        at: r.finished_at.or(r.started_at).unwrap_or(r.queued_at),
        kind: "job",
        status: r.status,
        label: r.name,
        detail: r.message,
        target: "jobs",
    }));
    entries.sort_by_key(|e| std::cmp::Reverse(e.at));
    entries.truncate(50);
    Ok(entries)
}
