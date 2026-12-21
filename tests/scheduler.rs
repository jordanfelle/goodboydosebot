use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Duration, NaiveTime, TimeZone, Utc};
use goodboydosebot::copy::{self, Pool};
use goodboydosebot::db::{Db, NewSchedule};
use goodboydosebot::scheduler::{
    Confirmed, Message, Notifier, SendError, confirm_skipped, confirm_taken, tick,
};

const OWNER: i64 = 1;
const BUDDY: i64 = 2;
const OWNER_CHAT: i64 = 100;
const BUDDY_CHAT: i64 = 200;

#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<(i64, String, Option<i64>)>>,
    stripped: Mutex<Vec<(i64, i32)>>,
    fail_once: AtomicBool,
    next_id: Mutex<i32>,
    /// Chats whose sends fail with a transient error / a "blocked" error.
    fail_chats: Mutex<Vec<i64>>,
    block_chats: Mutex<Vec<i64>>,
    /// Every chat a send was attempted to, including failures.
    tried: Mutex<Vec<i64>>,
}

impl Notifier for Fake {
    async fn send(&self, chat_id: i64, msg: Message) -> Result<i32, SendError> {
        self.tried.lock().unwrap().push(chat_id);
        if self.block_chats.lock().unwrap().contains(&chat_id) {
            return Err(SendError::Blocked);
        }
        if self.fail_chats.lock().unwrap().contains(&chat_id) {
            return Err(SendError::Other("down".into()));
        }
        if self.fail_once.swap(false, Ordering::SeqCst) {
            return Err(SendError::Other("boom".into()));
        }
        self.sent
            .lock()
            .unwrap()
            .push((chat_id, msg.text, msg.dose_buttons));
        let mut id = self.next_id.lock().unwrap();
        *id += 1;
        Ok(*id)
    }
    async fn strip_buttons(&self, chat_id: i64, msg_id: i32) {
        self.stripped.lock().unwrap().push((chat_id, msg_id));
    }
}

impl Fake {
    fn tries(&self, chat: i64) -> usize {
        self.tried
            .lock()
            .unwrap()
            .iter()
            .filter(|c| **c == chat)
            .count()
    }
    fn take(&self) -> Vec<(i64, String)> {
        self.sent
            .lock()
            .unwrap()
            .drain(..)
            .map(|(c, t, _)| (c, t))
            .collect()
    }
}

/// True if `text` was rendered from a template of `pool` (compares the text before the first placeholder).
fn is(pool: &Pool, text: &str) -> bool {
    pool.all()
        .iter()
        .any(|t| text.starts_with(&t[..t.find('{').unwrap_or(t.len())]))
}

fn at(h: u32, m: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 10, h, m, 0).unwrap()
}

async fn world(with_buddy: bool) -> (Db, Fake) {
    let db = Db::memory().await.unwrap();
    db.upsert_user(OWNER, OWNER_CHAT, Some("Owner"), "Owen")
        .await
        .unwrap();
    db.upsert_user(BUDDY, BUDDY_CHAT, Some("buddy"), "Bea")
        .await
        .unwrap();
    sqlx::query("UPDATE users SET tz = 'Europe/Amsterdam' WHERE tg_id = ?")
        .bind(OWNER)
        .execute(&db.pool)
        .await
        .unwrap();
    db.insert_schedule(&NewSchedule {
        owner_id: OWNER,
        name: "morning pills",
        escalate_after_min: 180,
        warn_before_min: 15,
        repeat_every_min: 30,
        buddy_id: with_buddy.then_some(BUDDY),
        times: &[NaiveTime::from_hms_opt(7, 0, 0).unwrap()], // 06:00Z in winter
        created_at: at(0, 0) - Duration::days(1),
    })
    .await
    .unwrap();
    (db, Fake::default())
}

async fn status(db: &Db) -> String {
    sqlx::query_scalar("SELECT status FROM doses ORDER BY id DESC LIMIT 1")
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn full_story_ping_reping_warn_escalate_then_late_take() {
    let (db, n) = world(true).await;

    tick(&db, &n, at(5, 59)).await.unwrap();
    assert!(n.take().is_empty(), "nothing before the due time");

    tick(&db, &n, at(6, 0)).await.unwrap();
    let s = n.take();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].0, OWNER_CHAT);
    assert!(is(&copy::FIRST_PING, &s[0].1), "{}", s[0].1);

    tick(&db, &n, at(6, 29)).await.unwrap();
    assert!(n.take().is_empty());
    tick(&db, &n, at(6, 30)).await.unwrap();
    let s = n.take();
    assert!(is(&copy::REPING, &s[0].1));
    assert_eq!(
        n.stripped.lock().unwrap().len(),
        1,
        "old reminder's buttons removed"
    );

    // Skip ahead through the cadence to the warning (due 06:00, escalate 09:00, warn 08:45).
    for m in [(7, 0), (7, 30), (8, 0), (8, 30)] {
        tick(&db, &n, at(m.0, m.1)).await.unwrap();
    }
    n.take();
    tick(&db, &n, at(8, 45)).await.unwrap();
    let s = n.take();
    assert_eq!(s.len(), 1);
    assert!(is(&copy::WARNING, &s[0].1), "{}", s[0].1);
    assert!(s[0].1.contains("15 min"), "{}", s[0].1);
    assert_eq!(s[0].0, OWNER_CHAT);

    tick(&db, &n, at(8, 46)).await.unwrap();
    assert!(n.take().is_empty(), "warned only once");

    tick(&db, &n, at(9, 0)).await.unwrap();
    let s = n.take();
    assert_eq!(s.len(), 2);
    let buddy = s.iter().find(|m| m.0 == BUDDY_CHAT).expect("buddy alerted");
    assert!(is(&copy::BUDDY_ALERT, &buddy.1), "{}", buddy.1);
    assert!(
        buddy.1.contains("Owen") && buddy.1.contains("07:00"),
        "{}",
        buddy.1
    );
    assert!(
        s.iter()
            .any(|m| m.0 == OWNER_CHAT && is(&copy::OWNER_ESCALATED, &m.1))
    );
    assert_eq!(status(&db).await, "escalated");

    tick(&db, &n, at(9, 30)).await.unwrap();
    assert!(n.take().is_empty(), "no more owner pings after escalation");

    let dose_id: i64 = sqlx::query_scalar("SELECT id FROM doses")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    let got = confirm_taken(&db, &n, dose_id, at(9, 40)).await.unwrap();
    assert_eq!(got, Confirmed::Done { buddy_told: true });
    let s = n.take();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].0, BUDDY_CHAT);
    assert!(is(&copy::BUDDY_ALL_GOOD, &s[0].1));
    assert_eq!(status(&db).await, "taken");
    assert_eq!(
        confirm_taken(&db, &n, dose_id, at(9, 41)).await.unwrap(),
        Confirmed::NotOpen,
        "second tap is a no-op"
    );
}

#[tokio::test]
async fn same_instant_twice_sends_once() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    tick(&db, &n, at(6, 0)).await.unwrap();
    assert_eq!(n.take().len(), 1);
    let dose_count: i64 = sqlx::query_scalar("SELECT count(*) FROM doses")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(dose_count, 1);
}

#[tokio::test]
async fn taken_in_time_stops_everything() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    let dose_id: i64 = sqlx::query_scalar("SELECT id FROM doses")
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(
        confirm_taken(&db, &n, dose_id, at(6, 5)).await.unwrap(),
        Confirmed::Done { buddy_told: false }
    );
    for m in [(6, 30), (8, 45), (9, 0), (12, 0)] {
        tick(&db, &n, at(m.0, m.1)).await.unwrap();
    }
    assert!(n.take().is_empty());
}

#[tokio::test]
async fn failed_send_is_retried_on_next_tick() {
    let (db, n) = world(true).await;
    n.fail_once.store(true, Ordering::SeqCst);
    tick(&db, &n, at(6, 0)).await.unwrap();
    assert!(n.take().is_empty());
    tick(&db, &n, at(6, 0) + Duration::seconds(30))
        .await
        .unwrap();
    let s = n.take();
    assert_eq!(s.len(), 1);
    assert!(is(&copy::FIRST_PING, &s[0].1));
}

#[tokio::test]
async fn failed_buddy_send_is_recorded_and_retried() {
    let (db, n) = world(true).await;
    for m in [(6, 0), (6, 30), (7, 0), (7, 30), (8, 0), (8, 30), (8, 45)] {
        tick(&db, &n, at(m.0, m.1)).await.unwrap();
    }
    n.take();
    n.fail_once.store(true, Ordering::SeqCst);
    tick(&db, &n, at(9, 0)).await.unwrap();
    assert_eq!(status(&db).await, "escalated");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM doses WHERE buddy_notified_at IS NULL"
        )
        .await,
        1,
        "the buddy was not reached, and that is on record"
    );
    tick(&db, &n, at(9, 0) + Duration::seconds(30))
        .await
        .unwrap();
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM doses WHERE buddy_notified_at IS NOT NULL"
        )
        .await,
        1
    );
    assert!(n.take().iter().any(|m| m.0 == BUDDY_CHAT));
}

#[tokio::test]
async fn restart_after_downtime_escalates_once_and_says_late() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    // Bot was down from 06:00 to 10:00. The owner still gets the warning first...
    tick(&db, &n, at(10, 0)).await.unwrap();
    let s = n.take();
    assert!(
        to(&s, BUDDY_CHAT).is_empty(),
        "buddy not told without a warning: {s:?}"
    );
    assert!(
        to(&s, OWNER_CHAT).iter().any(|t| is(&copy::WARNING, t)),
        "{s:?}"
    );
    // ...and the buddy hears about it once the warning period has passed.
    tick(&db, &n, at(10, 15)).await.unwrap();
    let s = n.take();
    let buddy = s.iter().find(|m| m.0 == BUDDY_CHAT).expect("buddy told");
    assert!(is(&copy::BUDDY_ALERT_LATE, &buddy.1), "{}", buddy.1);
    tick(&db, &n, at(10, 16)).await.unwrap();
    assert!(n.take().is_empty());
}

#[tokio::test]
async fn schedule_created_after_todays_slot_does_not_fire_retroactively() {
    let (db, n) = world(true).await;
    sqlx::query("UPDATE schedules SET active_from = ?")
        .bind(at(7, 0))
        .execute(&db.pool)
        .await
        .unwrap();
    tick(&db, &n, at(7, 30)).await.unwrap();
    assert!(n.take().is_empty());
}

#[tokio::test]
async fn resume_from_pause_does_not_fire_slots_from_the_pause() {
    let (db, n) = world(true).await;
    sqlx::query("UPDATE users SET paused_until = ?")
        .bind(at(6, 45))
        .execute(&db.pool)
        .await
        .unwrap();
    tick(&db, &n, at(6, 30)).await.unwrap(); // still paused
    tick(&db, &n, at(7, 0)).await.unwrap(); // resumed; the 06:00 slot fell inside the pause
    assert!(n.take().is_empty());
}

#[tokio::test]
async fn without_a_buddy_escalation_nags_the_owner_only() {
    let (db, n) = world(false).await;
    for m in [(6, 0), (6, 30), (7, 0), (7, 30), (8, 0), (8, 30), (8, 45)] {
        tick(&db, &n, at(m.0, m.1)).await.unwrap();
    }
    n.take();
    tick(&db, &n, at(9, 0)).await.unwrap();
    let s = n.take();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].0, OWNER_CHAT);
    assert!(is(&copy::OWNER_ESCALATED_NO_BUDDY, &s[0].1), "{}", s[0].1);
}

#[tokio::test]
async fn next_days_slot_closes_an_escalated_dose_as_missed() {
    let (db, n) = world(true).await;
    for m in [(6, 0), (9, 0)] {
        tick(&db, &n, at(m.0, m.1)).await.unwrap();
    }
    n.take();
    let next_day = at(6, 0) + Duration::days(1);
    tick(&db, &n, next_day).await.unwrap();
    let s = n.take();
    assert!(s.iter().any(|m| is(&copy::MISSED_OWNER, &m.1)), "{s:?}");
    assert!(
        s.iter().any(|m| is(&copy::FIRST_PING, &m.1)),
        "today's ping goes out too"
    );
}

#[tokio::test]
async fn blocked_owner_is_not_messaged() {
    let (db, n) = world(true).await;
    db.set_blocked(OWNER).await.unwrap();
    tick(&db, &n, at(6, 0)).await.unwrap();
    assert!(n.take().is_empty());
}
#[tokio::test]
async fn owner_who_blocked_before_the_first_reminder_never_gets_the_buddy_alerted() {
    let (db, n) = world(true).await;
    n.block_chats.lock().unwrap().push(OWNER_CHAT);
    for (h, m) in [(6, 0), (6, 30), (8, 45), (9, 0), (9, 15), (10, 0)] {
        tick(&db, &n, at(h, m)).await.unwrap();
    }
    assert_eq!(n.tries(BUDDY_CHAT), 0, "the owner never saw a reminder");
}

#[tokio::test]
async fn buddy_alert_that_loses_a_race_with_taken_is_followed_up() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    tick(&db, &n, at(8, 45)).await.unwrap();
    tick(&db, &n, at(9, 0)).await.unwrap();
    n.take();
    let id = count(&db, "SELECT id FROM doses").await;
    // Recording the alert works while the dose is still escalated...
    assert!(
        db.set_buddy_notified(id, BUDDY_CHAT, at(9, 0))
            .await
            .unwrap()
    );
    // ...but not once it has been settled: the caller must then send the follow-up itself.
    confirm_taken(&db, &n, id, at(9, 1)).await.unwrap();
    assert!(
        !db.set_buddy_notified(id, BUDDY_CHAT, at(9, 2))
            .await
            .unwrap()
    );
    assert_eq!(db.dose_status(id).await.unwrap().as_deref(), Some("taken"));
}

fn to(msgs: &[(i64, String)], chat: i64) -> Vec<&String> {
    msgs.iter()
        .filter(|(c, _)| *c == chat)
        .map(|(_, t)| t)
        .collect()
}

async fn count(db: &Db, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&db.pool).await.unwrap()
}

#[tokio::test]
async fn crash_between_claim_and_send_still_alerts_the_buddy_on_restart() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    // Simulate the process dying right after the escalation claim, before anything was sent.
    let id: i64 = count(&db, "SELECT id FROM doses").await;
    assert!(db.claim_escalate(id, at(9, 0)).await.unwrap());
    tick(&db, &n, at(9, 1)).await.unwrap();
    let s = n.take();
    assert_eq!(
        to(&s, BUDDY_CHAT).len(),
        1,
        "buddy alerted after the restart: {s:?}"
    );
    assert!(
        is(&copy::BUDDY_ALERT, to(&s, BUDDY_CHAT)[0])
            || is(&copy::BUDDY_ALERT_LATE, to(&s, BUDDY_CHAT)[0])
    );
    // Exactly once.
    tick(&db, &n, at(9, 2)).await.unwrap();
    assert!(to(&n.take(), BUDDY_CHAT).is_empty());
}

#[tokio::test]
async fn buddy_unreachable_is_retried_then_given_up_and_the_owner_is_told() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    tick(&db, &n, at(8, 45)).await.unwrap();
    n.take();
    n.fail_chats.lock().unwrap().push(BUDDY_CHAT);
    for m in 0..5 {
        tick(&db, &n, at(9, m)).await.unwrap();
    }
    assert_eq!(n.tries(BUDDY_CHAT), 5);
    let s = n.take();
    assert!(
        to(&s, OWNER_CHAT)
            .iter()
            .any(|t| is(&copy::OWNER_ESCALATED_NO_BUDDY, t)),
        "owner told the buddy could not be reached: {s:?}"
    );
    for m in 5..15 {
        tick(&db, &n, at(9, m)).await.unwrap();
    }
    assert_eq!(n.tries(BUDDY_CHAT), 5, "no endless retries");
}

#[tokio::test]
async fn blocked_owner_who_was_already_pinged_still_escalates_to_the_buddy() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    db.set_blocked(OWNER).await.unwrap();
    // Nobody can warn a blocked owner, so the buddy is told on time without one.
    tick(&db, &n, at(9, 0)).await.unwrap();
    let s = n.take();
    assert_eq!(to(&s, BUDDY_CHAT).len(), 1, "{s:?}");
    assert!(
        to(&s, OWNER_CHAT).is_empty(),
        "the blocked owner is not messaged"
    );
}

#[tokio::test]
async fn escalation_longer_than_the_slot_gap_still_alerts_before_the_next_slot() {
    let (db, n) = world(true).await;
    sqlx::query("UPDATE schedules SET escalate_after_min = 600")
        .execute(&db.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO schedule_times (schedule_id, local_time) VALUES (1, '12:00')")
        .execute(&db.pool)
        .await
        .unwrap();
    // 07:00 and 12:00 local (06:00Z and 11:00Z): the 07:00 dose must escalate before 11:00Z.
    for (h, m) in [(6, 0), (7, 0), (8, 0), (9, 0), (10, 0), (10, 40), (10, 55)] {
        tick(&db, &n, at(h, m)).await.unwrap();
    }
    let s = n.take();
    assert_eq!(
        to(&s, BUDDY_CHAT).len(),
        1,
        "buddy told before the 12:00 slot: {s:?}"
    );
}

#[tokio::test]
async fn a_dose_created_late_after_downtime_pings_first_and_does_not_escalate_at_once() {
    let (db, n) = world(true).await;
    // Bot was down from 05:00 to 10:00Z; the 06:00Z slot is created now.
    tick(&db, &n, at(10, 0)).await.unwrap();
    let s = n.take();
    assert_eq!(s.len(), 1, "{s:?}");
    assert_eq!(s[0].0, OWNER_CHAT);
    assert!(to(&s, BUDDY_CHAT).is_empty());
    tick(&db, &n, at(10, 1)).await.unwrap();
    assert!(to(&n.take(), BUDDY_CHAT).is_empty());
}

#[tokio::test]
async fn late_take_tells_the_buddy_who_was_alerted_even_if_the_buddy_was_changed_since() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    tick(&db, &n, at(8, 45)).await.unwrap();
    tick(&db, &n, at(9, 0)).await.unwrap();
    n.take();
    db.upsert_user(3, 300, Some("other"), "Cy").await.unwrap();
    sqlx::query("UPDATE schedules SET buddy_id = 3")
        .execute(&db.pool)
        .await
        .unwrap();
    let id = count(&db, "SELECT id FROM doses").await;
    let got = confirm_taken(&db, &n, id, at(9, 30)).await.unwrap();
    assert_eq!(got, Confirmed::Done { buddy_told: true });
    let s = n.take();
    assert_eq!(
        to(&s, BUDDY_CHAT).len(),
        1,
        "the original buddy hears it: {s:?}"
    );
    assert!(to(&s, 300).is_empty());
}

#[tokio::test]
async fn a_revoked_buddy_is_not_alerted() {
    let (db, n) = world(true).await;
    sqlx::query(
        "INSERT INTO buddy_links (owner_id, buddy_id, status, created_at) VALUES (1, 2, 'accepted', '2026-01-01T00:00:00Z')",
    )
    .execute(&db.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE buddy_links SET status = 'revoked'")
        .execute(&db.pool)
        .await
        .unwrap();
    tick(&db, &n, at(6, 0)).await.unwrap();
    tick(&db, &n, at(9, 0)).await.unwrap();
    assert_eq!(n.tries(BUDDY_CHAT), 0);
}

#[tokio::test]
async fn skipping_after_the_buddy_was_alerted_tells_them() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    tick(&db, &n, at(8, 45)).await.unwrap();
    tick(&db, &n, at(9, 0)).await.unwrap();
    n.take();
    let id = count(&db, "SELECT id FROM doses").await;
    assert_eq!(
        confirm_skipped(&db, &n, id).await.unwrap(),
        Confirmed::Done { buddy_told: true }
    );
    let s = n.take();
    assert!(
        to(&s, BUDDY_CHAT)
            .iter()
            .any(|t| is(&copy::BUDDY_SKIPPED, t)),
        "{s:?}"
    );
    assert_eq!(
        confirm_skipped(&db, &n, id).await.unwrap(),
        Confirmed::NotOpen
    );
}

#[tokio::test]
async fn failed_ping_keeps_the_snooze() {
    let (db, n) = world(true).await;
    tick(&db, &n, at(6, 0)).await.unwrap();
    n.take();
    let id = count(&db, "SELECT id FROM doses").await;
    assert!(db.snooze(id, at(6, 40)).await.unwrap());
    n.fail_chats.lock().unwrap().push(OWNER_CHAT);
    // Snooze elapsed: the ping is attempted and fails, which must restore the snooze, not drop it.
    tick(&db, &n, at(6, 40)).await.unwrap();
    n.fail_chats.lock().unwrap().clear();
    tick(&db, &n, at(6, 41)).await.unwrap();
    assert_eq!(n.take().len(), 1, "retried on the next tick");
}

#[tokio::test]
async fn pause_stops_pings_and_a_resume_does_not_backfill() {
    let (db, n) = world(true).await;
    sqlx::query("UPDATE users SET paused_until = ?")
        .bind(at(8, 0))
        .execute(&db.pool)
        .await
        .unwrap();
    tick(&db, &n, at(6, 30)).await.unwrap();
    assert!(n.take().is_empty());
    tick(&db, &n, at(8, 1)).await.unwrap();
    assert!(n.take().is_empty(), "the 06:00Z slot fell inside the pause");
    assert_eq!(count(&db, "SELECT count(*) FROM doses").await, 0);
}

#[tokio::test]
async fn unreachable_owner_with_a_never_sent_ping_does_not_alert_anyone() {
    let (db, n) = world(true).await;
    n.fail_chats.lock().unwrap().push(OWNER_CHAT);
    for m in 0..10 {
        tick(&db, &n, at(9, m)).await.unwrap();
    }
    assert_eq!(
        n.tries(BUDDY_CHAT),
        0,
        "never escalate someone who was never reminded"
    );
}
