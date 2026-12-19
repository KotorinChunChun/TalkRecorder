//! ファイルの種類、JSON の書式、録音の整合性に関する共通処理。
//! 上書き可否・確定順・失敗時の一時ファイルの扱いは各呼出元が決める。
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn ensure_plain_dir(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        !is_link(&meta) && meta.is_dir(),
        "通常のフォルダーではありません: {}",
        path.display()
    );
    Ok(())
}
pub(crate) fn ensure_plain_file(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        !is_link(&meta) && meta.is_file(),
        "通常のファイルではありません: {}",
        path.display()
    );
    Ok(())
}
pub(crate) fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

pub(crate) fn has_plain_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            ensure_plain_file(path)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    ensure_plain_file(path)?;
    ensure!(
        fs::metadata(path)?.len() <= MAX_JSON_BYTES,
        "JSON が大きすぎます: {}",
        path.display()
    );
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("JSON を読めません: {}", path.display()))
}

pub(crate) fn write_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let suffix = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = path
        .file_name()
        .context("保存ファイル名がありません")?
        .to_string_lossy();
    let temporary = path.with_file_name(format!("{name}.{}.{suffix}.partial", std::process::id()));
    write_new_json(&temporary, value)?;
    fs::rename(temporary, path)?;
    Ok(())
}

pub(crate) fn write_new_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let file = OpenOptions::new().write(true).create_new(true).open(path)?;
    sync_json(file, value)
}

pub(crate) fn sync_json(mut file: File, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

// 録音済みの内部記録と互換の FNV-1a。ファイルを一括で読み込まない。
pub(crate) fn fnv64(mut file: impl Read) -> Result<u64> {
    let mut hash = 0xcbf29ce484222325u64;
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        for &byte in &buffer[..n] {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_is_independent_of_read_boundaries() -> Result<()> {
        let reader = (&b"he"[..]).chain(&b"llo"[..]);
        assert_eq!(fnv64(reader)?, 0xa430d84680aabd0b);
        assert_eq!(fnv64(&b""[..])?, 0xcbf29ce484222325);
        Ok(())
    }

    #[test]
    fn metadata_is_synced_with_a_newline_and_never_overwritten_by_create() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("part.json");
        assert!(!has_plain_file(&file)?);
        write_new_json(&file, &vec![1])?;
        assert!(write_new_json(&file, &vec![2]).is_err());
        assert_eq!(fs::read(&file)?, b"[\n  1\n]\n");
        assert!(has_plain_file(dir.path()).is_err());
        Ok(())
    }
}
