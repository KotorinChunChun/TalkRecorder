//! 保存済みの機器形式を使うのは録音時のみ。プレビューは現在の選択を使う。
use crate::{
    capture::{self, DeviceInfo},
    config::{Config, TrackSettings},
};
use anyhow::{Context, Result};
use std::{
    borrow::Cow,
    fs::{self, OpenOptions},
    path::Path,
};

fn resolve<'a>(track: &TrackSettings, available: &'a [DeviceInfo]) -> Option<Cow<'a, DeviceInfo>> {
    available
        .iter()
        .find(|d| d.id == track.device_id && d.kind == track.kind)
        .map(Cow::Borrowed)
        .or_else(|| {
            DeviceInfo::configured_application(track.kind, &track.device_id).map(Cow::Owned)
        })
}

pub(crate) fn preview_selection(config: &Config, devices: &[DeviceInfo]) -> Vec<(usize, String)> {
    config
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.enabled && resolve(track, devices).is_some())
        .map(|(slot, track)| (slot, track.device_id.clone()))
        .collect()
}

pub(super) fn preview_devices(
    config: &Config,
    available: &[DeviceInfo],
) -> (Vec<usize>, Vec<DeviceInfo>) {
    config
        .tracks
        .iter()
        .enumerate()
        .filter(|(_, track)| track.enabled)
        .filter_map(|(slot, track)| {
            resolve(track, available)
                .map(|device| device.into_owned())
                .map(|device| (slot, device))
        })
        .unzip()
}

pub(super) fn select_devices(
    config: &Config,
    available: &[DeviceInfo],
) -> Result<(Vec<usize>, Vec<DeviceInfo>)> {
    let cached: Vec<DeviceInfo> = match fs::read(config.output_dir.join("device-formats.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("デバイス形式の保存記録が不正です")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![],
        Err(error) => return Err(error.into()),
    };
    let mut slots = Vec::new();
    let mut devices = Vec::new();
    for (slot, track) in config.tracks.iter().enumerate().filter(|(_, t)| t.enabled) {
        let device = resolve(track, available)
            .map(|d| d.into_owned())
            .or_else(|| {
                cached
                    .iter()
                    .find(|d| {
                        d.id == track.device_id
                            && d.kind == track.kind
                            && (1..=8).contains(&d.channels)
                            && d.sample_rate > 0
                    })
                    .cloned()
            })
            .with_context(|| {
                format!(
                    "{}は未接続で取得形式の記録もありません。一度接続した状態で開始してください",
                    track.label
                )
            })?;
        slots.push(slot);
        devices.push(device);
    }
    Ok((slots, devices))
}

pub(super) fn remember_devices(output: &Path, devices: &[DeviceInfo]) -> Result<()> {
    fs::create_dir_all(output)?;
    let path = output.join("device-formats.json");
    let mut all: Vec<DeviceInfo> = fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    for device in devices {
        all.retain(|old| old.id != device.id);
        all.insert(0, device.clone());
    }
    all.truncate(128);
    let temporary = output.join(format!(
        "device-formats-{}-{}.partial",
        std::process::id(),
        capture::qpc_100ns()
    ));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temporary)?;
    serde_json::to_writer(&mut file, &all)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)?;
    Ok(())
}
