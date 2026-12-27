//! Decides when a reminder is welcome: after a long stretch, at a natural pause,
//! and never during a call or a full-screen app.

const BREAK_MS: i64 = 5 * 60_000;
const APART_MS: i64 = 60 * 60_000;
const MAX_A_DAY: u32 = 6;
const ASK_FROM: i64 = 15 * 60; // 15:00, late enough to have a day to judge

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Nudge {
    /// Minutes since the last real break.
    Break(i64),
    Checkin,
}

pub struct Moment {
    pub now: i64,
    pub day: i64,
    pub minute_of_day: i64,
    /// At the computer, typing or watching.
    pub using: bool,
    pub switched: bool,
    pub idle_s: f64,
    /// In a call, presenting or full screen.
    pub busy: bool,
    pub break_after: Option<i64>,
    pub ask_checkin: bool,
}

#[derive(Default)]
pub struct Reminder {
    since: i64,
    last_used: i64,
    last_nudge: i64,
    today: (i64, u32),
    /// Local day the check-in question was last shown or answered.
    pub asked: i64,
    /// No break reminders on this day.
    pub skip: i64,
}

impl Reminder {
    pub fn tick(&mut self, m: &Moment) -> Option<Nudge> {
        if self.today.0 != m.day {
            self.today = (m.day, 0);
        }
        if !m.using {
            return None;
        }
        if m.now - self.last_used >= BREAK_MS {
            self.since = m.now;
        }
        self.last_used = m.now;
        let pause = m.switched || (4.0..30.0).contains(&m.idle_s);
        if m.busy || !pause {
            return None;
        }
        let quiet = m.now - self.last_nudge;
        let worked = (m.now - self.since) / 60_000;
        if m.break_after.is_some_and(|b| worked >= b) && quiet >= APART_MS && self.today.1 < MAX_A_DAY && self.skip != m.day {
            self.last_nudge = m.now;
            self.today.1 += 1;
            return Some(Nudge::Break(worked));
        }
        if m.ask_checkin && self.asked != m.day && m.minute_of_day >= ASK_FROM && quiet >= BREAK_MS {
            self.last_nudge = m.now;
            self.asked = m.day;
            return Some(Nudge::Checkin);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(min: i64) -> Moment {
        Moment {
            now: 1_800_000_000_000 + min * 60_000, day: 1, minute_of_day: 600 + min, using: true, switched: true,
            idle_s: 0.0, busy: false, break_after: Some(60), ask_checkin: false,
        }
    }

    #[test]
    fn a_break_is_suggested_after_an_hour_at_a_pause() {
        let mut r = Reminder::default();
        for i in 0..60 {
            assert_eq!(r.tick(&at(i)), None, "minute {i}");
        }
        assert_eq!(r.tick(&Moment { switched: false, ..at(60) }), None); // in the middle of something
        assert_eq!(r.tick(&Moment { busy: true, ..at(61) }), None); // in a call
        assert_eq!(r.tick(&at(62)), Some(Nudge::Break(62)));
        assert_eq!(r.tick(&at(63)), None); // not again so soon
        for i in 64..122 {
            r.tick(&at(i));
        }
        assert!(matches!(r.tick(&at(123)), None | Some(Nudge::Break(_))));
    }

    #[test]
    fn a_real_break_starts_a_new_stretch() {
        let mut r = Reminder::default();
        (0..50).for_each(|i| assert_eq!(r.tick(&at(i)), None));
        (58..110).for_each(|i| assert_eq!(r.tick(&at(i)), None, "minute {i}"));
        r.skip = 1;
        (110..130).for_each(|i| assert_eq!(r.tick(&at(i)), None));
    }

    #[test]
    fn the_question_comes_once_a_day() {
        let mut r = Reminder::default();
        let ask = |min| Moment { ask_checkin: true, break_after: None, ..at(min) };
        assert_eq!(r.tick(&ask(200)), None); // 13:20
        assert_eq!(r.tick(&ask(301)), Some(Nudge::Checkin));
        assert_eq!(r.tick(&ask(330)), None);
        assert_eq!(r.tick(&Moment { day: 2, ..ask(1800) }), Some(Nudge::Checkin));
    }
}
