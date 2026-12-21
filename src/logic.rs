//! Pure scheduling decisions. No I/O, no clock: everything takes `now` so it can be tested with a fake clock.

use chrono::{DateTime, Duration, NaiveDate, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pending,
    Taken,
    /// Escalation started. The owner can still confirm late.
    Escalated,
    Skipped,
    Missed,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Taken => "taken",
            Status::Escalated => "escalated",
            Status::Skipped => "skipped",
            Status::Missed => "missed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => Status::Pending,
            "taken" => Status::Taken,
            "escalated" => Status::Escalated,
            "skipped" => Status::Skipped,
            "missed" => Status::Missed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Dose {
    pub due_at: DateTime<Utc>,
    /// When the bot created the slot. Much later than `due_at` means the bot was down at the planned time.
    pub created_at: DateTime<Utc>,
    pub status: Status,
    pub warned_at: Option<DateTime<Utc>>,
    pub last_ping_at: Option<DateTime<Utc>>,
    pub snooze_until: Option<DateTime<Utc>>,
    /// The alert to the buddy was delivered.
    pub buddy_notified: bool,
    pub notify_attempts: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub escalate_after: Duration,
    pub warn_before: Duration,
    pub repeat_every: Duration,
    pub has_buddy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Ping {
        first: bool,
    },
    Warn,
    /// Start escalation. `late` is set when we only got here well after the planned time (bot was down).
    Escalate {
        late: bool,
    },
    /// Escalation started earlier but the buddy has not been reached yet: try again.
    NotifyBuddy {
        late: bool,
    },
    /// Close the dose as missed: too old, or the next slot of the same schedule is due.
    Miss,
}

/// A dose older than this is never pinged or escalated, only closed as missed.
pub const STALE_AFTER: Duration = Duration::hours(24);
/// Escalating later than this after the planned time is reported to the buddy as late.
pub const LATE_GRACE: Duration = Duration::minutes(10);
/// After this many failed attempts to reach the buddy we stop and tell the owner instead.
pub const MAX_NOTIFY_ATTEMPTS: u32 = 5;
/// Escalation never happens later than this before the next slot of the same schedule.
const BEFORE_NEXT_SLOT: Duration = Duration::minutes(5);

/// When escalation starts. The clock starts at the planned time, or, if the bot only created the dose late
/// (it was down), at that moment, so the owner always gets the full delay after their first reminder.
/// Capped so it fires before the next slot closes the dose.
pub fn escalate_at(
    dose: &Dose,
    policy: &Policy,
    next_slot: Option<DateTime<Utc>>,
) -> DateTime<Utc> {
    let anchor = if dose.created_at - dose.due_at > LATE_GRACE {
        dose.created_at
    } else {
        dose.due_at
    };
    let mut at = anchor + policy.escalate_after;
    if let Some(n) = next_slot {
        at = at.min(n - BEFORE_NEXT_SLOT);
    }
    at.max(anchor + Duration::minutes(1))
}

pub fn next_action(
    dose: &Dose,
    policy: &Policy,
    next_slot: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Action {
    if now < dose.due_at {
        return Action::None;
    }
    let superseded = now - dose.due_at >= STALE_AFTER || next_slot.is_some_and(|n| now >= n);
    let esc_at = escalate_at(dose, policy, next_slot);
    let late = now - esc_at > LATE_GRACE;

    match dose.status {
        Status::Taken | Status::Skipped | Status::Missed => return Action::None,
        Status::Escalated => {
            if superseded {
                return Action::Miss;
            }
            if dose.buddy_notified {
                return Action::None;
            }
            if policy.has_buddy && dose.notify_attempts < MAX_NOTIFY_ATTEMPTS {
                return Action::NotifyBuddy { late };
            }
            // No buddy, or we could not reach them: keep nagging the owner on the normal cadence.
            return ping_cadence(dose, policy, now);
        }
        Status::Pending => {}
    }
    if superseded {
        return Action::Miss;
    }
    // Never warn or escalate over someone who was never even reminded.
    if dose.last_ping_at.is_none() {
        return Action::Ping { first: true };
    }
    let warn_lead = policy.warn_before.min(policy.escalate_after);
    // A buddy is never told before the owner has had the promised warning time: if the warning was
    // missed (failed send, buddy attached late) it goes out first and escalation waits warn_lead.
    let warned_in_time = !policy.has_buddy
        || warn_lead.is_zero()
        || dose.warned_at.is_some_and(|w| now >= w + warn_lead);
    if now >= esc_at && warned_in_time {
        return Action::Escalate { late };
    }
    if policy.has_buddy && dose.warned_at.is_none() && now >= esc_at - warn_lead {
        return Action::Warn;
    }
    ping_cadence(dose, policy, now)
}

fn ping_cadence(dose: &Dose, policy: &Policy, now: DateTime<Utc>) -> Action {
    match dose.last_ping_at {
        None => Action::Ping { first: true },
        Some(last) => {
            // A snooze set after the last ping replaces the normal cadence.
            let next_ping = match dose.snooze_until {
                Some(s) if s > last => s,
                _ => last + policy.repeat_every,
            };
            if now >= next_ping {
                Action::Ping { first: false }
            } else {
                Action::None
            }
        }
    }
}

/// Consecutive local days (ending today) where every closed dose was taken.
/// Days without doses (paused, no schedule) neither count nor break the streak; a day still waiting on
/// a dose (today only) is neutral until it resolves.
pub fn streak_days(doses: &[(NaiveDate, Status)], today: NaiveDate) -> u32 {
    use std::collections::BTreeMap;
    let mut days: BTreeMap<NaiveDate, (bool, bool, bool)> = BTreeMap::new(); // (taken, bad, open)
    for (d, s) in doses {
        let e = days.entry(*d).or_default();
        match s {
            Status::Taken => e.0 = true,
            Status::Skipped | Status::Missed => e.1 = true,
            Status::Pending | Status::Escalated => e.2 = true,
        }
    }
    let mut streak = 0;
    for (d, (taken, bad, open)) in days.iter().rev() {
        if *d > today {
            continue;
        }
        if *bad {
            break;
        }
        if *open {
            continue;
        }
        if *taken {
            streak += 1;
        }
    }
    streak
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn t(h: u32, m: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 1, h, m, 0).unwrap()
    }

    fn policy() -> Policy {
        Policy {
            escalate_after: Duration::hours(3),
            warn_before: Duration::minutes(15),
            repeat_every: Duration::minutes(30),
            has_buddy: true,
        }
    }

    fn dose() -> Dose {
        Dose {
            due_at: t(7, 0),
            created_at: t(7, 0),
            status: Status::Pending,
            warned_at: None,
            last_ping_at: None,
            snooze_until: None,
            buddy_notified: false,
            notify_attempts: 0,
        }
    }

    fn day(d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 3, d).unwrap()
    }

    #[test]
    fn nothing_before_due() {
        assert_eq!(
            next_action(&dose(), &policy(), None, t(6, 59)),
            Action::None
        );
    }

    #[test]
    fn first_ping_at_due() {
        assert_eq!(
            next_action(&dose(), &policy(), None, t(7, 0)),
            Action::Ping { first: true }
        );
    }

    #[test]
    fn repings_every_30_min() {
        let mut d = dose();
        d.last_ping_at = Some(t(7, 0));
        assert_eq!(next_action(&d, &policy(), None, t(7, 29)), Action::None);
        assert_eq!(
            next_action(&d, &policy(), None, t(7, 30)),
            Action::Ping { first: false }
        );
    }

    #[test]
    fn snooze_replaces_cadence_then_normal_again() {
        let mut d = dose();
        d.last_ping_at = Some(t(7, 0));
        d.snooze_until = Some(t(7, 15));
        assert_eq!(next_action(&d, &policy(), None, t(7, 14)), Action::None);
        assert_eq!(
            next_action(&d, &policy(), None, t(7, 15)),
            Action::Ping { first: false }
        );
        d.last_ping_at = Some(t(7, 15));
        assert_eq!(next_action(&d, &policy(), None, t(7, 44)), Action::None);
        assert_eq!(
            next_action(&d, &policy(), None, t(7, 45)),
            Action::Ping { first: false }
        );
    }

    #[test]
    fn snooze_never_delays_warning_or_escalation() {
        let mut d = dose();
        d.last_ping_at = Some(t(9, 40));
        d.snooze_until = Some(t(11, 0));
        assert_eq!(next_action(&d, &policy(), None, t(9, 45)), Action::Warn);
        d.warned_at = Some(t(9, 45));
        assert_eq!(
            next_action(&d, &policy(), None, t(10, 0)),
            Action::Escalate { late: false }
        );
    }

    #[test]
    fn warns_once_then_escalates() {
        let mut d = dose();
        d.last_ping_at = Some(t(9, 30));
        assert_eq!(next_action(&d, &policy(), None, t(9, 44)), Action::None);
        assert_eq!(next_action(&d, &policy(), None, t(9, 45)), Action::Warn);
        d.warned_at = Some(t(9, 45));
        assert_ne!(next_action(&d, &policy(), None, t(9, 46)), Action::Warn);
        assert_eq!(
            next_action(&d, &policy(), None, t(10, 0)),
            Action::Escalate { late: false }
        );
    }

    #[test]
    fn no_warning_without_buddy() {
        let mut p = policy();
        p.has_buddy = false;
        let mut d = dose();
        d.last_ping_at = Some(t(9, 40));
        assert_eq!(next_action(&d, &p, None, t(9, 50)), Action::None);
    }

    #[test]
    fn warn_lead_longer_than_delay_warns_at_due() {
        let mut p = policy();
        p.escalate_after = Duration::minutes(10);
        p.warn_before = Duration::minutes(30);
        let mut d = dose();
        d.last_ping_at = Some(t(7, 0));
        assert_eq!(next_action(&d, &p, None, t(7, 0)), Action::Warn);
        // ...but never before the first reminder went out.
        assert_eq!(
            next_action(&dose(), &p, None, t(7, 0)),
            Action::Ping { first: true }
        );
    }

    #[test]
    fn downtime_catch_up_escalates_once_marked_late() {
        let mut d = dose();
        d.last_ping_at = Some(t(7, 0)); // it was created and pinged on time, then the bot went down
        // Even late, the owner gets the warning first, then the buddy is told after the warning period.
        assert_eq!(next_action(&d, &policy(), None, t(11, 0)), Action::Warn);
        d.warned_at = Some(t(11, 0));
        d.last_ping_at = Some(t(11, 0));
        assert_eq!(
            next_action(&d, &policy(), None, t(11, 15)),
            Action::Escalate { late: true }
        );
    }

    #[test]
    fn dose_created_late_gets_the_full_delay_after_its_first_ping() {
        // Bot was down 07:00-11:00; the slot is created at 11:00 and must not escalate immediately.
        let mut d = dose();
        d.created_at = t(11, 0);
        assert_eq!(
            next_action(&d, &policy(), None, t(11, 0)),
            Action::Ping { first: true }
        );
        d.last_ping_at = Some(t(11, 0));
        assert_eq!(next_action(&d, &policy(), None, t(11, 29)), Action::None);
        d.last_ping_at = Some(t(13, 30)); // re-pings carried on meanwhile
        assert_eq!(next_action(&d, &policy(), None, t(13, 45)), Action::Warn);
        d.warned_at = Some(t(13, 45));
        assert_eq!(
            next_action(&d, &policy(), None, t(14, 0)),
            Action::Escalate { late: false }
        );
    }

    #[test]
    fn a_buddy_is_never_told_before_the_warning_period_has_passed() {
        let mut d = dose();
        d.last_ping_at = Some(t(10, 0));
        // Escalation time passed (10:00) without a warning (e.g. buddy attached late): warn first.
        assert_eq!(next_action(&d, &policy(), None, t(10, 5)), Action::Warn);
        // Warned at 10:05: still waiting at 10:19, escalates at 10:20.
        d.warned_at = Some(t(10, 5));
        d.last_ping_at = Some(t(10, 5));
        assert_eq!(next_action(&d, &policy(), None, t(10, 19)), Action::None);
        assert_eq!(
            next_action(&d, &policy(), None, t(10, 20)),
            Action::Escalate { late: true }
        );
        // No warning requested: escalates at once. No buddy: also at once.
        let mut p = policy();
        p.warn_before = Duration::zero();
        d.warned_at = None;
        assert_eq!(
            next_action(&d, &p, None, t(10, 5)),
            Action::Escalate { late: false }
        );
    }

    #[test]
    fn escalation_is_capped_before_the_next_slot() {
        // Slots at 07:00 and 12:00, escalation 5h: must fire at 11:55, not be swallowed by the 12:00 slot.
        let mut p = policy();
        p.escalate_after = Duration::hours(5);
        let mut d = dose();
        d.last_ping_at = Some(t(11, 30));
        d.warned_at = Some(t(11, 40));
        let next = Some(t(12, 0));
        assert_eq!(next_action(&d, &p, next, t(11, 54)), Action::None);
        assert_eq!(
            next_action(&d, &p, next, t(11, 55)),
            Action::Escalate { late: false }
        );
        // And once the next slot is due an unescalated dose is closed.
        assert_eq!(next_action(&d, &p, next, t(12, 0)), Action::Miss);
    }

    #[test]
    fn escalated_but_buddy_not_reached_is_retried_then_owner_is_nagged() {
        let mut d = dose();
        d.status = Status::Escalated;
        d.last_ping_at = Some(t(9, 30));
        d.notify_attempts = 1;
        assert_eq!(
            next_action(&d, &policy(), None, t(10, 0)),
            Action::NotifyBuddy { late: false }
        );
        d.notify_attempts = MAX_NOTIFY_ATTEMPTS;
        assert_eq!(
            next_action(&d, &policy(), None, t(10, 0)),
            Action::Ping { first: false }
        );
    }

    #[test]
    fn escalated_without_buddy_keeps_nagging_owner() {
        let mut p = policy();
        p.has_buddy = false;
        let mut d = dose();
        d.status = Status::Escalated;
        d.last_ping_at = Some(t(10, 0));
        assert_eq!(next_action(&d, &p, None, t(10, 29)), Action::None);
        assert_eq!(
            next_action(&d, &p, None, t(10, 30)),
            Action::Ping { first: false }
        );
    }

    #[test]
    fn escalated_and_buddy_notified_is_quiet_until_superseded() {
        let mut d = dose();
        d.status = Status::Escalated;
        d.buddy_notified = true;
        assert_eq!(next_action(&d, &policy(), None, t(12, 0)), Action::None);
        assert_eq!(
            next_action(&d, &policy(), Some(t(19, 0)), t(19, 0)),
            Action::Miss
        );
    }

    #[test]
    fn next_slot_closes_pending_as_missed() {
        let mut d = dose();
        d.last_ping_at = Some(t(7, 0));
        assert_eq!(
            next_action(&d, &policy(), Some(t(8, 0)), t(8, 0)),
            Action::Miss
        );
    }

    #[test]
    fn stale_dose_is_missed_not_escalated() {
        let now = t(7, 0) + Duration::hours(25);
        assert_eq!(next_action(&dose(), &policy(), None, now), Action::Miss);
    }

    #[test]
    fn finished_doses_are_inert() {
        for s in [Status::Taken, Status::Skipped, Status::Missed] {
            let mut d = dose();
            d.status = s;
            assert_eq!(next_action(&d, &policy(), None, t(12, 0)), Action::None);
        }
    }

    #[test]
    fn streak_counts_consecutive_taken_days() {
        let doses = [
            (day(8), Status::Taken),
            (day(9), Status::Taken),
            (day(10), Status::Taken),
        ];
        assert_eq!(streak_days(&doses, day(10)), 3);
    }

    #[test]
    fn streak_breaks_on_skip_or_miss() {
        let doses = [
            (day(7), Status::Taken),
            (day(8), Status::Missed),
            (day(9), Status::Taken),
            (day(10), Status::Taken),
        ];
        assert_eq!(streak_days(&doses, day(10)), 2);
        let doses = [(day(9), Status::Skipped), (day(10), Status::Taken)];
        assert_eq!(streak_days(&doses, day(10)), 1);
    }

    #[test]
    fn partially_taken_day_with_a_miss_breaks() {
        let doses = [
            (day(9), Status::Taken),
            (day(9), Status::Missed),
            (day(10), Status::Taken),
        ];
        assert_eq!(streak_days(&doses, day(10)), 1);
    }

    #[test]
    fn open_dose_today_is_neutral_and_gaps_dont_break() {
        let doses = [
            (day(5), Status::Taken),
            (day(8), Status::Taken),
            (day(10), Status::Pending),
        ];
        assert_eq!(streak_days(&doses, day(10)), 2);
        assert_eq!(streak_days(&[], day(10)), 0);
    }
}
