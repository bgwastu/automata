use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::{DAY, Event, FIVE_MINUTES, INTERVAL, LIVE_INTERVAL, Point, Reading, Report, Row, Target};

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS metrics (
      resolution INTEGER NOT NULL, at INTEGER NOT NULL, app TEXT NOT NULL,
      service TEXT NOT NULL, container TEXT NOT NULL,
      cpu REAL, memory REAL, memory_limit REAL, disk REAL, disk_limit REAL, rx REAL, tx REAL,
      PRIMARY KEY (resolution, app, service, container, at)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS metrics_expiry ON metrics (resolution, at);
    CREATE TABLE IF NOT EXISTS batches (at INTEGER PRIMARY KEY, docker_ok INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS restarts (
      at INTEGER NOT NULL, app TEXT NOT NULL, service TEXT NOT NULL,
      container TEXT NOT NULL, label TEXT NOT NULL,
      PRIMARY KEY (at, app, service, container)
    ) WITHOUT ROWID;";

pub fn write(
    path: &Path,
    at: i64,
    rows: BTreeMap<Target, Reading>,
    events: Vec<Event>,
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
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO metrics VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)")?;
        for (target, value) in rows {
            insert.execute(params![
                LIVE_INTERVAL,
                at,
                target.app,
                target.service,
                target.container,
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
    // Refresh the current archive bucket so historical views also include recent readings.
    let bucket = at.div_euclid(INTERVAL) * INTERVAL;
    tx.execute(
        "INSERT OR REPLACE INTO metrics
         SELECT ?1, ?3, app, service, container, avg(cpu), avg(memory), avg(memory_limit),
           avg(disk), avg(disk_limit), avg(rx), avg(tx)
         FROM metrics WHERE resolution = ?2 AND at >= ?3 AND at <= ?4
         GROUP BY app, service, container",
        params![INTERVAL, LIVE_INTERVAL, bucket, at],
    )?;
    for event in events {
        tx.execute(
            "INSERT OR REPLACE INTO restarts VALUES (?1,?2,?3,?4,?5)",
            params![event.at, event.app, event.service, event.container, event.label],
        )?;
    }
    if let Some(since) = rollup {
        // Only roll up completed buckets. Start on a full boundary when reopening the database.
        let since = (since + FIVE_MINUTES - 1).div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
        let until = at.div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
        tx.execute(
            "INSERT OR REPLACE INTO metrics
             SELECT ?1, at / ?1 * ?1, app, service, container, avg(cpu), avg(memory), avg(memory_limit),
               avg(disk), avg(disk_limit), avg(rx), avg(tx)
             FROM metrics WHERE resolution = ?2 AND at >= ?3 AND at < ?4
             GROUP BY at / ?1, app, service, container",
            params![FIVE_MINUTES, INTERVAL, since, until],
        )?;
        tx.execute("DELETE FROM metrics WHERE resolution = ?1 AND at < ?2", params![LIVE_INTERVAL, until - DAY / 24])?;
        tx.execute("DELETE FROM metrics WHERE resolution = ?1 AND at < ?2", params![INTERVAL, until - 2 * DAY])?;
        tx.execute("DELETE FROM metrics WHERE resolution = ?1 AND at < ?2", params![FIVE_MINUTES, until - 30 * DAY])?;
        tx.execute("DELETE FROM batches WHERE at < ?1", [until - 2 * DAY])?;
        tx.execute("DELETE FROM restarts WHERE at < ?1", [until - 30 * DAY])?;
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

pub fn read(path: &Path, report: &mut Report, resolution: i64, target: &Target) -> Result<()> {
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
         WHERE resolution = ?1 AND at = ?2 AND app = ?3 AND service = ?4 AND container = ?5",
            params![LIVE_INTERVAL, at, target.app, target.service, target.container],
            |row| reading(row, 0),
        )
        .optional()?;
    if target.container.is_empty() {
        report.rows = tx
            .prepare(
                "SELECT app, service, container, cpu, memory, memory_limit, disk, disk_limit, rx, tx
             FROM metrics WHERE resolution = ?1 AND at = ?2 AND (
               (?3 = '' AND app != '' AND service = '') OR
               (?3 != '' AND app = ?3 AND service != '' AND container = '' AND ?4 = '') OR
               (?4 != '' AND app = ?3 AND service = ?4 AND container != '')
             )",
            )?
            .query_map(params![LIVE_INTERVAL, at, target.app, target.service], |row| {
                Ok(Row {
                    target: Target { app: row.get(0)?, service: row.get(1)?, container: row.get(2)? },
                    reading: reading(row, 3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
    }
    let raw_tail = at.div_euclid(FIVE_MINUTES) * FIVE_MINUTES;
    report.points = tx.prepare(
        "SELECT at / ?1 * ?1, avg(cpu), avg(memory), avg(memory_limit), avg(disk), avg(disk_limit), avg(rx), avg(tx)
         FROM (
           SELECT at, cpu, memory, memory_limit, disk, disk_limit, rx, tx
           FROM metrics WHERE resolution = ?2 AND app = ?3 AND service = ?4 AND container = ?5
             AND at >= ?6 AND at <= ?7
           UNION ALL
           SELECT at / ?9 * ?9, avg(cpu), avg(memory), avg(memory_limit), avg(disk), avg(disk_limit), avg(rx), avg(tx)
           FROM metrics WHERE ?2 = ?9 AND resolution = ?8 AND app = ?3 AND service = ?4 AND container = ?5
             AND at >= ?10 AND at <= ?7
           GROUP BY at / ?9
         ) GROUP BY at / ?1 ORDER BY at / ?1",
    )?.query_map(params![
        report.step, resolution, target.app, target.service, target.container,
        report.from, report.to, INTERVAL, FIVE_MINUTES, raw_tail.max(report.from),
    ], |row| Ok(Point { at: row.get(0)?, reading: reading(row, 1)? }))?
        .collect::<rusqlite::Result<_>>()?;
    report.events = tx
        .prepare(
            "SELECT at, app, service, container, label FROM restarts WHERE at >= ?1 AND at <= ?2
         AND (?3 = '' OR app = ?3) AND (?4 = '' OR service = ?4) AND (?5 = '' OR container = ?5)
         ORDER BY at DESC LIMIT 80",
        )?
        .query_map(params![report.from, report.to, target.app, target.service, target.container], |row| {
            Ok(Event {
                at: row.get(0)?,
                app: row.get(1)?,
                service: row.get(2)?,
                container: row.get(3)?,
                label: row.get(4)?,
                kind: "restart",
                failed: false,
            })
        })?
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
        let app = Target::app("web");
        let at = 21 * DAY;
        for (offset, cpu) in [
            (0, Some(40.0)),
            (LIVE_INTERVAL, Some(60.0)),
            (INTERVAL, None),
            (2 * INTERVAL, Some(70.0)),
            (FIVE_MINUTES, Some(20.0)),
        ] {
            write(
                &path,
                at + offset,
                BTreeMap::from([(app.clone(), Reading { cpu, ..Reading::default() })]),
                Vec::new(),
                true,
                (offset == FIVE_MINUTES).then_some(at),
            )
            .unwrap();
        }
        let mut live = Report::new(Range::Live, at + FIVE_MINUTES);
        read(&path, &mut live, LIVE_INTERVAL, &app).unwrap();
        assert_eq!(live.points.len(), 5);
        assert_eq!(live.points[1].reading.cpu, Some(60.0));
        let mut recent = Report::new(Range::Hour, at + FIVE_MINUTES);
        read(&path, &mut recent, INTERVAL, &app).unwrap();
        assert_eq!(recent.points.len(), 4);
        assert_eq!(recent.points[0].reading.cpu, Some(50.0));
        assert_eq!(recent.points[1].reading.cpu, None);
        assert_eq!(recent.latest.unwrap().cpu, Some(20.0));
        let mut week = Report::new(Range::Week, at + FIVE_MINUTES);
        read(&path, &mut week, FIVE_MINUTES, &app).unwrap();
        assert_eq!(week.points.len(), 1);
        assert_eq!(week.points[0].reading.cpu, Some(40.0));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
