//! WindowsのWASAPIとデバイス列挙。再接続の方針は呼び出し側で管理する。
use super::*;
use anyhow::{Context, ensure};
use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::Duration;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{HANDLE, RPC_E_CHANGED_MODE};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient,
    IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToStringAlloc,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, Owned, PCWSTR, PWSTR};

struct ComGuard(bool);

impl ComGuard {
    fn new() -> Result<Self> {
        // Enumeration can also be called on a UI thread initialized as STA.
        let status = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if status == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        status.ok().context("COM の初期化に失敗しました")?;
        Ok(Self(true))
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct TaskMem<T>(*mut T);

impl<T> Drop for TaskMem<T> {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.cast::<c_void>())) };
    }
}

struct PropertyValue(PROPVARIANT);

impl Drop for PropertyValue {
    fn drop(&mut self) {
        let _ = unsafe { PropVariantClear(&mut self.0) };
    }
}

struct RunningClient(IAudioClient);

impl Drop for RunningClient {
    fn drop(&mut self) {
        let _ = unsafe { self.0.Stop() };
    }
}

#[derive(Clone, Copy)]
struct Format {
    sample_rate: u32,
    channels: u16,
    block_align: u16,
    encoding: SampleEncoding,
}

unsafe fn describe_format(format: *const WAVEFORMATEX) -> Result<Format> {
    ensure!(!format.is_null(), "音声形式が取得できませんでした");
    // Windows returns at least WAVEFORMATEX; extensible data is read only
    // after checking both the tag and the extension length.
    let base = unsafe { format.read_unaligned() };
    let bits = base.wBitsPerSample;
    let tag = base.wFormatTag;
    let encoding = if tag == WAVE_FORMAT_EXTENSIBLE as u16 {
        let required_extension =
            std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>();
        ensure!(
            usize::from(base.cbSize) >= required_extension,
            "拡張音声形式が短すぎます"
        );
        let extended = unsafe { format.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned() };
        let subtype = extended.SubFormat;
        if subtype == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleEncoding::Float32
        } else if subtype == KSDATAFORMAT_SUBTYPE_PCM {
            SampleEncoding::Pcm(bits)
        } else {
            bail!("未対応の拡張音声形式です: {subtype:?}");
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT as u16 && bits == 32 {
        SampleEncoding::Float32
    } else if tag == 1 {
        SampleEncoding::Pcm(bits)
    } else {
        bail!("未対応の音声形式です: tag={tag}, bits={bits}");
    };
    ensure!(
        matches!(bits, 8 | 16 | 24 | 32),
        "未対応のサンプル幅です: {bits} bit"
    );
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let block_align = base.nBlockAlign;
    ensure!((1..=32).contains(&channels), "チャンネル数が範囲外です");
    ensure!(
        (8_000..=384_000).contains(&sample_rate),
        "サンプルレートが範囲外です"
    );
    ensure!(
        u32::from(block_align) == u32::from(channels) * u32::from(bits / 8),
        "音声フレームの幅がサンプル形式に一致しません"
    );
    Ok(Format {
        sample_rate,
        channels,
        block_align,
        encoding,
    })
}

fn endpoint_id(device: &IMMDevice) -> Result<String> {
    let pointer = TaskMem(unsafe { device.GetId()? }.0);
    unsafe { PWSTR(pointer.0).to_string() }.context("デバイス ID が無効です")
}

fn endpoint_name(device: &IMMDevice) -> Result<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let value = PropertyValue(unsafe { store.GetValue(&PKEY_Device_FriendlyName)? });
    let pointer = TaskMem(unsafe { PropVariantToStringAlloc(&value.0)? }.0);
    unsafe { PWSTR(pointer.0).to_string() }.context("デバイス名が無効です")
}

pub(super) fn enumerate_devices() -> Result<Vec<DeviceInfo>> {
    let _com = ComGuard::new()?;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let mut devices = Vec::new();
    for (kind, flow) in [
        (DeviceKind::Microphone, eCapture),
        (DeviceKind::Speaker, eRender),
    ] {
        let endpoints = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
        for index in 0..unsafe { endpoints.GetCount()? } {
            let endpoint = unsafe { endpoints.Item(index)? };
            let id = endpoint_id(&endpoint)?;
            let name = endpoint_name(&endpoint).unwrap_or_else(|_| id.clone());
            // Keep an endpoint selectable even if its driver temporarily
            // refuses format inspection; opening it reports the actual error.
            let inspected = (|| -> Result<Format> {
                let client: IAudioClient = unsafe { endpoint.Activate(CLSCTX_ALL, None)? };
                let format = TaskMem(unsafe { client.GetMixFormat()? });
                unsafe { describe_format(format.0) }
            })();
            let (sample_rate, channels) = inspected
                .map(|format| (format.sample_rate, format.channels))
                .unwrap_or((0, 0));
            devices.push(DeviceInfo {
                id,
                name,
                kind,
                sample_rate,
                channels,
            });
        }
    }
    Ok(devices)
}

pub(super) fn qpc_100ns() -> u64 {
    static FREQUENCY: OnceLock<u64> = OnceLock::new();
    let frequency = *FREQUENCY.get_or_init(|| {
        let mut frequency = 0;
        if unsafe { QueryPerformanceFrequency(&mut frequency) }.is_ok() && frequency > 0 {
            frequency as u64
        } else {
            0
        }
    });
    let mut counter = 0;
    if unsafe { QueryPerformanceCounter(&mut counter) }.is_err() || counter < 0 {
        return 0;
    }
    ticks_to_100ns(counter as u64, frequency)
}

pub(super) fn capture(
    track: usize,
    device: &DeviceInfo,
    sender: &SyncSender<CaptureEvent>,
    stop: &AtomicBool,
) -> Result<()> {
    capture_with_sink(track, device, stop, &[], &mut |event| {
        send_event(sender, event)
    })
}

pub(super) fn capture_with_sink(
    track: usize,
    device: &DeviceInfo,
    stop: &AtomicBool,
    fixed_device_ids: &[String],
    sink: &mut dyn FnMut(CaptureEvent) -> Result<()>,
) -> Result<()> {
    let _com = ComGuard::new()?;
    if let Some(path) = application_path(device.kind, &device.id) {
        let target = application::Target::find(path)?;
        let Some(client) = target.activate(stop)? else {
            return Ok(());
        };
        // プロセスループバックでは GetMixFormat を利用せず、
        // Windows のサンプルと同じ 44.1 kHz/16 bit/ステレオを指定する。
        let wave = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 2,
            nSamplesPerSec: 44_100,
            nAvgBytesPerSec: 176_400,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let input = Input::initialize(
            client,
            &wave,
            StreamType::Application,
            Some(device.channels),
            Some(target.source()),
        )?;
        return stream(track, input, stop, || target.check_running(), sink);
    }
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let identifier: Vec<u16> = device.id.encode_utf16().chain(Some(0)).collect();
    ensure!(
        !device.id.contains('\0'),
        "デバイス ID に NUL が含まれています"
    );
    let expected_flow = if device.kind == DeviceKind::Speaker {
        eRender
    } else {
        eCapture
    };
    let role = DefaultRole::selection(device.kind, &device.id).map(|role| match role {
        DefaultRole::System => eConsole,
        DefaultRole::Communications => eCommunications,
    });
    let follow_default = role.is_some();
    let endpoint = if let Some(role) = role {
        unsafe { enumerator.GetDefaultAudioEndpoint(expected_flow, role) }
            .with_context(|| format!("{}を待っています", device.name))?
    } else {
        unsafe { enumerator.GetDevice(PCWSTR(identifier.as_ptr())) }
            .context("選択したデバイスを開けませんでした")?
    };
    let source_id = endpoint_id(&endpoint)?;
    let endpoint_type: IMMEndpoint = endpoint.cast()?;
    ensure!(
        unsafe { endpoint_type.GetDataFlow()? } == expected_flow,
        "デバイスの入力・出力種別が設定と一致しません"
    );
    ensure!(
        !follow_default
            || !fixed_device_ids
                .iter()
                .any(|id| id.eq_ignore_ascii_case(&source_id)),
        "既定のデバイスは別の録音枠で選択されています"
    );
    let client: IAudioClient = unsafe { endpoint.Activate(CLSCTX_ALL, None)? };
    let native_format = TaskMem(unsafe { client.GetMixFormat()? });
    let source = follow_default.then(|| ActiveSource {
        id: source_id.clone(),
        name: endpoint_name(&endpoint).unwrap_or_else(|_| source_id.clone()),
    });
    let input = Input::initialize(
        client,
        native_format.0,
        if device.kind == DeviceKind::Speaker {
            StreamType::Loopback
        } else {
            StreamType::Input
        },
        follow_default.then_some(device.channels),
        source,
    )?;
    stream(
        track,
        input,
        stop,
        || {
            if let Some(role) = role {
                let still_selected = (|| -> Result<bool> {
                    let current =
                        unsafe { enumerator.GetDefaultAudioEndpoint(expected_flow, role)? };
                    Ok(endpoint_id(&current)?.eq_ignore_ascii_case(&source_id))
                })();
                if !still_selected.unwrap_or(false) {
                    return Err(DefaultChanged.into());
                }
            }
            Ok(())
        },
        sink,
    )
}

enum StreamType {
    Input,
    Loopback,
    Application,
}

struct Input {
    client: IAudioClient,
    format: Format,
    channels: u16,
    source: Option<ActiveSource>,
    event: Option<Owned<HANDLE>>,
}

impl Input {
    fn initialize(
        client: IAudioClient,
        wave: *const WAVEFORMATEX,
        stream_type: StreamType,
        channels: Option<u16>,
        source: Option<ActiveSource>,
    ) -> Result<Self> {
        let format = unsafe { describe_format(wave)? };
        let (flags, buffer_time) = match stream_type {
            StreamType::Input => (0, 1_000_000),
            StreamType::Loopback => (AUDCLNT_STREAMFLAGS_LOOPBACK, 1_000_000),
            StreamType::Application => (
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                0,
            ),
        };
        unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_time, 0, wave, None) }
            .context("WASAPI 共有モードの初期化に失敗しました")?;
        let event = if matches!(stream_type, StreamType::Application) {
            let event = unsafe { Owned::new(CreateEventW(None, false, false, PCWSTR::null())?) };
            unsafe { client.SetEventHandle(*event)? };
            Some(event)
        } else {
            None
        };
        Ok(Self {
            client,
            format,
            channels: channels.unwrap_or(format.channels),
            source,
            event,
        })
    }
}

fn stream(
    track: usize,
    input: Input,
    stop: &AtomicBool,
    mut check_source: impl FnMut() -> Result<()>,
    sink: &mut dyn FnMut(CaptureEvent) -> Result<()>,
) -> Result<()> {
    let Input {
        client,
        format,
        channels,
        source,
        event,
    } = input;
    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    unsafe { client.Start()? };
    let _running = RunningClient(client);
    if let Some(source) = source {
        sink(CaptureEvent::Source { track, source })?;
    }
    sink(CaptureEvent::Ready {
        track,
        sample_rate: format.sample_rate,
        channels,
    })?;
    let mut next_source_check = Instant::now() + Duration::from_millis(250);
    let mut clock_recovery = crate::clock_sync::ClockRecovery::new();
    let mut previous_clock_mode = None;
    let mut last_clock_report = 0u64;
    let mut previous_packet_start = None;
    while !stop.load(Ordering::Acquire) {
        if Instant::now() >= next_source_check {
            check_source()?;
            next_source_check = Instant::now() + Duration::from_millis(250);
        }
        // A zero packet count is absence of data, not proof of silence.
        while unsafe { capture.GetNextPacketSize()? } > 0 {
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut packet_flags = 0;
            let mut device_frame = 0;
            let mut packet_qpc = 0;
            unsafe {
                capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut packet_flags,
                    Some(&mut device_frame),
                    Some(&mut packet_qpc),
                )?
            };
            let received_qpc_100ns = qpc_100ns();
            let samples = (|| -> Result<Vec<f32>> {
                ensure!(
                    frames <= format.sample_rate,
                    "取得した音声パケットが上限の 1 秒を超えています"
                );
                let count = frames as usize * usize::from(format.channels);
                if packet_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || frames == 0 {
                    return packet_samples(None, count, format.encoding);
                }
                ensure!(!data.is_null(), "音声バッファが NULL です");
                let bytes = frames as usize * usize::from(format.block_align);
                // The buffer is owned by WASAPI until ReleaseBuffer below.
                let data = unsafe { std::slice::from_raw_parts(data, bytes) };
                packet_samples(Some(data), count, format.encoding)
            })();
            // Release even when conversion has failed, before propagating it.
            unsafe { capture.ReleaseBuffer(frames)? };
            let samples = remap_channels(samples?, format.channels, channels);
            if frames == 0 {
                break;
            }
            let discontinuity = packet_flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0
                || previous_packet_start.is_some_and(|previous| device_frame < previous);
            previous_packet_start = Some(device_frame);
            let estimate = clock_recovery.observe(crate::clock_sync::ClockObservation {
                device_frame,
                frames,
                sample_rate: format.sample_rate,
                raw_qpc_100ns: packet_qpc,
                received_qpc_100ns,
                native_timestamp_valid: packet_flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32
                    == 0,
                discontinuity,
            });
            if previous_clock_mode != Some(estimate.mode)
                || received_qpc_100ns.saturating_sub(last_clock_report) >= 50_000_000
            {
                sink(CaptureEvent::Timing {
                    track,
                    received_qpc_100ns,
                    device_frame,
                    packet_frames: frames,
                    raw_qpc_100ns: packet_qpc,
                    estimate,
                })?;
                previous_clock_mode = Some(estimate.mode);
                last_clock_report = received_qpc_100ns;
            }
            sink(CaptureEvent::Packet {
                track,
                sample_rate: format.sample_rate,
                channels,
                device_frame,
                qpc_100ns: estimate.qpc_100ns,
                samples,
                discontinuity,
                timestamp_valid: estimate.valid,
            })?;
            if stop.load(Ordering::Acquire) {
                break;
            }
        }
        if let Some(handle) = &event {
            unsafe { WaitForSingleObject(**handle, 5) };
        } else {
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}
