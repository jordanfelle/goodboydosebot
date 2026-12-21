//! Message copy. Rotating pools; templates use {placeholders} and Telegram HTML.
//! Callers must pass user-supplied values through `esc` first.

use std::sync::atomic::{AtomicUsize, Ordering};

pub struct Pool {
    lines: &'static [&'static str],
    last: AtomicUsize,
}

impl Pool {
    pub const fn new(lines: &'static [&'static str]) -> Self {
        Pool {
            lines,
            last: AtomicUsize::new(usize::MAX),
        }
    }

    /// A random line, never the same one twice in a row (when the pool has more than one).
    pub fn pick(&self) -> &'static str {
        let n = self.lines.len();
        let mut i = rand::random_range(0..n);
        if n > 1 && i == self.last.load(Ordering::Relaxed) {
            i = (i + 1) % n;
        }
        self.last.store(i, Ordering::Relaxed);
        self.lines[i]
    }

    pub fn all(&self) -> &'static [&'static str] {
        self.lines
    }
}

pub const PLACEHOLDERS: &[&str] = &[
    "med_name",
    "pet",
    "pet_caps",
    "streak",
    "next_time",
    "buddy",
    "owner",
    "time",
    "n",
];

pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (k, v) in vars {
        out = out.replace(&format!("{{{k}}}"), v);
    }
    out
}

pub static FIRST_PING: Pool = Pool::new(&[
    "🦴 <i>Arf!</i> Time for your daily treat! Don't make me do the sad puppy eyes. (<b>{med_name}</b>)",
    "🐾 <i>Bork bork!</i> Your <b>{med_name}</b> is due right now. Sit, stay, take it!",
    "🐶 <i>Tail wag intensifies</i> — it's treat o'clock! Grab your <b>{med_name}</b> with some water.",
    "🔔 <i>Ding!</i> The biscuit bell just rang. Time for <b>{med_name}</b>!",
]);

pub static REPING: Pool = Pool::new(&[
    "👀 <i>Still waiting by the treat jar...</i> Have you taken your <b>{med_name}</b> yet?",
    "🐕 <i>Head tilt.</i> Did someone say treat? Go grab your <b>{med_name}</b> so I can stop howling!",
    "💧 <i>Friendly paw tap:</i> don't forget your <b>{med_name}</b> (and grab a sip of water while you're at it).",
]);

pub static TAKEN: Pool = Pool::new(&[
    "🎉 <i>WHO'S A {pet_caps}?!</i> <b>{med_name}</b> logged. Head pats deployed.",
    "✨ <i>Cronch!</i> <b>{med_name}</b> recorded. Streak is now <b>{streak} days</b> strong!",
    "🐾 <i>Happy zoomies!</i> You're all set until <b>{next_time}</b>.",
]);

pub static SKIPPED: Pool = Pool::new(&[
    "⏭️ Okay, skipping <b>{med_name}</b> this time. No fetch, no fuss. I won't tell {buddy}.",
    "🐾 Noted: <b>{med_name}</b> skipped. Back to normal at the next one.",
]);

pub static WARNING: Pool = Pool::new(&[
    "🐕 <i>Ears up!</i> If you don't grab your <b>{med_name}</b> in {n} min, I'm fetching {buddy}.",
    "⚠️ Heads up, {pet}: <b>{med_name}</b> is still open. In {n} min I'll let {buddy} know.",
]);

pub static OWNER_ESCALATED: Pool = Pool::new(&[
    "🚨 I told {buddy} that <b>{med_name}</b> is still open. Tap <b>Taken</b> as soon as you've had it and I'll let them know.",
]);

pub static OWNER_ESCALATED_NO_BUDDY: Pool = Pool::new(&[
    "🚨 <b>{med_name}</b> is {n} min overdue and you have no buddy set up, so it's just me howling. Please take it! (/buddies to add one)",
]);

pub static BUDDY_ALERT: Pool = Pool::new(&[
    "🐾 {owner} hasn't confirmed <b>{med_name}</b> (due {time}). Maybe give them a nudge?",
]);

pub static BUDDY_ALERT_LATE: Pool = Pool::new(&[
    "🐾 {owner} hadn't confirmed <b>{med_name}</b> (due {time}) and I only got to tell you late because I was offline. They may well have taken it since. Maybe check in?",
]);

pub static BUDDY_ALL_GOOD: Pool =
    Pool::new(&["✅ Update: {owner} has now taken <b>{med_name}</b>. All good!"]);

pub static BUDDY_SKIPPED: Pool = Pool::new(&[
    "ℹ️ Update: <b>{owner}</b> chose to skip <b>{med_name}</b> this time, so there's nothing more to do.",
    "ℹ️ <b>{owner}</b> skipped <b>{med_name}</b> on purpose. No need to check in.",
]);

pub static MISSED_OWNER: Pool = Pool::new(&[
    "🐾 <b>{med_name}</b> from {time} wasn't confirmed, so I've closed it as missed. Fresh start now.",
]);

pub static ALL_POOLS: &[&Pool] = &[
    &FIRST_PING,
    &REPING,
    &TAKEN,
    &SKIPPED,
    &WARNING,
    &OWNER_ESCALATED,
    &OWNER_ESCALATED_NO_BUDDY,
    &BUDDY_ALERT,
    &BUDDY_ALERT_LATE,
    &BUDDY_ALL_GOOD,
    &BUDDY_SKIPPED,
    &MISSED_OWNER,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn templates_only_use_known_placeholders() {
        for pool in ALL_POOLS {
            for line in pool.all() {
                let mut rest = *line;
                while let Some(s) = rest.find('{') {
                    let e = rest[s..]
                        .find('}')
                        .unwrap_or_else(|| panic!("unclosed brace: {line}"));
                    let name = &rest[s + 1..s + e];
                    assert!(
                        PLACEHOLDERS.contains(&name),
                        "unknown placeholder {{{name}}} in {line}"
                    );
                    rest = &rest[s + e + 1..];
                }
            }
        }
    }

    #[test]
    fn html_tags_balanced() {
        for pool in ALL_POOLS {
            for line in pool.all() {
                for tag in ["b", "i"] {
                    assert_eq!(
                        line.matches(&format!("<{tag}>")).count(),
                        line.matches(&format!("</{tag}>")).count(),
                        "{line}"
                    );
                }
            }
        }
    }

    #[test]
    fn pick_does_not_repeat() {
        let p = Pool::new(&["a", "b"]);
        let mut last = p.pick();
        for _ in 0..50 {
            let n = p.pick();
            assert_ne!(n, last);
            last = n;
        }
    }

    #[test]
    fn escapes_html() {
        assert_eq!(esc("<a&b>"), "&lt;a&amp;b&gt;");
        assert_eq!(render("hi {x} {x}", &[("x", "1")]), "hi 1 1");
    }
}
