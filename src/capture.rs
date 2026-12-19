//! WASAPI shared-mode capture. Capture threads never wait for the consumer.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{SyncSender, TrySendError},
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(windows)]
mod application;

const APPLICATION_PREFIX: &str = "@app:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceKind {
    Microphone,
    Speaker,
}

#[derive(Clone, Copy)]
enum DefaultRole {
    System,
    Communications,
}

impl DefaultRole {
    fn id(self, kind: DeviceKind) -> &'static str {
        match (self, kind) {
            (Self::System, DeviceKind::Microphone) => "@default:system-microphone",
            (Self::System, DeviceKind::Speaker) => "@default:system-speaker",
            (Self::Communications, DeviceKind::Microphone) => "@default:microphone",
            (Self::Communications, DeviceKind::Speaker) => "@default:speaker",
        }
    }

    fn selection(kind: DeviceKind, id: &str) -> Option<Self> {
        [Self::System, Self::Communications]
            .into_iter()
            .find(|role| id == role.id(kind))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub sample_rate: u32,
    pub channels: u16,
}

impl DeviceInfo {
    pub fn follows_default(&self) -> bool {
        is_default_selection(self.kind, &self.id)
    }

    pub fn is_application(&self) -> bool {
        application_path(self.kind, &self.id).is_some()
    }

    pub fn configured_application(kind: DeviceKind, id: &str) -> Option<Self> {
        Self::application_selection(application_path(kind, id)?)
    }

    fn application_selection(path: &str) -> Option<Self> {
        let name = Path::new(path).file_name()?.to_string_lossy();
        Some(Self {
            id: format!("{APPLICATION_PREFIX}{path}"),
            name: format!("アプリ: {name}"),
            kind: DeviceKind::Speaker,
            sample_rate: 44_100,
            channels: 2,
        })
    }

    fn default_selection(kind: DeviceKind, role: DefaultRole) -> Self {
        Self {
            id: role.id(kind).into(),
            name: match role {
                DefaultRole::System => "Windowsの既定のデバイス",
                DefaultRole::Communications => "Windowsの既定の通信デバイス",
            }
            .into(),
            kind,
            sample_rate: 48_000,
            channels: if kind == DeviceKind::Microphone { 1 } else { 2 },
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActiveSource {
    pub id: String,
    pub name: String,
}

#[derive(Debug)]
pub enum CaptureEvent {
    Ready {
        track: usize,
        sample_rate: u32,
        channels: u16,
    },
    Packet {
        track: usize,
        sample_rate: u32,
        channels: u16,
        device_frame: u64,
        qpc_100ns: u64,
        samples: Vec<f32>,
        discontinuity: bool,
        timestamp_valid: bool,
    },
    Source {
        track: usize,
        source: ActiveSource,
    },
    Timing {
        track: usize,
        received_qpc_100ns: u64,
        device_frame: u64,
        packet_frames: u32,
        raw_qpc_100ns: u64,
        estimate: crate::clock_sync::ClockEstimate,
    },
    Error {
        track: usize,
        message: String,
    },
    /// A recoverable endpoint failure affects this track only. Missing samples
    /// stay Unknown on the shared timeline while the same endpoint is retried.
    Connection {
        track: usize,
        connected: bool,
        message: String,
    },
}

/// 利用可能な物理デバイスを返す。
pub fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
    platform::enumerate_devices()
}

/// 切断中でも選べる既定デバイス枠を含める。
pub fn enumerate_sources() -> Result<Vec<DeviceInfo>> {
    let mut devices = enumerate_devices()?;
    for kind in [DeviceKind::Microphone, DeviceKind::Speaker] {
        devices.extend(
            [DefaultRole::System, DefaultRole::Communications]
                .map(|role| DeviceInfo::default_selection(kind, role)),
        );
    }
    Ok(devices)
}

/// 設定の既定枠は機器の接続状態に依存しない。
pub fn is_default_selection(kind: DeviceKind, id: &str) -> bool {
    DefaultRole::selection(kind, id).is_some()
}

pub fn validate_application_selection(kind: DeviceKind, id: &str) -> bool {
    !id.starts_with(APPLICATION_PREFIX) || application_path(kind, id).is_some()
}

fn application_path(kind: DeviceKind, id: &str) -> Option<&str> {
    let path = id.strip_prefix(APPLICATION_PREFIX)?;
    (kind == DeviceKind::Speaker
        && !path.contains('\0')
        && Path::new(path).is_absolute()
        && Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe")))
    .then_some(path)
}

pub fn enumerate_applications() -> Result<Vec<DeviceInfo>> {
    #[cfg(windows)]
    return application::enumerate();
    #[cfg(not(windows))]
    bail!("アプリの音声を録音できるのは Windows 11 です")
}

/// A common monotonic clock, in the same units as WASAPI's packet timestamps.
pub fn qpc_100ns() -> u64 {
    platform::qpc_100ns()
}

pub fn start_capture(
    track: usize,
    device: DeviceInfo,
    sender: SyncSender<CaptureEvent>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<Result<()>> {
    thread::spawn(move || {
        let result = platform::capture(track, &device, &sender, &stop);
        if let Err(error) = &result {
            // An error event cannot be inserted into an already full queue. The
            // shared stop flag and the thread's returned error remain observable.
            stop.store(true, Ordering::Release);
            let _ = sender.try_send(CaptureEvent::Error {
                track,
                message: format!("{}: {error:#}", device.name),
            });
        }
        result
    })
}

/// Retains the endpoint ID and retries disconnects without stopping other
/// tracks. The first successful channel count remains fixed for this session;
/// if Windows exposes another channel layout, wait for the original layout.
/// Queue overflow and receiver shutdown are fatal and stop the shared session.
pub fn start_capture_resilient(
    track: usize,
    device: DeviceInfo,
    sender: SyncSender<CaptureEvent>,
    stop: Arc<AtomicBool>,
    reconnect_interval: Duration,
) -> JoinHandle<Result<()>> {
    start_capture_excluding(
        track,
        device,
        sender,
        stop,
        reconnect_interval,
        Arc::from([]),
    )
}

pub(crate) fn start_capture_excluding(
    track: usize,
    device: DeviceInfo,
    sender: SyncSender<CaptureEvent>,
    stop: Arc<AtomicBool>,
    reconnect_interval: Duration,
    fixed_device_ids: Arc<[String]>,
) -> JoinHandle<Result<()>> {
    thread::spawn(move || {
        let result = retry_capture(track, &device, &sender, &stop, reconnect_interval, |sink| {
            platform::capture_with_sink(track, &device, &stop, &fixed_device_ids, sink)
        });
        if let Err(error) = &result {
            stop.store(true, Ordering::Release);
            let _ = sender.try_send(CaptureEvent::Error {
                track,
                message: format!("{}: {error:#}", device.name),
            });
        }
        result
    })
}

#[derive(Debug)]
struct DefaultChanged;

impl std::fmt::Display for DefaultChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Windowsの既定のデバイスが切り替わりました")
    }
}

impl std::error::Error for DefaultChanged {}

#[derive(Debug)]
struct DeliveryFailure(&'static str);

impl std::fmt::Display for DeliveryFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for DeliveryFailure {}

fn send_event(sender: &SyncSender<CaptureEvent>, event: CaptureEvent) -> Result<()> {
    match sender.try_send(event) {
        Ok(()) => Ok(()),
        Err(TrySendError::Full(_)) => {
            Err(DeliveryFailure("録音キューの上限に達したため録音を停止します").into())
        }
        Err(TrySendError::Disconnected(_)) => {
            Err(DeliveryFailure("録音データの受信側が終了しました").into())
        }
    }
}

struct ReconnectState {
    expected_channels: Option<u16>,
    first_packet: bool,
    previous_trusted_qpc: Option<u64>,
}

impl ReconnectState {
    fn new(channels: u16) -> Self {
        Self {
            expected_channels: (channels > 0).then_some(channels),
            first_packet: true,
            previous_trusted_qpc: None,
        }
    }

    fn begin_attempt(&mut self) {
        self.first_packet = true;
    }

    fn forward(&mut self, event: CaptureEvent, sender: &SyncSender<CaptureEvent>) -> Result<()> {
        match event {
            CaptureEvent::Ready {
                track,
                sample_rate,
                channels,
            } => {
                let expected = self.expected_channels.get_or_insert(channels);
                if channels != *expected {
                    bail!(
                        "チャンネル数が変更されました（必要 {}、現在 {}）。元の形式への復帰を待機します",
                        expected,
                        channels
                    );
                }
                send_event(
                    sender,
                    CaptureEvent::Connection {
                        track,
                        connected: true,
                        message: "接続しました".into(),
                    },
                )?;
                send_event(
                    sender,
                    CaptureEvent::Ready {
                        track,
                        sample_rate,
                        channels,
                    },
                )
            }
            CaptureEvent::Packet {
                track,
                sample_rate,
                channels,
                device_frame,
                qpc_100ns,
                samples,
                discontinuity,
                timestamp_valid,
            } => {
                if self.expected_channels != Some(channels) {
                    bail!("再接続後のチャンネル数が確定済みの形式と一致しません");
                }
                let first = std::mem::replace(&mut self.first_packet, false);
                // Device frame positions restart on reconnect, but QPC is a
                // shared clock. Keep its trusted anchor across attempts.
                let timestamp_valid = trusted_packet_timestamp(
                    qpc_100ns,
                    timestamp_valid,
                    &mut self.previous_trusted_qpc,
                );
                send_event(
                    sender,
                    CaptureEvent::Packet {
                        track,
                        sample_rate,
                        channels,
                        device_frame,
                        qpc_100ns,
                        samples,
                        discontinuity: discontinuity || first,
                        timestamp_valid,
                    },
                )
            }
            event => send_event(sender, event),
        }
    }
}

fn retry_capture(
    track: usize,
    device: &DeviceInfo,
    sender: &SyncSender<CaptureEvent>,
    stop: &AtomicBool,
    reconnect_interval: Duration,
    mut attempt: impl FnMut(&mut dyn FnMut(CaptureEvent) -> Result<()>) -> Result<()>,
) -> Result<()> {
    if reconnect_interval.is_zero() || reconnect_interval > Duration::from_secs(3600) {
        bail!("再接続間隔は0秒より大きく3600秒以内にしてください");
    }
    let mut state = ReconnectState::new(device.channels);
    let mut last_failure = None;
    while !stop.load(Ordering::Acquire) {
        state.begin_attempt();
        let mut attempt_connected = false;
        let result = attempt(&mut |event| {
            let ready = matches!(event, CaptureEvent::Ready { .. });
            state.forward(event, sender)?;
            attempt_connected |= ready;
            Ok(())
        });
        if let Err(error) = &result
            && error.downcast_ref::<DeliveryFailure>().is_some()
        {
            return result;
        }
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let switched = result
            .as_ref()
            .is_err_and(|error| error.is::<DefaultChanged>());
        let message = result.err().map_or_else(
            || "入力が終了したため再接続します".into(),
            |error| format!("再接続待ち: {error:#}"),
        );
        if attempt_connected || last_failure.as_ref() != Some(&message) {
            send_event(
                sender,
                CaptureEvent::Connection {
                    track,
                    connected: false,
                    message: message.clone(),
                },
            )?;
        }
        last_failure = Some(message);
        if switched {
            continue;
        }
        let deadline = Instant::now() + reconnect_interval;
        while !stop.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(20)),
            );
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn remap_channels(samples: Vec<f32>, input: u16, output: u16) -> Vec<f32> {
    if input == output {
        return samples;
    }
    samples
        .chunks_exact(usize::from(input))
        .flat_map(|frame| {
            let pair = if output == 1 {
                [frame.iter().sum::<f32>() / f32::from(input), 0.0]
            } else if input == 1 {
                [frame[0]; 2]
            } else {
                let surround = frame[2..].iter().sum::<f32>() * 0.5;
                let scale = 1.0 + (f32::from(input) - 2.0) * 0.5;
                [(frame[0] + surround) / scale, (frame[1] + surround) / scale]
            };
            pair.into_iter().take(usize::from(output))
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum SampleEncoding {
    Pcm(u16),
    Float32,
}

/// Decodes container samples. WAVEFORMATEXTENSIBLE PCM valid bits are left
/// aligned, so normalization by container width also handles e.g. 24-in-32 PCM.
fn decode_samples(data: &[u8], encoding: SampleEncoding) -> Result<Vec<f32>> {
    let width = match encoding {
        SampleEncoding::Pcm(8) => 1,
        SampleEncoding::Pcm(16) => 2,
        SampleEncoding::Pcm(24) => 3,
        SampleEncoding::Pcm(32) | SampleEncoding::Float32 => 4,
        SampleEncoding::Pcm(bits) => bail!("未対応の PCM サンプル幅です: {bits} bit"),
    };
    if !data.len().is_multiple_of(width) {
        bail!("PCM バッファの長さがサンプル幅に一致しません");
    }
    data.chunks_exact(width)
        .map(|sample| {
            let value = match encoding {
                SampleEncoding::Pcm(8) => (sample[0] as f32 - 128.0) / 128.0,
                SampleEncoding::Pcm(16) => {
                    i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0
                }
                SampleEncoding::Pcm(24) => {
                    // Sign extension through an arithmetic right shift.
                    let value = i32::from_le_bytes([0, sample[0], sample[1], sample[2]]) >> 8;
                    value as f32 / 8_388_608.0
                }
                SampleEncoding::Pcm(32) => {
                    i32::from_le_bytes(sample.try_into().unwrap()) as f32 / 2_147_483_648.0
                }
                SampleEncoding::Float32 => f32::from_le_bytes(sample.try_into().unwrap()),
                SampleEncoding::Pcm(_) => unreachable!(),
            };
            if !value.is_finite() {
                bail!("取得した音声に非有限サンプルが含まれています");
            }
            // Floating-point WASAPI samples may exceed ±1. Do not clip them here.
            Ok(value)
        })
        .collect()
}

fn packet_samples(
    data: Option<&[u8]>,
    sample_count: usize,
    encoding: SampleEncoding,
) -> Result<Vec<f32>> {
    match data {
        None => Ok(vec![0.0; sample_count]),
        Some(data) => {
            let samples = decode_samples(data, encoding)?;
            if samples.len() != sample_count {
                bail!("取得した音声のサンプル数が一致しません");
            }
            Ok(samples)
        }
    }
}

fn ticks_to_100ns(ticks: u64, frequency: u64) -> u64 {
    if frequency == 0 {
        return 0;
    }
    ((u128::from(ticks) * 10_000_000) / u128::from(frequency)).min(u128::from(u64::MAX)) as u64
}

/// Some endpoint drivers return zero or regressing QPC even without the native
/// TIMESTAMP_ERROR flag. Preserve the last trusted anchor across such packets
/// and across discontinuities; an unknown clock must never be labelled valid.
fn trusted_packet_timestamp(
    qpc_100ns: u64,
    native_valid: bool,
    previous_trusted: &mut Option<u64>,
) -> bool {
    if !native_valid
        || qpc_100ns == 0
        || previous_trusted.is_some_and(|previous| qpc_100ns < previous)
    {
        return false;
    }
    *previous_trusted = Some(qpc_100ns);
    true
}

#[cfg(test)]
fn trusted_packet_timestamp_at(
    packet_qpc_100ns: u64,
    native_valid: bool,
    received_qpc_100ns: u64,
    previous_trusted: &mut Option<u64>,
) -> bool {
    // The shared-mode endpoint buffer is 100 ms and polling is normally 5 ms.
    // Allow ten seconds for scheduling stalls, while rejecting drivers that
    // advertise another epoch (observed on Remote Audio) as a valid QPC. Check
    // this before updating the monotonic anchor: a far-future value must not
    // make all subsequent normal timestamps appear to regress.
    const MAX_TIMESTAMP_SKEW_100NS: u64 = 10 * 10_000_000;
    if received_qpc_100ns == 0
        || packet_qpc_100ns.abs_diff(received_qpc_100ns) > MAX_TIMESTAMP_SKEW_100NS
    {
        return false;
    }
    trusted_packet_timestamp(packet_qpc_100ns, native_valid, previous_trusted)
}

#[cfg(windows)]
mod platform;

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub(super) fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
        bail!("WASAPI 録音は Windows 11 で利用してください")
    }

    pub(super) fn qpc_100ns() -> u64 {
        0
    }

    pub(super) fn capture(
        _track: usize,
        _device: &DeviceInfo,
        _sender: &SyncSender<CaptureEvent>,
        _stop: &AtomicBool,
    ) -> Result<()> {
        bail!("WASAPI 録音は Windows 11 で利用してください")
    }

    pub(super) fn capture_with_sink(
        _track: usize,
        _device: &DeviceInfo,
        _stop: &AtomicBool,
        _fixed_device_ids: &[String],
        _sink: &mut dyn FnMut(CaptureEvent) -> Result<()>,
    ) -> Result<()> {
        bail!("WASAPI 録音は Windows 11 で利用してください")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_device() -> DeviceInfo {
        DeviceInfo {
            id: "fixed-endpoint".into(),
            name: "test".into(),
            kind: DeviceKind::Microphone,
            sample_rate: 48_000,
            channels: 1,
        }
    }

    fn ready(channels: u16) -> CaptureEvent {
        CaptureEvent::Ready {
            track: 0,
            sample_rate: 48_000,
            channels,
        }
    }

    fn test_packet(device_frame: u64) -> CaptureEvent {
        CaptureEvent::Packet {
            track: 0,
            sample_rate: 48_000,
            channels: 1,
            device_frame,
            qpc_100ns: 1_000_000 + device_frame,
            samples: vec![0.5; 4],
            discontinuity: false,
            timestamp_valid: true,
        }
    }

    #[test]
    fn dynamic_sources_keep_the_same_channels_with_different_mix_formats() {
        assert_eq!(
            remap_channels(vec![1.0, -0.5], 1, 2),
            [1.0, 1.0, -0.5, -0.5]
        );
        assert_eq!(remap_channels(vec![1.0, -0.5], 2, 1), [0.25]);
        assert_eq!(remap_channels(vec![1.0, -0.5], 2, 2), [1.0, -0.5]);
        assert_eq!(
            remap_channels(vec![0.0, 0.0, 1.0], 3, 2),
            [1.0 / 3.0, 1.0 / 3.0]
        );
    }

    #[test]
    fn default_switch_restarts_without_waiting_for_the_regular_retry() -> Result<()> {
        let device =
            DeviceInfo::default_selection(DeviceKind::Microphone, DefaultRole::Communications);
        let (sender, receiver) = std::sync::mpsc::sync_channel(16);
        let stop = AtomicBool::new(false);
        let mut count = 0;
        retry_capture(
            0,
            &device,
            &sender,
            &stop,
            Duration::from_millis(5),
            |sink| {
                count += 1;
                sink(ready(1))?;
                if count == 1 {
                    return Err(DefaultChanged.into());
                }
                sink(test_packet(0))?;
                stop.store(true, Ordering::Release);
                Ok(())
            },
        )?;
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(matches!(
            &events[2],
            CaptureEvent::Connection {
                connected: false,
                ..
            }
        ));
        assert!(matches!(
            &events[3],
            CaptureEvent::Connection {
                connected: true,
                ..
            }
        ));
        assert!(matches!(
            &events[5],
            CaptureEvent::Packet {
                discontinuity: true,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn recoverable_endpoint_failure_retries_without_stopping_shared_session() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(32);
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        retry_capture(
            0,
            &test_device(),
            &sender,
            &stop,
            Duration::from_millis(1),
            |sink| {
                attempts += 1;
                if attempts == 1 {
                    bail!("一時切断");
                }
                sink(ready(1))?;
                sink(test_packet(0))?;
                assert!(!stop.load(Ordering::Acquire));
                stop.store(true, Ordering::Release);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(matches!(
            &events[0],
            CaptureEvent::Connection {
                connected: false,
                ..
            }
        ));
        assert!(events.iter().any(|e| matches!(
            e,
            CaptureEvent::Connection {
                connected: true,
                ..
            }
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            CaptureEvent::Packet {
                discontinuity: true,
                device_frame: 0,
                ..
            }
        )));
    }

    #[test]
    fn reconnect_marks_only_first_packet_discontinuous_and_keeps_channel_contract() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(32);
        let mut state = ReconnectState::new(1);
        state.forward(ready(1), &sender).unwrap();
        state.forward(test_packet(4), &sender).unwrap();
        state.forward(test_packet(8), &sender).unwrap();
        state.begin_attempt();
        assert!(state.forward(ready(2), &sender).is_err());
        state.forward(ready(1), &sender).unwrap();
        state.forward(test_packet(0), &sender).unwrap();
        let packets: Vec<_> = receiver
            .try_iter()
            .filter_map(|e| match e {
                CaptureEvent::Packet {
                    device_frame,
                    discontinuity,
                    ..
                } => Some((device_frame, discontinuity)),
                _ => None,
            })
            .collect();
        assert_eq!(packets, vec![(4, true), (8, false), (0, true)]);
    }

    #[test]
    fn reconnect_never_resets_the_shared_qpc_trust_and_preserves_unknown_samples() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(32);
        let mut state = ReconnectState::new(1);
        state.forward(ready(1), &sender).unwrap();
        for (index, qpc) in [1000, 900, 0, 1100].into_iter().enumerate() {
            if index == 1 {
                state.begin_attempt();
                state.forward(ready(1), &sender).unwrap();
            }
            let mut event = test_packet(if index == 0 { 100 } else { 0 });
            if let CaptureEvent::Packet { qpc_100ns, .. } = &mut event {
                *qpc_100ns = qpc;
            }
            state.forward(event, &sender).unwrap();
        }
        let packets: Vec<_> = receiver
            .try_iter()
            .filter_map(|event| match event {
                CaptureEvent::Packet {
                    qpc_100ns,
                    timestamp_valid,
                    samples,
                    ..
                } => {
                    assert_eq!(
                        samples,
                        vec![0.5; 4],
                        "untrusted timestamps must not discard audio"
                    );
                    Some((qpc_100ns, timestamp_valid))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            packets,
            vec![(1000, true), (900, false), (0, false), (1100, true)]
        );
        assert_eq!(state.previous_trusted_qpc, Some(1100));
    }

    #[test]
    fn full_capture_queue_is_fatal_instead_of_becoming_a_retry_loop() {
        let (sender, _receiver) = std::sync::mpsc::sync_channel(1);
        let stop = AtomicBool::new(false);
        let mut attempts = 0;
        let error = retry_capture(
            0,
            &test_device(),
            &sender,
            &stop,
            Duration::from_millis(1),
            |sink| {
                attempts += 1;
                sink(ready(1))?;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(error.downcast_ref::<DeliveryFailure>().is_some());
    }

    #[test]
    fn permanent_endpoint_failure_can_be_stopped_during_long_backoff() {
        let (sender, _receiver) = std::sync::mpsc::sync_channel(32);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let (failed, observed) = std::sync::mpsc::channel();
        let started = Instant::now();
        let worker = thread::spawn(move || {
            retry_capture(
                0,
                &test_device(),
                &sender,
                &worker_stop,
                Duration::from_secs(3600),
                |_| {
                    failed.send(()).unwrap();
                    bail!("未接続");
                },
            )
        });
        observed.recv_timeout(Duration::from_secs(1)).unwrap();
        stop.store(true, Ordering::Release);
        worker.join().unwrap().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn pcm_8_and_16_are_signed_correctly() {
        assert_eq!(
            decode_samples(&[0, 128, 255], SampleEncoding::Pcm(8)).unwrap(),
            vec![-1.0, 0.0, 127.0 / 128.0]
        );
        assert_eq!(
            decode_samples(&[0, 128, 0, 0, 255, 127], SampleEncoding::Pcm(16)).unwrap(),
            vec![-1.0, 0.0, 32767.0 / 32768.0]
        );
    }

    #[test]
    fn pcm_24_sign_extension_preserves_stereo_sample_order() {
        assert_eq!(
            decode_samples(
                &[0, 0, 128, 255, 255, 127, 0, 0, 0, 255, 255, 255],
                SampleEncoding::Pcm(24)
            )
            .unwrap(),
            vec![-1.0, 8388607.0 / 8388608.0, 0.0, -1.0 / 8388608.0]
        );
    }

    #[test]
    fn pcm_32_and_24_in_32_normalize_the_container() {
        let bytes: Vec<_> = [i32::MIN, 0, 0x40000000, -256]
            .into_iter()
            .flat_map(i32::to_le_bytes)
            .collect();
        assert_eq!(
            decode_samples(&bytes, SampleEncoding::Pcm(32)).unwrap(),
            vec![-1.0, 0.0, 0.5, -1.0 / 8388608.0]
        );
    }

    #[test]
    fn float32_is_not_clipped_and_nan_is_rejected() {
        let bytes: Vec<_> = [-1.25_f32, 0.0, 0.5, 1.25]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        assert_eq!(
            decode_samples(&bytes, SampleEncoding::Float32).unwrap(),
            vec![-1.25, 0.0, 0.5, 1.25]
        );
        assert!(decode_samples(&f32::NAN.to_le_bytes(), SampleEncoding::Float32).is_err());
    }

    #[test]
    fn silent_buffers_need_no_data_pointer() {
        assert_eq!(
            packet_samples(None, 4, SampleEncoding::Float32).unwrap(),
            vec![0.0; 4]
        );
        assert!(packet_samples(Some(&[0, 0]), 2, SampleEncoding::Pcm(16)).is_err());
        assert!(decode_samples(&[0, 0, 0], SampleEncoding::Pcm(16)).is_err());
    }

    #[test]
    fn clock_conversion_uses_100_nanoseconds_and_avoids_multiply_overflow() {
        assert_eq!(ticks_to_100ns(3_000_000, 3_000_000), 10_000_000);
        assert_eq!(ticks_to_100ns(1_500_000, 3_000_000), 5_000_000);
        assert_eq!(ticks_to_100ns(u64::MAX, 10_000_000), u64::MAX);
        assert_eq!(ticks_to_100ns(1, 0), 0);
    }

    #[test]
    fn timestamp_error_flags_and_invalid_qpc_never_replace_a_trusted_anchor() {
        let mut trusted = None;
        assert!(!trusted_packet_timestamp(0, true, &mut trusted));
        assert_eq!(trusted, None);
        assert!(!trusted_packet_timestamp(100, false, &mut trusted));
        assert_eq!(trusted, None);
        assert!(trusted_packet_timestamp(100, true, &mut trusted));
        assert_eq!(trusted, Some(100));
        assert!(!trusted_packet_timestamp(0, true, &mut trusted));
        assert!(!trusted_packet_timestamp(99, true, &mut trusted));
        assert!(!trusted_packet_timestamp(200, false, &mut trusted));
        assert_eq!(trusted, Some(100));
        // A native error with a spuriously high timestamp must not poison the
        // anchor: later valid packets continue from the last trusted value.
        assert!(trusted_packet_timestamp(101, true, &mut trusted));
        assert_eq!(trusted, Some(101));
        // The same helper/anchor is kept through a discontinuity; device-frame
        // resets do not authorize a reversal of the common monotonic QPC clock.
        assert!(!trusted_packet_timestamp(50, true, &mut trusted));
        assert_eq!(trusted, Some(101));
        assert!(trusted_packet_timestamp(101, true, &mut trusted));
        assert!(trusted_packet_timestamp(102, true, &mut trusted));
    }

    #[test]
    fn far_packet_clocks_are_rejected_before_they_poison_the_anchor() {
        let received = 20_300_000_000_000;
        let mut trusted = None;
        assert!(!trusted_packet_timestamp_at(
            8_000_000_000,
            true,
            received,
            &mut trusted
        ));
        assert_eq!(trusted, None);
        assert!(!trusted_packet_timestamp_at(
            received + 200_000_000,
            true,
            received,
            &mut trusted
        ));
        assert_eq!(trusted, None);
        assert!(trusted_packet_timestamp_at(
            received - 1_000_000,
            true,
            received,
            &mut trusted
        ));
        assert_eq!(trusted, Some(received - 1_000_000));
    }

    #[test]
    fn initially_stale_native_valid_audio_is_preserved_as_unknown() {
        let received = 20_300_000_000_000;
        let stale = 8_000_000_000;
        let mut trusted = None;
        let valid = trusted_packet_timestamp_at(stale, true, received, &mut trusted);
        let mut aligner = crate::sync_audio::Aligner::new(received, vec![1], 2.0).unwrap();
        aligner
            .ingest(CaptureEvent::Packet {
                track: 0,
                sample_rate: 48_000,
                channels: 1,
                device_frame: 0,
                qpc_100ns: stale,
                samples: vec![0.25; 480],
                timestamp_valid: valid,
                discontinuity: false,
            })
            .unwrap();
        let output = aligner.take(0, 480).unwrap();
        assert_eq!(output.valid, vec![false]);
        assert!(output.tracks[0].iter().all(|sample| *sample == 0.25));
    }
}
