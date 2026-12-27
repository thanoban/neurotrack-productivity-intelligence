//! Windows collectors. Raw Input listens beside the input path, so it can never
//! slow down or block a key press the way a keyboard hook can.

use super::remind::{Moment, Nudge};
use super::{Look, Now, Recorder, Shared, SharedKeyboard, clean_title, watch_limit};
use crate::rhythm::Pointer;
use crate::store::now_ms;
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, OnceLock, atomic::Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Power::*;
use windows::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Input::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Interface, PWSTR, w};

const STACK: usize = 256 * 1024;

pub fn start(shared: Arc<Shared>) -> Result<Vec<std::thread::JoinHandle<()>>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _ = SHARED.set(shared.clone());
    let (a, b) = (shared.clone(), shared.clone());
    let thread = |name: &str| std::thread::Builder::new().name(name.into()).stack_size(STACK);
    // The input thread waits for messages and ends with the process.
    thread("input").spawn(move || {
        if let Err(e) = input_loop(&a) {
            eprintln!("keyboard and mouse rhythm is off: {e:#}");
        }
    })?;
    let desktop = thread("desktop").spawn(move || desktop_loop(&b))?;
    let camera = thread("camera").spawn(move || super::camera::run(&shared))?;
    Ok(vec![desktop, camera])
}

// ---------------------------------------------------------------- input

static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
const SHOW_NUDGE: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;

/// The hidden window: keyboard and mouse input, screen on or off, sign-out, reminders.
unsafe extern "system" fn window_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(shared) = SHARED.get() else { return unsafe { DefWindowProcW(h, m, wp, lp) } };
    match m {
        WM_POWERBROADCAST if wp.0 as u32 == PBT_POWERSETTINGCHANGE && lp.0 != 0 => {
            let s = unsafe { &*(lp.0 as *const POWERBROADCAST_SETTING) };
            if s.PowerSetting == GUID_CONSOLE_DISPLAY_STATE {
                shared.display_on.store(s.Data[0] != 0, Ordering::Relaxed); // 2 is dimmed
            }
            LRESULT(1)
        }
        WM_ENDSESSION if wp.0 != 0 => {
            // Windows ends the program after this returns, so wait for the last save.
            shared.closing.store(true, Ordering::Relaxed);
            shared.stop.store(true, Ordering::Relaxed);
            wait_saved(shared);
            LRESULT(0)
        }
        SHOW_NUDGE => {
            let n = shared.nudge.lock().unwrap().take();
            if let Some(n) = n {
                tray(h, Some(n));
            }
            LRESULT(0)
        }
        TRAY => {
            match lp.0 as u32 & 0xFFFF {
                NIN_BALLOONUSERCLICK => {
                    if wp.0 == 2 {
                        crate::system::open_checkin();
                    } else {
                        let day = local_day(now_ms()).0;
                        shared.reminder.lock().unwrap().skip = day;
                    }
                    tray(h, None);
                }
                NIN_BALLOONTIMEOUT | NIN_BALLOONHIDE => tray(h, None),
                _ => {}
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(h, m, wp, lp) },
    }
}

pub fn wait_saved(shared: &Shared) {
    for _ in 0..80 {
        if shared.saved.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Show a Windows notification, or take the icon away again.
fn tray(h: HWND, n: Option<Nudge>) {
    let mut d = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: h, ..Default::default() };
    let put = |to: &mut [u16], text: &str| {
        let n = to.len() - 1;
        to.iter_mut().zip(text.encode_utf16().take(n)).for_each(|(a, b)| *a = b);
    };
    unsafe {
        for id in [1, 2] {
            d.uID = id;
            let _ = Shell_NotifyIconW(NIM_DELETE, &d);
        }
        let Some(n) = n else { return };
        let (id, title, text) = match n {
            Nudge::Break(m) => (1, "Time for a short break?", format!("{m} minutes without a real break. Stand up and look away from the screen for 5 to 10 minutes. Click to stop reminders for today.")),
            Nudge::Checkin => (2, "How are you today?", "Click to answer three short questions. It stays on this computer.".to_string()),
        };
        d.uID = id;
        d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_INFO;
        d.uCallbackMessage = TRAY;
        d.hIcon = LoadIconW(None, IDI_INFORMATION).unwrap_or_default();
        d.dwInfoFlags = NIIF_NOSOUND | NIIF_RESPECT_QUIET_TIME;
        put(&mut d.szTip, "NeuroTrack");
        put(&mut d.szInfoTitle, title);
        put(&mut d.szInfo, &text);
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
    }
}

/// A call, a game, a film or a presentation fills the screen, or the user asked for quiet.
fn full_screen() -> bool {
    unsafe { SHQueryUserNotificationState() }
        .is_ok_and(|s| !matches!(s, QUNS_ACCEPTS_NOTIFICATIONS | QUNS_APP | QUNS_NOT_PRESENT))
}

/// Local day and minute of the day.
fn local_day(now: i64) -> (i64, i64) {
    let m = now.div_euclid(60_000) + crate::zone::system(now);
    (m.div_euclid(1440), m.rem_euclid(1440))
}

fn input_loop(shared: &Shared) -> Result<()> {
    unsafe {
        let class = WNDCLASSW { lpfnWndProc: Some(window_proc), lpszClassName: w!("NeuroTrack"), ..Default::default() };
        RegisterClassW(&class);
        // A normal hidden window, because message-only ones are not told about sign-out.
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW, w!("NeuroTrack"), w!("NeuroTrack"), WS_POPUP, 0, 0, 0, 0, None, None, None, None,
        )?;
        shared.window.store(hwnd.0 as isize, Ordering::Relaxed);
        let _ = RegisterPowerSettingNotification(HANDLE(hwnd.0), &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE);
        let dev = |usage| RAWINPUTDEVICE { usUsagePage: 1, usUsage: usage, dwFlags: RIDEV_INPUTSINK, hwndTarget: hwnd };
        RegisterRawInputDevices(&[dev(2), dev(6)], size_of::<RAWINPUTDEVICE>() as u32)?;

        let start = Instant::now();
        let keyboard = SharedKeyboard::default();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_INPUT {
                let t = start.elapsed().as_secs_f64() * 1000.0;
                let mut raw = RAWINPUT::default();
                let mut size = size_of::<RAWINPUT>() as u32;
                let got = GetRawInputData(
                    HRAWINPUT(msg.lParam.0 as *mut c_void),
                    RID_INPUT,
                    Some(&mut raw as *mut _ as *mut c_void),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                );
                if got != u32::MAX && got > 0 {
                    handle(shared, &keyboard, &raw, t);
                }
            }
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe fn handle(shared: &Shared, keyboard: &SharedKeyboard, raw: &RAWINPUT, t: f64) {
    let mut out = shared.tally.lock().unwrap();
    if raw.header.dwType == RIM_TYPEKEYBOARD.0 {
        let k = unsafe { raw.data.keyboard };
        if k.VKey == 0xFF {
            return;
        }
        let mut kb = keyboard.lock().unwrap();
        if k.Flags & RI_KEY_BREAK as u16 == 0 {
            kb.press(k.VKey, t, &mut out);
        } else {
            kb.release(k.VKey, t, &mut out);
        }
    } else if raw.header.dwType == RIM_TYPEMOUSE.0 {
        let b = unsafe { raw.data.mouse.Anonymous.Anonymous.usButtonFlags } as u32;
        if b & (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_RIGHT_BUTTON_DOWN | RI_MOUSE_MIDDLE_BUTTON_DOWN) != 0 {
            out.clicks += 1.0;
        }
        if b & (RI_MOUSE_WHEEL | RI_MOUSE_HWHEEL) != 0 {
            out.wheel += 1.0;
        }
    }
}

// ---------------------------------------------------------------- desktop

fn idle_ms() -> f64 {
    unsafe {
        let mut i = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
        if !GetLastInputInfo(&mut i).as_bool() {
            return 0.0;
        }
        GetTickCount().wrapping_sub(i.dwTime) as f64
    }
}

fn desktop_loop(shared: &Shared) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let start = Instant::now();
    let mut names = Names::default();
    let mut audio = Audio::default();
    let mut pointer = Pointer::default();
    let mut rec = Recorder::default();
    let mut last = Instant::now();
    let mut last_wall = now_ms();
    let mut tick = 0u64;
    let mut around = Around::default();
    let mut was_paused = false;
    let mut last_app = String::new();
    let mut awake = crate::system::signed_in(); // only for the first start
    {
        let store = shared.store.lock().unwrap();
        let mut r = shared.reminder.lock().unwrap();
        r.asked = store.get("asked").and_then(|d| d.parse().ok()).unwrap_or(0);
    }

    while !shared.stop.load(Ordering::Relaxed) {
        // Fast only while the user is touching something.
        let idle = idle_ms();
        std::thread::sleep(Duration::from_millis(if idle < 2_000.0 { 40 } else { 500 }));
        if idle < 2_000.0 {
            let mut p = POINT::default();
            if unsafe { GetCursorPos(&mut p) }.is_ok() {
                let t = start.elapsed().as_secs_f64() * 1000.0;
                pointer.sample(p.x as f64, p.y as f64, t, &mut shared.tally.lock().unwrap());
            }
        }
        if last.elapsed() < Duration::from_secs(1) {
            continue;
        }
        let dt = last.elapsed().as_secs_f64();
        last = Instant::now();
        let now = now_ms();
        let slept = now - last_wall > 10_000;
        last_wall = now;
        tick += 1;

        let set = shared.settings.lock().unwrap().clone_light();
        if set.paused {
            if was_paused {
                *shared.tally.lock().unwrap() = Default::default(); // nothing counts while paused
                continue;
            }
            was_paused = true;
            rec.end(&shared.store.lock().unwrap(), &shared.tally, now, "paused"); // keep what came before
            *shared.now.lock().unwrap() = Now { state: "paused", ..Default::default() };
            continue;
        }
        if slept {
            rec.stop(&shared.store.lock().unwrap(), &shared.tally);
            continue;
        }
        was_paused = false;

        let hide = |app: String| if set.is_private(&app) { "Private".to_string() } else { app };
        let hwnd = unsafe { GetForegroundWindow() };
        let mut look = Look { idle_s: idle_ms() / 1000.0, ..Default::default() };
        if let Some(app) = names.of_window(hwnd) {
            let private = set.is_private(&app);
            if set.titles && !private {
                let text = window_text(hwnd);
                if !set.is_never(&text) {
                    look.title = clean_title(&text, &app);
                }
            }
            look.app = if private { "Private".into() } else { app };
        }

        if tick % 5 == 1 {
            around = Around {
                visible: dedup(visible_windows().into_iter().filter_map(|h| names.of_window(h)).map(hide)),
                sound: dedup(audio.playing().into_iter().filter_map(|p| names.of_pid(p)).map(hide)),
                mic: in_use("microphone"),
                camera: in_use("webcam"),
            };
        }
        let watch = watch_limit(
            shared.display_on.load(Ordering::Relaxed),
            shared.present.load(Ordering::Relaxed),
            around.sound.contains(&look.app),
            around.mic,
        );
        let state = {
            let store = shared.store.lock().unwrap();
            if shared.forget.swap(false, Ordering::Relaxed) {
                rec.forget(&shared.tally, now);
            }
            rec.begin(&store, now, awake.take());
            let state = rec.look(&store, &shared.tally, now, dt, &look, watch);
            if state != "away" {
                let mut t = shared.tally.lock().unwrap();
                if around.mic { t.mic_s += dt }
                if around.camera { t.cam_s += dt }
                drop(t);
                if tick % 5 == 1 {
                    rec.around(&around.visible, &around.sound, 5.0, &shared.tally);
                }
            }
            if tick.is_multiple_of(20) {
                rec.flush(&store, &shared.tally);
            }
            state
        };
        if set.break_after.is_some() || set.ask_checkin {
            let (day, minute_of_day) = local_day(now);
            let switched = !last_app.is_empty() && last_app != look.app;
            let m = Moment {
                now, day, minute_of_day, switched,
                using: state != "away",
                idle_s: look.idle_s,
                busy: around.mic || around.camera || full_screen(),
                break_after: set.break_after,
                ask_checkin: set.ask_checkin,
            };
            let n = shared.reminder.lock().unwrap().tick(&m);
            if let Some(n) = n {
                nudge(shared, n, day);
            }
            last_app.clone_from(&look.app);
        }
        if tick % 3600 == 60 {
            tidy(shared, now);
        }
        *shared.now.lock().unwrap() = Now {
            state,
            app: look.app,
            title: look.title,
            visible: around.visible.clone(),
            sound: around.sound.clone(),
            mic: around.mic,
            camera: around.camera,
        };
    }
    let why = if shared.closing.load(Ordering::Relaxed) { "" } else { "stopped" };
    rec.end(&shared.store.lock().unwrap(), &shared.tally, now_ms(), why);
    shared.saved.store(true, Ordering::Relaxed);
}

fn nudge(shared: &Shared, n: Nudge, day: i64) {
    if n == Nudge::Checkin {
        let store = shared.store.lock().unwrap();
        let _ = store.put("asked", &day.to_string());
        let from = now_ms() - local_day(now_ms()).1 * 60_000;
        if store.checkins(from, i64::MAX).is_ok_and(|c| !c.is_empty()) {
            return; // answered already
        }
    }
    try_nudge(shared, n);
}

/// Show a reminder now.
pub fn try_nudge(shared: &Shared, n: Nudge) {
    *shared.nudge.lock().unwrap() = Some(n);
    let h = HWND(shared.window.load(Ordering::Relaxed) as *mut c_void);
    unsafe {
        let _ = PostMessageW(Some(h), SHOW_NUDGE, WPARAM(0), LPARAM(0));
    }
}

#[derive(Default)]
struct Around {
    visible: Vec<String>,
    sound: Vec<String>,
    mic: bool,
    camera: bool,
}

fn dedup(it: impl Iterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for a in it {
        if !v.contains(&a) {
            v.push(a);
        }
    }
    v
}

/// Drop old records and give unused memory back to Windows.
fn tidy(shared: &Shared, now: i64) {
    let keep = shared.settings.lock().unwrap().keep_days;
    let store = shared.store.lock().unwrap();
    if keep > 0 {
        let _ = store.delete(0, now - keep * 86_400_000);
    }
    let _ = store.db.release_memory();
    drop(store);
    trim_memory();
}

pub fn trim_memory() {
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::EmptyWorkingSet(GetCurrentProcess());
    }
}

// ---------------------------------------------------------------- names

/// Friendly app names, kept per program file.
#[derive(Default)]
struct Names {
    by_path: HashMap<String, String>,
}

impl Names {
    fn of_window(&mut self, hwnd: HWND) -> Option<String> {
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        let name = self.of_pid(pid)?;
        if name != "Application Frame Host" {
            return (name != "LockApp").then_some(name);
        }
        // Store apps live in a child window owned by the real process.
        let mut found = (pid, 0u32);
        unsafe extern "system" fn child(h: HWND, l: LPARAM) -> BOOL {
            let f = unsafe { &mut *(l.0 as *mut (u32, u32)) };
            let mut p = 0u32;
            unsafe { GetWindowThreadProcessId(h, Some(&mut p)) };
            if p != f.0 {
                f.1 = p;
                return false.into();
            }
            true.into()
        }
        unsafe {
            let _ = EnumChildWindows(Some(hwnd), Some(child), LPARAM(&mut found as *mut _ as isize));
        }
        if found.1 == 0 { None } else { self.of_pid(found.1) }
    }

    fn of_pid(&mut self, pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        let path = unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
            let _ = CloseHandle(h);
            ok.ok()?;
            String::from_utf16_lossy(&buf[..len as usize])
        };
        if let Some(n) = self.by_path.get(&path) {
            return Some(n.clone());
        }
        let stem = std::path::Path::new(&path).file_stem()?.to_string_lossy().into_owned();
        let name = match stem.as_str() {
            "LockApp" | "LogonUI" => "LockApp".into(),
            _ => description(&path).unwrap_or(stem),
        };
        self.by_path.insert(path, name.clone());
        Some(name)
    }
}

/// The "File description" shown in a program's properties.
fn description(path: &str) -> Option<String> {
    let wide = windows::core::HSTRING::from(path);
    unsafe {
        let size = GetFileVersionInfoSizeW(&wide, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&wide, None, size, data.as_mut_ptr() as *mut c_void).ok()?;
        let (mut p, mut n) = (std::ptr::null_mut::<c_void>(), 0u32);
        let block = data.as_ptr() as *const c_void;
        if !VerQueryValueW(block, w!("\\VarFileInfo\\Translation"), &mut p, &mut n).as_bool() || n < 4 {
            return None;
        }
        let lang = *(p as *const [u16; 2]);
        let key = windows::core::HSTRING::from(format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", lang[0], lang[1]));
        if !VerQueryValueW(block, &key, &mut p, &mut n).as_bool() || n == 0 {
            return None;
        }
        let s = std::slice::from_raw_parts(p as *const u16, n as usize);
        let s = String::from_utf16_lossy(s);
        let s = s.trim_matches(['\0', ' ']).to_string();
        (!s.is_empty() && s.len() < 60).then_some(s)
    }
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

// ---------------------------------------------------------------- what is on screen

const COLS: i32 = 24;
const ROWS: i32 = 14;
const MIN_SHARE: f64 = 0.08;

/// Windows a person can really see: at least 8% of one screen after covering
/// windows are taken into account. Works across several screens.
fn visible_windows() -> Vec<HWND> {
    unsafe extern "system" fn monitor(_: HMONITOR, _: HDC, r: *mut RECT, l: LPARAM) -> BOOL {
        unsafe { (*(l.0 as *mut Vec<RECT>)).push(*r) };
        true.into()
    }
    unsafe extern "system" fn window(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                return true.into();
            }
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4);
            let style = GetWindowLongW(h, GWL_EXSTYLE) as u32;
            if cloaked != 0 || style & WS_EX_TRANSPARENT.0 != 0 {
                return true.into();
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(h, &mut class).max(0) as usize;
            let class = String::from_utf16_lossy(&class[..n]);
            let mut r = RECT::default();
            let ok = DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut c_void, size_of::<RECT>() as u32);
            if ok.is_ok() && r.right - r.left > 120 && r.bottom - r.top > 80 {
                // The desktop is kept as a cover but never reported.
                let desktop = matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd");
                (*(l.0 as *mut Vec<(HWND, RECT, bool)>)).push((h, r, desktop));
            }
        }
        true.into()
    }
    let mut screens: Vec<RECT> = Vec::new();
    let mut windows: Vec<(HWND, RECT, bool)> = Vec::new(); // front to back
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(monitor), LPARAM(&mut screens as *mut _ as isize));
        let _ = EnumWindows(Some(window), LPARAM(&mut windows as *mut _ as isize));
    }
    let rects: Vec<RECT> = windows.iter().map(|w| w.1).collect();
    let share = shares(&screens, &rects);
    windows.iter().zip(share).filter(|(w, s)| !w.2 && *s >= MIN_SHARE).map(|(w, _)| w.0).collect()
}

/// For each window, front to back, its largest uncovered share of any screen.
fn shares(screens: &[RECT], windows: &[RECT]) -> Vec<f64> {
    let mut best = vec![0.0f64; windows.len()];
    for s in screens {
        let mut hits = vec![0u32; windows.len()];
        for c in 0..COLS {
            for r in 0..ROWS {
                let x = s.left + (s.right - s.left) * (2 * c + 1) / (2 * COLS);
                let y = s.top + (s.bottom - s.top) * (2 * r + 1) / (2 * ROWS);
                if let Some(i) = windows.iter().position(|w| x >= w.left && x < w.right && y >= w.top && y < w.bottom) {
                    hits[i] += 1;
                }
            }
        }
        for (b, h) in best.iter_mut().zip(hits) {
            *b = b.max(h as f64 / (COLS * ROWS) as f64);
        }
    }
    best
}

// ---------------------------------------------------------------- sound, mic, camera

#[derive(Default)]
struct Audio {
    enumerator: Option<IMMDeviceEnumerator>,
}

impl Audio {
    /// Processes that are making sound right now. Only the level is read, never the sound.
    fn playing(&mut self) -> Vec<u32> {
        self.read().unwrap_or_else(|_| {
            self.enumerator = None;
            Vec::new()
        })
    }

    fn read(&mut self) -> windows::core::Result<Vec<u32>> {
        unsafe {
            if self.enumerator.is_none() {
                self.enumerator = Some(CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?);
            }
            let device = self.enumerator.as_ref().unwrap().GetDefaultAudioEndpoint(eRender, eMultimedia)?;
            let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
            let list = manager.GetSessionEnumerator()?;
            let mut out = Vec::new();
            for i in 0..list.GetCount()? {
                let s = list.GetSession(i)?;
                if s.GetState()? != AudioSessionStateActive {
                    continue;
                }
                let level = s.cast::<IAudioMeterInformation>().and_then(|m| m.GetPeakValue()).unwrap_or(0.0);
                if level > 0.001 {
                    out.push(s.cast::<IAudioSessionControl2>()?.GetProcessId()?);
                }
            }
            Ok(out)
        }
    }
}

/// Windows notes when an app starts and stops using the mic or camera.
/// A stop time of zero means it is in use now.
fn in_use(what: &str) -> bool {
    let root = format!("Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\{what}");
    let me = std::env::current_exe().ok().map(|p| p.to_string_lossy().replace('\\', "#")).unwrap_or_default();
    [root.clone(), format!("{root}\\NonPackaged")].iter().any(|path| {
        subkeys(path).iter().any(|k| !k.eq_ignore_ascii_case(&me) && stop_time(&format!("{path}\\{k}")) == Some(0))
    })
}

fn subkeys(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &windows::core::HSTRING::from(path), None, KEY_READ, &mut key).is_err() {
            return out;
        }
        for i in 0.. {
            let mut buf = [0u16; 512];
            let mut len = buf.len() as u32;
            if RegEnumKeyExW(key, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        let _ = RegCloseKey(key);
    }
    out
}

fn stop_time(path: &str) -> Option<u64> {
    let (mut v, mut n) = (0u64, 8u32);
    let ok = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER, &windows::core::HSTRING::from(path), w!("LastUsedTimeStop"),
            RRF_RT_REG_QWORD, None, Some(&mut v as *mut _ as *mut c_void), Some(&mut n),
        )
    };
    ok.is_ok().then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn covered_windows_are_not_visible() {
        let screens = [r(0, 0, 1920, 1080), r(1920, 0, 3840, 1080)];
        // Front: left half. Behind it: full first screen. Hidden: small one under the front.
        // Second screen: full.
        let w = [r(0, 0, 960, 1080), r(0, 0, 1920, 1080), r(100, 100, 600, 600), r(1920, 0, 3840, 1080)];
        assert_eq!(shares(&screens, &w), vec![0.5, 0.5, 0.0, 1.0]);
    }
}
