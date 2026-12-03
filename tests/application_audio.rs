#![cfg(windows)]

use std::{
    f32::consts::TAU,
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use talk_recorder::capture::{CaptureEvent, DeviceInfo, DeviceKind, start_capture_resilient};
use windows::{
    Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC},
    core::PCWSTR,
};

#[test]
fn synthetic_tone_process() -> Result<()> {
    let Ok(tone) = std::env::var("TALKRECORDER_TEST_TONE") else {
        return Ok(());
    };
    let frequency: f32 = tone.parse()?;
    let amplitude = if frequency == 0.0 { 0.0 } else { 2500.0 };
    let frames = 44_100 * 4;
    let bytes = frames * 4;
    let mut wave = Vec::with_capacity(bytes as usize + 44);
    wave.extend(b"RIFF");
    wave.extend((bytes + 36u32).to_le_bytes());
    wave.extend(b"WAVEfmt ");
    wave.extend(16u32.to_le_bytes());
    wave.extend([1, 0, 2, 0]);
    wave.extend(44_100u32.to_le_bytes());
    wave.extend(176_400u32.to_le_bytes());
    wave.extend([4, 0, 16, 0]);
    wave.extend(b"data");
    wave.extend(bytes.to_le_bytes());
    for frame in 0..frames {
        let sample = (amplitude * (TAU * frequency * frame as f32 / 44_100.0).sin()) as i16;
        wave.extend(sample.to_le_bytes());
        wave.extend(sample.to_le_bytes());
    }
    ensure!(
        unsafe {
            PlaySoundW(
                PCWSTR(wave.as_ptr().cast()),
                None,
                SND_MEMORY | SND_SYNC | SND_NODEFAULT,
            )
        }
        .as_bool(),
        "合成音の再生に失敗しました"
    );
    Ok(())
}

struct Fixture(Child);

impl Fixture {
    fn play(path: &Path, frequency: u32) -> Result<Self> {
        Ok(Self(
            Command::new(path)
                .args(["--exact", "synthetic_tone_process"])
                .env("TALKRECORDER_TEST_TONE", frequency.to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()?,
        ))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Capture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<Result<()>>>,
}

impl Capture {
    fn finish(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            handle
                .join()
                .map_err(|_| anyhow::anyhow!("取得処理が異常終了しました"))??;
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn wait_for_event(
    events: &Receiver<CaptureEvent>,
    predicate: impl Fn(&CaptureEvent) -> bool,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .context("アプリ音源から予定したイベントを受信できませんでした")?;
        ensure!(Instant::now() < deadline, "アプリ音源の待機が時間切れです");
        if let CaptureEvent::Error { message, .. } = &event {
            anyhow::bail!("{message}");
        }
        if predicate(&event) {
            return Ok(());
        }
    }
}

fn strength(samples: &[f32], frequency: f32) -> f32 {
    let (re, im) = samples
        .iter()
        .enumerate()
        .fold((0.0, 0.0), |(re, im), (index, sample)| {
            let (sin, cos) = (TAU * frequency * index as f32 / 44_100.0).sin_cos();
            (re + sample * cos, im + sample * sin)
        });
    re.hypot(im) / samples.len() as f32
}

#[test]
#[ignore = "合成音をWindowsで同時に再生し、アプリ別WASAPI録音・終了・再起動を検証する"]
fn captures_only_the_selected_application_and_recovers_after_restart() -> Result<()> {
    verify_application_loopback(true)
}

#[test]
#[ignore = "実行中の録音を妨げない無音の音源でWASAPI接続と再起動時の再接続を検証する"]
fn reconnects_to_the_restarted_application_with_silent_audio() -> Result<()> {
    verify_application_loopback(false)
}

fn verify_application_loopback(audible: bool) -> Result<()> {
    let root = tempfile::tempdir()?;
    let target = root.path().join("selected-source.exe");
    let other = root.path().join("other-source.exe");
    let source = std::env::current_exe()?;
    fs::copy(&source, &target)?;
    fs::copy(&source, &other)?;
    let device = DeviceInfo::configured_application(
        DeviceKind::Speaker,
        &format!("@app:{}", target.display()),
    )
    .context("合成音源の選択が不正です")?;
    let (sender, events) = mpsc::sync_channel(1024);
    let stop = Arc::new(AtomicBool::new(false));
    let mut capture = Capture {
        stop: stop.clone(),
        handle: Some(start_capture_resilient(
            0,
            device,
            sender,
            stop,
            Duration::from_millis(100),
        )),
    };
    let wanted_tone = if audible { 440 } else { 0 };
    let other_tone = if audible { 880 } else { 0 };
    let _other = Fixture::play(&other, other_tone)?;
    wait_for_event(&events, |event| {
        matches!(
            event,
            CaptureEvent::Connection {
                connected: false,
                ..
            }
        )
    })?;
    let first = Fixture::play(&target, wanted_tone)?;
    let first_id = format!("(PID {})", first.0.id());
    wait_for_event(
        &events,
        |event| matches!(event, CaptureEvent::Source { source, .. } if source.id.ends_with(&first_id)),
    )?;
    let mut samples = Vec::new();
    let end = Instant::now() + Duration::from_secs(3);
    while samples.len() < 22_050 {
        let event = events.recv_timeout(end.saturating_duration_since(Instant::now()))?;
        if let CaptureEvent::Packet {
            sample_rate,
            channels,
            samples: packet,
            ..
        } = event
        {
            assert_eq!((sample_rate, channels), (44_100, 2));
            samples.extend(packet.into_iter().step_by(2));
        }
    }
    let wanted = samples
        .chunks_exact(4410)
        .map(|chunk| strength(chunk, 440.0))
        .fold(0.0, f32::max);
    let unwanted = samples
        .chunks_exact(4410)
        .map(|chunk| strength(chunk, 880.0))
        .fold(0.0, f32::max);
    if audible {
        ensure!(
            wanted > 0.0001 && unwanted < wanted / 10.0,
            "対象の合成音={wanted:.6}、別アプリの合成音={unwanted:.6}"
        );
    } else {
        assert!(samples.iter().all(|value| value.abs() < 0.0001));
    }
    drop(first);
    wait_for_event(&events, |event| {
        matches!(
            event,
            CaptureEvent::Connection {
                connected: false,
                ..
            }
        )
    })?;
    let second = Fixture::play(&target, wanted_tone)?;
    let second_id = format!("(PID {})", second.0.id());
    wait_for_event(
        &events,
        |event| matches!(event, CaptureEvent::Source { source, .. } if source.id.ends_with(&second_id)),
    )?;
    wait_for_event(
        &events,
        |event| matches!(event, CaptureEvent::Packet { samples, .. } if !audible || samples.iter().any(|value| value.abs() > 0.0001)),
    )?;
    capture.finish()?;
    Ok(())
}
