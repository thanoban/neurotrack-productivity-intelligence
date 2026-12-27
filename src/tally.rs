//! Per-minute totals. Every field is a plain sum, so rows can be added together
//! to get an hour, a day or a month.

macro_rules! tally {
    ($($f:ident),* $(,)?) => {
        #[derive(Default, Clone, Debug, PartialEq)]
        pub struct Tally { $(pub $f: f64),* }
        impl Tally {
            pub const COLS: &'static [&'static str] = &[$(stringify!($f)),*];
            pub fn values(&self) -> Vec<f64> { vec![$(self.$f),*] }
            pub fn from_values(v: &[f64]) -> Self {
                let mut it = v.iter().copied();
                Self { $($f: it.next().unwrap_or(0.0)),* }
            }
            pub fn add(&mut self, o: &Tally) { $(self.$f += o.$f;)* }
            pub fn is_empty(&self) -> bool { true $(&& self.$f == 0.0)* }
        }
    };
}

tally! {
    // seconds
    active_s, passive_s, mic_s, cam_s, multi_s,
    // typing: counts and timing only, never which key
    keys, corrections, shortcuts, hold_ms, hold_n, gap_ms, gap_n, gap_sq, pauses,
    // pointer
    clicks, wheel, mouse_path, mouse_straight, mouse_ms, mouse_moves, mouse_steps, mouse_turns,
    // attention
    switches, tabs,
    // camera
    face_s, watch_s, lean, blinks, closed_ms,
}
