//! Chat flows: onboarding, the /new wizard, commands, buddy invites. Pure of Telegram types so it is testable:
//! it takes an `Input` and returns the messages to send (`Out`).

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveTime, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

use crate::copy::{self, esc, render};
use crate::db::{Db, NewSchedule, OpenDose};
use crate::logic::{Status, streak_days};
use crate::scheduler::{self, Confirmed, Notifier};
use crate::store::{Claim, LinkResult, ScheduleInfo, UserRow};
use crate::time::{next_slot_after, parse_hhmm};

pub const MAX_NAME: usize = 60;
pub const MAX_PET: usize = 30;
const MAX_TIMES: usize = 6;
/// Escalation must fire at least this long before the next slot of the same schedule.
const SLOT_MARGIN_MIN: i64 = 5;

const COMMON_TZ: [&str; 8] = [
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Los_Angeles",
    "America/Phoenix",
    "America/Anchorage",
    "Pacific/Honolulu",
    "UTC",
];
const PETS: [&str; 3] = ["good boy", "good girl", "good pup"];

pub struct Who {
    pub id: i64,
    pub chat: i64,
    pub username: Option<String>,
    pub first_name: String,
}

pub enum Input {
    Command {
        name: String,
        args: String,
    },
    Text(String),
    /// Callback data of an inline button.
    Button(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Out {
    pub chat: i64,
    pub text: String,
    pub buttons: Vec<Vec<(String, String)>>,
}

impl Out {
    fn new(chat: i64, text: impl Into<String>) -> Self {
        Out {
            chat,
            text: text.into(),
            buttons: vec![],
        }
    }
    fn rows(mut self, rows: Vec<Vec<(String, String)>>) -> Self {
        self.buttons = rows.into_iter().filter(|r| !r.is_empty()).collect();
        self
    }
}

fn btn(label: impl Into<String>, data: impl Into<String>) -> (String, String) {
    (label.into(), data.into())
}

pub struct Ctx<'a, N> {
    pub db: &'a Db,
    pub n: &'a N,
    /// The bot's @username (without the @), for invite links.
    pub bot: &'a str,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Draft {
    name: String,
    times: Vec<String>,
    escalate: i64,
    warn: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
enum Wiz {
    Tz { onboarding: bool },
    Pet,
    PetCustom,
    Name,
    Count(Draft),
    Times { draft: Draft, count: usize },
    Escalate(Draft),
    Warn(Draft),
    Buddy(Draft),
    BuddyHandle(Draft),
}

enum WIn {
    Text(String),
    Btn(String),
}

// ---------------------------------------------------------------- parsing helpers

/// "90", "90m", "2h", "1h30", "1h 30m" -> minutes.
pub fn parse_minutes(s: &str) -> Option<i64> {
    let s = s.trim().to_lowercase().replace(' ', "");
    let s = s.trim_end_matches("mins").trim_end_matches("min");
    if let Some((h, rest)) = s.split_once('h') {
        let h = i64::from(h.parse::<u32>().ok()?);
        let rest = rest.trim_end_matches('m');
        let m: i64 = if rest.is_empty() {
            0
        } else {
            i64::from(rest.parse::<u32>().ok()?)
        };
        return (m < 60).then_some(h * 60 + m);
    }
    s.trim_end_matches('m').parse::<u32>().ok().map(i64::from)
}

pub fn fmt_min(m: i64) -> String {
    match (m / 60, m % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

/// The longest escalation delay that still fires before the next slot of a schedule with these times.
pub fn max_escalate(times: &[NaiveTime]) -> i64 {
    let mut mins: Vec<i64> = times
        .iter()
        .map(|t| {
            use chrono::Timelike;
            t.hour() as i64 * 60 + t.minute() as i64
        })
        .collect();
    mins.sort();
    mins.dedup();
    let gap = match mins.len() {
        0 | 1 => 24 * 60,
        n => (0..n)
            .map(|i| (mins[(i + 1) % n] - mins[i]).rem_euclid(24 * 60))
            .min()
            .unwrap_or(24 * 60),
    };
    (gap - SLOT_MARGIN_MIN).clamp(1, 720)
}

pub fn parse_username(s: &str) -> Option<String> {
    let u = s.trim().trim_start_matches('@').to_lowercase();
    (5..=32).contains(&u.len()).then_some(())?;
    u.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        .then_some(u)
}

pub fn find_tz(s: &str) -> Option<Tz> {
    let s = s.trim();
    if let Ok(t) = s.parse::<Tz>() {
        return Some(t);
    }
    chrono_tz::TZ_VARIANTS
        .iter()
        .find(|t| t.name().eq_ignore_ascii_case(s))
        .copied()
}

/// Free text that ends up inside messages: trimmed, no control characters, bounded.
fn clean(s: &str, max: usize) -> Option<String> {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim().to_string();
    (!s.is_empty() && s.chars().count() <= max).then_some(s)
}

fn name_of(u: &UserRow) -> String {
    if u.first_name.is_empty() {
        u.username
            .as_ref()
            .map_or("someone".into(), |n| format!("@{n}"))
    } else {
        u.first_name.clone()
    }
}

fn times_of(d: &Draft) -> Vec<NaiveTime> {
    d.times.iter().filter_map(|t| parse_hhmm(t)).collect()
}

// ---------------------------------------------------------------- entry point

pub async fn handle<N: Notifier>(cx: &Ctx<'_, N>, who: &Who, input: Input) -> Result<Vec<Out>> {
    cx.db
        .upsert_user(who.id, who.chat, who.username.as_deref(), &who.first_name)
        .await?;
    let Some(user) = cx.db.user(who.id).await? else {
        return Ok(vec![]);
    };
    match input {
        Input::Command { name, args } => {
            cx.db.wizard_clear(user.tg_id).await?;
            command(cx, &user, &name.to_lowercase(), args.trim()).await
        }
        Input::Text(t) => match load_wiz(cx, &user).await? {
            Some(w) => wizard(cx, &user, w, WIn::Text(t)).await,
            None => Ok(vec![Out::new(
                user.chat_id,
                "I only understand commands and buttons. Try /help.",
            )]),
        },
        Input::Button(d) => button(cx, &user, &d).await,
    }
}

async fn load_wiz<N>(cx: &Ctx<'_, N>, user: &UserRow) -> Result<Option<Wiz>> {
    Ok(cx
        .db
        .wizard_get(user.tg_id, cx.now)
        .await?
        .and_then(|s| serde_json::from_str(&s).ok()))
}

async fn save_wiz<N>(cx: &Ctx<'_, N>, user: &UserRow, w: &Wiz) -> Result<()> {
    cx.db
        .wizard_set(user.tg_id, &serde_json::to_string(w)?, cx.now)
        .await
}

const HELP: &str =
    "<b>GoodBoyDoseBot</b> 🐾 reminds you to take your pills and, if you don't confirm in time, \
tells a buddy you pick. Unless you turn it off, I always warn you before I message anyone else.

/new - add a reminder schedule
/schedule - view, pause, delete your schedules
/treat - log a dose as taken
/snooze - delay the next reminder
/bowl - today's doses
/streak - your streak
/pause, /resume - quiet reminders for a while
/buddies - your buddies
/timezone - change your timezone
/deleteme - delete all your data";

async fn command<N: Notifier>(
    cx: &Ctx<'_, N>,
    user: &UserRow,
    name: &str,
    args: &str,
) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    match name {
        "start" => {
            if let Some(code) = args.strip_prefix("inv_") {
                return invite_landing(cx, user, code).await;
            }
            if user.tz.is_none() {
                let mut v = vec![Out::new(
                    chat,
                    "Woof! 🐶 I'm <b>GoodBoyDoseBot</b>. Let's get you set up: I need your timezone first so reminders land at the right local time.",
                )];
                v.extend(enter(cx, user, Wiz::Tz { onboarding: true }).await?);
                return Ok(v);
            }
            Ok(vec![Out::new(chat, HELP)])
        }
        "help" => Ok(vec![Out::new(chat, HELP)]),
        "cancel" => Ok(vec![Out::new(chat, "Okay, cancelled.")]),
        "timezone" => enter(cx, user, Wiz::Tz { onboarding: false }).await,
        "new" => {
            if user.tz.is_none() {
                let mut v = vec![Out::new(chat, "I need your timezone first.")];
                v.extend(enter(cx, user, Wiz::Tz { onboarding: true }).await?);
                return Ok(v);
            }
            if cx.db.schedules_of(user.tg_id).await?.len() >= 10 {
                return Ok(vec![Out::new(
                    chat,
                    "That's the limit of 10 schedules. Delete one with /schedule first.",
                )]);
            }
            enter(cx, user, Wiz::Name).await
        }
        "schedule" => schedule_list(cx, user).await,
        "treat" => treat(cx, user).await,
        "snooze" => snooze(cx, user, args).await,
        "bowl" => bowl(cx, user).await,
        "streak" => streak(cx, user).await,
        "pause" => pause(cx, user, args).await,
        "resume" => {
            cx.db.set_paused_until(user.tg_id, Some(cx.now)).await?;
            Ok(vec![Out::new(
                chat,
                "Welcome back! Reminders are on again. I won't send the ones from while you were away.",
            )])
        }
        "buddies" => buddies(cx, user, args).await,
        "deleteme" => Ok(vec![
            Out::new(
                chat,
                "This deletes <b>all</b> your schedules, history and buddy links, and can't be undone. Backup copies I keep for safety (up to 7 days) are not rewritten; they age out on their own. Sure?",
            )
            .rows(vec![vec![
                btn("Yes, delete everything", format!("m:delyes:{}", cx.now.timestamp())),
                btn("No, keep it", "m:x"),
            ]]),
        ]),
        _ => Ok(vec![Out::new(chat, "I don't know that one. Try /help.")]),
    }
}

// ---------------------------------------------------------------- wizard

async fn enter<N>(cx: &Ctx<'_, N>, user: &UserRow, w: Wiz) -> Result<Vec<Out>> {
    save_wiz(cx, user, &w).await?;
    Ok(vec![prompt(cx, user, &w).await?])
}

async fn reask<N>(cx: &Ctx<'_, N>, user: &UserRow, w: Wiz, problem: &str) -> Result<Vec<Out>> {
    Ok(vec![
        Out::new(user.chat_id, problem),
        prompt(cx, user, &w).await?,
    ])
}

async fn prompt<N>(cx: &Ctx<'_, N>, user: &UserRow, w: &Wiz) -> Result<Out> {
    let chat = user.chat_id;
    Ok(match w {
        Wiz::Tz { .. } => Out::new(
            chat,
            "Which timezone are you in? Tap one, or type an IANA name like <code>America/New_York</code>.",
        )
        .rows(
            COMMON_TZ
                .chunks(2)
                .enumerate()
                .map(|(r, c)| {
                    c.iter()
                        .enumerate()
                        .map(|(i, z)| btn(*z, format!("w:tz:{}", r * 2 + i)))
                        .collect()
                })
                .collect(),
        ),
        Wiz::Pet => Out::new(chat, "What should I call you in my messages?").rows(vec![
            PETS.iter()
                .enumerate()
                .map(|(i, p)| btn(*p, format!("w:pet:{i}")))
                .collect(),
            vec![btn("Something else", "w:pet:c")],
        ]),
        Wiz::PetCustom => Out::new(
            chat,
            format!("Type what I should call you (up to {MAX_PET} characters)."),
        ),
        Wiz::Name => Out::new(
            chat,
            "What's this schedule called? For example <i>morning pills</i>. You don't have to name the medication.",
        ),
        Wiz::Count(_) => Out::new(chat, "How many times a day?").rows(vec![
            (1..=MAX_TIMES).map(|k| btn(k.to_string(), format!("w:n:{k}"))).collect(),
        ]),
        Wiz::Times { draft, count } => Out::new(
            chat,
            format!(
                "Time {} of {count}? Use 24h <code>HH:MM</code> in your timezone, e.g. <code>07:00</code>.",
                draft.times.len() + 1
            ),
        ),
        Wiz::Escalate(d) => {
            let max = max_escalate(&times_of(d));
            let opts: Vec<_> = [15, 30, 60, 120, 180, 360]
                .into_iter()
                .filter(|m| *m <= max)
                .map(|m| btn(fmt_min(m), format!("w:e:{m}")))
                .collect();
            Out::new(
                chat,
                format!(
                    "If you haven't confirmed, how long until I tell your buddy? Tap one, or type e.g. <code>90</code> or <code>2h</code> (at most {}, so it fires before your next reminder).",
                    fmt_min(max)
                ),
            )
            .rows(vec![opts])
        }
        Wiz::Warn(d) => Out::new(
            chat,
            "I'll warn you first so your buddy isn't messaged by surprise. How long before telling them? (Pick \"No warning\" to skip it.)",
        )
        .rows(vec![
            [0, 5, 15, 30]
                .into_iter()
                .filter(|m| *m <= d.escalate)
                .map(|m| {
                    btn(
                        if m == 0 { "No warning".into() } else { fmt_min(m) },
                        format!("w:w:{m}"),
                    )
                })
                .collect(),
        ]),
        Wiz::Buddy(_) => {
            let mut rows: Vec<Vec<(String, String)>> = cx
                .db
                .accepted_buddies(user.tg_id)
                .await?
                .into_iter()
                .map(|b| vec![btn(b.name, format!("w:bd:{}", b.user_id))])
                .collect();
            rows.push(vec![btn("Invite by @username", "w:bd:h")]);
            rows.push(vec![btn("Get an invite link", "w:bd:l")]);
            rows.push(vec![btn("No buddy", "w:bd:0")]);
            Out::new(
                chat,
                "Who should I tell if you don't confirm? They have to accept first. You can also just send me their @username.",
            )
            .rows(rows)
        }
        Wiz::BuddyHandle(_) => Out::new(chat, "Send me their Telegram @username."),
    })
}

async fn button<N: Notifier>(cx: &Ctx<'_, N>, user: &UserRow, data: &str) -> Result<Vec<Out>> {
    if let Some(rest) = data.strip_prefix("w:") {
        return match load_wiz(cx, user).await? {
            Some(w) => wizard(cx, user, w, WIn::Btn(rest.to_string())).await,
            None => Ok(vec![Out::new(
                user.chat_id,
                "That button has expired. Start again with /new.",
            )]),
        };
    }
    if let Some(rest) = data.strip_prefix("b:") {
        return buddy_button(cx, user, rest).await;
    }
    if let Some(rest) = data.strip_prefix("m:") {
        return manage_button(cx, user, rest).await;
    }
    Ok(vec![])
}

async fn wizard<N: Notifier>(
    cx: &Ctx<'_, N>,
    user: &UserRow,
    state: Wiz,
    inp: WIn,
) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    match state.clone() {
        Wiz::Tz { onboarding } => {
            let tz = match &inp {
                WIn::Btn(b) => b
                    .strip_prefix("tz:")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| COMMON_TZ.get(i))
                    .and_then(|z| z.parse().ok()),
                WIn::Text(t) => find_tz(t),
            };
            let Some(tz) = tz else {
                return reask(cx, user, state, "I don't know that timezone.").await;
            };
            cx.db.set_tz(user.tg_id, tz, cx.now).await?;
            let ok = Out::new(chat, format!("Timezone set to <b>{}</b>.", esc(tz.name())));
            if onboarding {
                save_wiz(cx, user, &Wiz::Pet).await?;
                Ok(vec![ok, prompt(cx, user, &Wiz::Pet).await?])
            } else {
                cx.db.wizard_clear(user.tg_id).await?;
                Ok(vec![ok])
            }
        }
        Wiz::Pet => match &inp {
            WIn::Btn(b) if b == "pet:c" => enter(cx, user, Wiz::PetCustom).await,
            WIn::Btn(b) => {
                let pet = b
                    .strip_prefix("pet:")
                    .and_then(|i| i.parse::<usize>().ok())
                    .and_then(|i| PETS.get(i));
                let Some(pet) = pet else {
                    return reask(cx, user, state, "Pick one of these.").await;
                };
                finish_pet(cx, user, pet).await
            }
            WIn::Text(_) => reask(cx, user, state, "Tap one of the buttons.").await,
        },
        Wiz::PetCustom => match &inp {
            WIn::Text(t) => match clean(t, MAX_PET) {
                Some(p) => finish_pet(cx, user, &p).await,
                None => reask(cx, user, state, "Keep it to one short line.").await,
            },
            WIn::Btn(_) => reask(cx, user, state, "Type it as a message.").await,
        },
        Wiz::Name => match &inp {
            WIn::Text(t) => match clean(t, MAX_NAME) {
                Some(name) => {
                    enter(
                        cx,
                        user,
                        Wiz::Count(Draft {
                            name,
                            times: vec![],
                            escalate: 0,
                            warn: 0,
                        }),
                    )
                    .await
                }
                None => {
                    reask(
                        cx,
                        user,
                        state,
                        &format!("Use 1 to {MAX_NAME} characters, one line."),
                    )
                    .await
                }
            },
            WIn::Btn(_) => reask(cx, user, state, "Type a name as a message.").await,
        },
        Wiz::Count(draft) => {
            let k = match &inp {
                WIn::Btn(b) => b.strip_prefix("n:").and_then(|k| k.parse::<usize>().ok()),
                WIn::Text(t) => t.trim().parse().ok(),
            };
            match k {
                Some(k) if (1..=MAX_TIMES).contains(&k) => {
                    enter(cx, user, Wiz::Times { draft, count: k }).await
                }
                _ => reask(cx, user, state, "Pick a number from 1 to 6.").await,
            }
        }
        Wiz::Times { mut draft, count } => {
            let WIn::Text(t) = &inp else {
                return reask(cx, user, state, "Type the time as a message.").await;
            };
            let Some(time) = parse_hhmm(t.trim()) else {
                return reask(cx, user, state, "That doesn't look like HH:MM (24h).").await;
            };
            let s = time.format("%H:%M").to_string();
            if draft.times.contains(&s) {
                return reask(cx, user, state, "You already added that time.").await;
            }
            draft.times.push(s);
            if draft.times.len() < count {
                enter(cx, user, Wiz::Times { draft, count }).await
            } else {
                enter(cx, user, Wiz::Escalate(draft)).await
            }
        }
        Wiz::Escalate(mut draft) => {
            let m = match &inp {
                WIn::Btn(b) => b.strip_prefix("e:").and_then(|m| m.parse().ok()),
                WIn::Text(t) => parse_minutes(t),
            };
            let max = max_escalate(&times_of(&draft));
            match m {
                Some(m) if (1..=max).contains(&m) => {
                    draft.escalate = m;
                    enter(cx, user, Wiz::Warn(draft)).await
                }
                _ => {
                    reask(
                        cx,
                        user,
                        state,
                        &format!(
                            "Pick between 1 min and {}. It has to fire before your next reminder.",
                            fmt_min(max)
                        ),
                    )
                    .await
                }
            }
        }
        Wiz::Warn(mut draft) => {
            let m = match &inp {
                WIn::Btn(b) => b.strip_prefix("w:").and_then(|m| m.parse().ok()),
                WIn::Text(t) => parse_minutes(t).or_else(|| {
                    matches!(t.trim().to_lowercase().as_str(), "none" | "no" | "0").then_some(0)
                }),
            };
            match m {
                Some(m) if (0..=draft.escalate).contains(&m) => {
                    draft.warn = m;
                    enter(cx, user, Wiz::Buddy(draft)).await
                }
                _ => {
                    reask(
                        cx,
                        user,
                        state,
                        &format!("Pick between 0 and {} min.", draft.escalate),
                    )
                    .await
                }
            }
        }
        Wiz::Buddy(draft) => match &inp {
            WIn::Btn(b) => match b.strip_prefix("bd:") {
                Some("h") => enter(cx, user, Wiz::BuddyHandle(draft)).await,
                Some("l") => create(cx, user, draft, Choice::Link).await,
                Some("0") => create(cx, user, draft, Choice::None).await,
                Some(id) => match id.parse::<i64>() {
                    Ok(id) => create(cx, user, draft, Choice::Existing(id)).await,
                    Err(_) => reask(cx, user, state, "Pick one of these.").await,
                },
                None => reask(cx, user, state, "Pick one of these.").await,
            },
            WIn::Text(t) => match parse_username(t) {
                Some(u) => create(cx, user, draft, Choice::Handle(u)).await,
                None => reask(cx, user, state, "That doesn't look like an @username.").await,
            },
        },
        Wiz::BuddyHandle(draft) => match &inp {
            WIn::Text(t) => match parse_username(t) {
                Some(u) => create(cx, user, draft, Choice::Handle(u)).await,
                None => reask(cx, user, state, "That doesn't look like an @username.").await,
            },
            WIn::Btn(_) => reask(cx, user, state, "Type the @username as a message.").await,
        },
    }
}

async fn finish_pet<N>(cx: &Ctx<'_, N>, user: &UserRow, pet: &str) -> Result<Vec<Out>> {
    cx.db.set_pet(user.tg_id, pet).await?;
    cx.db.wizard_clear(user.tg_id).await?;
    Ok(vec![Out::new(
        user.chat_id,
        format!(
            "Got it, <b>{}</b>! Now add your first reminder with /new. /help lists everything.",
            esc(pet)
        ),
    )])
}

enum Choice {
    None,
    Existing(i64),
    Handle(String),
    Link,
}

fn invite_link<N>(cx: &Ctx<'_, N>, code: &str) -> String {
    format!("https://t.me/{}?start=inv_{code}", cx.bot)
}

async fn create<N>(cx: &Ctx<'_, N>, user: &UserRow, d: Draft, choice: Choice) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    let times = times_of(&d);
    let existing = match &choice {
        Choice::Existing(id) => {
            if !cx
                .db
                .accepted_buddies(user.tg_id)
                .await?
                .iter()
                .any(|b| b.user_id == *id)
            {
                return reask(
                    cx,
                    user,
                    Wiz::Buddy(d),
                    "That person isn't one of your buddies.",
                )
                .await;
            }
            Some(*id)
        }
        _ => None,
    };
    let sid = cx
        .db
        .insert_schedule(&NewSchedule {
            owner_id: user.tg_id,
            name: &d.name,
            escalate_after_min: d.escalate,
            warn_before_min: d.warn,
            repeat_every_min: 30,
            buddy_id: existing,
            times: &times,
            created_at: cx.now,
        })
        .await?;
    cx.db.wizard_clear(user.tg_id).await?;

    let mut out = vec![];
    let mut buddy_line = String::from("No buddy: if you miss a dose I'll only keep nagging you.");
    match choice {
        Choice::None => {}
        Choice::Existing(id) => {
            let b = cx
                .db
                .user(id)
                .await?
                .map(|u| name_of(&u))
                .unwrap_or_default();
            buddy_line = format!("Buddy: <b>{}</b>.", esc(&b));
        }
        Choice::Link => {
            let (_, code) = cx.db.create_invite(user.tg_id, Some(sid), cx.now).await?;
            buddy_line = "Buddy: waiting for someone to accept your invite link. Until then I'll only nag you.".into();
            out.push(Out::new(
                chat,
                format!(
                    "Forward this link to your buddy (single use, valid 7 days):\n{}",
                    invite_link(cx, &code)
                ),
            ));
        }
        Choice::Handle(h) => {
            // Same reply whether or not they use the bot, so this can't be used to probe who is registered.
            out.extend(ask_handle(cx, user, &h, Some(sid)).await?);
            buddy_line = format!(
                "Buddy: <b>@{}</b> once they accept. Until then I'll only nag you.",
                esc(&h)
            );
        }
    }

    let tz = user.tz.unwrap_or(chrono_tz::UTC);
    let next = times
        .iter()
        .filter_map(|t| next_slot_after(*t, tz, cx.now))
        .min()
        .map(|t| t.with_timezone(&tz).format("%a %H:%M").to_string())
        .unwrap_or_default();
    let warn = if d.warn == 0 {
        "no warning".to_string()
    } else {
        format!("warning {} before", fmt_min(d.warn))
    };
    let summary = format!(
        "✅ <b>{}</b> saved.\nTimes: {}\nIf you haven't confirmed after {}, I tell your buddy ({warn}).\n{buddy_line}\nFirst reminder: {next}.",
        esc(&d.name),
        d.times.join(", "),
        fmt_min(d.escalate),
    );
    out.insert(0, Out::new(chat, summary));
    Ok(out)
}

/// Asks `handle` to be a buddy. The owner always gets a forwardable invite link and the same wording; if
/// that person already uses the bot they also get the request directly (never twice, never after a decline).
async fn ask_handle<N>(
    cx: &Ctx<'_, N>,
    user: &UserRow,
    handle: &str,
    schedule: Option<i64>,
) -> Result<Vec<Out>> {
    let mut out = vec![];
    if let Some(b) = cx
        .db
        .user_by_username(handle)
        .await?
        .filter(|u| u.tg_id != user.tg_id)
        && let LinkResult::Created(l, _) = cx
            .db
            .request_buddy(user.tg_id, b.tg_id, schedule, cx.now)
            .await?
    {
        out.push(buddy_request(user, b.chat_id, l.id));
    }
    let (_, code) = cx.db.create_invite(user.tg_id, schedule, cx.now).await?;
    out.insert(
        0,
        Out::new(
            user.chat_id,
            format!(
                "If @{} already uses me, I've sent them your request. Either way you can forward this link (single use, valid 7 days):\n{}",
                esc(handle),
                invite_link(cx, &code)
            ),
        ),
    );
    Ok(out)
}

fn buddy_request(owner: &UserRow, buddy_chat: i64, link_id: i64) -> Out {
    Out::new(
        buddy_chat,
        format!(
            "🐕 <b>{}</b> would like you to be their buddy for pill reminders.\n\nIf they don't confirm a dose in time, I'll send you one short message so you can check on them. I won't tell you anything else about them. You can stop any time with /buddies.\n\nAccept?",
            esc(&name_of(owner))
        ),
    )
    .rows(vec![vec![
        btn("Accept", format!("b:a:{link_id}")),
        btn("No thanks", format!("b:d:{link_id}")),
    ]])
}

// ---------------------------------------------------------------- buddies

async fn invite_landing<N>(cx: &Ctx<'_, N>, user: &UserRow, code: &str) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    if code.is_empty() || code.len() > 64 || !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Ok(vec![Out::new(chat, "That invite link isn't valid.")]);
    }
    match cx.db.claim_invite(code, user.tg_id, cx.now).await? {
        Claim::Invalid => Ok(vec![Out::new(
            chat,
            "That invite link is invalid, expired or already used. Ask for a new one.",
        )]),
        Claim::Already => Ok(vec![Out::new(
            chat,
            "You already have a pending or accepted request from this person. Check /buddies.",
        )]),
        Claim::Claimed(l) => {
            let Some(owner) = cx.db.user(l.owner_id).await? else {
                return Ok(vec![]);
            };
            Ok(vec![
                buddy_request(&owner, chat, l.id),
                Out::new(
                    owner.chat_id,
                    format!(
                        "{} opened your invite link and is deciding.",
                        esc(&name_of(user))
                    ),
                ),
            ])
        }
    }
}

async fn buddy_button<N>(cx: &Ctx<'_, N>, user: &UserRow, rest: &str) -> Result<Vec<Out>> {
    let mut p = rest.split(':');
    let (Some(kind), Some(id)) = (p.next(), p.next().and_then(|i| i.parse::<i64>().ok())) else {
        return Ok(vec![]);
    };
    let chat = user.chat_id;
    match kind {
        "a" | "d" => {
            let accept = kind == "a";
            let Some(l) = cx.db.respond_link(id, user.tg_id, accept, cx.now).await? else {
                return Ok(vec![Out::new(chat, "That request is no longer open.")]);
            };
            let owner = cx.db.user(l.owner_id).await?;
            let owner_name = owner.as_ref().map(name_of).unwrap_or_default();
            let mut v = vec![Out::new(
                chat,
                if accept {
                    format!(
                        "Thanks! You're now a buddy for <b>{}</b>. 🐾",
                        esc(&owner_name)
                    )
                } else {
                    "No problem, I won't ask again.".to_string()
                },
            )];
            if let Some(o) = owner {
                v.push(Out::new(
                    o.chat_id,
                    if accept {
                        format!(
                            "🎉 <b>{}</b> accepted and is now your buddy.",
                            esc(&name_of(user))
                        )
                    } else {
                        format!("<b>{}</b> declined to be your buddy.", esc(&name_of(user)))
                    },
                ));
            }
            Ok(v)
        }
        "r" => {
            let Some(l) = cx.db.end_link(id, user.tg_id).await? else {
                return Ok(vec![Out::new(chat, "That link is already gone.")]);
            };
            let other = if l.owner_id == user.tg_id {
                l.buddy_id
            } else {
                Some(l.owner_id)
            };
            let mut v = vec![Out::new(chat, "Done, that buddy link is removed.")];
            if let Some(o) = other
                && let Some(ou) = cx.db.user(o).await?
            {
                v.push(Out::new(
                    ou.chat_id,
                    format!(
                        "<b>{}</b> ended your buddy link. 🐾 Check /schedule: a schedule without a buddy only nags you.",
                        esc(&name_of(user))
                    ),
                ));
            }
            Ok(v)
        }
        _ => Ok(vec![]),
    }
}

async fn buddies<N>(cx: &Ctx<'_, N>, user: &UserRow, args: &str) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    if args.eq_ignore_ascii_case("link") {
        let (_, code) = cx.db.create_invite(user.tg_id, None, cx.now).await?;
        return Ok(vec![Out::new(
            chat,
            format!(
                "Forward this link to your buddy (single use, valid 7 days):\n{}",
                invite_link(cx, &code)
            ),
        )]);
    }
    if !args.is_empty() {
        let Some(h) = parse_username(args) else {
            return Ok(vec![Out::new(
                chat,
                "Use /buddies @username or /buddies link.",
            )]);
        };
        return ask_handle(cx, user, &h, None).await;
    }
    let mine = cx.db.accepted_buddies(user.tg_id).await?;
    let others = cx.db.buddy_for(user.tg_id).await?;
    let mut v = vec![];
    let mut head = String::from("<b>Your buddies</b>\n");
    if mine.is_empty() {
        head.push_str("None yet.\n");
    }
    head.push_str("\nAdd one: <code>/buddies @username</code> or <code>/buddies link</code>.");
    v.push(
        Out::new(chat, head).rows(
            mine.iter()
                .map(|b| {
                    vec![btn(
                        format!("Remove {}", b.name),
                        format!("b:r:{}", b.link_id),
                    )]
                })
                .collect(),
        ),
    );
    if !others.is_empty() {
        v.push(
            Out::new(chat, "<b>You're a buddy for</b>").rows(
                others
                    .iter()
                    .map(|b| {
                        vec![btn(
                            format!("Stop being {}'s buddy", b.name),
                            format!("b:r:{}", b.link_id),
                        )]
                    })
                    .collect(),
            ),
        );
    }
    Ok(v)
}

// ---------------------------------------------------------------- schedules and doses

fn schedule_text(s: &ScheduleInfo) -> String {
    format!(
        "<b>{}</b>{}\n{} · escalates after {} · {} · buddy: {}",
        esc(&s.name),
        if s.paused { " (paused)" } else { "" },
        s.times.join(", "),
        fmt_min(s.escalate_after_min),
        if s.warn_before_min == 0 {
            "no warning".to_string()
        } else {
            format!("warns {} before", fmt_min(s.warn_before_min))
        },
        s.buddy_name.as_deref().map_or("none".into(), esc)
    )
}

async fn schedule_list<N>(cx: &Ctx<'_, N>, user: &UserRow) -> Result<Vec<Out>> {
    let all = cx.db.schedules_of(user.tg_id).await?;
    if all.is_empty() {
        return Ok(vec![Out::new(
            user.chat_id,
            "No schedules yet. Add one with /new.",
        )]);
    }
    Ok(all
        .iter()
        .map(|s| {
            Out::new(user.chat_id, schedule_text(s)).rows(vec![vec![
                btn(
                    if s.paused { "Resume" } else { "Pause" },
                    format!("m:p:{}", s.id),
                ),
                btn("Buddy", format!("m:bc:{}", s.id)),
                btn("Delete", format!("m:d:{}", s.id)),
            ]])
        })
        .collect())
}

async fn manage_button<N>(cx: &Ctx<'_, N>, user: &UserRow, rest: &str) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    let parts: Vec<&str> = rest.split(':').collect();
    let num = |i: usize| parts.get(i).and_then(|v| v.parse::<i64>().ok());
    match (parts[0], num(1)) {
        ("x", _) => Ok(vec![Out::new(chat, "Okay, nothing changed.")]),
        ("p", Some(id)) => Ok(vec![Out::new(
            chat,
            match cx.db.toggle_schedule_pause(user.tg_id, id, cx.now).await? {
                Some(true) => "Paused. Use /schedule to resume.",
                Some(false) => "Resumed. I won't send reminders from while it was paused.",
                None => "That schedule is gone.",
            },
        )]),
        ("d", Some(id)) => Ok(vec![
            Out::new(chat, "Delete this schedule and its history?").rows(vec![vec![
                btn("Yes, delete", format!("m:dy:{id}")),
                btn("Keep it", "m:x"),
            ]]),
        ]),
        ("dy", Some(id)) => Ok(vec![Out::new(
            chat,
            if cx.db.delete_schedule(user.tg_id, id).await? {
                "Deleted."
            } else {
                "That schedule is gone."
            },
        )]),
        ("bc", Some(id)) => {
            let mut rows: Vec<Vec<(String, String)>> = cx
                .db
                .accepted_buddies(user.tg_id)
                .await?
                .into_iter()
                .map(|b| vec![btn(b.name, format!("m:bs:{id}:{}", b.user_id))])
                .collect();
            rows.push(vec![btn("No buddy", format!("m:bs:{id}:0"))]);
            Ok(vec![
                Out::new(
                    chat,
                    "Who should I tell for this schedule? (Add people with /buddies first.)",
                )
                .rows(rows),
            ])
        }
        ("bs", Some(id)) => {
            let buddy = num(2).filter(|b| *b != 0);
            let ok = cx.db.set_schedule_buddy(user.tg_id, id, buddy).await?;
            Ok(vec![Out::new(
                chat,
                if ok {
                    "Updated."
                } else {
                    "I couldn't do that: is that person one of your buddies?"
                },
            )])
        }
        ("ps", Some(days)) if (0..=7).contains(&days) => {
            let until = cx.now + Duration::days(if days == 0 { 3650 } else { days });
            cx.db.set_paused_until(user.tg_id, Some(until)).await?;
            Ok(vec![Out::new(
                chat,
                if days == 0 {
                    "Paused until you send /resume.".to_string()
                } else {
                    format!("Paused for {days} day(s). /resume brings me back sooner.")
                },
            )])
        }
        ("delyes", _) => {
            // The confirmation button is only good for ten minutes.
            let fresh = num(1).is_some_and(|ts| (0..=600).contains(&(cx.now.timestamp() - ts)));
            if !fresh {
                return Ok(vec![Out::new(
                    chat,
                    "That confirmation expired. Send /deleteme again if you still want this.",
                )]);
            }
            // Owners who relied on this person as their buddy are told before the links vanish.
            let owners = cx.db.buddy_for(user.tg_id).await?;
            cx.db.delete_user(user.tg_id).await?;
            let mut v = vec![Out::new(
                chat,
                "All your data is deleted from the live database; old backup copies expire within 7 days. Bye for now! 🐾",
            )];
            for o in owners {
                if let Some(ou) = cx.db.user(o.user_id).await? {
                    v.push(Out::new(
                        ou.chat_id,
                        format!(
                            "<b>{}</b> deleted their account, so they're no longer your buddy. Check /schedule: schedules without a buddy only nag you.",
                            esc(&name_of(user))
                        ),
                    ));
                }
            }
            Ok(v)
        }
        _ => Ok(vec![]),
    }
}

async fn pause<N>(cx: &Ctx<'_, N>, user: &UserRow, args: &str) -> Result<Vec<Out>> {
    if let Ok(d) = args.trim_end_matches('d').parse::<i64>()
        && (1..=7).contains(&d)
    {
        return manage_button(cx, user, &format!("ps:{d}")).await;
    }
    Ok(vec![
        Out::new(user.chat_id, "Pause all reminders for how long?").rows(vec![vec![
            btn("1 day", "m:ps:1"),
            btn("3 days", "m:ps:3"),
            btn("1 week", "m:ps:7"),
            btn("Until I resume", "m:ps:0"),
        ]]),
    ])
}

async fn local_taken_text<N>(cx: &Ctx<'_, N>, od: &OpenDose) -> Result<String> {
    taken_text(cx.db, od, cx.now).await
}

/// The reply after a dose is confirmed: random praise with streak and the next reminder time.
pub async fn taken_text(db: &Db, od: &OpenDose, now: DateTime<Utc>) -> Result<String> {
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
        .map_or("-".to_string(), |t| {
            t.with_timezone(&tz).format("%H:%M").to_string()
        });
    let name = esc(&od.schedule_name);
    let pet = esc(&od.owner_pet);
    let pet_caps = esc(&od.owner_pet.to_uppercase());
    Ok(render(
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

async fn treat<N: Notifier>(cx: &Ctx<'_, N>, user: &UserRow) -> Result<Vec<Out>> {
    let chat = user.chat_id;
    let open = cx.db.due_open_doses(user.tg_id, cx.now).await?;
    match open.as_slice() {
        [] => Ok(vec![Out::new(
            chat,
            "Nothing is waiting for you right now.",
        )]),
        [(id, ..)] => {
            let od = cx.db.dose(*id).await?;
            match (
                scheduler::confirm_taken(cx.db, cx.n, *id, cx.now).await?,
                od,
            ) {
                (Confirmed::Done { .. }, Some(od)) => {
                    Ok(vec![Out::new(chat, local_taken_text(cx, &od).await?)])
                }
                _ => Ok(vec![Out::new(chat, "Already handled.")]),
            }
        }
        many => {
            let tz = user.tz.unwrap_or(chrono_tz::UTC);
            Ok(vec![
                Out::new(chat, "Which one did you take?").rows(
                    many.iter()
                        .map(|(id, due, _, name)| {
                            vec![btn(
                                format!("{} {}", due.with_timezone(&tz).format("%H:%M"), name),
                                format!("t:{id}"),
                            )]
                        })
                        .collect(),
                ),
            ])
        }
    }
}

async fn snooze<N>(cx: &Ctx<'_, N>, user: &UserRow, args: &str) -> Result<Vec<Out>> {
    let mins = args
        .parse::<i64>()
        .ok()
        .filter(|m| matches!(m, 10 | 15 | 30))
        .unwrap_or(15);
    let mut n = 0;
    for (id, _, status, _) in cx.db.due_open_doses(user.tg_id, cx.now).await? {
        if status == Status::Pending && cx.db.snooze(id, cx.now + Duration::minutes(mins)).await? {
            n += 1;
        }
    }
    Ok(vec![Out::new(
        user.chat_id,
        if n == 0 {
            "Nothing to snooze right now.".to_string()
        } else {
            format!("💤 Okay, I'll ask again in {mins} min.")
        },
    )])
}

async fn bowl<N>(cx: &Ctx<'_, N>, user: &UserRow) -> Result<Vec<Out>> {
    let tz = user.tz.unwrap_or(chrono_tz::UTC);
    let today = cx.now.with_timezone(&tz).date_naive();
    let start =
        crate::time::slot_utc(today, NaiveTime::MIN, tz).unwrap_or(cx.now - Duration::hours(12));
    let doses = cx
        .db
        .doses_between(user.tg_id, start, start + Duration::hours(26))
        .await?;
    let lines: Vec<String> = doses
        .iter()
        .filter(|(due, ..)| due.with_timezone(&tz).date_naive() == today)
        .map(|(due, st, name)| {
            let mark = match st {
                Status::Taken => "✅ taken",
                Status::Pending => "⏳ waiting",
                Status::Escalated => "🚨 buddy told",
                Status::Skipped => "⏭ skipped",
                Status::Missed => "❌ missed",
            };
            format!(
                "{} {} - {mark}",
                due.with_timezone(&tz).format("%H:%M"),
                esc(name)
            )
        })
        .collect();
    Ok(vec![Out::new(
        user.chat_id,
        if lines.is_empty() {
            "Nothing has come due today yet.".to_string()
        } else {
            // Telegram caps a message at 4096 characters.
            let mut body = String::new();
            let mut shown = 0;
            for l in &lines {
                if body.len() + l.len() > 3500 {
                    break;
                }
                body.push_str(l);
                body.push('\n');
                shown += 1;
            }
            if shown < lines.len() {
                body.push_str(&format!("...and {} more", lines.len() - shown));
            }
            format!("<b>Today's bowl</b>\n{body}")
        },
    )])
}

async fn streak<N>(cx: &Ctx<'_, N>, user: &UserRow) -> Result<Vec<Out>> {
    let tz = user.tz.unwrap_or(chrono_tz::UTC);
    let today = cx.now.with_timezone(&tz).date_naive();
    let history = cx
        .db
        .recent_doses(user.tg_id, cx.now - Duration::days(400))
        .await?;
    let local: Vec<_> = history
        .iter()
        .map(|(t, s)| (t.with_timezone(&tz).date_naive(), *s))
        .collect();
    let n = streak_days(&local, today);
    Ok(vec![Out::new(
        user.chat_id,
        if n == 0 {
            "No streak yet. Take your next dose and it starts. 🐾".to_string()
        } else {
            format!(
                "🔥 <b>{n}</b> day{} in a row, {}!",
                if n == 1 { "" } else { "s" },
                esc(&user.pet_name)
            )
        },
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minutes_parse() {
        assert_eq!(parse_minutes("90"), Some(90));
        assert_eq!(parse_minutes("90m"), Some(90));
        assert_eq!(parse_minutes("2h"), Some(120));
        assert_eq!(parse_minutes("1h30"), Some(90));
        assert_eq!(parse_minutes("1h 30m"), Some(90));
        assert_eq!(parse_minutes("45 min"), Some(45));
        for bad in ["", "abc", "1h99", "-5", "h"] {
            assert_eq!(parse_minutes(bad), None, "{bad}");
        }
    }

    #[test]
    fn escalation_ceiling_follows_the_slot_gap() {
        let t = |h| NaiveTime::from_hms_opt(h, 0, 0).unwrap();
        assert_eq!(max_escalate(&[t(7)]), 720); // capped at 12h
        assert_eq!(max_escalate(&[t(7), t(19)]), 715);
        assert_eq!(max_escalate(&[t(7), t(12)]), 295);
        assert_eq!(max_escalate(&[t(8), t(9), t(20)]), 55);
        assert_eq!(max_escalate(&[t(23), t(1)]), 115); // wraps midnight
    }

    #[test]
    fn usernames() {
        assert_eq!(parse_username("@Bea_99"), Some("bea_99".into()));
        for bad in ["@ab", "@has space", "@bad-dash", "", "@a\nb12345"] {
            assert_eq!(parse_username(bad), None, "{bad}");
        }
    }

    #[test]
    fn timezones_are_found_case_insensitively() {
        assert!(find_tz("europe/amsterdam").is_some());
        assert!(find_tz("Mars/Olympus").is_none());
    }

    #[test]
    fn free_text_is_bounded_and_cleaned() {
        assert_eq!(clean("  hi\u{7}  ", 10).as_deref(), Some("hi"));
        assert!(clean("", 10).is_none());
        assert!(clean(&"x".repeat(61), 60).is_none());
    }
}
