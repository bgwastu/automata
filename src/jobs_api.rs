//! Job and activity endpoints for the dashboard and host operator API.

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use serde_json::json;

use crate::ctx::Ctx;
use crate::history::{self, Kind};
use crate::operations::{Activity, Edit, JobSpec};

type Ctxt = State<Arc<Ctx>>;

pub fn read_routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/apps/{app}/activity", get(activity))
        .route("/api/apps/{app}/jobs", get(list))
        .route("/api/apps/{app}/job-runs/{id}/logs", get(logs))
}

pub fn write_routes() -> Router<Arc<Ctx>> {
    Router::new()
        .route("/api/apps/{app}/jobs", post(create))
        .route("/api/apps/{app}/jobs/{id}", patch(update).delete(delete))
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
    let services = history::active(&ctx, &app)
        .and_then(|d| d.release.map(|_| d.images.into_keys().collect::<Vec<_>>()))
        .unwrap_or_default();
    Ok(Json(json!({
        "jobs": ctx.operations.jobs(&app)?,
        "runs": ctx.operations.runs(&app)?,
        "services": services,
        "timezone": chrono::Local::now().format("%Z").to_string(),
    }))
    .into_response())
}

async fn create(State(ctx): Ctxt, Path(app): Path<String>, Json(spec): Json<JobSpec>) -> Reply {
    save(&ctx, &app, None, spec)
}

async fn update(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>, Json(spec): Json<JobSpec>) -> Reply {
    save(&ctx, &app, Some(id), spec)
}

fn save(ctx: &Ctx, app: &str, id: Option<i64>, mut spec: JobSpec) -> Reply {
    check_app(ctx, app)?;
    let next = spec.validate().map_err(|e| ApiError(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
    let status = if id.is_some() { StatusCode::OK } else { StatusCode::CREATED };
    edit(ctx, ctx.operations.save_job(app, id, spec, next)?, |id| (status, Json(json!({ "id": id }))).into_response())
}

async fn delete(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    edit(&ctx, ctx.operations.delete_job(&app, id)?, |_| StatusCode::NO_CONTENT.into_response())
}

async fn run(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    edit(&ctx, ctx.operations.enqueue(&app, id)?, |id| {
        (StatusCode::ACCEPTED, Json(json!({ "id": id }))).into_response()
    })
}

async fn cancel(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    edit(&ctx, ctx.operations.cancel(&app, id)?, |_| StatusCode::ACCEPTED.into_response())
}

async fn logs(State(ctx): Ctxt, Path((app, id)): Path<(String, i64)>) -> Reply {
    check_app(&ctx, &app)?;
    let body = ctx.operations.logs(&app, id)?.ok_or_else(missing)?;
    Ok(([(header::CACHE_CONTROL, "no-store"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response())
}

async fn activity(State(ctx): Ctxt, Path(app): Path<String>) -> Reply {
    check_app(&ctx, &app)?;
    let mut entries = ctx.operations.backups(&app)?;
    ctx.app(&app, |state| {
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
        entries.extend(state.deployments.iter().map(|d| {
            let label = match d.kind {
                Kind::Imported => "Existing release",
                Kind::Deploy => "Deploy",
                Kind::ImageUpdate => "Image update",
                Kind::Rollback => "Rollback",
            };
            Activity {
                at: d.at,
                kind: "deployment",
                label: format!("{label} {}", d.rev),
                detail: d.error.clone(),
                status: if d.error.is_some() { "failed" } else { "succeeded" }.into(),
                target: "deployments",
            }
        }));
    });
    entries.extend(ctx.operations.runs(&app)?.into_iter().map(|r| Activity {
        at: r.finished_at.or(r.started_at).unwrap_or(r.queued_at),
        kind: "job",
        status: r.status,
        label: r.name,
        detail: r.message,
        target: "jobs",
    }));
    entries.sort_by_key(|e| std::cmp::Reverse(e.at));
    entries.truncate(50);
    Ok(Json(entries).into_response())
}
