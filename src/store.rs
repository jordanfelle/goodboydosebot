//! Queries used by the chat flows (users, wizard state, schedules, buddy links).

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use sqlx::Row;

use crate::db::Db;
use crate::logic::Status;

/// A wizard row older than this is ignored.
pub const WIZARD_TTL: Duration = Duration::hours(24);
/// Invite links stop working after this long.
pub const INVITE_TTL: Duration = Duration::days(7);

#[derive(Debug, Clone)]
pub struct UserRow {
    pub tg_id: i64,
    pub chat_id: i64,
    pub username: Option<String>,
    pub first_name: String,
    pub tz: Option<Tz>,
    pub pet_name: String,
    pub paused_until: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct ScheduleInfo {
    pub id: i64,
    pub name: String,
    pub escalate_after_min: i64,
    pub warn_before_min: i64,
    pub paused: bool,
    pub buddy_id: Option<i64>,
    pub buddy_name: Option<String>,
    pub times: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct LinkRow {
    pub id: i64,
    pub owner_id: i64,
    pub buddy_id: Option<i64>,
    pub schedule_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct BuddyInfo {
    pub link_id: i64,
    pub user_id: i64,
    pub name: String,
}

#[derive(Debug)]
pub enum LinkResult {
    Created(LinkRow, Option<String>),
    /// This pair already has a live (pending or accepted) link.
    Already,
}

#[derive(Debug)]
pub enum Claim {
    Claimed(LinkRow),
    Invalid,
    Already,
}

fn user_from(r: &sqlx::sqlite::SqliteRow) -> UserRow {
    UserRow {
        tg_id: r.get("tg_id"),
        chat_id: r.get("chat_id"),
        username: r.get("username"),
        first_name: r.get("first_name"),
        tz: r
            .get::<Option<String>, _>("tz")
            .and_then(|t| t.parse().ok()),
        pet_name: r.get("pet_name"),
        paused_until: r.get("paused_until"),
    }
}

const USER_COLS: &str = "tg_id, chat_id, username, first_name, tz, pet_name, paused_until";

impl Db {
    pub async fn user(&self, tg_id: i64) -> Result<Option<UserRow>> {
        let r = sqlx::query(
            "SELECT tg_id, chat_id, username, first_name, tz, pet_name, paused_until FROM users WHERE tg_id = ?",
        )
        .bind(tg_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(r.as_ref().map(user_from))
    }

    pub async fn user_by_username(&self, username: &str) -> Result<Option<UserRow>> {
        let r = sqlx::query(
            "SELECT tg_id, chat_id, username, first_name, tz, pet_name, paused_until FROM users
             WHERE username = ? AND blocked = 0",
        )
        .bind(username.to_lowercase())
        .fetch_optional(&self.pool)
        .await?;
        let _ = USER_COLS;
        Ok(r.as_ref().map(user_from))
    }

    /// Changing timezone moves every slot, so schedules start fresh from now (no retroactive pings).
    pub async fn set_tz(&self, tg_id: i64, tz: Tz, now: DateTime<Utc>) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE users SET tz = ? WHERE tg_id = ?")
            .bind(tz.name())
            .bind(tg_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE schedules SET active_from = ? WHERE owner_id = ?")
            .bind(now)
            .bind(tg_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn set_pet(&self, tg_id: i64, pet: &str) -> Result<()> {
        sqlx::query("UPDATE users SET pet_name = ? WHERE tg_id = ?")
            .bind(pet)
            .bind(tg_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_paused_until(&self, tg_id: i64, until: Option<DateTime<Utc>>) -> Result<()> {
        sqlx::query("UPDATE users SET paused_until = ? WHERE tg_id = ?")
            .bind(until)
            .bind(tg_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Deletes the user and everything that hangs off them (schedules, doses, links, wizard state).
    pub async fn delete_user(&self, tg_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM users WHERE tg_id = ?")
            .bind(tg_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn wizard_get(&self, tg_id: i64, now: DateTime<Utc>) -> Result<Option<String>> {
        let r = sqlx::query("SELECT state FROM wizard WHERE tg_id = ? AND updated_at > ?")
            .bind(tg_id)
            .bind(now - WIZARD_TTL)
            .fetch_optional(&self.pool)
            .await?;
        Ok(r.map(|r| r.get("state")))
    }

    pub async fn wizard_set(&self, tg_id: i64, state: &str, now: DateTime<Utc>) -> Result<()> {
        sqlx::query(
            "INSERT INTO wizard (tg_id, state, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(tg_id) DO UPDATE SET state = ?2, updated_at = ?3",
        )
        .bind(tg_id)
        .bind(state)
        .bind(now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn wizard_clear(&self, tg_id: i64) -> Result<()> {
        sqlx::query("DELETE FROM wizard WHERE tg_id = ?")
            .bind(tg_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn schedules_of(&self, owner: i64) -> Result<Vec<ScheduleInfo>> {
        let rows = sqlx::query(
            "SELECT s.id, s.name, s.escalate_after_min, s.warn_before_min, s.paused, s.buddy_id, b.first_name AS buddy_name
             FROM schedules s LEFT JOIN users b ON b.tg_id = s.buddy_id
             WHERE s.owner_id = ? ORDER BY s.id",
        )
        .bind(owner)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let id: i64 = r.get("id");
            let mut times: Vec<String> = sqlx::query_scalar(
                "SELECT local_time FROM schedule_times WHERE schedule_id = ? ORDER BY local_time",
            )
            .bind(id)
            .fetch_all(&self.pool)
            .await?;
            times.sort();
            out.push(ScheduleInfo {
                id,
                name: r.get("name"),
                escalate_after_min: r.get("escalate_after_min"),
                warn_before_min: r.get("warn_before_min"),
                paused: r.get("paused"),
                buddy_id: r.get("buddy_id"),
                buddy_name: r.get("buddy_name"),
                times,
            });
        }
        Ok(out)
    }

    pub async fn delete_schedule(&self, owner: i64, id: i64) -> Result<bool> {
        let r = sqlx::query("DELETE FROM schedules WHERE id = ? AND owner_id = ?")
            .bind(id)
            .bind(owner)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() == 1)
    }

    /// Flips pause. Un-pausing starts the schedule fresh from `now` (no backfill). Returns the new state.
    pub async fn toggle_schedule_pause(
        &self,
        owner: i64,
        id: i64,
        now: DateTime<Utc>,
    ) -> Result<Option<bool>> {
        let r = sqlx::query(
            "UPDATE schedules SET paused = 1 - paused,
                    active_from = CASE WHEN paused = 1 THEN ?3 ELSE active_from END
             WHERE id = ?1 AND owner_id = ?2 RETURNING paused",
        )
        .bind(id)
        .bind(owner)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(r.map(|r| r.get("paused")))
    }

    /// Sets (or clears) a schedule's buddy. Only an accepted buddy of this owner is allowed.
    pub async fn set_schedule_buddy(
        &self,
        owner: i64,
        schedule: i64,
        buddy: Option<i64>,
    ) -> Result<bool> {
        let r = sqlx::query(
            "UPDATE schedules SET buddy_id = ?3 WHERE id = ?1 AND owner_id = ?2
               AND (?3 IS NULL OR EXISTS (SELECT 1 FROM buddy_links l
                    WHERE l.owner_id = ?2 AND l.buddy_id = ?3 AND l.status = 'accepted'))",
        )
        .bind(schedule)
        .bind(owner)
        .bind(buddy)
        .execute(&self.pool)
        .await?;
        Ok(r.rows_affected() == 1)
    }

    /// People who accepted to be this owner's buddy.
    pub async fn accepted_buddies(&self, owner: i64) -> Result<Vec<BuddyInfo>> {
        let rows = sqlx::query(
            "SELECT l.id, u.tg_id, u.first_name FROM buddy_links l JOIN users u ON u.tg_id = l.buddy_id
             WHERE l.owner_id = ? AND l.status = 'accepted' ORDER BY l.id",
        )
        .bind(owner)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| BuddyInfo {
                link_id: r.get("id"),
                user_id: r.get("tg_id"),
                name: r.get("first_name"),
            })
            .collect())
    }

    /// People this user has accepted to be a buddy for (owners).
    pub async fn buddy_for(&self, buddy: i64) -> Result<Vec<BuddyInfo>> {
        let rows = sqlx::query(
            "SELECT l.id, u.tg_id, u.first_name FROM buddy_links l JOIN users u ON u.tg_id = l.owner_id
             WHERE l.buddy_id = ? AND l.status = 'accepted' ORDER BY l.id",
        )
        .bind(buddy)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| BuddyInfo {
                link_id: r.get("id"),
                user_id: r.get("tg_id"),
                name: r.get("first_name"),
            })
            .collect())
    }

    /// Asks a known user to be a buddy (pending until they accept).
    pub async fn request_buddy(
        &self,
        owner: i64,
        buddy: i64,
        schedule: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<LinkResult> {
        let r = sqlx::query(
            "INSERT OR IGNORE INTO buddy_links (owner_id, buddy_id, schedule_id, status, expires_at, created_at)
             SELECT ?1, ?2, ?3, 'pending', ?5, ?4
             WHERE NOT EXISTS (SELECT 1 FROM buddy_links d WHERE d.owner_id = ?1 AND d.buddy_id = ?2 AND d.status = 'declined')
               AND (SELECT COUNT(*) FROM buddy_links p WHERE p.owner_id = ?1 AND p.buddy_id IS NOT NULL AND p.status = 'pending') < 10
             RETURNING id",
        )
        .bind(owner)
        .bind(buddy)
        .bind(schedule)
        .bind(now)
        .bind(now + INVITE_TTL)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match r {
            Some(r) => LinkResult::Created(
                LinkRow {
                    id: r.get("id"),
                    owner_id: owner,
                    buddy_id: Some(buddy),
                    schedule_id: schedule,
                },
                None,
            ),
            None => LinkResult::Already,
        })
    }

    /// Creates a single-use invite code (128 random bits) for someone who may not use the bot yet.
    pub async fn create_invite(
        &self,
        owner: i64,
        schedule: Option<i64>,
        now: DateTime<Utc>,
    ) -> Result<(i64, String)> {
        let code = format!("{:032x}", rand::random::<u128>());
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO buddy_links (owner_id, schedule_id, invite_code, status, expires_at, created_at)
             VALUES (?, ?, ?, 'pending', ?, ?) RETURNING id",
        )
        .bind(owner)
        .bind(schedule)
        .bind(&code)
        .bind(now + INVITE_TTL)
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok((id, code))
    }

    /// Someone opened an invite link: binds the link to them (the code is spent) and leaves it pending
    /// until they accept.
    pub async fn claim_invite(
        &self,
        code: &str,
        claimer: i64,
        now: DateTime<Utc>,
    ) -> Result<Claim> {
        let owner: Option<i64> = sqlx::query_scalar(
            "SELECT owner_id FROM buddy_links WHERE invite_code = ? AND status = 'pending'
               AND buddy_id IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(code)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        let Some(owner) = owner else {
            return Ok(Claim::Invalid);
        };
        if owner == claimer {
            return Ok(Claim::Invalid);
        }
        let dup: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM buddy_links WHERE owner_id = ? AND buddy_id = ? AND status IN ('pending', 'accepted', 'declined')",
        )
        .bind(owner)
        .bind(claimer)
        .fetch_one(&self.pool)
        .await?;
        if dup > 0 {
            return Ok(Claim::Already);
        }
        let r = sqlx::query(
            "UPDATE buddy_links SET buddy_id = ?1, invite_code = NULL
             WHERE invite_code = ?2 AND status = 'pending' AND buddy_id IS NULL
               AND (expires_at IS NULL OR expires_at > ?3)
             RETURNING id, owner_id, schedule_id",
        )
        .bind(claimer)
        .bind(code)
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(match r {
            Some(r) => Claim::Claimed(LinkRow {
                id: r.get("id"),
                owner_id: r.get("owner_id"),
                buddy_id: Some(claimer),
                schedule_id: r.get("schedule_id"),
            }),
            None => Claim::Already,
        })
    }

    pub async fn link(&self, id: i64) -> Result<Option<LinkRow>> {
        let r =
            sqlx::query("SELECT id, owner_id, buddy_id, schedule_id FROM buddy_links WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(r.map(|r| LinkRow {
            id: r.get("id"),
            owner_id: r.get("owner_id"),
            buddy_id: r.get("buddy_id"),
            schedule_id: r.get("schedule_id"),
        }))
    }

    /// The invited person answers. Only that person, only while the link is pending.
    pub async fn respond_link(
        &self,
        id: i64,
        buddy: i64,
        accept: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<LinkRow>> {
        let mut tx = self.pool.begin().await?;
        let r = sqlx::query(
            "UPDATE buddy_links SET status = ? WHERE id = ? AND buddy_id = ? AND status = 'pending' AND (expires_at IS NULL OR expires_at > ?)
             RETURNING owner_id, schedule_id",
        )
        .bind(if accept { "accepted" } else { "declined" })
        .bind(id)
        .bind(buddy)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(r) = r else { return Ok(None) };
        let row = LinkRow {
            id,
            owner_id: r.get("owner_id"),
            buddy_id: Some(buddy),
            schedule_id: r.get("schedule_id"),
        };
        if accept && let Some(s) = row.schedule_id {
            sqlx::query("UPDATE schedules SET buddy_id = ? WHERE id = ? AND owner_id = ? AND buddy_id IS NULL")
                .bind(buddy)
                .bind(s)
                .bind(row.owner_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(row))
    }

    /// Either side ends a link. The schedule trigger clears the buddy from the owner's schedules.
    pub async fn end_link(&self, id: i64, actor: i64) -> Result<Option<LinkRow>> {
        let r = sqlx::query(
            "UPDATE buddy_links SET status = 'revoked', invite_code = NULL
             WHERE id = ?1 AND (owner_id = ?2 OR buddy_id = ?2) AND status IN ('accepted', 'pending')
             RETURNING owner_id, buddy_id, schedule_id",
        )
        .bind(id)
        .bind(actor)
        .fetch_optional(&self.pool)
        .await?;
        Ok(r.map(|r| LinkRow {
            id,
            owner_id: r.get("owner_id"),
            buddy_id: r.get("buddy_id"),
            schedule_id: r.get("schedule_id"),
        }))
    }

    /// Doses of one owner due in [from, to), for /bowl.
    pub async fn doses_between(
        &self,
        owner: i64,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<(DateTime<Utc>, Status, String)>> {
        let rows = sqlx::query(
            "SELECT d.due_at, d.status, s.name FROM doses d JOIN schedules s ON s.id = d.schedule_id
             WHERE s.owner_id = ? AND d.due_at >= ? AND d.due_at < ? ORDER BY d.due_at",
        )
        .bind(owner)
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    r.get("due_at"),
                    Status::parse(&r.get::<String, _>("status"))?,
                    r.get("name"),
                ))
            })
            .collect())
    }

    /// Open doses that are due (pending or escalated), newest first: what /treat and /snooze act on.
    pub async fn due_open_doses(
        &self,
        owner: i64,
        now: DateTime<Utc>,
    ) -> Result<Vec<(i64, DateTime<Utc>, Status, String)>> {
        let rows = sqlx::query(
            "SELECT d.id, d.due_at, d.status, s.name FROM doses d JOIN schedules s ON s.id = d.schedule_id
             WHERE s.owner_id = ? AND d.status IN ('pending', 'escalated') AND d.due_at <= ?
             ORDER BY d.due_at DESC",
        )
        .bind(owner)
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                Some((
                    r.get("id"),
                    r.get("due_at"),
                    Status::parse(&r.get::<String, _>("status"))?,
                    r.get("name"),
                ))
            })
            .collect())
    }
}
