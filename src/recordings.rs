use std::{
    collections::HashMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, NaiveDate, TimeDelta, Timelike};
use serde::{Deserialize, Serialize};

use crate::{
    config::OutputFormat,
    editor::EditAction,
    file_io::{ensure_plain_dir, ensure_plain_file, read_json},
    recovery::validate_complete,
    storage::hide_console,
};

const RATE: u64 = 48_000;
const PREVIEW_SECS: usize = 8;
const PREVIEW_BYTES: usize = PREVIEW_SECS * RATE as usize * 4;

#[derive(Debug, Clone, Serialize)]
pub struct Track {
    pub number: usize,
    pub label: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct Recording {
    pub session: String,
    pub number: u64,
    pub started: DateTime<FixedOffset>,
    pub duration_secs: f64,
    pub recovered: bool,
    pub folder: PathBuf,
    pub format: OutputFormat,
    pub tracks: Vec<Track>,
}

impl Recording {
    pub fn matches_time(&self, date: Option<NaiveDate>, hour: Option<u32>) -> bool {
        date.is_none_or(|date| self.started.date_naive() == date)
            && hour.is_none_or(|hour| self.started.hour() == hour)
    }

    pub fn preview(&self, track: usize, ffmpeg: &Path) -> Result<()> {
        let track = self
            .tracks
            .iter()
            .find(|item| item.number == track)
            .context("選んだトラックがありません")?;
        ensure_plain_dir(&self.folder)?;
        ensure_plain_file(&track.path)?;
        let samples = decode_preview(&track.path, self.format, ffmpeg)?;
        play_wave(&pcm_wave(&samples))
    }
}

#[derive(Default, Serialize)]
pub struct Catalog {
    pub recordings: Vec<Recording>,
    pub unreadable: usize,
}

#[derive(Deserialize)]
struct Session {
    started: DateTime<FixedOffset>,
    #[serde(default)]
    slots: Vec<usize>,
    #[serde(default)]
    config: serde_json::Value,
}

#[derive(Deserialize)]
struct Completion {
    frames: u64,
    channels: Vec<u16>,
    #[serde(default)]
    format: Option<OutputFormat>,
}

#[derive(Deserialize)]
struct Edit {
    segment: u64,
    action: EditAction,
}

fn segment_offsets(file: &Path) -> HashMap<u64, u64> {
    let mut offsets = HashMap::new();
    if ensure_plain_file(file).is_ok()
        && let Ok(file) = File::open(file)
    {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(edit) = serde_json::from_str::<Edit>(&line) else {
                continue;
            };
            if let EditAction::Keep { start, .. } | EditAction::Cut { start, .. } = edit.action {
                offsets.entry(edit.segment).or_insert(start);
            }
        }
    }
    offsets
}

pub fn list(root: &Path) -> Result<Catalog> {
    list_selected(root, None)
}

pub(crate) fn list_selected(root: &Path, folders: Option<&[PathBuf]>) -> Result<Catalog> {
    let mut catalog = Catalog::default();
    if !root.try_exists()? {
        return Ok(catalog);
    }
    for dir in fs::read_dir(root)? {
        let dir = dir?;
        let path = dir.path();
        if folders.is_some_and(|folders| !folders.contains(&path)) {
            continue;
        }
        if !dir.file_type()?.is_dir() || ensure_plain_dir(&path).is_err() {
            continue;
        }
        let metadata = path.join("session.json");
        if !metadata.try_exists()? {
            continue;
        }
        let Some(id) = dir.file_name().into_string().ok() else {
            continue;
        };
        let session = read_json::<Session>(&metadata);
        let Ok(session) = session else {
            catalog.unreadable += 1;
            continue;
        };
        let offsets = segment_offsets(&path.join("timeline.jsonl"));
        collect_segments(
            &mut catalog,
            &path,
            &id,
            &session,
            |number| offsets.get(&number).copied(),
            false,
        )?;
        let recovered = path.join("recovered");
        if ensure_plain_dir(&recovered).is_ok() {
            for child in fs::read_dir(recovered)? {
                let child = child?;
                let child_dir = child.path();
                if !child.file_type()?.is_dir() || ensure_plain_dir(&child_dir).is_err() {
                    continue;
                }
                let Some(name) = child.file_name().into_string().ok() else {
                    continue;
                };
                let range = child_dir.join("source.json");
                let offset = read_json::<serde_json::Value>(&range)
                    .ok()
                    .and_then(|value| value["source_start"].as_u64());
                collect_segments(
                    &mut catalog,
                    &child_dir,
                    &format!("{id}/recovered/{name}"),
                    &session,
                    |_| offset,
                    true,
                )?;
            }
        }
    }
    catalog.recordings.sort_unstable_by(|a, b| {
        b.started
            .cmp(&a.started)
            .then_with(|| b.number.cmp(&a.number))
    });
    Ok(catalog)
}

fn collect_segments(
    catalog: &mut Catalog,
    folder: &Path,
    id: &str,
    session: &Session,
    offset: impl Fn(u64) -> Option<u64>,
    recovered: bool,
) -> Result<()> {
    let fallback = if recovered {
        OutputFormat::Wav
    } else {
        serde_json::from_value(session.config["format"].clone()).unwrap_or_default()
    };
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".complete.json"))
            .and_then(|s| s.parse::<u64>().ok())
        else {
            continue;
        };
        if name != format!("{number:06}.complete.json").as_str() {
            continue;
        }
        let path = entry.path();
        let item = (|| -> Result<Recording> {
            let proof: Completion = read_json(&path)?;
            let format = proof.format.unwrap_or(fallback);
            ensure!(
                number > 0
                    && proof.frames > 0
                    && (1..=4).contains(&proof.channels.len())
                    && proof.channels.iter().all(|ch| (1..=8).contains(ch)),
                "録音の確定記録が不正です"
            );
            let format = validate_complete(folder, number, &proof.channels, proof.frames, format)?;
            let started = offset(number)
                .and_then(|frames| i64::try_from(frames / RATE).ok())
                .and_then(TimeDelta::try_seconds)
                .and_then(|offset| session.started.checked_add_signed(offset))
                .unwrap_or(session.started);
            let tracks = (1..=proof.channels.len())
                .map(|index| {
                    let label = session
                        .slots
                        .get(index - 1)
                        .and_then(|&slot| session.config["tracks"][slot]["label"].as_str())
                        .map_or_else(|| format!("トラック{index}"), str::to_owned);
                    let path =
                        crate::storage::track_path(folder, number, index - 1, format.extension());
                    Track {
                        number: index,
                        label,
                        path,
                    }
                })
                .collect();
            Ok(Recording {
                session: id.into(),
                number,
                started,
                duration_secs: proof.frames as f64 / RATE as f64,
                recovered,
                folder: folder.into(),
                format,
                tracks,
            })
        })();
        match item {
            Ok(item) => catalog.recordings.push(item),
            Err(_) => catalog.unreadable += 1,
        }
    }
    Ok(())
}

fn decode_preview(path: &Path, format: OutputFormat, ffmpeg: &Path) -> Result<Vec<u8>> {
    let demuxer = match format {
        OutputFormat::Wav => "wav",
        OutputFormat::Flac => "flac",
        OutputFormat::Opus => "ogg",
        OutputFormat::M4a => "mov",
    };
    let mut command = Command::new(ffmpeg);
    hide_console(&mut command);
    let mut child = command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-protocol_whitelist",
            "file,pipe",
            "-f",
            demuxer,
            "-i",
        ])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-t",
            &PREVIEW_SECS.to_string(),
            "-ac",
            "2",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("試聴に使うFFmpegを起動できません")?;
    let stdout = child.stdout.take().context("試聴用の出力がありません")?;
    let reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        stdout
            .take(PREVIEW_BYTES as u64 + 1)
            .read_to_end(&mut buffer)?;
        Ok(buffer)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            result => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(result.err().map_or_else(
                    || anyhow::anyhow!("試聴用の復号が時間切れになりました"),
                    anyhow::Error::from,
                ));
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow::anyhow!("試聴の読込に失敗しました"))??;
    ensure!(
        status?.success()
            && !bytes.is_empty()
            && bytes.len() <= PREVIEW_BYTES
            && bytes.len().is_multiple_of(4),
        "試聴用の音声を読み込めませんでした"
    );
    Ok(bytes)
}

fn pcm_wave(samples: &[u8]) -> Vec<u8> {
    let length = samples.len() as u32;
    let mut wave = Vec::with_capacity(44 + samples.len());
    wave.extend(b"RIFF");
    wave.extend((36 + length).to_le_bytes());
    wave.extend(b"WAVEfmt ");
    wave.extend(16u32.to_le_bytes());
    wave.extend([1, 0, 2, 0]);
    wave.extend(48_000u32.to_le_bytes());
    wave.extend(192_000u32.to_le_bytes());
    wave.extend([4, 0, 16, 0]);
    wave.extend(b"data");
    wave.extend(length.to_le_bytes());
    wave.extend(samples);
    wave
}

#[cfg(windows)]
fn play_wave(wave: &[u8]) -> Result<()> {
    use windows::{
        Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC},
        core::PCWSTR,
    };
    // 同期呼出しの間、WAVバッファを保持する。UIは専用スレッドから呼び出す。
    ensure!(
        unsafe {
            PlaySoundW(
                PCWSTR(wave.as_ptr().cast()),
                None,
                SND_MEMORY | SND_NODEFAULT | SND_SYNC,
            )
        }
        .as_bool(),
        "音声出力を開始できませんでした"
    );
    Ok(())
}

#[cfg(not(windows))]
fn play_wave(_: &[u8]) -> Result<()> {
    anyhow::bail!("試聴は Windows 11 で利用してください")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::SegmentWriter;

    #[test]
    fn catalog_groups_complete_tracks_and_uses_segment_time_across_midnight() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("sample");
        fs::create_dir(&dir)?;
        fs::write(
            dir.join("session.json"),
            r#"{"started":"2026-12-02T23:59:59+09:00","slots":[0,2],"config":{"tracks":[{"label":"マイク1"},{},{"label":"スピーカー1"}]}}"#,
        )?;
        let mut writer =
            SegmentWriter::new(&dir, 1, vec![1, 2], OutputFormat::Wav, Path::new("ffmpeg"))?;
        writer.write(&[vec![0.25; 16], vec![0.5; 32]])?;
        writer.finish(false)?;
        fs::write(
            dir.join("timeline.jsonl"),
            r#"{"segment":1,"action":{"Keep":{"start":96000,"end":96016}}}"#,
        )?;
        fs::write(dir.join("000002_track1.wav.partial"), b"pending")?;
        let catalog = list(root.path())?;
        let item = &catalog.recordings[0];
        assert_eq!(catalog.recordings.len(), 1);
        assert_eq!(item.tracks[1].label, "スピーカー1");
        assert!(item.matches_time(Some("2026-12-03".parse()?), Some(0)));
        let other = root.path().join("other");
        fs::create_dir(&other)?;
        for name in [
            "session.json",
            "000001.complete.json",
            "000001_track1.wav",
            "000001_track2.wav",
        ] {
            fs::copy(dir.join(name), other.join(name))?;
        }
        let selected = list_selected(root.path(), Some(std::slice::from_ref(&dir)))?;
        assert_eq!(selected.recordings.len(), 1);
        assert_eq!(selected.recordings[0].folder, dir);
        let mut next = SegmentWriter::new(
            &other,
            2,
            vec![1, 2],
            OutputFormat::Wav,
            Path::new("ffmpeg"),
        )?;
        next.write(&[vec![0.25; 16], vec![0.5; 32]])?;
        next.finish(false)?;
        assert_eq!(
            list_selected(root.path(), Some(&[dir.clone(), other]))?
                .recordings
                .len(),
            3
        );
        fs::remove_file(&item.tracks[1].path)?;
        assert_eq!(list(root.path())?.recordings.len(), 2);
        let catalog = list_selected(root.path(), Some(&[dir]))?;
        assert!(catalog.recordings.is_empty());
        assert_eq!(catalog.unreadable, 1);
        Ok(())
    }

    #[test]
    #[ignore = "固定FFmpegで全保存形式を復号する"]
    fn preview_decodes_all_output_formats() -> Result<()> {
        let root = tempfile::tempdir()?;
        let ffmpeg = std::env::var_os("TALKRECORDER_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("runtime/ffmpeg/bin/ffmpeg.exe"));
        for (index, format) in [
            OutputFormat::Wav,
            OutputFormat::M4a,
            OutputFormat::Opus,
            OutputFormat::Flac,
        ]
        .into_iter()
        .enumerate()
        {
            let number = index as u64 + 1;
            let mut writer = SegmentWriter::new(root.path(), number, vec![1], format, &ffmpeg)?;
            let samples = (0..RATE)
                .map(|frame| (frame as f32 * 0.06).sin() * 0.2)
                .collect();
            writer.write(&[samples])?;
            writer.finish(false)?;
            let path = root
                .path()
                .join(format!("{number:06}_track1.{}", format.extension()));
            let bytes = decode_preview(&path, format, &ffmpeg)?;
            assert_eq!(bytes.len(), RATE as usize * 4, "{format:?}");
            assert!(bytes.iter().any(|&value| value != 0));
        }
        Ok(())
    }

    #[test]
    fn preview_wave_wraps_stereo_samples() {
        let wav = pcm_wave(&[0, 1, 2, 3]);
        assert_eq!(wav.len(), 48);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[40..], &[4, 0, 0, 0, 0, 1, 2, 3]);
    }
}
