use chrono::{DateTime, TimeZone, Utc};
use goodboydosebot::db::Db;
use goodboydosebot::flow::{Ctx, Input, Out, Who, handle};
use goodboydosebot::scheduler::{Message, Notifier, SendError};

struct Null;
impl Notifier for Null {
    async fn send(&self, _: i64, _: Message) -> Result<i32, SendError> {
        Ok(1)
    }
    async fn strip_buttons(&self, _: i64, _: i32) {}
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 6, 0, 0).unwrap()
}

fn who(id: i64, name: &str) -> Who {
    Who {
        id,
        chat: id * 10,
        username: Some(name.to_lowercase()),
        first_name: name.into(),
    }
}

async fn say(db: &Db, w: &Who, i: Input) -> Vec<Out> {
    let cx = Ctx {
        db,
        n: &Null,
        bot: "GoodBoyDoseBot",
        now: now(),
    };
    handle(&cx, w, i).await.unwrap()
}
async fn cmd(db: &Db, w: &Who, c: &str, a: &str) -> Vec<Out> {
    say(
        db,
        w,
        Input::Command {
            name: c.into(),
            args: a.into(),
        },
    )
    .await
}
async fn txt(db: &Db, w: &Who, t: &str) -> Vec<Out> {
    say(db, w, Input::Text(t.into())).await
}
async fn tap(db: &Db, w: &Who, d: &str) -> Vec<Out> {
    say(db, w, Input::Button(d.into())).await
}
fn joined(v: &[Out]) -> String {
    v.iter()
        .map(|o| o.text.clone())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn onboard(db: &Db, w: &Who) {
    cmd(db, w, "start", "").await;
    tap(db, w, "w:tz:0").await;
    tap(db, w, "w:pet:0").await;
}

/// Runs /new for a single 07:00 schedule up to the buddy step.
async fn new_until_buddy(db: &Db, w: &Who) {
    cmd(db, w, "new", "").await;
    txt(db, w, "morning pills").await;
    tap(db, w, "w:n:1").await;
    txt(db, w, "07:00").await;
    tap(db, w, "w:e:180").await;
    tap(db, w, "w:w:15").await;
}

#[tokio::test]
async fn onboarding_sets_timezone_and_pet() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    let v = cmd(&db, &a, "start", "").await;
    assert!(joined(&v).contains("timezone"));
    let v = txt(&db, &a, "Mars/Olympus").await;
    assert!(joined(&v).contains("don't know"));
    tap(&db, &a, "w:tz:0").await;
    tap(&db, &a, "w:pet:c").await;
    txt(&db, &a, "best <b>pup").await;
    let u = db.user(1).await.unwrap().unwrap();
    assert_eq!(u.tz.unwrap().name(), "Europe/Amsterdam");
    assert_eq!(u.pet_name, "best <b>pup");
}

#[tokio::test]
async fn wizard_creates_schedule_and_survives_a_fresh_context() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "new", "").await;
    txt(&db, &a, "morning pills").await;
    tap(&db, &a, "w:n:2").await;
    txt(&db, &a, "07:00").await;
    // a duplicate time is rejected, a bad one too
    assert!(joined(&txt(&db, &a, "07:00").await).contains("already"));
    assert!(joined(&txt(&db, &a, "25:00").await).contains("HH:MM"));
    txt(&db, &a, "19:30").await;
    tap(&db, &a, "w:e:180").await;
    tap(&db, &a, "w:w:15").await;
    let v = tap(&db, &a, "w:bd:0").await;
    assert!(joined(&v).contains("No buddy"), "{}", joined(&v));
    let s = db.schedules_of(1).await.unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].times, vec!["07:00", "19:30"]);
    assert_eq!((s[0].escalate_after_min, s[0].warn_before_min), (180, 15));
    assert!(s[0].buddy_id.is_none());
}

#[tokio::test]
async fn escalation_must_fit_before_the_next_slot() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "new", "").await;
    txt(&db, &a, "pills").await;
    tap(&db, &a, "w:n:2").await;
    txt(&db, &a, "08:00").await;
    txt(&db, &a, "09:00").await;
    let v = txt(&db, &a, "3h").await;
    assert!(joined(&v).contains("before your next reminder"));
    assert!(db.schedules_of(1).await.unwrap().is_empty());
    assert!(!joined(&txt(&db, &a, "55").await).contains("before your next"));
}

#[tokio::test]
async fn a_command_cancels_the_wizard() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "new", "").await;
    cmd(&db, &a, "help", "").await;
    let v = txt(&db, &a, "morning pills").await;
    assert!(joined(&v).contains("only understand"));
}

#[tokio::test]
async fn buddy_by_handle_needs_acceptance() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await; // Bobby already uses the bot
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@Bobby").await;
    // the request goes to Bobby's chat with accept/decline buttons
    let req = v.iter().find(|o| o.chat == 20).expect("request to buddy");
    assert!(req.buttons[0][0].1.starts_with("b:a:"));
    // not a buddy yet: schedule has none
    assert!(db.schedules_of(1).await.unwrap()[0].buddy_id.is_none());
    // somebody else can't answer for Bobby
    let evil = who(3, "Eve");
    let r = tap(&db, &evil, &req.buttons[0][0].1).await;
    assert!(joined(&r).contains("no longer open"));
    assert!(db.schedules_of(1).await.unwrap()[0].buddy_id.is_none());
    // Bobby accepts: attached, owner told
    let r = tap(&db, &b, &req.buttons[0][0].1).await;
    assert!(
        r.iter()
            .any(|o| o.chat == 10 && o.text.contains("accepted"))
    );
    assert_eq!(db.schedules_of(1).await.unwrap()[0].buddy_id, Some(2));
    // pressing again does nothing
    assert!(joined(&tap(&db, &b, &req.buttons[0][0].1).await).contains("no longer open"));
}

#[tokio::test]
async fn declined_buddy_is_never_attached() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@bobby").await;
    let req = v.iter().find(|o| o.chat == 20).unwrap();
    let r = tap(&db, &b, &req.buttons[0][1].1).await;
    assert!(
        r.iter()
            .any(|o| o.chat == 10 && o.text.contains("declined"))
    );
    assert!(db.schedules_of(1).await.unwrap()[0].buddy_id.is_none());
}

#[tokio::test]
async fn unknown_handle_gets_a_single_use_invite_link() {
    let db = Db::memory().await.unwrap();
    let (a, b, c) = (who(1, "Alice"), who(2, "Bobby"), who(3, "Cara"));
    onboard(&db, &a).await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@newbie1").await;
    let text = joined(&v);
    let code = text
        .split("start=inv_")
        .nth(1)
        .expect("link")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .next()
        .unwrap()
        .to_string();
    assert_eq!(code.len(), 32);
    // opening the link shows the accept prompt and tells the owner
    let r = cmd(&db, &b, "start", &format!("inv_{code}")).await;
    let req = r.iter().find(|o| o.chat == 20).expect("prompt");
    assert!(r.iter().any(|o| o.chat == 10), "{r:?}");
    // the code is spent: a second person can't use it
    assert!(joined(&cmd(&db, &c, "start", &format!("inv_{code}")).await).contains("invalid"));
    tap(&db, &b, &req.buttons[0][0].1).await;
    assert_eq!(db.schedules_of(1).await.unwrap()[0].buddy_id, Some(2));
}

#[tokio::test]
async fn invalid_and_own_invites_are_rejected() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    assert!(joined(&cmd(&db, &a, "start", "inv_nope").await).contains("invalid"));
    assert!(
        joined(&cmd(&db, &a, "start", "inv_'; DROP TABLE users;--").await).contains("isn't valid")
    );
    let v = cmd(&db, &a, "buddies", "link").await;
    let code = joined(&v).split("inv_").nth(1).unwrap().trim().to_string();
    assert!(joined(&cmd(&db, &a, "start", &format!("inv_{code}")).await).contains("invalid"));
}

#[tokio::test]
async fn expired_invite_is_rejected() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    let (_, code) = db
        .create_invite(1, None, now() - chrono::Duration::days(8))
        .await
        .unwrap();
    assert!(joined(&cmd(&db, &b, "start", &format!("inv_{code}")).await).contains("expired"));
}

#[tokio::test]
async fn either_side_can_end_a_buddy_link_and_the_schedule_loses_the_buddy() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@bobby").await;
    let req = v.iter().find(|o| o.chat == 20).unwrap();
    tap(&db, &b, &req.buttons[0][0].1).await;
    let v = cmd(&db, &b, "buddies", "").await;
    let remove = v
        .iter()
        .flat_map(|o| o.buttons.iter().flatten())
        .find(|(l, _)| l.contains("Stop being"))
        .unwrap()
        .1
        .clone();
    let r = tap(&db, &b, &remove).await;
    assert!(r.iter().any(|o| o.chat == 10 && o.text.contains("ended")));
    assert!(db.schedules_of(1).await.unwrap()[0].buddy_id.is_none());
    // a stranger can't end it
    assert!(joined(&tap(&db, &who(3, "Eve"), &remove).await).contains("already gone"));
}

#[tokio::test]
async fn cannot_attach_someone_who_is_not_an_accepted_buddy() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    new_until_buddy(&db, &a).await;
    // a forged "existing buddy" button for a user who never accepted
    tap(&db, &a, "w:bd:2").await;
    assert!(db.schedules_of(1).await.unwrap().is_empty());
    let s = db.schedules_of(1).await.unwrap();
    assert!(s.is_empty());
    // and the schedule-level button
    tap(&db, &a, "w:bd:0").await;
    let id = db.schedules_of(1).await.unwrap()[0].id;
    assert!(joined(&tap(&db, &a, &format!("m:bs:{id}:2")).await).contains("couldn't"));
}

#[tokio::test]
async fn only_the_owner_can_touch_a_schedule() {
    let db = Db::memory().await.unwrap();
    let (a, e) = (who(1, "Alice"), who(3, "Eve"));
    onboard(&db, &a).await;
    new_until_buddy(&db, &a).await;
    tap(&db, &a, "w:bd:0").await;
    let id = db.schedules_of(1).await.unwrap()[0].id;
    cmd(&db, &e, "help", "").await;
    assert!(joined(&tap(&db, &e, &format!("m:dy:{id}")).await).contains("gone"));
    assert!(joined(&tap(&db, &e, &format!("m:p:{id}")).await).contains("gone"));
    assert_eq!(db.schedules_of(1).await.unwrap().len(), 1);
    tap(&db, &a, &format!("m:dy:{id}")).await;
    assert!(db.schedules_of(1).await.unwrap().is_empty());
}

#[tokio::test]
async fn resume_and_timezone_change_do_not_backfill() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    new_until_buddy(&db, &a).await;
    tap(&db, &a, "w:bd:0").await;
    let id = db.schedules_of(1).await.unwrap()[0].id;
    let later = now() + chrono::Duration::hours(5);
    db.set_tz(1, chrono_tz::Europe::London, later)
        .await
        .unwrap();
    let af: DateTime<Utc> = sqlx_active_from(&db, id).await;
    assert_eq!(af, later);
    // pausing then resuming a schedule restarts it from now
    db.toggle_schedule_pause(1, id, now()).await.unwrap();
    db.toggle_schedule_pause(1, id, later + chrono::Duration::hours(1))
        .await
        .unwrap();
    assert_eq!(
        sqlx_active_from(&db, id).await,
        later + chrono::Duration::hours(1)
    );
}

async fn sqlx_active_from(db: &Db, id: i64) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT active_from FROM schedules WHERE id = ?")
        .bind(id)
        .fetch_one(&db.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn deleteme_removes_everything_including_links() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@bobby").await;
    let req = v.iter().find(|o| o.chat == 20).unwrap();
    tap(&db, &b, &req.buttons[0][0].1).await;
    let ask = cmd(&db, &a, "deleteme", "").await;
    assert_eq!(ask[0].buttons[0].len(), 2);
    let yes = ask[0].buttons[0][0].1.clone();
    // a stale confirmation (older than ten minutes) does nothing
    let stale = format!("m:delyes:{}", now().timestamp() - 700);
    assert!(joined(&tap(&db, &a, &stale).await).contains("expired"));
    assert!(db.user(1).await.unwrap().is_some());
    tap(&db, &a, &yes).await;
    assert!(db.user(1).await.unwrap().is_none());
    assert!(db.schedules_of(1).await.unwrap().is_empty());
    assert!(db.buddy_for(2).await.unwrap().is_empty());
    for q in [
        "SELECT COUNT(*) FROM doses",
        "SELECT COUNT(*) FROM buddy_links",
        "SELECT COUNT(*) FROM wizard",
        "SELECT COUNT(*) FROM schedule_times",
    ] {
        let n: i64 = sqlx::query_scalar(q).fetch_one(&db.pool).await.unwrap();
        assert_eq!(n, 0, "{q}");
    }
}

#[tokio::test]
async fn user_text_cannot_inject_html() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "new", "").await;
    txt(&db, &a, "<a href=x>pills</a>").await;
    tap(&db, &a, "w:n:1").await;
    txt(&db, &a, "07:00").await;
    tap(&db, &a, "w:e:60").await;
    tap(&db, &a, "w:w:5").await;
    let v = tap(&db, &a, "w:bd:0").await;
    assert!(!joined(&v).contains("<a href"));
    assert!(joined(&v).contains("&lt;a href"));
    let l = cmd(&db, &a, "schedule", "").await;
    assert!(!joined(&l).contains("<a href"));
}

#[tokio::test]
async fn pause_and_resume() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "pause", "3").await;
    assert_eq!(
        db.user(1).await.unwrap().unwrap().paused_until,
        Some(now() + chrono::Duration::days(3))
    );
    cmd(&db, &a, "resume", "").await;
    assert_eq!(db.user(1).await.unwrap().unwrap().paused_until, Some(now()));
}
#[tokio::test]
async fn a_declined_request_is_not_repeated_and_replies_do_not_reveal_registration() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    let known = cmd(&db, &a, "buddies", "@bobby").await;
    let unknown = cmd(&db, &a, "buddies", "@nobody1").await;
    // same wording for the owner, only the registered person gets a request
    let strip = |s: String, h: &str| s.split("https").next().unwrap().replace(h, "X");
    assert_eq!(
        strip(joined(&known[..1]), "@bobby"),
        strip(joined(&unknown[..1]), "@nobody1")
    );
    assert_eq!(known.len(), 2);
    assert_eq!(unknown.len(), 1);
    // Bobby declines; asking again reaches nobody
    let req = known.iter().find(|o| o.chat == 20).unwrap();
    tap(&db, &b, &req.buttons[0][1].1).await;
    let again = cmd(&db, &a, "buddies", "@bobby").await;
    assert_eq!(again.len(), 1);
}

#[tokio::test]
async fn at_most_ten_requests_wait_at_once() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    let mut reached = 0;
    for i in 0..14 {
        let v = who(100 + i, &format!("victim{i:02}"));
        cmd(&db, &v, "help", "").await;
        let r = cmd(&db, &a, "buddies", &format!("@victim{i:02}")).await;
        if r.iter().any(|o| o.chat == (100 + i) * 10) {
            reached += 1;
        }
    }
    assert_eq!(reached, 10);
}

#[tokio::test]
async fn an_old_request_cannot_be_accepted_or_replace_the_current_buddy() {
    let db = Db::memory().await.unwrap();
    let (a, b, c) = (who(1, "Alice"), who(2, "Bobby"), who(3, "Carla"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    cmd(&db, &c, "help", "").await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@bobby").await;
    let req = v.iter().find(|o| o.chat == 20).unwrap().buttons[0][0]
        .1
        .clone();
    // Cara becomes the buddy for the same schedule first
    let id = {
        tap(&db, &a, "w:bd:0").await; // finish nothing; wizard already consumed
        db.schedules_of(1).await.unwrap()[0].id
    };
    let v = cmd(&db, &a, "buddies", "@carla").await;
    let creq = v.iter().find(|o| o.chat == 30).unwrap().buttons[0][0]
        .1
        .clone();
    tap(&db, &c, &creq).await;
    assert!(db.set_schedule_buddy(1, id, Some(3)).await.unwrap());
    // Bobby's older request is accepted: Cara stays
    tap(&db, &b, &req).await;
    assert_eq!(db.schedules_of(1).await.unwrap()[0].buddy_id, Some(3));
}

#[tokio::test]
async fn expired_request_is_not_acceptable() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    let l = match db
        .request_buddy(1, 2, None, now() - chrono::Duration::days(8))
        .await
        .unwrap()
    {
        goodboydosebot::store::LinkResult::Created(l, _) => l,
        other => panic!("{other:?}"),
    };
    assert!(joined(&tap(&db, &b, &format!("b:a:{}", l.id)).await).contains("no longer open"));
    assert!(db.buddy_for(2).await.unwrap().is_empty());
}

#[tokio::test]
async fn owners_are_told_when_their_buddy_deletes_their_account() {
    let db = Db::memory().await.unwrap();
    let (a, b) = (who(1, "Alice"), who(2, "Bobby"));
    onboard(&db, &a).await;
    cmd(&db, &b, "help", "").await;
    new_until_buddy(&db, &a).await;
    let v = txt(&db, &a, "@bobby").await;
    let req = v.iter().find(|o| o.chat == 20).unwrap();
    tap(&db, &b, &req.buttons[0][0].1).await;
    let ask = cmd(&db, &b, "deleteme", "").await;
    let r = tap(&db, &b, &ask[0].buttons[0][0].1).await;
    assert!(
        r.iter()
            .any(|o| o.chat == 10 && o.text.contains("no longer your buddy"))
    );
    assert!(db.schedules_of(1).await.unwrap()[0].buddy_id.is_none());
}

#[tokio::test]
async fn escalation_prompt_never_has_an_empty_keyboard() {
    let db = Db::memory().await.unwrap();
    let a = who(1, "Alice");
    onboard(&db, &a).await;
    cmd(&db, &a, "new", "").await;
    txt(&db, &a, "pills").await;
    tap(&db, &a, "w:n:2").await;
    txt(&db, &a, "08:00").await;
    let v = txt(&db, &a, "08:10").await;
    assert!(v.iter().all(|o| o.buttons.iter().all(|r| !r.is_empty())));
}
