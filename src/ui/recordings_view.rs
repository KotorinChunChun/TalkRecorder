use std::{
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use chrono::NaiveDate;
use eframe::egui;

use crate::recordings::{self, Catalog};

#[derive(Default)]
pub(super) struct RecordingsView {
    directory: Option<PathBuf>,
    catalog: Option<Catalog>,
    loading: Option<Receiver<anyhow::Result<Catalog>>>,
    preview: Option<Receiver<anyhow::Result<()>>>,
    message: String,
    date: Option<NaiveDate>,
    hour: Option<u32>,
    recent: Vec<PathBuf>,
    only_recent: bool,
    reload: bool,
}

impl RecordingsView {
    pub(super) fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    pub(super) fn set_recent(&mut self, folders: Vec<PathBuf>) {
        self.recent = folders;
        if self.only_recent || self.has_recent() {
            self.select_recent(false);
        }
    }

    pub(super) fn has_recent(&self) -> bool {
        !self.recent.is_empty()
    }

    pub(super) fn select_recent(&mut self, recent: bool) {
        self.only_recent = recent && self.has_recent();
        self.catalog = None;
        self.loading = None;
        self.reload = true;
    }

    fn filters(&self) -> (Option<NaiveDate>, Option<u32>) {
        if self.only_recent {
            (None, None)
        } else {
            (self.date, self.hour)
        }
    }

    pub(super) fn show(&mut self, ui: &mut egui::Ui, directory: &Path, ffmpeg: &Path) {
        let changed = self.directory.as_deref() != Some(directory);
        if changed {
            self.directory = Some(directory.into());
            self.catalog = None;
            self.loading = None;
            self.date = None;
            self.hour = None;
            self.message.clear();
        }
        if let Some(result) = completed(&self.loading) {
            self.loading = None;
            match result {
                Ok(catalog) => self.catalog = Some(catalog),
                Err(error) => self.message = format!("録音一覧を読み込めません。{error:#}"),
            }
        }
        if let Some(result) = completed(&self.preview) {
            self.preview = None;
            if let Err(error) = result {
                self.message = format!("試聴に失敗しました。{error:#}");
            }
        }
        let refresh = ui
            .horizontal(|ui| {
                if self.only_recent {
                    ui.strong("今回の録音");
                    if ui.button("元の一覧に戻る").clicked() {
                        self.select_recent(false);
                    }
                }
                let refresh = ui
                    .add_enabled(self.loading.is_none(), egui::Button::new("再読込"))
                    .clicked();
                if self.loading.is_some() {
                    ui.spinner();
                }
                if self.preview.is_some() {
                    ui.label("試聴中");
                }
                refresh
            })
            .inner;
        if changed || refresh || self.reload {
            self.reload = false;
            self.message.clear();
            let folders = self.only_recent.then(|| self.recent.clone());
            let root = folders
                .as_ref()
                .and_then(|items| items.first())
                .and_then(|path| path.parent())
                .unwrap_or(directory)
                .to_owned();
            self.loading = Some(background(ui.ctx(), move || {
                recordings::list_selected(&root, folders.as_deref())
            }));
        }
        if !self.message.is_empty() {
            ui.label(&self.message);
        }
        let Some(catalog) = &self.catalog else { return };
        if catalog.unreadable != 0 {
            ui.label(format!(
                "読み込めない確定記録・セッション {} 件",
                catalog.unreadable
            ));
        }
        if !self.only_recent {
            ui.horizontal(|ui| {
                let days: std::collections::BTreeSet<_> = catalog
                    .recordings
                    .iter()
                    .map(|item| item.started.date_naive())
                    .collect();
                egui::ComboBox::from_id_salt("recording-date")
                    .selected_text(
                        self.date
                            .map_or_else(|| "すべての日付".into(), |date| date.to_string()),
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.date, None, "すべての日付");
                        for date in days.into_iter().rev() {
                            ui.selectable_value(&mut self.date, Some(date), date.to_string());
                        }
                    });
                egui::ComboBox::from_id_salt("recording-hour")
                    .selected_text(
                        self.hour.map_or_else(
                            || "すべての時間帯".into(),
                            |hour| format!("{hour:02}時台"),
                        ),
                    )
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.hour, None, "すべての時間帯");
                        for hour in 0..24 {
                            ui.selectable_value(
                                &mut self.hour,
                                Some(hour),
                                format!("{hour:02}時台"),
                            );
                        }
                    });
            });
        }
        let (date, hour) = self.filters();
        let rows: Vec<_> = catalog
            .recordings
            .iter()
            .filter(|item| item.matches_time(date, hour))
            .collect();
        if rows.is_empty() && self.loading.is_none() {
            ui.label("条件に合う確定済みの録音がありません");
        }
        let mut play = None;
        let mut open = None;
        egui::ScrollArea::vertical().show_rows(ui, 26., rows.len(), |ui, range| {
            for index in range {
                let item = rows[index];
                ui.horizontal(|ui| {
                    ui.label(item.started.format("%Y-%m-%d %H:%M:%S").to_string());
                    ui.label(format!(
                        "区間 {}  {:.1} 秒",
                        item.number, item.duration_secs
                    ));
                    if item.recovered {
                        ui.label("復旧");
                    }
                    for track in &item.tracks {
                        let label = format!("{}を試聴", track.label);
                        let response = ui
                            .push_id(&track.path, |ui| {
                                ui.add_enabled(self.preview.is_none(), egui::Button::new(label))
                                    .on_hover_text("冒頭を最大8秒再生。右クリックでファイル操作")
                            })
                            .inner;
                        if response.clicked() {
                            play = Some((item, track.number));
                        }
                        response.context_menu(|ui| {
                            for (label, action) in [
                                ("ファイルを選択して開く", FileAction::Select),
                                ("ファイルのパスをコピー", FileAction::CopyPath),
                                ("ファイル名をコピー", FileAction::CopyName),
                            ] {
                                if ui.button(label).clicked() {
                                    ui.close();
                                    self.message =
                                        match file_target(&item.folder, &track.path, action) {
                                            Ok(FileTarget::Explorer(path)) => select_file(&path)
                                                .err()
                                                .map(|e| format!("ファイルを選択できません。{e:#}"))
                                                .unwrap_or_default(),
                                            Ok(FileTarget::Clipboard(text)) => {
                                                ui.ctx().copy_text(text);
                                                String::new()
                                            }
                                            Err(e) => format!("ファイルを確認できません。{e:#}"),
                                        };
                                }
                            }
                        });
                    }
                    if ui.button("フォルダー").clicked() {
                        open = Some(item.folder.clone());
                    }
                });
            }
        });
        if let Some((item, track)) = play {
            self.message.clear();
            let item = item.clone();
            let ffmpeg = ffmpeg.to_owned();
            self.preview = Some(background(ui.ctx(), move || item.preview(track, &ffmpeg)));
        }
        if let Some(folder) = open
            && let Err(error) = open_folder(&folder)
        {
            self.message = format!("フォルダーを開けません。{error:#}");
        }
    }
}

#[test]
fn recordings_recent_restores_filters_and_drops_stale_load() {
    let mut view = RecordingsView {
        date: NaiveDate::from_ymd_opt(2026, 1, 1),
        hour: Some(23),
        ..Default::default()
    };
    let previous = view.filters();
    view.set_recent(vec!["root/a".into(), "root/b".into()]);
    view.loading = Some(mpsc::channel().1);
    view.select_recent(true);
    assert!(view.loading.is_none() && view.reload);
    assert_eq!(view.filters(), (None, None));
    view.select_recent(false);
    assert_eq!(view.filters(), previous);
    view.set_recent(Vec::new());
    assert!(!view.has_recent());
}

#[derive(Clone, Copy)]
enum FileAction {
    Select,
    CopyPath,
    CopyName,
}

#[derive(Debug, PartialEq)]
enum FileTarget {
    Explorer(PathBuf),
    Clipboard(String),
}

fn file_target(folder: &Path, path: &Path, action: FileAction) -> anyhow::Result<FileTarget> {
    use anyhow::{Context, ensure};
    ensure!(
        path.parent() == Some(folder),
        "録音フォルダー外のファイルです"
    );
    crate::file_io::ensure_plain_dir(folder)?;
    crate::file_io::ensure_plain_file(path)?;
    let path = std::path::absolute(path)?;
    let text = match action {
        FileAction::Select => return Ok(FileTarget::Explorer(path)),
        FileAction::CopyPath => path.as_os_str(),
        FileAction::CopyName => path.file_name().context("ファイル名がありません")?,
    };
    Ok(FileTarget::Clipboard(
        text.to_str()
            .context("ファイル名を文字列に変換できません")?
            .to_owned(),
    ))
}

fn select_file(path: &Path) -> anyhow::Result<()> {
    std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(path)
        .spawn()?;
    Ok(())
}

#[test]
fn recordings_file_actions_use_exact_track_and_recheck_missing_files() -> anyhow::Result<()> {
    use std::fs;
    let root = tempfile::tempdir()?;
    let dir = root.path().join("試験 録音, 1");
    fs::create_dir(&dir)?;
    for segment in 1..=2 {
        for track in 1..=4 {
            let name = format!("{segment:06}_track{track}.wav");
            let path = dir.join(&name);
            fs::write(&path, b"test")?;
            let absolute = std::path::absolute(&path)?;
            assert_eq!(
                file_target(&dir, &path, FileAction::Select)?,
                FileTarget::Explorer(absolute.clone())
            );
            assert_eq!(
                file_target(&dir, &path, FileAction::CopyPath)?,
                FileTarget::Clipboard(absolute.display().to_string())
            );
            assert_eq!(
                file_target(&dir, &path, FileAction::CopyName)?,
                FileTarget::Clipboard(name)
            );
            assert!(file_target(root.path(), &path, FileAction::Select).is_err());
            fs::rename(&path, path.with_extension("moved"))?;
            assert!(file_target(&dir, &path, FileAction::CopyPath).is_err());
        }
    }
    Ok(())
}

fn open_folder(folder: &Path) -> anyhow::Result<()> {
    crate::file_io::ensure_plain_dir(folder)?;
    std::process::Command::new("explorer.exe")
        .arg(folder)
        .spawn()?;
    Ok(())
}

fn completed<T>(worker: &Option<Receiver<anyhow::Result<T>>>) -> Option<anyhow::Result<T>> {
    match worker.as_ref()?.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("処理が中断されました"))),
    }
}

fn background<T: Send + 'static>(
    ctx: &egui::Context,
    operation: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Receiver<anyhow::Result<T>> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let ctx = ctx.clone();
    thread::spawn(move || {
        let _ = sender.send(operation());
        ctx.request_repaint();
    });
    receiver
}
