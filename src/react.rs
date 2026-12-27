//! Reaction check: three minutes in a small window. Based on the brief psychomotor
//! vigilance test. The score is speed (1 / time), which studies found more sensitive
//! to tiredness than the median time.

use crate::store::Reaction;
use anyhow::{Result, bail, ensure};
use std::cell::RefCell;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

pub const SECONDS: u64 = 180;
const LAPSE_MS: f64 = 355.0;
const EARLY_MS: f64 = 100.0;
const GIVE_UP_MS: f64 = 3000.0;

#[derive(Default)]
struct View {
    text: String,
    target: bool,
    pressed: Option<Instant>,
    closed: bool,
}

thread_local!(static VIEW: RefCell<View> = RefCell::default());

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let now = Instant::now();
    match m {
        WM_KEYDOWN if wp.0 == 0x1B => VIEW.with_borrow_mut(|v| v.closed = true),
        // Bit 30 is set while a key is held down.
        WM_KEYDOWN if lp.0 & (1 << 30) == 0 => VIEW.with_borrow_mut(|v| v.pressed = Some(now)),
        WM_LBUTTONDOWN => VIEW.with_borrow_mut(|v| v.pressed = Some(now)),
        WM_CLOSE => VIEW.with_borrow_mut(|v| v.closed = true),
        WM_PAINT => unsafe { paint(h) },
        _ => return unsafe { DefWindowProcW(h, m, wp, lp) },
    }
    LRESULT(0)
}

unsafe fn paint(h: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(h, &mut ps);
        let mut r = RECT::default();
        let _ = GetClientRect(h, &mut r);
        FillRect(dc, &r, HBRUSH(GetStockObject(BLACK_BRUSH).0));
        VIEW.with_borrow(|v| {
            if v.target {
                let old = SelectObject(dc, GetStockObject(WHITE_BRUSH));
                let (x, y) = ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
                let _ = Ellipse(dc, x - 45, y - 45, x + 45, y + 45);
                SelectObject(dc, old);
            } else if !v.text.is_empty() {
                SetTextColor(dc, COLORREF(0x00DDDDDD));
                SetBkMode(dc, TRANSPARENT);
                let old = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
                let mut t: Vec<u16> = v.text.encode_utf16().collect();
                let mut area = RECT { left: 30, top: r.bottom / 2 - 40, right: r.right - 30, bottom: r.bottom };
                DrawTextW(dc, &mut t, &mut area, DT_CENTER | DT_WORDBREAK);
                SelectObject(dc, old);
            }
        });
        let _ = EndPaint(h, &ps);
    }
}

fn show(h: HWND, text: &str, target: bool) {
    VIEW.with_borrow_mut(|v| {
        v.text = text.into();
        v.target = target;
        v.pressed = None;
    });
    unsafe {
        let _ = InvalidateRect(Some(h), None, false);
        let _ = UpdateWindow(h);
        let _ = DwmFlush(); // back when the picture is on its way to the screen
    }
}

/// Wait for a key press. None when time runs out.
fn press(limit: Duration) -> Result<Option<Instant>> {
    let end = Instant::now() + limit;
    loop {
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
        }
        let (hit, closed) = VIEW.with_borrow_mut(|v| (v.pressed.take(), v.closed));
        if closed {
            bail!("stopped, nothing saved");
        }
        if hit.is_some() {
            return Ok(hit);
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        unsafe { MsgWaitForMultipleObjects(None, false, left.as_millis().clamp(1, 50) as u32, QS_ALLINPUT) };
    }
}

pub fn run(seconds: u64) -> Result<Reaction> {
    let h = unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(proc),
            lpszClassName: w!("NeuroTrackReaction"),
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let (x, y) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let h = CreateWindowExW(
            WS_EX_TOPMOST, w!("NeuroTrackReaction"), w!("NeuroTrack reaction check"),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE, (x - 560) / 2, (y - 380) / 2, 560, 380, None, None, None, None,
        )?;
        let _ = SetForegroundWindow(h);
        h
    };
    let out = trials(h, seconds);
    unsafe {
        let _ = DestroyWindow(h);
    }
    score(&out?)
}

fn trials(h: HWND, seconds: u64) -> Result<Vec<f64>> {
    show(h, "Press any key as soon as the white circle appears.\n\nIt takes about 3 minutes. Press a key to begin, or Esc to stop.", false);
    ensure!(press(Duration::from_secs(120))?.is_some(), "not started, nothing saved");
    let mut seed = crate::store::now_ms() as u64 | 1;
    let begin = Instant::now();
    let mut times = Vec::new();
    while begin.elapsed().as_secs() < seconds {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        show(h, "", false);
        if press(Duration::from_millis(1000 + seed % 3000))?.is_some() {
            show(h, "Too early. Wait for the circle.", false);
            press(Duration::from_millis(1000))?;
            continue;
        }
        show(h, "", true);
        let shown = Instant::now();
        let hit = press(Duration::from_millis(GIVE_UP_MS as u64))?;
        let ms = hit.map_or(GIVE_UP_MS, |t| t.saturating_duration_since(shown).as_secs_f64() * 1000.0);
        if ms >= EARLY_MS {
            times.push(ms);
            show(h, &format!("{ms:.0} ms"), false);
            press(Duration::from_millis(700))?;
        }
    }
    Ok(times)
}

fn score(times: &[f64]) -> Result<Reaction> {
    ensure!(times.len() >= 5, "not enough answers, nothing saved");
    let mut t = times.to_vec();
    t.sort_by(f64::total_cmp);
    Ok(Reaction {
        ts: 0,
        median_ms: t[t.len() / 2],
        lapses: t.iter().filter(|x| **x > LAPSE_MS).count() as i64,
        trials: t.len() as i64,
        speed: t.iter().map(|x| 1000.0 / x).sum::<f64>() / t.len() as f64,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn speed_counts_every_answer() {
        let r = super::score(&[250.0, 250.0, 200.0, 500.0, 250.0]).unwrap();
        assert_eq!((r.median_ms, r.lapses, r.trials), (250.0, 1, 5));
        assert!((r.speed - 3.8).abs() < 1e-9);
        assert!(super::score(&[250.0]).is_err());
    }
}
