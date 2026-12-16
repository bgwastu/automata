//! Metric samples in SQLite. Host rows have an empty `app`. The `service` and `container` columns
//! are unused and stay empty, so databases written by 0.16 keep working.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::{DAY, FIVE_MINUTES, INTERVAL, Point, Reading, Report, Row};

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS metrics (
      resolution INTEGER NOT NULL, at INTEGER NOT NULL, app TEXT NOT NULL,
      service TEXT NOT NULL, container TEXT NOT NULL,
      cpu REAL, memory REAL, memory_limit REAL, disk REAL, disk_limit REAL, rx REAL, tx REAL,
      PRIMARY KEY (resolution, app, service, container, at)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS metrics_expiry ON metrics (resolution, at);
    CREATE TABLE IF NOT EXISTS batches (at INTEGER PRIMARY KEY, docker_ok INTEGER NOT NULL);";

/// Delete what 0.16 collected and nothing reads anymore, and give the space back.
pub fn drop_unused(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    let db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(10))?;
    db.execute_batch(SCHEMA)?;
    let removed = db.execute("DELETE FROM metrics WHERE resolution < ?1 OR service != ''", [INTERVAL])?;
    db.execute_batch("DROP TABLE IF EXISTS restarts")?;
    if removed > 0 {
        db.execute_batch("VACUUM")?;
    }
    Ok(())
}

pub fn write(
    path: &Path,
    at: i64,
    rows: BTreeMap<String, Reading>,
    docker_ok: bool,
    rollup: Option<i64>,
) -> Result<()> {
    let mut db = Connection::open(path)?;
    db.busy_timeout(Duration::from_secs(2))?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    let tx = db.transaction()?;
    tx.execute_batch(SCHEMA)?;
    tx.execute("INSERT OR REPLACE INTO batches VALUES (?1, ?2)", params![at, docker_ok])?;
    {
        let mut insert = tx.prepare("INSERT OR REPLACE INTO metrics VALUES (?1,?2,?3,'','',?4,?5,?6,?7,?8,?9,?10)")?;
        for (app, value) in rows {
            insert.execute(params![
                INTERVAL,
                at,
                app,
                value.cpu,
                value.memory,
                value.memory_limit,
                value.disk,
                value.disk_limit,
                value.rx,
                value.tx,
            ])?;
        }
    }
    if let Some(since) = rollup {
        // Only roll up completed buckets. Start on a full boundary when reopening the database.
        let since = (since + FIVE_MINUTES - 1).div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
        let until = at.div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
        tx.execute(
            "INSERT OR REPLACE INTO metrics
             SELECT ?1, at / ?1 * ?1, app, '', '', avg(cpu), avg(memory), avg(memory_limit),
               avg(disk), avg(disk_limit), avg(rx), avg(tx)
             FROM metrics WHERE resolution = ?2 AND at >= ?3 AND at < ?4
             GROUP BY at / ?1, app",
            params![FIVE_MINUTES, INTERVAL, since, until],
        )?;
        tx.execute("DELETE FROM metrics WHERE resolution = ?1 AND at < ?2", params![INTERVAL, until - 2 * DAY])?;
        tx.execute("DELETE FROM metrics WHERE resolution = ?1 AND at < ?2", params![FIVE_MINUTES, until - 30 * DAY])?;
        tx.execute("DELETE FROM batches WHERE at < ?1", [until - 2 * DAY])?;
    }
    tx.commit()?;
    Ok(())
}

fn reading(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Reading> {
    Ok(Reading {
        cpu: row.get(index)?,
        memory: row.get(index + 1)?,
        memory_limit: row.get(index + 2)?,
        disk: row.get(index + 3)?,
        disk_limit: row.get(index + 4)?,
        rx: row.get(index + 5)?,
        tx: row.get(index + 6)?,
    })
}

pub fn read(path: &Path, report: &mut Report, resolution: i64, app: &str) -> Result<()> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_secs(2))?;
    let tx = db.transaction()?;
    let latest: Option<(i64, bool)> = tx
        .query_row("SELECT at, docker_ok FROM batches WHERE at <= ?1 ORDER BY at DESC LIMIT 1", [report.to], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    let Some((at, docker_ok)) = latest else { return Ok(()) };
    report.collected_at = Some(at);
    report.docker_ok = Some(docker_ok);
    report.latest = tx
        .query_row(
            "SELECT cpu, memory, memory_limit, disk, disk_limit, rx, tx FROM metrics
             WHERE resolution = ?1 AND at = ?2 AND app = ?3 AND service = ''",
            params![INTERVAL, at, app],
            |row| reading(row, 0),
        )
        .optional()?;
    if app.is_empty() {
        report.rows = tx
            .prepare(
                "SELECT app, cpu, memory, memory_limit, disk, disk_limit, rx, tx
                 FROM metrics WHERE resolution = ?1 AND at = ?2 AND app != '' AND service = ''",
            )?
            .query_map(params![INTERVAL, at], |row| Ok(Row { app: row.get(0)?, reading: reading(row, 1)? }))?
            .collect::<rusqlite::Result<_>>()?;
    }
    // Five-minute buckets only exist once complete, so add the newest samples to them.
    let raw_tail = at.div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
    report.points = tx.prepare(
        "SELECT at / ?1 * ?1, avg(cpu), avg(memory), avg(memory_limit), avg(disk), avg(disk_limit), avg(rx), avg(tx)
         FROM (
           SELECT at, cpu, memory, memory_limit, disk, disk_limit, rx, tx
           FROM metrics WHERE resolution = ?2 AND app = ?3 AND service = '' AND at >= ?4 AND at <= ?5
           UNION ALL
           SELECT at / ?6 * ?6, avg(cpu), avg(memory), avg(memory_limit), avg(disk), avg(disk_limit), avg(rx), avg(tx)
           FROM metrics WHERE ?2 = ?6 AND resolution = ?7 AND app = ?3 AND service = '' AND at >= ?8 AND at <= ?5
           GROUP BY at / ?6
         ) GROUP BY at / ?1 ORDER BY at / ?1",
    )?.query_map(params![
        report.step, resolution, app, report.from, report.to, FIVE_MINUTES, INTERVAL, raw_tail.max(report.from),
    ], |row| Ok(Point { at: row.get(0)?, reading: reading(row, 1)? }))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::Range;

    #[test]
    fn aggregates_finished_buckets_and_includes_recent_raw_without_double_counting() {
        let dir = std::env::temp_dir().join(format!("automata-metrics-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("monitoring.sqlite");
        let at = 21 * DAY;
        for (offset, cpu) in [(0, Some(40.0)), (INTERVAL, Some(60.0)), (2 * INTERVAL, None), (FIVE_MINUTES, Some(20.0))]
        {
            write(
                &path,
                at + offset,
                BTreeMap::from([("web".into(), Reading { cpu, ..Reading::default() })]),
                true,
                (offset == FIVE_MINUTES).then_some(at),
            )
            .unwrap();
        }
        let mut recent = Report::new(Range::Hour, at + FIVE_MINUTES);
        read(&path, &mut recent, INTERVAL, "web").unwrap();
        assert_eq!(recent.points.len(), 4);
        assert_eq!(recent.points[1].reading.cpu, Some(60.0));
        assert_eq!(recent.points[2].reading.cpu, None);
        assert_eq!(recent.latest.unwrap().cpu, Some(20.0));
        let mut week = Report::new(Range::Week, at + FIVE_MINUTES);
        read(&path, &mut week, FIVE_MINUTES, "web").unwrap();
        assert_eq!(week.points.len(), 1);
        assert_eq!(week.points[0].reading.cpu, Some(35.0));

        // What 0.16 wrote per service and every five seconds goes; the rest stays.
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "INSERT INTO metrics VALUES (5000,1,'web','','',1,1,1,1,1,1,1);
             INSERT INTO metrics VALUES (30000,1,'web','db','',1,1,1,1,1,1,1);
             CREATE TABLE restarts (at INTEGER);",
        )
        .unwrap();
        drop(db);
        drop_unused(&path).unwrap();
        let db = Connection::open(&path).unwrap();
        let count = |sql: &str| db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(count("SELECT count(*) FROM metrics WHERE resolution = 5000 OR service != ''"), 0);
        assert_eq!(count("SELECT count(*) FROM metrics WHERE resolution = 30000"), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
