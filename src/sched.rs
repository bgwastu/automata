//! One scheduler loop for every periodic job: backups, image checks, cleanup and self-update.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use chrono::{DateTime, Local};
use croner::Cron;

use crate::ctx::Ctx;

pub fn parse(expr: &str) -> Result<Cron> {
    expr.parse::<Cron>().map_err(|e| anyhow!("invalid cron \"{expr}\": {e}"))
}

/// The first occurrence after a moment, both in milliseconds.
pub fn next_after(expr: &str, at: i64) -> Option<i64> {
    let at = DateTime::from_timestamp(at / 1000, 0)?.with_timezone(&Local);
    Some(parse(expr).ok()?.find_next_occurrence(&at, false).ok()?.timestamp_millis())
}

pub fn next(expr: &str) -> Option<DateTime<Local>> {
    parse(expr).ok()?.find_next_occurrence(&Local::now(), false).ok()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    Backup(String),
    Images,
    SelfUpdate,
    Cleanup,
    TestRestore,
}

struct Entry {
    job: Job,
    expr: String,
    next: Option<DateTime<Local>>,
}

#[derive(Default)]
pub struct Scheduler {
    entries: Mutex<Vec<Entry>>,
}

impl Scheduler {
    /// Replace the job list. Jobs whose schedule did not change keep their next run time. One that is
    /// new here and marked as missed runs right away.
    pub fn set(&self, jobs: Vec<(Job, String, bool)>) {
        let mut entries = self.entries.lock().unwrap();
        let old = std::mem::take(&mut *entries);
        *entries = jobs
            .into_iter()
            .map(|(job, expr, missed)| {
                let next = match old.iter().find(|e| e.job == job) {
                    Some(known) if known.expr == expr => known.next,
                    None if missed => Some(Local::now()),
                    _ => next(&expr),
                };
                Entry { job, expr, next }
            })
            .collect();
    }

    fn due(&self) -> Vec<Job> {
        let now = Local::now();
        let mut entries = self.entries.lock().unwrap();
        let mut due = vec![];
        for e in entries.iter_mut() {
            if e.next.is_some_and(|n| n <= now) {
                due.push(e.job.clone());
                e.next = next(&e.expr);
            }
        }
        due
    }
}

pub async fn run(ctx: Arc<Ctx>) {
    loop {
        tokio::time::sleep(Duration::from_secs(15)).await;
        for job in ctx.scheduler.due() {
            let ctx = ctx.clone();
            tokio::spawn(async move { crate::reconcile::job(&ctx, job).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missed_job_runs_once_at_startup() {
        let scheduler = Scheduler::default();
        let jobs = |missed| {
            vec![
                (Job::Backup("web".into()), "0 0 1 1 *".to_string(), missed),
                (Job::Cleanup, "0 0 1 1 *".into(), false),
            ]
        };
        scheduler.set(jobs(true));
        assert_eq!(scheduler.due(), [Job::Backup("web".into())]);
        scheduler.set(jobs(true));
        assert!(scheduler.due().is_empty(), "the backup that is running is not started again");
        assert_eq!(next_after("0 3 * * *", 0), next_after("0 3 * * *", 1));
        assert!(next_after("0 3 * * *", now()).unwrap() > now());
    }

    fn now() -> i64 {
        crate::ctx::now_ms()
    }
}
