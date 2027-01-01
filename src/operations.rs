//! Durable history: jobs and their runs, deployments, app activity, operator actions and alerts.

use std::collections::BTreeSet;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::ctx::{Outcome, now_ms};
use crate::history::Deployment;

pub const JOB_LIMIT: usize = 100;
const HISTORY_LIMIT: i64 = 100;
const LATE_WINDOW_MS: i64 = 60_000;

pub struct Operations(Mutex<Connection>);

/// A job as it runs, and as it is stored.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct JobSpec {
    pub name: String,
    /// Compose service whose image runs the command. Empty for the only one the app has.
    pub service: String,
    pub schedule: String,
    pub command: Vec<String>,
    pub timeout_seconds: u32,
    pub paused: bool,
}

impl JobSpec {
    pub fn validate(&mut self) -> Result<()> {
        self.name = self.name.trim().into();
        self.schedule = self.schedule.trim().into();
        if self.name.is_empty() || self.name.len() > 80 || self.name.chars().any(char::is_control) {
            bail!("job name must be 1–80 bytes of text");
        }
        if self.service.len() > 128 || !self.service.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b)) {
            bail!("invalid Compose service name");
        }
        let Some(program) = self.command.first() else { bail!("command must contain an executable") };
        if program.is_empty()
            || program.starts_with('-')
            || !program.bytes().all(|b| b.is_ascii_alphanumeric() || b"/_.-+".contains(&b))
        {
            bail!("the first command element must be an executable name or path");
        }
        if self.command.len() > 64
            || self.command.iter().map(String::len).sum::<usize>() > 8192
            || self.command.iter().any(|a| a.contains('\0'))
        {
            bail!("command exceeds the argument limit or contains a NUL byte");
        }
        if !(1..=3600).contains(&self.timeout_seconds) {
            bail!("timeout must be between 1 second and 1 hour");
        }
        if self.schedule.split_whitespace().count() != 5 || self.schedule.len() > 100 {
            bail!("schedule must be a five-field cron expression");
        }
        crate::sched::parse(&self.schedule)?
            .find_next_occurrence(&chrono::Local::now(), false)
            .context("schedule has no upcoming occurrence")?;
        Ok(())
    }

    fn next(&self) -> Option<i64> {
        (!self.paused).then(|| crate::sched::next(&self.schedule)).flatten().map(|at| at.timestamp_millis())
    }
}

#[derive(Serialize)]
pub struct Job {
    id: i64,
    #[serde(flatten)]
    spec: JobSpec,
    next_at: Option<i64>,
}

struct StoredJob {
    id: i64,
    spec: JobSpec,
    next_at: Option<i64>,
    deleted: bool,
}

#[derive(Serialize)]
pub struct Run {
    pub id: i64,
    pub job_id: i64,
    pub name: String,
    pub status: String,
    pub queued_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub scheduled_at: Option<i64>,
    pub message: Option<String>,
}

#[derive(Debug)]
pub struct Pending {
    pub id: i64,
    pub app: String,
    pub container: String,
}

pub enum Edit<T> {
    Done(T),
    Missing,
    Conflict(&'static str),
}

#[derive(Serialize)]
pub struct OperatorOperation {
    id: i64,
    pub kind: String,
    pub app: Option<String>,
    pub status: String,
    created_at: i64,
    finished_at: Option<i64>,
    #[serde(skip)]
    pub logs: String,
}

fn insert_operation(conn: &Connection, kind: &str, app: Option<&str>, reference: Option<i64>) -> Result<i64> {
    conn.execute(
        "INSERT INTO operator_operations(kind,app,reference,status,created_at) VALUES(?,?,?,'queued',?)",
        params![kind, app, reference, now_ms()],
    )?;
    Ok(conn.last_insert_rowid())
}

#[derive(Serialize)]
pub struct Activity {
    pub at: i64,
    pub kind: &'static str,
    pub status: String,
    pub label: String,
    pub detail: Option<String>,
    pub target: &'static str,
}

fn parse_spec(row: &Row<'_>, index: usize) -> rusqlite::Result<JobSpec> {
    let json: String = row.get(index)?;
    serde_json::from_str(&json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(e)))
}

impl Operations {
    pub fn open(path: &Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(path)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             BEGIN;
             CREATE TABLE IF NOT EXISTS jobs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, app TEXT NOT NULL, name TEXT NOT NULL,
                spec TEXT NOT NULL, next_at INTEGER, deleted_at INTEGER
             );
             CREATE UNIQUE INDEX IF NOT EXISTS job_names ON jobs(app, name) WHERE deleted_at IS NULL;
             CREATE TABLE IF NOT EXISTS job_runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT, job_id INTEGER NOT NULL REFERENCES jobs(id),
                app TEXT NOT NULL, name TEXT NOT NULL, spec TEXT NOT NULL, container TEXT NOT NULL UNIQUE,
                status TEXT NOT NULL, queued_at INTEGER NOT NULL, started_at INTEGER, finished_at INTEGER,
                scheduled_at INTEGER, message TEXT, logs TEXT NOT NULL DEFAULT ''
             );
             CREATE INDEX IF NOT EXISTS job_runs_app ON job_runs(app, id);
             CREATE UNIQUE INDEX IF NOT EXISTS one_active_run ON job_runs(job_id)
                WHERE status IN ('queued', 'running', 'cancelling');
             CREATE TABLE IF NOT EXISTS backup_activity (
                id INTEGER PRIMARY KEY, app TEXT NOT NULL, kind TEXT NOT NULL, at INTEGER NOT NULL,
                ok INTEGER NOT NULL, message TEXT
             );
             CREATE INDEX IF NOT EXISTS backup_activity_app ON backup_activity(app, id);
             CREATE TABLE IF NOT EXISTS operator_operations (
                id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, app TEXT, reference INTEGER,
                status TEXT NOT NULL, created_at INTEGER NOT NULL, finished_at INTEGER, logs TEXT NOT NULL DEFAULT ''
             );
             CREATE TABLE IF NOT EXISTS deployments (
                seq INTEGER PRIMARY KEY AUTOINCREMENT, app TEXT NOT NULL, id TEXT NOT NULL,
                data TEXT NOT NULL, logs TEXT NOT NULL DEFAULT ''
             );
             CREATE UNIQUE INDEX IF NOT EXISTS deployment_ids ON deployments(app, id);
             CREATE TABLE IF NOT EXISTS alerts (key TEXT PRIMARY KEY, title TEXT NOT NULL, at INTEGER NOT NULL);
             COMMIT;",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    pub fn jobs(&self, app: &str) -> Result<Vec<Job>> {
        let conn = self.0.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, spec, next_at FROM jobs WHERE app=? AND deleted_at IS NULL ORDER BY name")?;
        Ok(stmt
            .query_map([app], |row| Ok(Job { id: row.get(0)?, spec: parse_spec(row, 1)?, next_at: row.get(2)? }))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn reconcile_jobs(&self, app: &str, desired: &[JobSpec]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let stored = {
            let mut stmt = tx.prepare(
                "SELECT id,spec,next_at,deleted_at IS NOT NULL FROM jobs WHERE app=?
                 ORDER BY deleted_at IS NOT NULL,id DESC",
            )?;
            stmt.query_map([app], |row| {
                Ok(StoredJob { id: row.get(0)?, spec: parse_spec(row, 1)?, next_at: row.get(2)?, deleted: row.get(3)? })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut cancelled = false;
        for spec in desired {
            // A job that comes back keeps its id and run history.
            if let Some(old) = stored.iter().find(|job| job.spec.name == spec.name) {
                if !old.deleted && old.spec == *spec {
                    continue;
                }
                let new_schedule = old.deleted || old.spec.schedule != spec.schedule || old.spec.paused != spec.paused;
                let next = if new_schedule { spec.next() } else { old.next_at };
                tx.execute(
                    "UPDATE jobs SET spec=?1,next_at=?2,deleted_at=NULL WHERE id=?3",
                    params![serde_json::to_string(spec)?, next, old.id],
                )?;
                if new_schedule && !old.deleted {
                    cancelled |= tx.execute(
                        "UPDATE job_runs SET status='cancelled',finished_at=?,message='Job schedule changed'
                         WHERE job_id=? AND status='queued' AND scheduled_at IS NOT NULL",
                        params![now_ms(), old.id],
                    )? > 0;
                }
            } else {
                tx.execute(
                    "INSERT INTO jobs(app,name,spec,next_at) VALUES(?,?,?,?)",
                    params![app, spec.name, serde_json::to_string(spec)?, spec.next()],
                )?;
            }
        }
        for old in stored.iter().filter(|job| !job.deleted) {
            if desired.iter().any(|spec| spec.name == old.spec.name) {
                continue;
            }
            tx.execute("UPDATE jobs SET deleted_at=?,next_at=NULL WHERE id=?", params![now_ms(), old.id])?;
            tx.execute(
                "UPDATE job_runs SET status='cancelled',finished_at=?,message='Job removed from infra'
                 WHERE job_id=? AND status='queued'",
                params![now_ms(), old.id],
            )?;
            cancelled = true;
        }
        if cancelled {
            trim_runs(&tx, app)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn enqueue(&self, app: &str, id: i64) -> Result<Edit<(i64, i64)>> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let found: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE app=? AND id=? AND deleted_at IS NULL)",
            params![app, id],
            |r| r.get(0),
        )?;
        if !found {
            return Ok(Edit::Missing);
        }
        Ok(match insert_run(&tx, id, None)? {
            Some(id) => {
                let operation = insert_operation(&tx, "job_run", Some(app), Some(id))?;
                tx.commit()?;
                Edit::Done((id, operation))
            }
            None => Edit::Conflict("this job already has a queued or running run"),
        })
    }

    pub fn start_operation(&self, kind: &str, app: Option<&str>, reference: Option<i64>) -> Result<i64> {
        let conn = self.0.lock().unwrap();
        insert_operation(&conn, kind, app, reference)
    }

    pub fn mark_operation_running(&self, id: i64) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute("UPDATE operator_operations SET status='running' WHERE id=? AND status='queued'", [id])?;
        Ok(())
    }

    pub fn finish_operation(&self, id: i64, ok: bool, logs: &str) -> Result<()> {
        let status = if ok { "succeeded" } else { "failed" };
        let conn = self.0.lock().unwrap();
        conn.execute(
            "UPDATE operator_operations SET status=?, finished_at=?, logs=? WHERE id=?",
            params![status, now_ms(), logs, id],
        )?;
        Self::trim_operations(&conn)
    }

    pub fn mark_sync_operations_running(&self, reference: u64) -> Result<()> {
        self.0.lock().unwrap().execute(
            "UPDATE operator_operations SET status='running' WHERE kind='sync' AND status='queued' AND reference<=?",
            [reference as i64],
        )?;
        Ok(())
    }

    pub fn finish_sync_operations(&self, reference: u64, ok: bool, logs: &str) -> Result<()> {
        let status = if ok { "succeeded" } else { "failed" };
        let conn = self.0.lock().unwrap();
        conn.execute(
            "UPDATE operator_operations SET status=?, finished_at=?, logs=? WHERE kind='sync' AND status IN ('queued','running') AND reference<=?",
            params![status, now_ms(), logs, reference as i64],
        )?;
        Self::trim_operations(&conn)
    }

    pub fn recover_operator_operations(&self) -> Result<()> {
        let conn = self.0.lock().unwrap();
        conn.execute(
            "UPDATE operator_operations SET status='interrupted', finished_at=?, logs='Automata was restarted' WHERE kind NOT IN ('job_run','job_cancel') AND status IN ('queued','running')",
            [now_ms()],
        )?;
        Self::trim_operations(&conn)
    }

    fn trim_operations(conn: &Connection) -> Result<()> {
        conn.execute("DELETE FROM operator_operations WHERE finished_at IS NOT NULL AND id NOT IN (SELECT id FROM operator_operations ORDER BY id DESC LIMIT 500)", [])?;
        Ok(())
    }

    pub fn operation(&self, id: i64) -> Result<Option<OperatorOperation>> {
        let conn = self.0.lock().unwrap();
        Ok(conn.query_row(
            "SELECT o.id,o.kind,o.app,CASE WHEN o.kind IN ('job_run','job_cancel') THEN COALESCE(r.status,o.status) ELSE o.status END,
                    o.created_at,COALESCE(r.finished_at,o.finished_at),COALESCE(r.logs,o.logs)
             FROM operator_operations o LEFT JOIN job_runs r ON o.kind IN ('job_run','job_cancel') AND r.app=o.app AND r.id=o.reference
             WHERE o.id=?",
            [id],
            |row| Ok(OperatorOperation {
                id: row.get(0)?, kind: row.get(1)?, app: row.get(2)?, status: row.get(3)?,
                created_at: row.get(4)?, finished_at: row.get(5)?, logs: row.get(6)?,
            }),
        ).optional()?)
    }

    /// Advance schedules atomically with enqueueing their latest due occurrence.
    pub fn schedule(&self, available: impl Fn(&str) -> bool) -> Result<bool> {
        let now = now_ms();
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let due = {
            let mut stmt =
                tx.prepare("SELECT id, app, spec, next_at FROM jobs WHERE next_at<=? AND deleted_at IS NULL")?;
            stmt.query_map([now], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, parse_spec(r, 2)?, r.get::<_, i64>(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let changed = !due.is_empty();
        for (id, app, spec, due_at) in due {
            if now.saturating_sub(due_at) < LATE_WINDOW_MS && available(&app) {
                insert_run(&tx, id, Some(due_at))?;
            }
            tx.execute("UPDATE jobs SET next_at=? WHERE id=?", params![spec.next(), id])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub fn pending(&self, interrupted: bool) -> Result<Vec<Pending>> {
        let conn = self.0.lock().unwrap();
        let sql = if interrupted {
            "SELECT id, app, container FROM job_runs WHERE status IN ('running','cancelling') ORDER BY id"
        } else {
            "SELECT r.id, r.app, r.container FROM job_runs r JOIN jobs j ON j.id=r.job_id
             WHERE r.status='queued' AND j.deleted_at IS NULL
             AND r.id=(SELECT min(id) FROM job_runs WHERE app=r.app AND status='queued')
             ORDER BY r.id"
        };
        let mut stmt = conn.prepare(sql)?;
        Ok(stmt
            .query_map([], |r| Ok(Pending { id: r.get(0)?, app: r.get(1)?, container: r.get(2)? }))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn claim(&self, id: i64) -> Result<Option<JobSpec>> {
        let conn = self.0.lock().unwrap();
        let spec = conn
            .query_row("SELECT spec FROM job_runs WHERE id=? AND status='queued'", [id], |r| parse_spec(r, 0))
            .optional()?;
        if spec.is_some() {
            conn.execute("UPDATE job_runs SET status='running', started_at=? WHERE id=?", params![now_ms(), id])?;
        }
        Ok(spec)
    }

    pub fn cancel(&self, app: &str, id: i64) -> Result<Edit<i64>> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let status: Option<String> = tx
            .query_row("SELECT status FROM job_runs WHERE app=? AND id=?", params![app, id], |r| r.get(0))
            .optional()?;
        match status.as_deref() {
            None => return Ok(Edit::Missing),
            Some("queued") => {
                tx.execute("UPDATE job_runs SET status='cancelled', finished_at=? WHERE id=?", params![now_ms(), id])?;
                trim_runs(&tx, app)?;
            }
            Some("running" | "cancelling") => {
                tx.execute("UPDATE job_runs SET status='cancelling' WHERE id=?", [id])?;
            }
            _ => return Ok(Edit::Conflict("this run has already finished")),
        }
        let op = insert_operation(&tx, "job_cancel", Some(app), Some(id))?;
        trim_runs(&tx, app)?;
        tx.commit()?;
        Ok(Edit::Done(op))
    }

    pub fn cancelling(&self, id: i64) -> Result<bool> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .query_row("SELECT status='cancelling' FROM job_runs WHERE id=?", [id], |r| r.get(0))?)
    }

    pub fn finish(&self, app: &str, id: i64, status: &str, message: Option<&str>, logs: &str) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute("UPDATE job_runs SET status=?, finished_at=?, message=?, logs=? WHERE id=? AND status IN ('running','cancelling')",
            params![status, now_ms(), message, logs, id])?;
        trim_runs(&tx, app)?;
        tx.commit()?;
        Ok(())
    }

    pub fn runs(&self, app: &str) -> Result<Vec<Run>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id,job_id,name,status,queued_at,started_at,finished_at,scheduled_at,message
             FROM job_runs WHERE app=? ORDER BY (finished_at IS NULL) DESC,id DESC LIMIT 100",
        )?;
        Ok(stmt
            .query_map([app], |r| {
                Ok(Run {
                    id: r.get(0)?,
                    job_id: r.get(1)?,
                    name: r.get(2)?,
                    status: r.get(3)?,
                    queued_at: r.get(4)?,
                    started_at: r.get(5)?,
                    finished_at: r.get(6)?,
                    scheduled_at: r.get(7)?,
                    message: r.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn logs(&self, app: &str, id: i64) -> Result<Option<String>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .query_row("SELECT logs FROM job_runs WHERE app=? AND id=?", params![app, id], |r| r.get(0))
            .optional()?)
    }

    /// Record a backup, restore or Access change for an app.
    pub fn record_activity(&self, app: &str, kind: &'static str, outcome: &Outcome) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO backup_activity(app,kind,at,ok,message) VALUES(?,?,?,?,?)",
            params![app, kind, outcome.at, outcome.ok, outcome.message],
        )?;
        tx.execute(
            "DELETE FROM backup_activity WHERE app=?1 AND id NOT IN
            (SELECT id FROM backup_activity WHERE app=?1 ORDER BY id DESC LIMIT ?2)",
            params![app, HISTORY_LIMIT],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The last outcome of one kind of activity.
    pub fn last_activity(&self, app: &str, kind: &str) -> Result<Option<Outcome>> {
        let conn = self.0.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT at,ok,message FROM backup_activity WHERE app=? AND kind=? ORDER BY id DESC LIMIT 1",
                [app, kind],
                |r| Ok(Outcome { at: r.get(0)?, ok: r.get(1)?, message: r.get(2)? }),
            )
            .optional()?)
    }

    /// Jobs whose last finished run did not succeed, with what went wrong.
    pub fn failing_jobs(&self, app: &str) -> Result<Vec<(String, String)>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT j.spec, r.status, r.message FROM jobs j JOIN job_runs r ON r.id=(
                SELECT max(id) FROM job_runs WHERE job_id=j.id AND status NOT IN ('queued','running','cancelling','cancelled'))
             WHERE j.app=? AND j.deleted_at IS NULL AND r.status!='succeeded' ORDER BY j.name",
        )?;
        let rows = stmt
            .query_map([app], |r| Ok((parse_spec(r, 0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter(|(spec, ..)| !spec.paused)
            .map(|(spec, status, message)| (spec.name, message.unwrap_or_else(|| status.replace('_', " "))))
            .collect())
    }

    pub fn activity(&self, app: &str) -> Result<Vec<Activity>> {
        let conn = self.0.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT kind,at,ok,message FROM backup_activity WHERE app=? ORDER BY id DESC LIMIT 50")?;
        Ok(stmt
            .query_map([app], |r| {
                let (kind, label) = match r.get::<_, String>(0)?.as_str() {
                    "restore" => ("restore", "Restore"),
                    "restore_test" => ("restore_test", "Test restore"),
                    "restart" => ("restart", "Restarted"),
                    "retry" => ("retry", "Retried"),
                    "repair" => ("repair", "Recreated missing containers"),
                    "access_apply" => ("access_apply", "Applied Access policy"),
                    "access_adopt" => ("access_adopt", "Recorded Access ownership"),
                    "access_repair" => ("access_repair", "Repaired Access policy"),
                    "access_retire" => ("access_retire", "Retired Access management"),
                    "access_delete" => ("access_delete", "Deleted Access application"),
                    _ => ("backup", "Backup"),
                };
                Ok(Activity {
                    kind,
                    at: r.get(1)?,
                    status: if r.get(2)? { "succeeded" } else { "failed" }.into(),
                    label: label.into(),
                    detail: r.get(3)?,
                    target: if kind.starts_with("access_") || matches!(kind, "repair" | "restart" | "retry") {
                        "overview"
                    } else {
                        "backups"
                    },
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_deployment(&self, app: &str, entry: &Deployment) -> Result<()> {
        let conn = self.0.lock().unwrap();
        insert_deployment(&conn, app, entry)
    }

    /// Newest first, without logs.
    pub fn deployments(&self, app: &str) -> Result<Vec<Deployment>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare("SELECT data, logs != '' FROM deployments WHERE app=? ORDER BY seq DESC")?;
        Ok(stmt.query_map([app], parse_deployment)?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn deployment(&self, app: &str, id: &str) -> Result<Option<Deployment>> {
        let conn = self.0.lock().unwrap();
        Ok(conn
            .query_row("SELECT data, logs != '' FROM deployments WHERE app=? AND id=?", [app, id], parse_deployment)
            .optional()?)
    }

    pub fn deployment_logs(&self, app: &str, id: &str) -> Result<Option<String>> {
        let conn = self.0.lock().unwrap();
        Ok(conn.query_row("SELECT logs FROM deployments WHERE app=? AND id=?", [app, id], |r| r.get(0)).optional()?)
    }

    /// Keep exactly these entries, saving what changed in them. Their logs stay.
    pub fn retain_deployments(&self, app: &str, keep: &[Deployment]) -> Result<()> {
        let mut conn = self.0.lock().unwrap();
        let tx = conn.transaction()?;
        let stored = {
            let mut stmt = tx.prepare("SELECT id FROM deployments WHERE app=?")?;
            stmt.query_map([app], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let kept: BTreeSet<_> = keep.iter().map(|entry| entry.id.as_str()).collect();
        for id in stored.iter().filter(|id| !kept.contains(id.as_str())) {
            tx.execute("DELETE FROM deployments WHERE app=? AND id=?", [app, id])?;
        }
        for entry in keep {
            tx.execute(
                "UPDATE deployments SET data=?3 WHERE app=?1 AND id=?2 AND data != ?3",
                params![app, entry.id, deployment_json(entry)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn delete_deployments(&self, app: &str) -> Result<()> {
        self.0.lock().unwrap().execute("DELETE FROM deployments WHERE app=?", [app])?;
        Ok(())
    }

    /// Image ids that any retained release still needs.
    pub fn retained_images(&self) -> Result<BTreeSet<String>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare("SELECT data, 0 FROM deployments")?;
        let entries = stmt.query_map([], parse_deployment)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(entries.into_iter().filter(|d| d.release.is_some()).flat_map(|d| d.images.into_values()).collect())
    }

    /// Alerts that were sent and have not been resolved.
    pub fn alerts(&self) -> Result<Vec<(String, String)>> {
        let conn = self.0.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, title FROM alerts ORDER BY at")?;
        Ok(stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_alert(&self, key: &str, title: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute("INSERT OR REPLACE INTO alerts(key,title,at) VALUES(?,?,?)", params![key, title, now_ms()])?;
        Ok(())
    }

    pub fn remove_alert(&self, key: &str) -> Result<()> {
        self.0.lock().unwrap().execute("DELETE FROM alerts WHERE key=?", [key])?;
        Ok(())
    }
}

/// The entry as stored; logs have their own column.
fn deployment_json(entry: &Deployment) -> Result<String> {
    let mut value = serde_json::to_value(entry)?;
    if let Some(object) = value.as_object_mut() {
        object.insert("logs".into(), serde_json::json!([]));
    }
    Ok(value.to_string())
}

fn insert_deployment(conn: &Connection, app: &str, entry: &Deployment) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO deployments(app,id,data,logs) VALUES(?,?,?,?)",
        params![app, entry.id, deployment_json(entry)?, entry.logs.join("\n")],
    )?;
    Ok(())
}

fn parse_deployment(row: &Row<'_>) -> rusqlite::Result<Deployment> {
    let json: String = row.get(0)?;
    let mut entry: Deployment = serde_json::from_str(&json)
        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e)))?;
    entry.has_logs = row.get(1)?;
    Ok(entry)
}

fn trim_runs(conn: &Connection, app: &str) -> Result<()> {
    conn.execute(
        "UPDATE operator_operations SET (status,finished_at,logs) =
             (SELECT r.status,r.finished_at,r.logs FROM job_runs r WHERE r.id=operator_operations.reference)
         WHERE app=? AND kind IN ('job_run','job_cancel') AND finished_at IS NULL
           AND reference IN (SELECT id FROM job_runs WHERE app=? AND finished_at IS NOT NULL)",
        [app, app],
    )?;
    Operations::trim_operations(conn)?;
    conn.execute(
        "DELETE FROM job_runs WHERE app=?1 AND finished_at IS NOT NULL AND id NOT IN
         (SELECT id FROM job_runs WHERE app=?1 AND finished_at IS NOT NULL ORDER BY id DESC LIMIT ?2)",
        params![app, HISTORY_LIMIT],
    )?;
    conn.execute(
        "DELETE FROM jobs WHERE app=? AND deleted_at IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM job_runs WHERE job_id=jobs.id)",
        [app],
    )?;
    Ok(())
}

fn insert_run(conn: &Connection, id: i64, due: Option<i64>) -> Result<Option<i64>> {
    let mut salt = [0u8; 12];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut salt)
        .map_err(|_| anyhow::anyhow!("could not generate a job run ID"))?;
    let container = format!("automata-job-{}", hex::encode(salt));
    let wrote = conn.execute(
        "INSERT INTO job_runs(job_id,app,name,spec,container,status,queued_at,scheduled_at)
         SELECT id,app,name,spec,?2,'queued',?3,?4 FROM jobs WHERE id=?1 AND deleted_at IS NULL
         AND NOT EXISTS(SELECT 1 FROM job_runs WHERE job_id=?1 AND status IN ('queued','running','cancelling'))",
        params![id, container, now_ms(), due],
    )?;
    Ok((wrote == 1).then(|| conn.last_insert_rowid()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(schedule: &str) -> JobSpec {
        JobSpec {
            name: "Refresh".into(),
            service: "app".into(),
            schedule: schedule.into(),
            command: vec!["true".into()],
            timeout_seconds: 10,
            paused: false,
        }
    }

    #[test]
    fn a_job_that_comes_back_keeps_its_id_schedule_and_history() {
        let db = Operations::init(Connection::open_in_memory().unwrap()).unwrap();
        let spec = job("0 * * * *");
        let specs = std::slice::from_ref(&spec);
        db.reconcile_jobs("demo", specs).unwrap();
        let (id, next) = (db.jobs("demo").unwrap()[0].id, db.jobs("demo").unwrap()[0].next_at);
        db.reconcile_jobs("demo", specs).unwrap();
        assert_eq!((db.jobs("demo").unwrap()[0].id, db.jobs("demo").unwrap()[0].next_at), (id, next));

        assert!(matches!(db.enqueue("other", id).unwrap(), Edit::Missing));
        let Edit::Done((run, _)) = db.enqueue("demo", id).unwrap() else { panic!("queue") };
        assert!(db.claim(run).unwrap().is_some());
        db.reconcile_jobs("demo", &[]).unwrap();
        assert!(db.jobs("demo").unwrap().is_empty());
        db.reconcile_jobs("demo", specs).unwrap();
        assert_eq!(db.jobs("demo").unwrap()[0].id, id);
        assert!(matches!(db.enqueue("demo", id).unwrap(), Edit::Conflict(_)));
        db.finish("demo", run, "succeeded", None, "output").unwrap();
        let Edit::Done((queued, _)) = db.enqueue("demo", id).unwrap() else { panic!("queue again") };
        db.reconcile_jobs("demo", &[]).unwrap();
        assert!(db.claim(queued).unwrap().is_none());
        assert_eq!(db.runs("demo").unwrap().len(), 2);
        assert_eq!(db.logs("demo", run).unwrap().as_deref(), Some("output"));
    }

    #[test]
    fn pausing_cancels_a_queued_occurrence_but_allows_manual_runs() {
        let db = Operations::init(Connection::open_in_memory().unwrap()).unwrap();
        let mut spec = job("* * * * *");
        db.reconcile_jobs("demo", std::slice::from_ref(&spec)).unwrap();
        let id = db.jobs("demo").unwrap()[0].id;
        db.0.lock().unwrap().execute("UPDATE jobs SET next_at=? WHERE id=?", params![now_ms() - 1, id]).unwrap();
        assert!(db.schedule(|app| app == "demo").unwrap());
        let scheduled = db.runs("demo").unwrap().pop().unwrap();
        assert!(scheduled.scheduled_at.is_some());
        spec.paused = true;
        db.reconcile_jobs("demo", &[spec]).unwrap();
        assert_eq!(db.runs("demo").unwrap()[0].status, "cancelled");
        assert!(db.claim(scheduled.id).unwrap().is_none());
        assert!(matches!(db.enqueue("demo", id).unwrap(), Edit::Done(_)));
    }
}
