//! The tick loop: creates dose slots, then applies whatever `logic::next_action` says for each open dose.
//!
//! Every transition first *claims* the dose with a conditional UPDATE, then sends. If the send fails the claim is
//! reverted so the next tick retries; if the claim fails (a button press got there first) nothing is sent.

use std::future::Future;

use anyhow::Result;
use chrono::{DateTime, Duration, Utc};

use crate::copy::{self, esc, render};
use crate::db::{Db, OpenDose, Revert};
use crate::logic::{Action, MAX_NOTIFY_ATTEMPTS, Policy, next_action};
use crate::time::{next_slot_after, slot_utc};

/// How far back a slot is still created (bot was down at the planned time). Older slots are skipped.
pub const CREATE_GRACE: Duration = Duration::hours(6);

#[derive(Debug, Clone)]
pub struct Message {
    pub text: String,
    /// Attach the Taken / Snooze / Skip buttons for this dose.
    pub dose_buttons: Option<i64>,
}

#[derive(Debug)]
pub enum SendError {
    /// The user blocked the bot or deleted the chat.
    Blocked,
    Other(String),
}

pub trait Notifier: Send + Sync {
    fn send(
        &self,
        chat_id: i64,
        msg: Message,
    ) -> impl Future<Output = Result<i32, SendError>> + Send;
    /// Remove the inline buttons from an earlier reminder. Best effort.
    fn strip_buttons(&self, chat_id: i64, msg_id: i32) -> impl Future<Output = ()> + Send;
}

pub async fn tick<N: Notifier>(db: &Db, n: &N, now: DateTime<Utc>) -> Result<()> {
    materialize(db, now).await?;
    for od in db.open_doses().await? {
        if let Err(e) = handle(db, n, &od, now).await {
            tracing::error!(dose = od.id, error = %e, "dose handling failed");
        }
    }
    Ok(())
}

/// Creates a dose for every slot that came due recently and doesn't exist yet.
pub async fn materialize(db: &Db, now: DateTime<Utc>) -> Result<()> {
    for s in db.active_schedules(now).await? {
        let first_day = (now - CREATE_GRACE).with_timezone(&s.tz).date_naive();
        let last_day = now.with_timezone(&s.tz).date_naive();
        let floor = s
            .paused_until
            .map_or(s.active_from, |p| p.max(s.active_from));
        let mut day = first_day;
        while day <= last_day {
            for t in &s.times {
                let Some(due) = slot_utc(day, *t, s.tz) else {
                    continue;
                };
                if due <= now && now - due < CREATE_GRACE && due >= floor {
                    db.insert_dose(s.id, due, now).await?;
                }
            }
            day += Duration::days(1);
        }
    }
    Ok(())
}

async fn handle<N: Notifier>(db: &Db, n: &N, od: &OpenDose, now: DateTime<Utc>) -> Result<()> {
    let Some(tz) = od.owner_tz else { return Ok(()) };
    // A pause is deliberate: nothing is sent, and nobody is alerted. A blocked owner can't be messaged, but a
    // dose that was already pinged still escalates, otherwise blocking the bot would silence the safety net.
    let paused = od.schedule_paused || od.owner_paused_until.is_some_and(|p| p > now);
    let next_slot = db
        .schedule_times(od.schedule_id)
        .await?
        .into_iter()
        .filter_map(|t| next_slot_after(t, tz, od.dose.due_at))
        .min();
    let policy = Policy {
        escalate_after: Duration::minutes(od.escalate_after_min),
        // A blocked owner can't be warned, so waiting for a warning would silence the safety net.
        warn_before: if od.owner_blocked {
            Duration::zero()
        } else {
            Duration::minutes(od.warn_before_min)
        },
        repeat_every: Duration::minutes(od.repeat_every_min),
        has_buddy: od.buddy_chat.is_some(),
    };
    let action = next_action(&od.dose, &policy, next_slot, now);
    if paused && action != Action::Miss {
        return Ok(());
    }
    if od.owner_blocked
        && !matches!(
            action,
            Action::Escalate { .. } | Action::NotifyBuddy { .. } | Action::Miss
        )
    {
        return Ok(());
    }

    let name = esc(&od.schedule_name);
    let pet = esc(&od.owner_pet);
    let pet_caps = esc(&od.owner_pet.to_uppercase());
    let owner = esc(&od.owner_name);
    let buddy = esc(od.buddy_name.as_deref().unwrap_or("your buddy"));
    let due_local = od
        .dose
        .due_at
        .with_timezone(&tz)
        .format("%H:%M")
        .to_string();
    let base = [
        ("med_name", name.as_str()),
        ("pet", pet.as_str()),
        ("pet_caps", pet_caps.as_str()),
        ("owner", owner.as_str()),
        ("buddy", buddy.as_str()),
        ("time", due_local.as_str()),
    ];

    match action {
        Action::None => {}
        Action::Ping { first } => {
            let prev = (od.dose.last_ping_at, od.dose.snooze_until);
            if !db.claim_ping(od.id, now).await? {
                return Ok(());
            }
            let text = render(
                if first {
                    copy::FIRST_PING.pick()
                } else {
                    copy::REPING.pick()
                },
                &base,
            );
            match n
                .send(
                    od.owner_chat,
                    Message {
                        text,
                        dose_buttons: Some(od.id),
                    },
                )
                .await
            {
                Ok(msg_id) => {
                    if let Some(old) = od.reminder_msg_id {
                        n.strip_buttons(od.owner_chat, old).await;
                    }
                    db.set_reminder_msg(od.id, msg_id).await?;
                }
                Err(e) => {
                    let revert = Revert::Ping {
                        last: prev.0,
                        snooze: prev.1,
                    };
                    fail_owner(db, od, e, revert).await?
                }
            }
        }
        Action::Warn => {
            if !db.claim_warn(od.id, now).await? {
                return Ok(());
            }
            let esc_at = crate::logic::escalate_at(&od.dose, &policy, next_slot);
            let mins = (esc_at - now).num_minutes().max(1).to_string();
            let mut vars = base.to_vec();
            vars.push(("n", mins.as_str()));
            let text = render(copy::WARNING.pick(), &vars);
            if let Err(e) = n
                .send(
                    od.owner_chat,
                    Message {
                        text,
                        dose_buttons: Some(od.id),
                    },
                )
                .await
            {
                fail_owner(db, od, e, Revert::Warn).await?;
            }
        }
        Action::Escalate { late } => {
            if !db.claim_escalate(od.id, now).await? {
                return Ok(());
            }
            escalate(db, n, od, late, now, &base).await?;
        }
        Action::NotifyBuddy { late } => {
            // The open-dose list was read at the start of the tick: re-check, so a Taken/Skip that landed since
            // doesn't leave the buddy with an alert for a dose that is already settled.
            if db.dose_status(od.id).await?.as_deref() != Some("escalated") {
                return Ok(());
            }
            escalate(db, n, od, late, now, &base).await?
        }
        Action::Miss => {
            if !db.mark_missed(od.id).await? {
                return Ok(());
            }
            if let Some(old) = od.reminder_msg_id {
                n.strip_buttons(od.owner_chat, old).await;
            }
            if !od.owner_blocked {
                tell_owner(db, n, od, copy::MISSED_OWNER.pick(), &base, None).await?;
            }
        }
    }
    Ok(())
}

/// Tries to alert the buddy. Success is recorded (with the chat that got it) only after Telegram accepted the
/// message, so a crash or a failed send leaves the dose in "escalated, buddy not reached" and the next tick retries.
async fn escalate<N: Notifier>(
    db: &Db,
    n: &N,
    od: &OpenDose,
    late: bool,
    now: DateTime<Utc>,
    base: &[(&str, &str)],
) -> Result<()> {
    let told = match od.buddy_chat {
        None => false,
        Some(chat) => {
            let pool = if late {
                &copy::BUDDY_ALERT_LATE
            } else {
                &copy::BUDDY_ALERT
            };
            let msg = Message {
                text: render(pool.pick(), base),
                dose_buttons: None,
            };
            match n.send(chat, msg).await {
                Ok(_) => {
                    if !db.set_buddy_notified(od.id, chat, now).await? {
                        // Taken/skipped while the alert was in flight: the closer saw no alerted chat and sent
                        // nothing, so correct the record for the buddy here.
                        let tpl = match db.dose_status(od.id).await?.as_deref() {
                            Some("taken") => Some(copy::BUDDY_ALL_GOOD.pick()),
                            Some("skipped") => Some(copy::BUDDY_SKIPPED.pick()),
                            _ => None,
                        };
                        if let Some(t) = tpl {
                            let _ = n
                                .send(
                                    chat,
                                    Message {
                                        text: render(t, base),
                                        dose_buttons: None,
                                    },
                                )
                                .await;
                        }
                        return Ok(());
                    }
                    true
                }
                Err(SendError::Blocked) => {
                    if let Some(b) = od.buddy_id {
                        db.set_blocked(b).await?;
                    }
                    db.give_up_notify(od.id).await?;
                    false
                }
                Err(SendError::Other(e)) => {
                    let attempts = db.bump_notify_attempts(od.id).await?;
                    tracing::warn!(dose = od.id, attempts, error = %e, "buddy send failed");
                    if attempts < MAX_NOTIFY_ATTEMPTS {
                        return Ok(()); // retried on the next tick
                    }
                    false
                }
            }
        }
    };
    if od.owner_blocked {
        return Ok(());
    }
    if told {
        tell_owner(db, n, od, copy::OWNER_ESCALATED.pick(), base, Some(od.id)).await
    } else {
        let mins = (now - od.dose.due_at).num_minutes().to_string();
        let mut vars = base.to_vec();
        vars.push(("n", mins.as_str()));
        tell_owner(
            db,
            n,
            od,
            copy::OWNER_ESCALATED_NO_BUDDY.pick(),
            &vars,
            Some(od.id),
        )
        .await
    }
}

async fn tell_owner<N: Notifier>(
    db: &Db,
    n: &N,
    od: &OpenDose,
    template: &str,
    vars: &[(&str, &str)],
    buttons: Option<i64>,
) -> Result<()> {
    let msg = Message {
        text: render(template, vars),
        dose_buttons: buttons,
    };
    if let Err(SendError::Blocked) = n.send(od.owner_chat, msg).await {
        db.set_blocked(od.owner_id).await?;
    }
    Ok(())
}

async fn fail_owner(db: &Db, od: &OpenDose, e: SendError, revert: Revert) -> Result<()> {
    match e {
        SendError::Blocked => {
            // The reminder never arrived, so it must not count as delivered: otherwise a user who blocked the bot
            // before their first reminder would still have their buddy alerted about a dose they never saw.
            db.set_blocked(od.owner_id).await?;
            db.revert(od.id, revert).await?;
        }
        SendError::Other(msg) => {
            tracing::warn!(dose = od.id, error = %msg, "send failed, will retry");
            db.revert(od.id, revert).await?;
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum Confirmed {
    /// Recorded. `buddy_told` is true if the buddy had been alerted and got a follow-up.
    Done { buddy_told: bool },
    /// Already taken / skipped / missed, or unknown.
    NotOpen,
}

/// The owner pressed Taken (or /treat). Records it and, if the buddy had been alerted, tells them it's fine now.
pub async fn confirm_taken<N: Notifier>(
    db: &Db,
    n: &N,
    dose_id: i64,
    now: DateTime<Utc>,
) -> Result<Confirmed> {
    close(db, n, dose_id, Some(now), copy::BUDDY_ALL_GOOD.pick()).await
}

/// The owner pressed Skip. If the buddy had already been alerted they are told it was a deliberate skip.
pub async fn confirm_skipped<N: Notifier>(db: &Db, n: &N, dose_id: i64) -> Result<Confirmed> {
    close(db, n, dose_id, None, copy::BUDDY_SKIPPED.pick()).await
}

async fn close<N: Notifier>(
    db: &Db,
    n: &N,
    dose_id: i64,
    taken_at: Option<DateTime<Utc>>,
    buddy_template: &str,
) -> Result<Confirmed> {
    let Some(od) = db.dose(dose_id).await? else {
        return Ok(Confirmed::NotOpen);
    };
    // One statement both closes the dose and returns the chat the alert went to, so a racing tick can't make
    // "was the buddy alerted?" stale.
    let closed = match taken_at {
        Some(t) => db.mark_taken(dose_id, t).await?,
        None => db.mark_skipped(dose_id).await?,
    };
    let Some(alerted_chat) = closed else {
        return Ok(Confirmed::NotOpen);
    };
    if let Some(chat) = alerted_chat {
        let name = esc(&od.schedule_name);
        let owner = esc(&od.owner_name);
        let text = render(buddy_template, &[("med_name", &name), ("owner", &owner)]);
        let _ = n
            .send(
                chat,
                Message {
                    text,
                    dose_buttons: None,
                },
            )
            .await;
    }
    if let Some(old) = od.reminder_msg_id {
        n.strip_buttons(od.owner_chat, old).await;
    }
    Ok(Confirmed::Done {
        buddy_told: alerted_chat.is_some(),
    })
}
