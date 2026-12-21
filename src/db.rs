//! SQLite access. Plain `sqlx::query` (no compile-time macros), so the build needs no database.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveTime, Utc};
use chrono_tz::Tz;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Row, SqlitePool};
use std::str::FromStr;
use std::time::Duration as StdDuration;

use crate::logic::{Dose, MAX_NOTIFY_ATTEMPTS, Status};

#[derive(Clone)]
pub struct Db {
    pub pool: SqlitePool,
}

impl Db {
    pub async fn open(path: &str) -> Result<Self> {
        let opts = SqliteConnectOptions::from_str(path)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .foreign_keys(true)
            .busy_timeout(StdDuration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    /// In-memory database for tests. One connection: each in-memory connection is its own database.
    pub async fn memory() -> Result<Self> {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None)
            .connect_with(opts)
            .await?;
        Self::from_pool(pool).await
    }

    async fn from_pool(pool: SqlitePool) -> Result<Self> {
        sqlx::migrate!()
            .run(&pool)
            .await
            .context("running migrations")?;
        Ok(Db { pool })
    }

    pub async fn upsert_user(
        &self,
        tg_id: i64,
        chat_id: i64,
        username: Option<&str>,
        first_name: &str,
    ) -> Result<()> {
        let username = username.map(|u| u.trim_start_matches('@').to_lowercase());
        // Names end up inside messages; Telegram caps a message at 4096 chars, so keep them short.
        let first_name: String = first_name.chars().take(64).collect();
        let first_name = first_name.as_str();
        let mut tx = self.pool.begin().await?;
        if let Some(u) = &username {
            // A handle can move to a different account; never leave it on two rows.
            sqlx::query("UPDATE users SET username = NULL WHERE username = ? AND tg_id != ?")
                .bind(u)
                .bind(tg_id)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query(
            "INSERT INTO users (tg_id, chat_id, username, first_name, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(tg_id) DO UPDATE SET chat_id = ?2, username = ?3, first_name = ?4, blocked = 0",
        )
        .bind(tg_id)
        .bind(chat_id)
        .bind(username)
        .bind(first_name)
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_blocked(&self, tg_id: i64) -> Result<()> {
        sqlx::query("UPDATE users SET blocked = 1 WHERE tg_id = ?")
            .bind(tg_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Active schedules (not paused, owner reachable, timezone known) with their daily times.
    pub async fn active_schedules(&self, now: DateTime<Utc>) -> Result<Vec<ScheduleRow>> {
        let rows = sqlx::query(
            "SELECT s.id, s.active_from, u.tz, u.paused_until
             FROM schedules s JOIN users u ON u.tg_id = s.owner_id
             WHERE s.paused = 0 AND u.blocked = 0 AND u.tz IS NOT NULL
               AND (u.paused_until IS NULL OR u.paused_until <= ?1)",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let id: i64 = r.get("id");
            let tz: String = r.get("tz");
            let Ok(tz) = tz.parse::<Tz>() else { continue };
            let mut times = self.schedule_times(id).await?;
            times.sort();
            out.push(ScheduleRow {
                id,
                active_from: r.get("active_from"),
                paused_until: r.get("paused_until"),
                tz,
                times,
            });
        }
        Ok(out)
    }

    /// Creates a dose for a slot. `None` if that slot already exists.
    pub async fn insert_dose(
        &self,
        schedule_id: i64,
        due_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<Option<i64>> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO doses (schedule_id, due_at, created_at) VALUES (?, ?, ?)",
        )
        .bind(schedule_id)
        .bind(due_at)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok((r.rows_affected() == 1).then(|| r.last_insert_rowid()))
    }

    /// Doses still waiting on something (pending or escalated), with everything the tick needs.
    pub async fn open_doses(&self) -> Result<Vec<OpenDose>> {
        self.load_doses(None).await
    }

    /// One dose in any status, with the same context.
    pub async fn dose(&self, id: i64) -> Result<Option<OpenDose>> {
        Ok(self.load_doses(Some(id)).await?.into_iter().next())
    }

    async fn load_doses(&self, id: Option<i64>) -> Result<Vec<OpenDose>> {
        let rows = sqlx::query(
            "SELECT d.id, d.schedule_id, d.due_at, d.created_at, d.status, d.warned_at, d.last_ping_at,
                    d.snooze_until, d.reminder_msg_id, d.buddy_notified_at, d.notify_attempts,
                    s.name, s.escalate_after_min, s.warn_before_min, s.repeat_every_min, s.paused, s.buddy_id,
                    o.tg_id AS owner_id, o.chat_id AS owner_chat, o.tz AS owner_tz, o.pet_name, o.blocked AS owner_blocked,
                    o.paused_until AS owner_paused_until, o.first_name AS owner_name,
                    b.chat_id AS buddy_chat, b.first_name AS buddy_name, b.blocked AS buddy_blocked
             FROM doses d
             JOIN schedules s ON s.id = d.schedule_id
             JOIN users o ON o.tg_id = s.owner_id
             LEFT JOIN users b ON b.tg_id = s.buddy_id
             WHERE (?1 IS NULL AND d.status IN ('pending', 'escalated')) OR d.id = ?1
             ORDER BY d.due_at",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let status: String = r.get("status");
            let Some(status) = Status::parse(&status) else {
                continue;
            };
            let buddy_chat: Option<i64> = r.get("buddy_chat");
            let buddy_blocked: Option<bool> = r.get("buddy_blocked");
            let buddy_notified_at: Option<DateTime<Utc>> = r.get("buddy_notified_at");
            out.push(OpenDose {
                id: r.get("id"),
                schedule_id: r.get("schedule_id"),
                dose: Dose {
                    due_at: r.get("due_at"),
                    created_at: r.get("created_at"),
                    status,
                    warned_at: r.get("warned_at"),
                    last_ping_at: r.get("last_ping_at"),
                    snooze_until: r.get("snooze_until"),
                    buddy_notified: buddy_notified_at.is_some(),
                    notify_attempts: r.get::<i64, _>("notify_attempts").max(0) as u32,
                },
                reminder_msg_id: r.get("reminder_msg_id"),
                schedule_name: r.get("name"),
                escalate_after_min: r.get("escalate_after_min"),
                warn_before_min: r.get("warn_before_min"),
                repeat_every_min: r.get("repeat_every_min"),
                schedule_paused: r.get("paused"),
                owner_id: r.get("owner_id"),
                owner_chat: r.get("owner_chat"),
                owner_tz: r
                    .get::<Option<String>, _>("owner_tz")
                    .and_then(|t| t.parse().ok()),
                owner_name: r.get("owner_name"),
                owner_pet: r.get("pet_name"),
                owner_blocked: r.get("owner_blocked"),
                owner_paused_until: r.get("owner_paused_until"),
                buddy_id: r.get("buddy_id"),
                buddy_chat: if buddy_blocked == Some(true) {
                    None
                } else {
                    buddy_chat
                },
                buddy_name: r.get("buddy_name"),
            });
        }
        Ok(out)
    }

    pub async fn insert_schedule(&self, s: &NewSchedule<'_>) -> Result<i64> {
        let mut tx = self.pool.begin().await?;
        let id = sqlx::query(
            "INSERT INTO schedules (owner_id, name, escalate_after_min, warn_before_min, repeat_every_min, buddy_id,
                                    created_at, active_from)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(s.owner_id)
        .bind(s.name)
        .bind(s.escalate_after_min)
        .bind(s.warn_before_min)
        .bind(s.repeat_every_min)
        .bind(s.buddy_id)
        .bind(s.created_at)
        .bind(s.created_at)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
        for t in s.times {
            sqlx::query(
                "INSERT OR IGNORE INTO schedule_times (schedule_id, local_time) VALUES (?, ?)",
            )
            .bind(id)
            .bind(t.format("%H:%M").to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(id)
    }

    pub async fn schedule_times(&self, schedule_id: i64) -> Result<Vec<NaiveTime>> {
        let times: Vec<String> =
            sqlx::query_scalar("SELECT local_time FROM schedule_times WHERE schedule_id = ?")
                .bind(schedule_id)
                .fetch_all(&self.pool)
                .await?;
        Ok(times
            .iter()
            .filter_map(|t| crate::time::parse_hhmm(t))
            .collect())
    }

    // Transitions. Each is a conditional UPDATE: it returns true only for the caller that actually moved the row,
    // so a button press racing a tick (or a restart) can never cause a double send.

    pub async fn claim_ping(&self, id: i64, now: DateTime<Utc>) -> Result<bool> {
        self.exec1(
            "UPDATE doses SET last_ping_at = ?, snooze_until = NULL WHERE id = ? AND status IN ('pending','escalated')",
            now,
            id,
        )
        .await
    }

    pub async fn claim_warn(&self, id: i64, now: DateTime<Utc>) -> Result<bool> {
        self.exec1(
            "UPDATE doses SET warned_at = ? WHERE id = ? AND status = 'pending' AND warned_at IS NULL",
            now,
            id,
        )
        .await
    }

    pub async fn claim_escalate(&self, id: i64, now: DateTime<Utc>) -> Result<bool> {
        self.exec1(
            "UPDATE doses SET status = 'escalated', escalated_at = ? WHERE id = ? AND status = 'pending'",
            now,
            id,
        )
        .await
    }

    /// Undo a ping/warn claim after a failed send so the next tick retries.
    pub async fn revert(&self, id: i64, action: Revert) -> Result<()> {
        match action {
            Revert::Ping { last, snooze } => {
                sqlx::query(
                    "UPDATE doses SET last_ping_at = ?, snooze_until = ? WHERE id = ? AND status IN ('pending','escalated')",
                )
                .bind(last)
                .bind(snooze)
                .bind(id)
                .execute(&self.pool)
                .await?;
            }
            Revert::Warn => {
                sqlx::query(
                    "UPDATE doses SET warned_at = NULL WHERE id = ? AND status = 'pending'",
                )
                .bind(id)
                .execute(&self.pool)
                .await?;
            }
        }
        Ok(())
    }

    /// The buddy alert was delivered to `chat`. Follow-ups go to this chat.
    /// Returns false if the dose was closed (taken / skipped / missed) while the alert was in flight: then nobody
    /// recorded that the buddy was told, so the caller must send the follow-up itself.
    pub async fn set_buddy_notified(&self, id: i64, chat: i64, now: DateTime<Utc>) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE doses SET buddy_notified_at = ?, notified_chat = ? WHERE id = ? AND status = 'escalated'",
        )
        .bind(now)
        .bind(chat)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// The dose's current status text (`pending`, `escalated`, `taken`, ...), read fresh from the database.
    pub async fn dose_status(&self, id: i64) -> Result<Option<String>> {
        Ok(sqlx::query_scalar("SELECT status FROM doses WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?)
    }

    /// Counts a failed attempt to reach the buddy; returns the new total.
    pub async fn bump_notify_attempts(&self, id: i64) -> Result<u32> {
        let n: i64 = sqlx::query_scalar(
            "UPDATE doses SET notify_attempts = notify_attempts + 1 WHERE id = ? RETURNING notify_attempts",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await?;
        Ok(n.max(0) as u32)
    }

    /// Stop trying to reach the buddy (blocked the bot, or too many failures).
    pub async fn give_up_notify(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE doses SET notify_attempts = ? WHERE id = ?")
            .bind(MAX_NOTIFY_ATTEMPTS as i64)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Snooze: next ping at `until`. Only for a pending dose.
    pub async fn snooze(&self, id: i64, until: DateTime<Utc>) -> Result<bool> {
        self.exec1(
            "UPDATE doses SET snooze_until = ? WHERE id = ? AND status = 'pending'",
            until,
            id,
        )
        .await
    }

    /// (due_at, status) for all of an owner's doses since `since`, for streaks and history.
    pub async fn recent_doses(
        &self,
        owner_id: i64,
        since: DateTime<Utc>,
    ) -> Result<Vec<(DateTime<Utc>, Status)>> {
        let rows = sqlx::query(
            "SELECT d.due_at, d.status FROM doses d JOIN schedules s ON s.id = d.schedule_id
             WHERE s.owner_id = ? AND d.due_at >= ? ORDER BY d.due_at",
        )
        .bind(owner_id)
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    r.get::<DateTime<Utc>, _>("due_at"),
                    Status::parse(&r.get::<String, _>("status"))?,
                ))
            })
            .collect())
    }

    pub async fn set_reminder_msg(&self, id: i64, msg_id: i32) -> Result<()> {
        sqlx::query("UPDATE doses SET reminder_msg_id = ? WHERE id = ?")
            .bind(msg_id)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn mark_missed(&self, id: i64) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE doses SET status = 'missed' WHERE id = ? AND status IN ('pending','escalated')",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Marks a dose taken. `None` if it was not open. Otherwise the chat the buddy alert was delivered to
    /// (if one was), read in the same statement, so a racing tick can't make the answer stale.
    pub async fn mark_taken(&self, id: i64, now: DateTime<Utc>) -> Result<Option<Option<i64>>> {
        self.close_open(
            "UPDATE doses SET status = 'taken', taken_at = ? WHERE id = ?2 AND status IN ('pending','escalated') RETURNING notified_chat",
            Some(now),
            id,
        )
        .await
    }

    /// Marks a dose skipped; same return as `mark_taken`.
    pub async fn mark_skipped(&self, id: i64) -> Result<Option<Option<i64>>> {
        self.close_open(
            "UPDATE doses SET status = 'skipped' WHERE id = ?2 AND status IN ('pending','escalated') RETURNING notified_chat",
            None,
            id,
        )
        .await
    }

    async fn close_open(
        &self,
        sql: &'static str,
        now: Option<DateTime<Utc>>,
        id: i64,
    ) -> Result<Option<Option<i64>>> {
        let row = sqlx::query(sql)
            .bind(now)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.get::<Option<i64>, _>("notified_chat")))
    }

    async fn exec1(&self, sql: &'static str, when: DateTime<Utc>, id: i64) -> Result<bool> {
        let r = sqlx::query(sql)
            .bind(when)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() == 1)
    }
}

pub struct NewSchedule<'a> {
    pub owner_id: i64,
    pub name: &'a str,
    pub escalate_after_min: i64,
    pub warn_before_min: i64,
    pub repeat_every_min: i64,
    pub buddy_id: Option<i64>,
    pub times: &'a [NaiveTime],
    pub created_at: DateTime<Utc>,
}

pub enum Revert {
    Ping {
        last: Option<DateTime<Utc>>,
        snooze: Option<DateTime<Utc>>,
    },
    Warn,
}

#[derive(Debug, Clone)]
pub struct ScheduleRow {
    pub id: i64,
    pub active_from: DateTime<Utc>,
    pub paused_until: Option<DateTime<Utc>>,
    pub tz: Tz,
    pub times: Vec<NaiveTime>,
}

#[derive(Debug, Clone)]
pub struct OpenDose {
    pub id: i64,
    pub schedule_id: i64,
    pub dose: Dose,
    pub reminder_msg_id: Option<i32>,
    pub schedule_name: String,
    pub escalate_after_min: i64,
    pub warn_before_min: i64,
    pub repeat_every_min: i64,
    pub schedule_paused: bool,
    pub owner_id: i64,
    pub owner_chat: i64,
    pub owner_tz: Option<Tz>,
    pub owner_name: String,
    pub owner_pet: String,
    pub owner_blocked: bool,
    pub owner_paused_until: Option<DateTime<Utc>>,
    pub buddy_id: Option<i64>,
    /// Chat of the accepted buddy, if they exist and haven't blocked the bot.
    pub buddy_chat: Option<i64>,
    pub buddy_name: Option<String>,
}

impl Db {
    /// Writes a consistent copy of the database to `dir/goodboydosebot-YYYYMMDD.db` (replacing today's earlier one) and
    /// deletes all but the newest `keep` copies. The live file is in WAL mode, so a plain file copy by a backup tool
    /// could be torn; this copy is always whole.
    pub async fn snapshot(
        &self,
        dir: &std::path::Path,
        keep: usize,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        let target = dir.join(format!("goodboydosebot-{}.db", now.format("%Y%m%d")));
        let tmp = dir.join("snapshot.tmp");
        let _ = std::fs::remove_file(&tmp);
        sqlx::query("VACUUM INTO ?")
            .bind(tmp.to_string_lossy().into_owned())
            .execute(&self.pool)
            .await?;
        std::fs::rename(&tmp, &target)?;
        let mut old: Vec<_> = std::fs::read_dir(dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("goodboydosebot-") && n.ends_with(".db"))
            .collect();
        old.sort();
        let excess = old.len().saturating_sub(keep);
        for n in &old[..excess] {
            let _ = std::fs::remove_file(dir.join(n));
        }
        Ok(())
    }
}
