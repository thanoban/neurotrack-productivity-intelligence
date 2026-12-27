//! Optional camera. Off until the user turns it on.
//!
//! Uses the face detector built into Windows. Each picture is looked at once in
//! memory and dropped. Only counts are kept: was someone there, and how close.

use super::Shared;
use anyhow::{Context, Result};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Capture::Frames::{MediaFrameReader, MediaFrameSourceKind};
use windows::Media::Capture::{MediaCapture, MediaCaptureInitializationSettings, MediaCaptureMemoryPreference, StreamingCaptureMode};
use windows::Media::FaceAnalysis::FaceDetector;

const EVERY_S: f64 = 5.0;

pub fn run(shared: &Shared) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let mut eye: Option<Eye> = None;
    let mut retry = Instant::now();
    let mut last_picture = Instant::now();
    while !shared.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(500));
        let set = shared.settings.lock().unwrap().clone_light();
        if !set.camera || set.paused {
            eye = None; // closing it turns the camera light off
            shared.present.store(false, Ordering::Relaxed);
            continue;
        }
        if Instant::now() < retry {
            continue;
        }
        retry = Instant::now() + Duration::from_secs_f64(EVERY_S);
        if eye.is_none() {
            match Eye::open() {
                Ok(e) => eye = Some(e),
                Err(e) => {
                    eprintln!("camera is not available, carrying on without it: {e:#}");
                    retry = Instant::now() + Duration::from_secs(300);
                    continue;
                }
            }
        }
        let seen = eye.as_ref().unwrap().look();
        let mut t = shared.tally.lock().unwrap();
        match seen {
            Ok(Some(size)) => {
                last_picture = Instant::now();
                t.watch_s += EVERY_S;
                shared.present.store(size > 0.0, Ordering::Relaxed);
                if size > 0.0 {
                    t.face_s += EVERY_S;
                    t.lean += size * EVERY_S;
                }
            }
            Ok(None) => {
                // No new picture. After a while we no longer know if someone is there.
                if last_picture.elapsed() > Duration::from_secs(30) {
                    drop(t);
                    shared.present.store(false, Ordering::Relaxed);
                    eye = None; // open it again next time
                    last_picture = Instant::now();
                }
            }
            Err(e) => {
                drop(t);
                eprintln!("camera stopped: {e:#}");
                eye = None;
                shared.present.store(false, Ordering::Relaxed);
            }
        }
    }
}

struct Eye {
    capture: MediaCapture,
    reader: MediaFrameReader,
    detector: FaceDetector,
}

impl Eye {
    fn open() -> Result<Self> {
        let capture = MediaCapture::new()?;
        let init = MediaCaptureInitializationSettings::new()?;
        init.SetStreamingCaptureMode(StreamingCaptureMode::Video)?;
        init.SetMemoryPreference(MediaCaptureMemoryPreference::Cpu)?;
        capture.InitializeWithSettingsAsync(&init)?.join().context("camera access was refused or it is busy")?;
        let source = capture
            .FrameSources()?
            .into_iter()
            .map(|p| p.Value())
            .filter_map(|s| s.ok())
            .find(|s| s.Info().and_then(|i| i.SourceKind()) == Ok(MediaFrameSourceKind::Color))
            .context("no color camera")?;
        // The smallest picture that still shows a face keeps memory and power low.
        let small = source
            .SupportedFormats()?
            .into_iter()
            .filter_map(|f| {
                let v = f.VideoFormat().ok()?;
                let (w, h) = (v.Width().ok()?, v.Height().ok()?);
                (w >= 320 && h >= 240).then_some((w * h, f))
            })
            .min_by_key(|(area, _)| *area);
        if let Some((_, f)) = small {
            source.SetFormatAsync(&f)?.join()?;
        }
        let reader = capture.CreateFrameReaderAsync(&source)?.join()?;
        reader.StartAsync()?.join()?;
        Ok(Self { capture, reader, detector: FaceDetector::CreateAsync()?.join()? })
    }

    /// None: no picture. Some(0): nobody. Some(x): face width as a share of the picture.
    fn look(&self) -> Result<Option<f64>> {
        let Ok(frame) = self.reader.TryAcquireLatestFrame() else { return Ok(None) };
        let Ok(bitmap) = frame.VideoMediaFrame().and_then(|v| v.SoftwareBitmap()) else { return Ok(None) };
        let gray = SoftwareBitmap::Convert(&bitmap, BitmapPixelFormat::Gray8)?;
        let width = gray.PixelWidth()? as f64;
        let faces = self.detector.DetectFacesAsync(&gray)?.join()?;
        let largest = faces.into_iter().filter_map(|f| f.FaceBox().ok()).map(|b| b.Width).max().unwrap_or(0);
        let _ = (bitmap.Close(), gray.Close(), frame.Close());
        Ok(Some(largest as f64 / width))
    }
}

impl Drop for Eye {
    fn drop(&mut self) {
        let _ = self.reader.StopAsync().and_then(|a| a.join());
        let _ = self.reader.Close();
        let _ = self.capture.Close();
    }
}
