//! Telegram glue: the real `Notifier`, and the Taken / Snooze / Skip button handlers.

use chrono::{Duration, Utc};
use teloxide::adaptors::Throttle;
use teloxide::prelude::*;
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, MessageId, ParseMode};
use teloxide::{ApiError, RequestError};

use crate::copy::{self, esc, render};
use crate::db::Db;
use crate::logic::streak_days;
use crate::scheduler::{self, Confirmed, Message, Notifier, SendError};
use crate::time::next_slot_after;

pub type Tg = Throttle<Bot>;

#[derive(Clone)]
pub struct TgNotifier {
    pub bot: Tg,
}

pub fn dose_keyboard(dose_id: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new([[
        InlineKeyboardButton::callback("🦴 Taken!", format!("t:{dose_id}")),
        InlineKeyboardButton::callback("💤 Snooze 15m", format!("s:{dose_id}:15")),
        InlineKeyboardButton::callback("⏭️ Skip", format!("k:{dose_id}")),
    ]])
}

fn classify(e: RequestError) -> SendError {
    match e {
        RequestError::Api(
            ApiError::BotBlocked | ApiError::ChatNotFound | ApiError::UserDeactivated,
        ) => SendError::Blocked,
        other => SendError::Other(other.to_string()),
    }
}

impl Notifier for TgNotifier {
    async fn send(&self, chat_id: i64, msg: Message) -> Result<i32, SendError> {
        let mut req = self
            .bot
            .send_message(ChatId(chat_id), msg.text)
            .parse_mode(ParseMode::Html);
        if let Some(id) = msg.dose_buttons {
            req = req.reply_markup(dose_keyboard(id));
        }
        req.await.map(|m| m.id.0).map_err(classify)
    }

    async fn strip_buttons(&self, chat_id: i64, msg_id: i32) {
        let _ = self
            .bot
            .edit_message_reply_markup(ChatId(chat_id), MessageId(msg_id))
            .await;
    }
}

enum Press {
    Taken(i64),
    Snooze(i64, i64),
    Skip(i64),
}

fn parse_callback(data: &str) -> Option<Press> {
    let mut p = data.split(':');
    let kind = p.next()?;
    let id: i64 = p.next()?.parse().ok()?;
    match kind {
        "t" => Some(Press::Taken(id)),
        "k" => Some(Press::Skip(id)),
        "s" => {
            let mins: i64 = p.next()?.parse().ok()?;
            matches!(mins, 10 | 15 | 30).then_some(Press::Snooze(id, mins))
        }
        _ => None,
    }
}

pub async fn on_callback(bot: Tg, q: CallbackQuery, db: Db) -> anyhow::Result<()> {
    let Some(press) = q.data.as_deref().and_then(parse_callback) else {
        let _ = bot.answer_callback_query(q.id).await;
        return Ok(());
    };
    let dose_id = match press {
        Press::Taken(i) | Press::Skip(i) | Press::Snooze(i, _) => i,
    };
    // Only the dose's owner may press its buttons.
    let Some(od) = db.dose(dose_id).await? else {
        let _ = bot
            .answer_callback_query(q.id)
            .text("That reminder is gone.")
            .await;
        return Ok(());
    };
    if q.from.id.0 as i64 != od.owner_id {
        let _ = bot
            .answer_callback_query(q.id)
            .text("This isn't your reminder.")
            .await;
        return Ok(());
    }

    let now = Utc::now();
    let notifier = TgNotifier { bot: bot.clone() };
    let name = esc(&od.schedule_name);
    let pet = esc(&od.owner_pet);
    let pet_caps = esc(&od.owner_pet.to_uppercase());
    let buddy = esc(od.buddy_name.as_deref().unwrap_or("your buddy"));
    let toast;
    let reply: Option<String> = match press {
        Press::Taken(_) => match scheduler::confirm_taken(&db, &notifier, dose_id, now).await? {
            Confirmed::NotOpen => {
                toast = "Already handled.";
                None
            }
            Confirmed::Done { .. } => {
                toast = "Logged!";
                let tz = od.owner_tz.unwrap_or(chrono_tz::UTC);
                let today = now.with_timezone(&tz).date_naive();
                let history = db
                    .recent_doses(od.owner_id, now - Duration::days(400))
                    .await?;
                let local: Vec<_> = history
                    .iter()
                    .map(|(t, s)| (t.with_timezone(&tz).date_naive(), *s))
                    .collect();
                let streak = streak_days(&local, today).to_string();
                let next_time = db
                    .schedule_times(od.schedule_id)
                    .await?
                    .into_iter()
                    .filter_map(|t| next_slot_after(t, tz, now))
                    .min()
                    .map(|t| t.with_timezone(&tz).format("%H:%M").to_string())
                    .unwrap_or_else(|| "-".into());
                Some(render(
                    copy::TAKEN.pick(),
                    &[
                        ("med_name", &name),
                        ("pet", &pet),
                        ("pet_caps", &pet_caps),
                        ("streak", &streak),
                        ("next_time", &next_time),
                    ],
                ))
            }
        },
        Press::Snooze(_, mins) => {
            if db.snooze(dose_id, now + Duration::minutes(mins)).await? {
                toast = "Snoozed.";
                Some(format!("💤 Okay, I'll ask again in {mins} min."))
            } else {
                toast = "Already handled.";
                None
            }
        }
        Press::Skip(_) => match scheduler::confirm_skipped(&db, &notifier, dose_id).await? {
            Confirmed::Done { .. } => {
                toast = "Skipped.";
                Some(render(
                    copy::SKIPPED.pick(),
                    &[("med_name", &name), ("buddy", &buddy)],
                ))
            }
            Confirmed::NotOpen => {
                toast = "Already handled.";
                None
            }
        },
    };
    let _ = bot.answer_callback_query(q.id).text(toast).await;
    if let Some(m) = &q.message {
        // Remove the buttons from the reminder that was just answered, so an old reminder can't be tapped twice.
        let _ = bot.edit_message_reply_markup(m.chat().id, m.id()).await;
    }
    if let Some(text) = reply {
        let _ = bot
            .send_message(ChatId(od.owner_chat), text)
            .parse_mode(ParseMode::Html)
            .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_known_callbacks() {
        assert!(matches!(parse_callback("t:5"), Some(Press::Taken(5))));
        assert!(matches!(parse_callback("k:9"), Some(Press::Skip(9))));
        assert!(matches!(
            parse_callback("s:3:15"),
            Some(Press::Snooze(3, 15))
        ));
    }

    #[test]
    fn rejects_malformed_or_unlisted_callbacks() {
        for bad in ["", "t", "t:x", "s:3", "s:3:7", "s:3:99999", "z:1", "t:-"] {
            assert!(parse_callback(bad).is_none(), "{bad}");
        }
    }
}
