use std::{collections::HashMap, path::Path};

use anyhow::{Context, Result, ensure};
use talk_recorder::{config::Config, recordings};

pub(super) fn run(args: &[String], path: &Path) -> Result<()> {
    let mut list = false;
    let mut preview = false;
    let mut options = HashMap::new();
    let mut arguments = args.iter().map(String::as_str);
    while let Some(flag) = arguments.next() {
        match flag {
            "--recording-list" if !list => list = true,
            "--recording-preview" if !preview => preview = true,
            "--config" | "--date" | "--hour" | "--session" | "--segment" | "--track" => {
                let value = arguments
                    .next()
                    .filter(|s| !s.starts_with("--"))
                    .with_context(|| format!("{flag} の値を指定してください"))?;
                ensure!(
                    options.insert(flag, value).is_none(),
                    "オプションが重複しています: {flag}"
                );
            }
            _ => anyhow::bail!("録音一覧や試聴に使用できないオプションです: {flag}"),
        }
    }
    ensure!(
        options.contains_key("--config"),
        "--config で使用する設定ファイルを指定してください"
    );
    ensure!(
        list != preview,
        "一覧と試聴はどちらか一方を指定してください"
    );
    let config = Config::load(path)?;
    if list {
        ensure!(
            options
                .keys()
                .all(|flag| matches!(*flag, "--config" | "--date" | "--hour")),
            "録音一覧では --date と --hour で絞り込めます"
        );
        let date = options
            .get("--date")
            .map(|s| s.parse())
            .transpose()
            .context("日付は YYYY-MM-DD で指定してください")?;
        let hour: Option<u32> = options.get("--hour").map(|s| s.parse()).transpose()?;
        ensure!(
            hour.is_none_or(|hour| hour < 24),
            "時間帯は0〜23で指定してください"
        );
        let mut catalog = recordings::list(&config.output_dir)?;
        catalog
            .recordings
            .retain(|item| item.matches_time(date, hour));
        println!("{}", serde_json::to_string_pretty(&catalog)?);
    } else {
        ensure!(
            options.len() == 4
                && ["--session", "--segment", "--track"]
                    .iter()
                    .all(|flag| options.contains_key(flag)),
            "試聴に --session、--segment、--track を指定してください"
        );
        let session = options["--session"];
        let number: u64 = options["--segment"].parse()?;
        let track: usize = options["--track"].parse()?;
        let catalog = recordings::list(&config.output_dir)?;
        let item = catalog
            .recordings
            .iter()
            .find(|item| item.session == session && item.number == number)
            .context("指定した確定済みの録音がありません")?;
        item.preview(track, &config.ffmpeg_path)?;
    }
    Ok(())
}
