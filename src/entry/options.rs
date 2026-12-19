//! 設定を読まずに操作の優先順位と引数を検査する。
#[derive(Debug, PartialEq)]
pub(super) enum Command<'a> {
    Capture {
        preview: bool,
        stop_after: Option<f64>,
    },
    Recordings,
    Audit {
        details: bool,
    },
    Defaults,
    SelfCheck,
    Storage,
    Denoise(&'a str),
    Recover,
    Compact,
    Desktop {
        startup: bool,
        origin: &'static str,
    },
}

fn check_capture_options(args: &[String]) -> anyhow::Result<()> {
    let mut args = args.iter().map(String::as_str);
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = args.next() {
        anyhow::ensure!(seen.insert(flag), "オプションが重複しています: {flag}");
        match flag {
            "--record" | "--preview" => {}
            "--config" | "--stop-after-secs" => {
                anyhow::ensure!(
                    args.next().is_some_and(|value| !value.starts_with("--")),
                    "オプションの値を指定してください: {flag}"
                );
            }
            _ => anyhow::bail!("録音や入力確認に使用できないオプションです: {flag}"),
        }
    }
    Ok(())
}

pub(super) fn parse(
    args: &[String],
    console: bool,
    has_config: bool,
) -> anyhow::Result<Command<'_>> {
    let stop_after = if let Some(index) = args.iter().position(|arg| arg == "--stop-after-secs") {
        let seconds: f64 = args
            .get(index + 1)
            .ok_or_else(|| anyhow::anyhow!("停止までの秒数を指定してください"))?
            .parse()?;
        anyhow::ensure!(
            seconds.is_finite() && (1.0..=3600.0).contains(&seconds),
            "停止までの秒数は1〜3600秒で指定してください"
        );
        Some(seconds)
    } else {
        None
    };
    let record = args.iter().any(|arg| arg == "--record");
    let preview = args.iter().any(|arg| arg == "--preview");
    if record || preview {
        anyhow::ensure!(
            console,
            "録音や入力確認は TalkRecorder-cli.exe で実行してください"
        );
        anyhow::ensure!(
            !(record && preview),
            "--record と --preview はどちらか一方を指定してください"
        );
        check_capture_options(&args[1..])?;
        anyhow::ensure!(
            has_config,
            "--config で使用する設定ファイルを指定してください"
        );
        return Ok(Command::Capture {
            preview,
            stop_after,
        });
    }
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "--recording-list" | "--recording-preview"))
    {
        anyhow::ensure!(
            console,
            "録音一覧と試聴は TalkRecorder-cli.exe で実行してください"
        );
        return Ok(Command::Recordings);
    }
    let has = |flag| args.iter().any(|arg| arg == flag);
    if has("--recording-audit") {
        return Ok(Command::Audit {
            details: has("--audit-details"),
        });
    }
    if has("--write-default-config") {
        return Ok(Command::Defaults);
    }
    if has("--self-check") {
        return Ok(Command::SelfCheck);
    }
    if has("--check-storage") {
        return Ok(Command::Storage);
    }
    if let Some(index) = args.iter().position(|arg| arg == "--check-denoise") {
        let id = args
            .get(index + 1)
            .ok_or_else(|| anyhow::anyhow!("プラグインIDを指定してください"))?;
        return Ok(Command::Denoise(id));
    }
    if has("--recover") {
        return Ok(Command::Recover);
    }
    if has("--compact-wav") {
        return Ok(Command::Compact);
    }
    anyhow::ensure!(!console, "利用できるコマンドは --help で確認してください");
    let origin = match args
        .windows(2)
        .find(|pair| pair[0] == "--launch-origin")
        .map(|pair| pair[1].as_str())
    {
        Some("host_manual") => "host_manual",
        Some("via_kotorintoys") => "via_kotorintoys",
        Some("direct_task") => "direct_task",
        _ => "standalone",
    };
    Ok(Command::Desktop {
        startup: has("--startup"),
        origin,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(options: &str) -> Vec<String> {
        std::iter::once("TalkRecorder")
            .chain(options.split_whitespace())
            .map(String::from)
            .collect()
    }

    #[test]
    fn capture_limits_and_duplicates_are_checked_before_start() {
        for limit in [1, 3600] {
            assert_eq!(
                parse(
                    &args(&format!("--preview --config x --stop-after-secs {limit}")),
                    true,
                    true
                )
                .unwrap(),
                Command::Capture {
                    preview: true,
                    stop_after: Some(f64::from(limit))
                }
            );
        }
        for flags in [
            "--record --preview",
            "--record --record",
            "--preview --config x --config y",
            "--record --stop-after-secs NaN",
            "--record --stop-after-secs 3601",
            "--record --stop-after-secs 0",
        ] {
            assert!(parse(&args(flags), true, true).is_err());
        }
        assert!(parse(&args("--record"), true, false).is_err());
        assert!(parse(&args("--record --config x"), false, true).is_err());
    }

    #[test]
    fn launch_origins_and_command_priority_are_preserved() {
        assert_eq!(
            parse(&args("--startup --launch-origin other"), false, false).unwrap(),
            Command::Desktop {
                startup: true,
                origin: "standalone"
            }
        );
        assert_eq!(
            parse(
                &args("--startup --launch-origin via_kotorintoys"),
                false,
                false
            )
            .unwrap(),
            Command::Desktop {
                startup: true,
                origin: "via_kotorintoys"
            }
        );
        assert_eq!(
            parse(&args("--recover --check-storage"), true, false).unwrap(),
            Command::Storage
        );
        assert_eq!(
            parse(&args("--audit-details --recording-audit"), true, false).unwrap(),
            Command::Audit { details: true }
        );
        assert!(parse(&args("--check-denoise"), true, false).is_err());
    }
}
