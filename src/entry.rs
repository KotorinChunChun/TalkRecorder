mod capture_command;
mod options;
mod recordings_command;

use options::Command;
use talk_recorder::config::Config;

fn print_help() {
    println!(
        "TalkRecorder {}\n\
         --record --config PATH [--stop-after-secs 秒]\n\
         --preview --config PATH [--stop-after-secs 秒]\n\
         --list-devices / --list-apps\n\
         --recording-audit [--audit-details] --config PATH\n\
         --recording-list [--date YYYY-MM-DD] [--hour 0-23] --config PATH\n\
         --recording-preview --session ID --segment 番号 --track 番号 --config PATH\n\
         --write-default-config / --self-check / --check-storage / --recover / --compact-wav --config PATH\n\
         --check-denoise PLUGIN_ID --config PATH\n\
         入力確認と録音は標準入力の stop または Ctrl+C で正常停止します。",
        talk_recorder::APP_VERSION
    );
}

pub fn run(console: bool) -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--speech-worker") {
        return talk_recorder::speech::run_worker();
    }
    if console && (args.len() == 1 || args.iter().any(|arg| arg == "--help")) {
        print_help();
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--list-apps") {
        let sources = talk_recorder::capture::enumerate_applications()?;
        println!("{}", serde_json::to_string_pretty(&sources)?);
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--list-devices") {
        println!(
            "{}",
            serde_json::to_string_pretty(&talk_recorder::capture::enumerate_sources()?)?
        );
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let base = exe
        .ancestors()
        .find(|p| p.join("runtime").is_dir() && p.join("Cargo.toml").is_file())
        .map(std::path::Path::to_path_buf)
        .or_else(|| exe.parent().map(std::path::Path::to_path_buf))
        .ok_or_else(|| anyhow::anyhow!("実行ファイルのフォルダーを確認できません"))?;
    let specified_path = args
        .windows(2)
        .find(|p| p[0] == "--config")
        .map(|p| {
            if console {
                std::path::absolute(&p[1])
            } else {
                Ok(std::path::PathBuf::from(&p[1]))
            }
        })
        .transpose()?;
    std::env::set_current_dir(base)?;
    let command = options::parse(&args, console, specified_path.is_some())?;
    let path = specified_path.unwrap_or_else(talk_recorder::ui::config_path_default);
    match command {
        Command::Capture {
            preview,
            stop_after,
        } => capture_command::run(&path, preview, stop_after)?,
        Command::Recordings => recordings_command::run(&args[1..], &path)?,
        Command::Audit { details } => {
            let config = Config::load(&path)?;

            let report = talk_recorder::audit::read_report(&config.output_dir, details)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        Command::Defaults => {
            Config::default().save_atomic(&path)?;
            println!("{}", path.display());
        }
        Command::SelfCheck => {
            let config = Config::load(&path)?;
            let mut client = talk_recorder::speech::SpeechClient::spawn(&config.speech)?;
            let analysis = client.process(
                0,
                48000,
                1,
                &vec![0.; 48000],
                talk_recorder::speech::DenoiseMode::Off,
            )?;
            println!(
                "speech.cpp {}: {:?}, {} samples",
                client.version,
                analysis.state,
                analysis.samples.len()
            );
        }
        Command::Storage => {
            let config = Config::load(&path)?;
            let mut monitor = talk_recorder::disk_space::SpaceMonitor::start(
                &config.output_dir,
                config.stop_free_space_mb,
            )?;
            let reading = monitor.check_now()?;
            println!(
                "{}",
                serde_json::json!({
                    "success": reading.is_none_or(|reading| !reading.is_low()),
                    "stop_free_space_mb":config.stop_free_space_mb,
                    "available_bytes":reading.map(|reading|reading.available_bytes),
                    "recorded_audio":false
                })
            );
            if let Some(reading) = reading {
                anyhow::ensure!(!reading.is_low(), "{}", reading.message());
            }
        }
        Command::Denoise(id) => {
            let config = Config::load(&path)?;
            let mode = talk_recorder::speech::DenoiseMode::Plugin(id.to_owned());
            mode.validate()?;
            let mut client = talk_recorder::speech::SpeechClient::spawn(&config.speech)?;
            client.prepare_denoise(std::slice::from_ref(&mode))?;
            let start = std::time::Instant::now();
            client.check_denoise(
                &[mode],
                std::time::Duration::from_secs_f64(config.analysis_timeout_secs),
            )?;
            println!(
                "{}",
                serde_json::json!({"plugin":id,"success":true,"seconds":start.elapsed().as_secs_f64(),"recorded_audio":false})
            );
        }
        Command::Recover => {
            let mut config = Config::load(&path)?;
            config.auto_recover = true;
            let report = talk_recorder::maintenance::run(&config, true)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            anyhow::ensure!(
                report.errors().next().is_none(),
                "復旧できない範囲があります。元データを保持しました"
            );
        }
        Command::Compact => {
            let config = Config::load(&path)?;
            let report = talk_recorder::compact::compact_recordings(
                &config.output_dir,
                &config.ffmpeg_path,
            )?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            anyhow::ensure!(report.errors.is_empty(), "圧縮できないWAVは保持しました");
        }
        Command::Desktop { startup, origin } => talk_recorder::ui::run(path, startup, origin)?,
    }
    Ok(())
}
