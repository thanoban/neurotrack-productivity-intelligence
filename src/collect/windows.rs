//! Windows collectors. Raw Input listens beside the input path, so it can never
//! slow down or block a key press the way a keyboard hook can.

use super::{Look, Now, Recorder, Shared, SharedKeyboard, clean_title};
use crate::rhythm::Pointer;
use crate::store::now_ms;
use anyhow::Result;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, atomic::Ordering};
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
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL, Interface, PWSTR, w};

const STACK: usize = 256 * 1024;

pub fn start(shared: Arc<Shared>) -> Result<Vec<std::thread::JoinHandle<()>>> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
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

fn input_loop(shared: &Shared) -> Result<()> {
    unsafe {
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0), w!("STATIC"), w!("neurotrack"), WINDOW_STYLE(0),
            0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None,
        )?;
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
        if set.paused && was_paused {
            *shared.tally.lock().unwrap() = Default::default(); // nothing counts while paused
            continue;
        }
        if set.paused || slept {
            rec.stop(&shared.store.lock().unwrap(), &shared.tally); // keep what came before
            was_paused = set.paused;
            if set.paused {
                *shared.now.lock().unwrap() = Now { state: "paused", ..Default::default() };
            }
            continue;
        }
        was_paused = false;

        let hide = |app: String| if set.is_private(&app) { "Private".to_string() } else { app };
        let hwnd = unsafe { GetForegroundWindow() };
        let mut look = Look { idle_s: idle_ms() / 1000.0, ..Default::default() };
        if let Some(app) = names.of_window(hwnd) {
            let private = set.is_private(&app);
            if set.titles && !private {
                look.title = clean_title(&window_text(hwnd), &app);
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
        let passive = around.mic || around.sound.contains(&look.app) || shared.present.load(Ordering::Relaxed);
        let state = {
            let store = shared.store.lock().unwrap();
            let state = rec.look(&store, &shared.tally, now, dt, &look, passive);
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
    rec.stop(&shared.store.lock().unwrap(), &shared.tally);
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
