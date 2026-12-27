//! Turns raw key and pointer events into rhythm totals.
//! Key codes are only used here, in memory, to pick a type. They are never stored.

use crate::tally::Tally;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Key {
    Typing,
    Correction,
    Modifier,
    Other,
}

/// Windows virtual-key code to type of key.
pub fn classify(vk: u16) -> Key {
    match vk {
        0x08 | 0x2E => Key::Correction,
        0x10..=0x12 | 0x5B | 0x5C | 0xA0..=0xA5 => Key::Modifier,
        0x0D | 0x20 | 0x30..=0x39 | 0x41..=0x5A | 0x60..=0x6F => Key::Typing,
        0xBA..=0xC0 | 0xDB..=0xDF | 0xE2 | 0xE5 => Key::Typing,
        _ => Key::Other,
    }
}

const MAX_GAP_MS: f64 = 1_500.0; // longer than this is a pause, not typing rhythm
const MAX_PAUSE_MS: f64 = 30_000.0; // longer than this is a new burst
const STALE_MS: f64 = 5_000.0; // a missed key-up (screen lock) must not block a key

pub struct Keyboard {
    down: [f64; 256], // time each key went down, or -1
    last: f64,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self { down: [-1.0; 256], last: f64::NEG_INFINITY }
    }
}

impl Keyboard {
    fn held(&self, codes: &[usize], t: f64) -> bool {
        codes.iter().any(|&c| self.down[c] >= 0.0 && t - self.down[c] < STALE_MS)
    }

    pub fn press(&mut self, vk: u16, t: f64, out: &mut Tally) {
        let i = (vk & 0xFF) as usize;
        let was = self.down[i];
        if was >= 0.0 && t - was < STALE_MS {
            return; // auto-repeat while held
        }
        let ctrl = self.held(&[0x11, 0xA2, 0xA3], t);
        let alt = self.held(&[0x12, 0xA4, 0xA5], t);
        let win = self.held(&[0x5B, 0x5C], t);
        self.down[i] = t;
        let kind = classify(vk);
        if !matches!(kind, Key::Typing | Key::Correction) {
            return;
        }
        // Ctrl and Alt together is AltGr, which types characters.
        if win || (ctrl != alt) {
            out.shortcuts += 1.0;
            return;
        }
        out.keys += 1.0;
        if kind == Key::Correction {
            out.corrections += 1.0;
        }
        let gap = t - self.last;
        if gap <= MAX_GAP_MS {
            out.gap_ms += gap;
            out.gap_sq += gap * gap;
            out.gap_n += 1.0;
        } else if gap <= MAX_PAUSE_MS {
            out.pauses += 1.0;
        }
        self.last = t;
    }

    pub fn release(&mut self, vk: u16, t: f64, out: &mut Tally) {
        let i = (vk & 0xFF) as usize;
        let was = std::mem::replace(&mut self.down[i], -1.0);
        let hold = t - was;
        if was >= 0.0 && classify(vk) == Key::Typing && (10.0..600.0).contains(&hold) {
            out.hold_ms += hold;
            out.hold_n += 1.0;
        }
    }
}

const STILL_MS: f64 = 150.0;
const MIN_MOVE_PX: f64 = 40.0;

/// Splits pointer travel into movements and measures how direct each one was.
#[derive(Default)]
pub struct Pointer {
    at: Option<(f64, f64)>,
    start: (f64, f64),
    start_t: f64,
    moved_t: f64,
    path: f64,
    dir: (f64, f64),
    steps: f64,
    turns: f64,
}

impl Pointer {
    pub fn sample(&mut self, x: f64, y: f64, t: f64, out: &mut Tally) {
        let Some((px, py)) = self.at else {
            self.at = Some((x, y));
            return;
        };
        let step = (x - px).hypot(y - py);
        if step > 0.0 {
            if self.path == 0.0 {
                self.start = (px, py);
                self.start_t = t;
            }
            let (dx, dy) = (x - px, y - py);
            // A turn is a change of direction left-right or up-down since the last step.
            let turned = dx * self.dir.0 < 0.0 || dy * self.dir.1 < 0.0;
            if self.path > 0.0 {
                self.steps += 1.0;
                self.turns += turned as u8 as f64;
            }
            self.dir = (dx, dy);
            self.path += step;
            self.moved_t = t;
            self.at = Some((x, y));
        } else if self.path > 0.0 && t - self.moved_t >= STILL_MS {
            let straight = (px - self.start.0).hypot(py - self.start.1);
            let ms = self.moved_t - self.start_t;
            if straight >= MIN_MOVE_PX && ms > 0.0 {
                out.mouse_path += self.path;
                out.mouse_straight += straight;
                out.mouse_ms += ms;
                out.mouse_moves += 1.0;
                out.mouse_steps += self.steps;
                out.mouse_turns += self.turns;
            }
            self.path = 0.0;
            (self.dir, self.steps, self.turns) = ((0.0, 0.0), 0.0, 0.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_rhythm_and_corrections() {
        let (mut k, mut t) = (Keyboard::default(), Tally::default());
        for (i, vk) in [0x41u16, 0x42, 0x08, 0x43].iter().enumerate() {
            let at = i as f64 * 200.0;
            k.press(*vk, at, &mut t);
            k.press(*vk, at + 30.0, &mut t); // auto-repeat is ignored
            k.release(*vk, at + 90.0, &mut t);
        }
        assert_eq!((t.keys, t.corrections, t.gap_n), (4.0, 1.0, 3.0));
        assert_eq!(t.gap_ms / t.gap_n, 200.0);
        assert_eq!(t.hold_ms / t.hold_n, 90.0);
        k.press(0x44, 5_000.0, &mut t);
        assert_eq!(t.pauses, 1.0);
    }

    #[test]
    fn shortcuts_are_not_typing_but_altgr_is() {
        let (mut k, mut t) = (Keyboard::default(), Tally::default());
        k.press(0x11, 0.0, &mut t);
        k.press(0x43, 50.0, &mut t);
        assert_eq!((t.keys, t.shortcuts), (0.0, 1.0));
        k.press(0x12, 60.0, &mut t);
        k.press(0x51, 90.0, &mut t);
        assert_eq!((t.keys, t.shortcuts), (1.0, 1.0));
    }

    #[test]
    fn a_missed_key_up_does_not_stick() {
        let (mut k, mut t) = (Keyboard::default(), Tally::default());
        k.press(0x11, 0.0, &mut t);
        k.press(0x41, 60_000.0, &mut t);
        assert_eq!((t.keys, t.shortcuts), (1.0, 0.0));
    }

    #[test]
    fn pointer_directness() {
        let (mut p, mut t) = (Pointer::default(), Tally::default());
        for (i, (x, y)) in [(0., 0.), (100., 0.), (100., 100.), (100., 100.)].iter().enumerate() {
            p.sample(*x, *y, i as f64 * 160.0, &mut t);
        }
        assert_eq!(t.mouse_moves, 1.0);
        assert_eq!(t.mouse_path, 200.0);
        assert!((t.mouse_straight - 141.42).abs() < 0.01);
        assert_eq!((t.mouse_steps, t.mouse_turns), (1.0, 0.0));
    }

    #[test]
    fn a_shaky_pointer_turns_more() {
        let (mut p, mut t) = (Pointer::default(), Tally::default());
        for (i, x) in [0., 50., 40., 90., 80., 130., 130., 130., 130., 130.].iter().enumerate() {
            p.sample(*x, 0.0, i as f64 * 40.0, &mut t);
        }
        assert_eq!((t.mouse_moves, t.mouse_steps, t.mouse_turns), (1.0, 4.0, 4.0));
    }
}
