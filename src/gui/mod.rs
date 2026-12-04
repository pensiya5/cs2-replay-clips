mod timeline;

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
};

use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions, Vec2};
use serde_json::{Value, json};

use crate::{
    params::{
        AppSettings, ClipParams, ConflictPolicy, EncoderBackendChoice, ExportedManifest,
        FilterMode, H264Profile, ProgressStage, VideoMetadata,
    },
    pipeline, sink,
};

use timeline::{TimelineClick, TimelineEpisode, format_time, show_timeline};

const STORAGE_SETTINGS_KEY: &str = "cs2_replay_clips_settings_v1";
const STORAGE_SAVE_DIR_KEY: &str = "cs2_replay_clips_save_dir_v1";

pub fn run(
    initial_video: Option<PathBuf>,
    initial_save_dir: Option<PathBuf>,
) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CS2 Replay Clips")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([920.0, 620.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "cs2-replay-clips",
        options,
        Box::new(move |cc| {
            Ok(Box::new(ReplayClipsApp::new(
                cc,
                initial_video,
                initial_save_dir,
            )))
        }),
    )
    .map_err(|e| format!("Не удалось запустить окно GUI: {e}"))
}

#[derive(Clone)]
struct EditableEpisode {
    enabled: bool,
    manual_window: bool,
    left: f64,
    right: f64,
    data: Value,
}

enum WorkerEvent {
    Probed {
        generation: u64,
        result: Result<VideoMetadata, String>,
    },
    HudProgress(ProgressStage),
    HudFinished {
        generation: u64,
        result: Result<Vec<Value>, String>,
    },
    PreviewLoaded {
        generation: u64,
        time_sec: f64,
        result: Result<(usize, usize, Vec<u8>), String>,
    },
    ExportProgress(ProgressStage),
    ExportFinished {
        result: Result<ExportedManifest, String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveTask {
    Idle,
    Probing,
    DetectingHud,
    Exporting,
}

struct ReplayClipsApp {
    video_path: Option<PathBuf>,
    save_dir: Option<PathBuf>,
    events_path: Option<PathBuf>,

    metadata: Option<VideoMetadata>,
    range_start: f64,
    range_end: f64,

    settings: AppSettings,
    ffmpeg_detected: Option<PathBuf>,

    raw_events: Vec<Value>,
    filtered_event_count: usize,
    episodes: Vec<EditableEpisode>,
    selected_episode: Option<usize>,

    preview_time: f64,
    preview_texture: Option<TextureHandle>,
    preview_status: Option<String>,
    preview_generation: u64,

    active_task: ActiveTask,
    probe_generation: u64,
    hud_generation: u64,
    progress_frac: f32,
    progress_text: String,
    status_message: String,
    last_error: Option<String>,
    last_export_dir: Option<PathBuf>,

    cancel_flag: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<WorkerEvent>>,
    preview_rx: Option<Receiver<WorkerEvent>>,
}

impl ReplayClipsApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        initial_video: Option<PathBuf>,
        initial_save_dir: Option<PathBuf>,
    ) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.window_fill = Color32::from_rgb(16, 19, 24);
        visuals.panel_fill = Color32::from_rgb(21, 25, 32);
        cc.egui_ctx.set_visuals(visuals);

        let settings = cc
            .storage
            .and_then(|s| s.get_string(STORAGE_SETTINGS_KEY))
            .and_then(|raw| serde_json::from_str::<AppSettings>(&raw).ok())
            .unwrap_or_default();

        let saved_dir = initial_save_dir.or_else(|| {
            cc.storage
                .and_then(|s| s.get_string(STORAGE_SAVE_DIR_KEY))
                .map(PathBuf::from)
        });

        let ffmpeg_detected = sink::detect_ffmpeg(settings.export.ffmpeg_path.as_deref());

        let mut app = Self {
            video_path: None,
            save_dir: saved_dir,
            events_path: None,
            metadata: None,
            range_start: 0.0,
            range_end: 0.0,
            settings,
            ffmpeg_detected,
            raw_events: Vec::new(),
            filtered_event_count: 0,
            episodes: Vec::new(),
            selected_episode: None,
            preview_time: 0.0,
            preview_texture: None,
            preview_status: None,
            preview_generation: 0,
            active_task: ActiveTask::Idle,
            probe_generation: 0,
            hud_generation: 0,
            progress_frac: 0.0,
            progress_text: String::new(),
            status_message: "Выберите или перетащите WebM-файл (AV1) для начала работы.".into(),
            last_error: None,
            last_export_dir: None,
            cancel_flag: None,
            rx: None,
            preview_rx: None,
        };

        if let Some(video) = initial_video {
            app.set_video_path(&cc.egui_ctx, video);
        }
        app
    }

    fn set_video_path(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.save_dir.is_none()
            && let Some(parent) = path.parent()
        {
            self.save_dir = Some(parent.join("clips"));
        }
        self.video_path = Some(path.clone());
        self.metadata = None;
        self.raw_events.clear();
        self.episodes.clear();
        self.selected_episode = None;
        self.preview_texture = None;
        self.last_error = None;
        self.start_probe(ctx, path);
    }

    fn start_probe(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.probe_generation += 1;
        let generation = self.probe_generation;
        self.active_task = ActiveTask::Probing;
        self.progress_text = "Чтение метаданных WebM…".into();
        self.progress_frac = 0.0;

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = pipeline::probe_video(&path);
            let _ = tx.send(WorkerEvent::Probed { generation, result });
            ctx.request_repaint();
        });
    }

    fn start_detect_events(&mut self, ctx: &egui::Context) {
        let Some(video_path) = self.video_path.clone() else {
            return;
        };
        if let Some(events_path) = self.events_path.clone() {
            match pipeline::load_events_file(&events_path) {
                Ok(events) => {
                    self.raw_events = events;
                    self.replan_episodes(true);
                    self.status_message = format!(
                        "Загружено событий из JSON: {} · собрано клипов: {}",
                        self.raw_events.len(),
                        self.episodes.len()
                    );
                    self.last_error = None;
                    if let Some(ep) = self.episodes.first() {
                        let t = ep.data["t"].as_f64().unwrap_or(ep.left);
                        self.request_preview(ctx, t);
                    }
                }
                Err(err) => {
                    self.last_error = Some(err);
                }
            }
            return;
        }

        if let Err(err) = self.settings.detector.validate() {
            self.last_error = Some(err);
            return;
        }

        self.hud_generation += 1;
        let generation = self.hud_generation;
        let start = self.range_start;
        let end = self.range_end;
        let detector_params = self.settings.detector.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.active_task = ActiveTask::DetectingHud;
        self.progress_frac = 0.0;
        self.progress_text = "Анализ HUD…".into();
        self.last_error = None;

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut last_tick = std::time::Instant::now();
            let result = pipeline::detect_events(
                &video_path,
                start,
                end,
                &detector_params,
                &mut |stage| {
                    if last_tick.elapsed().as_millis() >= 80 {
                        last_tick = std::time::Instant::now();
                        let _ = tx.send(WorkerEvent::HudProgress(stage));
                        ctx.request_repaint();
                    }
                },
                Some(&cancel),
            );
            let _ = tx.send(WorkerEvent::HudFinished { generation, result });
            ctx.request_repaint();
        });
    }

    fn start_export(&mut self, ctx: &egui::Context) {
        let Some(video_path) = self.video_path.clone() else {
            self.last_error = Some("Не выбран входной WebM-файл".into());
            return;
        };
        let Some(metadata) = self.metadata.clone() else {
            self.last_error = Some("Метаданные видео ещё не загружены".into());
            return;
        };
        let Some(save_dir) = self.save_dir.clone() else {
            self.last_error = Some("Не выбрана папка для сохранения".into());
            return;
        };
        if let Err(err) = self.settings.validate() {
            self.last_error = Some(err);
            return;
        }

        let mut selected: Vec<Value> = self
            .episodes
            .iter()
            .filter(|ep| ep.enabled)
            .map(|ep| {
                let mut val = ep.data.clone();
                val["window"] = json!([ep.left, ep.right]);
                val
            })
            .collect();
        if selected.is_empty() {
            self.last_error = Some("Нет выбранных клипов для экспорта".into());
            return;
        }

        let export_params = self.settings.export.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.active_task = ActiveTask::Exporting;
        self.progress_frac = 0.0;
        self.progress_text = format!("Подготовка экспорта ({} клипов)…", selected.len());
        self.last_error = None;

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut last_tick = std::time::Instant::now();
            let result = pipeline::export_episodes(
                &video_path,
                &metadata,
                &save_dir,
                &mut selected,
                &export_params,
                &mut |stage| {
                    let is_clip_done = matches!(
                        stage,
                        ProgressStage::ExportingClip { clip_progress, .. } if clip_progress >= 1.0
                    );
                    if is_clip_done || last_tick.elapsed().as_millis() >= 80 {
                        last_tick = std::time::Instant::now();
                        let _ = tx.send(WorkerEvent::ExportProgress(stage));
                        ctx.request_repaint();
                    }
                },
                Some(&cancel),
            );
            let _ = tx.send(WorkerEvent::ExportFinished { result });
            ctx.request_repaint();
        });
    }

    fn request_preview(&mut self, ctx: &egui::Context, time_sec: f64) {
        let Some(video_path) = self.video_path.clone() else {
            return;
        };
        let duration = self.metadata.as_ref().map_or(0.0, |m| m.duration_sec);
        let clamped = time_sec.clamp(0.0, duration.max(0.0));
        self.preview_time = clamped;
        self.preview_generation += 1;
        let generation = self.preview_generation;
        self.preview_status = Some(format!("Загрузка кадра {}…", format_time(clamped)));

        let (tx, rx) = mpsc::channel();
        self.preview_rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = pipeline::render_preview(&video_path, clamped);
            let _ = tx.send(WorkerEvent::PreviewLoaded {
                generation,
                time_sec: clamped,
                result,
            });
            ctx.request_repaint();
        });
    }

    fn replan_episodes(&mut self, reset_manual: bool) {
        let Some(metadata) = &self.metadata else {
            return;
        };
        if self.settings.clip.validate().is_err() || self.settings.filter.validate().is_err() {
            return;
        }
        let manual_items: Vec<EditableEpisode> = if reset_manual {
            Vec::new()
        } else {
            self.episodes
                .iter()
                .filter(|ep| ep.manual_window)
                .cloned()
                .collect()
        };

        if let Ok((count, planned)) = pipeline::plan_episodes(
            self.raw_events.clone(),
            self.range_start,
            self.range_end,
            metadata,
            &self.settings.clip,
            &self.settings.filter,
        ) {
            self.filtered_event_count = count;
            let mut rebuilt: Vec<EditableEpisode> = planned
                .into_iter()
                .map(|data| {
                    let left = data["window"][0].as_f64().unwrap_or(0.0);
                    let right = data["window"][1].as_f64().unwrap_or(0.0);
                    EditableEpisode {
                        enabled: true,
                        manual_window: false,
                        left,
                        right,
                        data,
                    }
                })
                .collect();
            rebuilt.extend(manual_items);
            rebuilt.sort_by(|a, b| a.left.total_cmp(&b.left));
            self.episodes = rebuilt;
            if self
                .selected_episode
                .is_some_and(|idx| idx >= self.episodes.len())
            {
                self.selected_episode = self.episodes.first().map(|_| 0);
            } else if self.selected_episode.is_none() && !self.episodes.is_empty() {
                self.selected_episode = Some(0);
            }
        }
    }

    fn poll_workers(&mut self, ctx: &egui::Context) {
        let events: Vec<WorkerEvent> = self
            .rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for msg in events {
            match msg {
                WorkerEvent::Probed { generation, result } => {
                    if generation != self.probe_generation {
                        continue;
                    }
                    self.active_task = ActiveTask::Idle;
                    self.cancel_flag = None;
                    match result {
                        Ok(meta) => {
                            self.range_start = 0.0;
                            self.range_end = meta.duration_sec;
                            self.status_message = format!(
                                "Загружен: {}x{}, {:.1} с, {} FPS{}",
                                meta.width,
                                meta.height,
                                meta.duration_sec,
                                meta.fps,
                                if meta.duration_estimated {
                                    " (длительность оценена)"
                                } else {
                                    ""
                                }
                            );
                            self.metadata = Some(meta);
                            self.request_preview(ctx, 0.0);
                        }
                        Err(err) => {
                            self.last_error = Some(err);
                        }
                    }
                }
                WorkerEvent::HudProgress(ProgressStage::ScanningHud {
                    current_sec,
                    start_sec,
                    end_sec,
                }) => {
                    let span = (end_sec - start_sec).max(0.001);
                    self.progress_frac = ((current_sec - start_sec) / span).clamp(0.0, 1.0) as f32;
                    self.progress_text = format!(
                        "Сканирование HUD: {} / {} ({:.0}%)",
                        format_time(current_sec),
                        format_time(end_sec),
                        self.progress_frac * 100.0
                    );
                }
                WorkerEvent::HudProgress(_) => {}
                WorkerEvent::HudFinished { generation, result } => {
                    if generation != self.hud_generation {
                        continue;
                    }
                    self.active_task = ActiveTask::Idle;
                    self.cancel_flag = None;
                    self.progress_frac = 1.0;
                    match result {
                        Ok(events) => {
                            self.raw_events = events;
                            self.replan_episodes(true);
                            self.status_message = format!(
                                "Найдено событий: {} · сформировано клипов: {}",
                                self.raw_events.len(),
                                self.episodes.len()
                            );
                            if let Some(ep) = self.episodes.first() {
                                let t = ep.data["t"].as_f64().unwrap_or(ep.left);
                                self.request_preview(ctx, t);
                            }
                        }
                        Err(err) => {
                            self.last_error = Some(err);
                        }
                    }
                }
                WorkerEvent::ExportProgress(stage) => match stage {
                    ProgressStage::LoadingAudio { total_clips, .. } => {
                        self.progress_frac = 0.05;
                        self.progress_text =
                            format!("Декодирование аудиодорожки ({total_clips} клипов)…");
                    }
                    ProgressStage::ExportingClip {
                        clip_index,
                        total_clips,
                        clip_progress,
                        file_name,
                    } => {
                        let total = total_clips.max(1) as f32;
                        self.progress_frac =
                            ((clip_index as f32 + clip_progress) / total).clamp(0.0, 1.0);
                        self.progress_text = format!(
                            "Экспорт [{}/{}] {} ({:.0}%)",
                            clip_index + 1,
                            total_clips,
                            file_name,
                            clip_progress * 100.0
                        );
                    }
                    ProgressStage::ScanningHud { .. } => {}
                },
                WorkerEvent::ExportFinished { result } => {
                    self.active_task = ActiveTask::Idle;
                    self.cancel_flag = None;
                    self.progress_frac = 1.0;
                    match result {
                        Ok(summary) => {
                            self.last_export_dir = self.save_dir.clone();
                            self.status_message = format!(
                                "Готово: экспортировано {} клипов (пропущено {}), событий: {}",
                                summary.clip_paths.len(),
                                summary.skipped_paths.len(),
                                summary.event_count
                            );
                            self.progress_text = self.status_message.clone();
                        }
                        Err(err) => {
                            self.last_error = Some(err);
                        }
                    }
                }
                WorkerEvent::PreviewLoaded { .. } => {}
            }
        }

        let preview_events: Vec<WorkerEvent> = self
            .preview_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for msg in preview_events {
            if let WorkerEvent::PreviewLoaded {
                generation,
                time_sec,
                result,
            } = msg
            {
                if generation != self.preview_generation {
                    continue;
                }
                match result {
                    Ok((w, h, rgb)) => {
                        let pixels: Vec<Color32> = rgb
                            .as_chunks::<3>()
                            .0
                            .iter()
                            .map(|c| Color32::from_rgb(c[0], c[1], c[2]))
                            .collect();
                        let image = ColorImage::new([w, h], pixels);
                        self.preview_texture =
                            Some(ctx.load_texture("frame_preview", image, TextureOptions::LINEAR));
                        self.preview_status = Some(format!("Кадр {}", format_time(time_sec)));
                    }
                    Err(err) => {
                        self.preview_status = Some(format!("Ошибка превью: {err}"));
                    }
                }
            }
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        for path in dropped {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "json" {
                self.events_path = Some(path);
                self.start_detect_events(ctx);
            } else if matches!(ext.as_str(), "webm" | "mkv") {
                self.set_video_path(ctx, path);
            }
        }
    }

    fn add_manual_clip(&mut self) {
        let Some(meta) = &self.metadata else {
            return;
        };
        let t = self.preview_time;
        let max_dur = meta.duration_sec;
        let left = (t - self.settings.clip.pre_roll_sec).max(0.0);
        let right = (t + self.settings.clip.post_roll_sec).min(max_dur);
        if right <= left {
            return;
        }
        let data = json!({
            "t": (t * 1000.0).round() / 1000.0,
            "victim": "Manual",
            "killer": "Manual",
            "confidence": 1.0,
            "manual": true,
            "deaths": [{"t": (t * 1000.0).round() / 1000.0, "manual": true}],
            "window": [left, right],
        });
        self.episodes.push(EditableEpisode {
            enabled: true,
            manual_window: true,
            left,
            right,
            data,
        });
        self.episodes.sort_by(|a, b| a.left.total_cmp(&b.left));
        if let Some(pos) = self
            .episodes
            .iter()
            .position(|e| (e.left - left).abs() < 1e-6 && (e.right - right).abs() < 1e-6)
        {
            self.selected_episode = Some(pos);
        }
    }
}

impl eframe::App for ReplayClipsApp {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if let Ok(json) = serde_json::to_string(&self.settings) {
            storage.set_string(STORAGE_SETTINGS_KEY, json);
        }
        if let Some(dir) = &self.save_dir {
            storage.set_string(STORAGE_SAVE_DIR_KEY, dir.to_string_lossy().into_owned());
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_workers(&ctx);
        self.handle_dropped_files(&ctx);

        let busy = self.active_task != ActiveTask::Idle;

        // Top bar: file pickers, metadata, and analyze action
        egui::Panel::top("top_panel").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("CS2 Replay Clips");
                ui.separator();
                if let Some(meta) = &self.metadata {
                    let audio_label = if meta.audio_tracks.is_empty() {
                        "без звука".to_string()
                    } else {
                        let a = &meta.audio_tracks[self
                            .settings
                            .export
                            .audio_track
                            .min(meta.audio_tracks.len() - 1)];
                        format!(
                            "{} {} Гц {} ch",
                            a.codec,
                            a.sample_rate.unwrap_or(0),
                            a.channels.unwrap_or(0)
                        )
                    };
                    ui.label(format!(
                        "{}x{} · {:.1} с{} · {} FPS{} · {}",
                        meta.width,
                        meta.height,
                        meta.duration_sec,
                        if meta.duration_estimated { "~" } else { "" },
                        meta.fps,
                        if meta.fps_estimated { "~" } else { "" },
                        audio_label
                    ));
                } else {
                    ui.weak("Перетащите .webm (AV1) или .json событий в окно");
                }
            });

            ui.add_space(4.0);
            egui::Grid::new("paths_grid")
                .num_columns(4)
                .spacing([8.0, 4.0])
                .show(ui, |ui| {
                    ui.label("Видео (WebM):");
                    let mut video_str = self
                        .video_path
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let resp = ui.add_sized(
                        [420.0, 22.0],
                        egui::TextEdit::singleline(&mut video_str).hint_text("Путь к .webm файлу…"),
                    );
                    if resp.lost_focus() && !video_str.trim().is_empty() {
                        let candidate = PathBuf::from(video_str.trim());
                        if self.video_path.as_ref() != Some(&candidate) && candidate.exists() {
                            self.set_video_path(&ctx, candidate);
                        }
                    }
                    if ui
                        .add_enabled(!busy, egui::Button::new("Выбрать WebM…"))
                        .clicked()
                        && let Some(picked) = rfd::FileDialog::new()
                            .add_filter("WebM / Matroska", &["webm", "mkv"])
                            .pick_file()
                    {
                        self.set_video_path(&ctx, picked);
                    }
                    if ui
                        .add_enabled(
                            !busy && self.video_path.is_some() && self.metadata.is_some(),
                            egui::Button::new(if self.events_path.is_some() {
                                "Загрузить события JSON"
                            } else {
                                "Найти моменты (HUD)"
                            }),
                        )
                        .clicked()
                    {
                        self.start_detect_events(&ctx);
                    }
                    ui.end_row();

                    ui.label("Папка вывода:");
                    let mut dir_str = self
                        .save_dir
                        .as_ref()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let dir_resp = ui.add_sized(
                        [420.0, 22.0],
                        egui::TextEdit::singleline(&mut dir_str)
                            .hint_text("Каталог для MP4 и episodes.json…"),
                    );
                    if dir_resp.changed() {
                        self.save_dir =
                            (!dir_str.trim().is_empty()).then(|| PathBuf::from(dir_str));
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Папка…")).clicked()
                        && let Some(picked) = rfd::FileDialog::new().pick_folder()
                    {
                        self.save_dir = Some(picked);
                    }
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(!busy, egui::Button::new("events.json…"))
                            .clicked()
                            && let Some(picked) = rfd::FileDialog::new()
                                .add_filter("JSON", &["json"])
                                .pick_file()
                        {
                            self.events_path = Some(picked);
                            if self.metadata.is_some() {
                                self.start_detect_events(&ctx);
                            }
                        }
                        if self.events_path.is_some() && ui.button("Авто HUD").clicked() {
                            self.events_path = None;
                        }
                    });
                    ui.end_row();
                });

            if let Some(duration_sec) = self.metadata.as_ref().map(|m| m.duration_sec) {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Отрезок анализа:");
                    let mut changed = false;
                    changed |= ui
                        .add_enabled(
                            !busy,
                            egui::DragValue::new(&mut self.range_start)
                                .speed(0.5)
                                .range(0.0..=(duration_sec - 0.1).max(0.0))
                                .suffix(" с"),
                        )
                        .changed();
                    ui.label("—");
                    changed |= ui
                        .add_enabled(
                            !busy,
                            egui::DragValue::new(&mut self.range_end)
                                .speed(0.5)
                                .range((self.range_start + 0.1).min(duration_sec)..=duration_sec)
                                .suffix(" с"),
                        )
                        .changed();
                    if ui
                        .add_enabled(!busy, egui::Button::new("Весь ролик"))
                        .clicked()
                    {
                        self.range_start = 0.0;
                        self.range_end = duration_sec;
                        changed = true;
                    }
                    if changed && !self.raw_events.is_empty() {
                        self.replan_episodes(false);
                    }
                    ui.separator();
                    if !self.raw_events.is_empty()
                        && ui.button("Сохранить events.json…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("JSON", &["json"])
                            .set_file_name("events.json")
                            .save_file()
                    {
                        match serde_json::to_string_pretty(&self.raw_events) {
                            Ok(text) => {
                                if let Err(e) = std::fs::write(&path, text) {
                                    self.last_error = Some(format!("Ошибка записи JSON: {e}"));
                                } else {
                                    self.status_message =
                                        format!("События сохранены: {}", path.display());
                                }
                            }
                            Err(e) => self.last_error = Some(e.to_string()),
                        }
                    }
                });
            }
            ui.add_space(4.0);
        });

        // Right panel: Clip parameters & export settings
        egui::Panel::right("params_panel")
            .resizable(true)
            .default_size(340.0)
            .min_size(280.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Параметры клипа");
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Стандарт (12–20с)").clicked() {
                            self.settings.clip = ClipParams::default();
                            self.settings.filter.mode = FilterMode::All;
                            self.replan_episodes(false);
                        }
                        if ui.button("Короткие (6–12с)").clicked() {
                            self.settings.clip = ClipParams {
                                pre_roll_sec: 4.5,
                                post_roll_sec: 1.5,
                                merge_enabled: true,
                                merge_gap_sec: 3.0,
                                min_duration_sec: 6.0,
                                max_duration_sec: 12.0,
                                clamp_to_range: true,
                            };
                            self.replan_episodes(false);
                        }
                        if ui.button("Только Subject").clicked() {
                            self.settings.filter.mode = FilterMode::OnlySubjectKills;
                            self.replan_episodes(false);
                        }
                    });

                    ui.separator();
                    let mut clip_changed = false;
                    ui.label("Тайминги окна");
                    clip_changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.clip.pre_roll_sec, 0.0..=30.0)
                                .text("До события (с)"),
                        )
                        .changed();
                    clip_changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.clip.post_roll_sec, 0.0..=15.0)
                                .text("После события (с)"),
                        )
                        .changed();
                    clip_changed |= ui
                        .checkbox(
                            &mut self.settings.clip.merge_enabled,
                            "Склеивать близкие события",
                        )
                        .changed();
                    if self.settings.clip.merge_enabled {
                        clip_changed |= ui
                            .add(
                                egui::Slider::new(
                                    &mut self.settings.clip.merge_gap_sec,
                                    0.5..=15.0,
                                )
                                .text("Макс. пауза (с)"),
                            )
                            .changed();
                    }
                    clip_changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.clip.min_duration_sec, 1.0..=60.0)
                                .text("Мин. длина (с)"),
                        )
                        .changed();
                    clip_changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut self.settings.clip.max_duration_sec,
                                1.0..=120.0,
                            )
                            .text("Макс. длина (с)"),
                        )
                        .changed();
                    if self.settings.clip.max_duration_sec < self.settings.clip.min_duration_sec {
                        self.settings.clip.max_duration_sec = self.settings.clip.min_duration_sec;
                    }
                    let sum_rolls =
                        self.settings.clip.pre_roll_sec + self.settings.clip.post_roll_sec;
                    if sum_rolls > self.settings.clip.max_duration_sec {
                        self.settings.clip.max_duration_sec = sum_rolls;
                    }
                    clip_changed |= ui
                        .checkbox(
                            &mut self.settings.clip.clamp_to_range,
                            "Обрезать клипы границами диапазона",
                        )
                        .changed();

                    ui.separator();
                    ui.label("Фильтр событий");
                    egui::ComboBox::from_label("Какие события")
                        .selected_text(self.settings.filter.mode.label())
                        .show_ui(ui, |ui| {
                            for mode in [
                                FilterMode::All,
                                FilterMode::OnlySubjectAny,
                                FilterMode::OnlySubjectKills,
                                FilterMode::OnlySubjectDeaths,
                                FilterMode::VictimLeft,
                                FilterMode::VictimRight,
                            ] {
                                if ui
                                    .selectable_value(
                                        &mut self.settings.filter.mode,
                                        mode,
                                        mode.label(),
                                    )
                                    .changed()
                                {
                                    clip_changed = true;
                                }
                            }
                        });
                    clip_changed |= ui
                        .add(
                            egui::Slider::new(&mut self.settings.filter.min_confidence, 0.0..=1.0)
                                .text("Мин. уверенность"),
                        )
                        .changed();

                    if clip_changed {
                        self.replan_episodes(false);
                    }

                    ui.separator();
                    ui.collapsing("Детектор HUD", |ui| {
                        ui.add(
                            egui::Slider::new(&mut self.settings.detector.sample_fps, 0.5..=8.0)
                                .step_by(0.5)
                                .text("Частота (FPS)"),
                        );
                        ui.add(
                            egui::Slider::new(&mut self.settings.detector.confirm_sec, 0.1..=1.5)
                                .text("Подтверждение (с)"),
                        );
                    });

                    ui.separator();
                    ui.label("Кодирование и вывод MP4");
                    egui::ComboBox::from_label("Энкодер")
                        .selected_text(self.settings.export.encoder.label())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.settings.export.encoder,
                                EncoderBackendChoice::Auto,
                                EncoderBackendChoice::Auto.label(),
                            );
                            #[cfg(windows)]
                            ui.selectable_value(
                                &mut self.settings.export.encoder,
                                EncoderBackendChoice::MediaFoundation,
                                EncoderBackendChoice::MediaFoundation.label(),
                            );
                            ui.selectable_value(
                                &mut self.settings.export.encoder,
                                EncoderBackendChoice::Ffmpeg,
                                EncoderBackendChoice::Ffmpeg.label(),
                            );
                            ui.selectable_value(
                                &mut self.settings.export.encoder,
                                EncoderBackendChoice::BuiltIn,
                                EncoderBackendChoice::BuiltIn.label(),
                            );
                        });
                    if let Some(ff) = &self.ffmpeg_detected {
                        ui.weak(format!("ffmpeg найден: {}", ff.display()));
                    } else {
                        ui.weak("ffmpeg в PATH не найден (доступен встроенный энкодер)");
                    }
                    if matches!(self.settings.export.encoder, EncoderBackendChoice::Ffmpeg) {
                        ui.horizontal(|ui| {
                            if ui.small_button("Выбрать ffmpeg…").clicked()
                                && let Some(picked) = rfd::FileDialog::new().pick_file()
                            {
                                self.ffmpeg_detected = sink::detect_ffmpeg(Some(&picked));
                                self.settings.export.ffmpeg_path = Some(picked);
                            }
                            if self.settings.export.ffmpeg_path.is_some()
                                && ui.small_button("Авто-PATH").clicked()
                            {
                                self.settings.export.ffmpeg_path = None;
                                self.ffmpeg_detected = sink::detect_ffmpeg(None);
                            }
                        });
                    }

                    egui::ComboBox::from_label("Профиль H.264")
                        .selected_text(self.settings.export.h264_profile.label())
                        .show_ui(ui, |ui| {
                            for p in [H264Profile::Main, H264Profile::High, H264Profile::Baseline] {
                                ui.selectable_value(
                                    &mut self.settings.export.h264_profile,
                                    p,
                                    p.label(),
                                );
                            }
                        });

                    let mut auto_bitrate = self.settings.export.video_bitrate_kbps.is_none();
                    if ui
                        .checkbox(&mut auto_bitrate, "Автобитрейт видео")
                        .changed()
                    {
                        self.settings.export.video_bitrate_kbps =
                            if auto_bitrate { None } else { Some(12_000) };
                    }
                    if let Some(kbps) = &mut self.settings.export.video_bitrate_kbps {
                        ui.add(
                            egui::DragValue::new(kbps)
                                .speed(250)
                                .range(500..=50_000)
                                .suffix(" кбит/с"),
                        );
                    }

                    let fps_label = self
                        .settings
                        .export
                        .target_fps
                        .map_or_else(|| "Исходный".to_string(), |f| format!("{f} FPS"));
                    egui::ComboBox::from_label("Целевой FPS")
                        .selected_text(fps_label)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.settings.export.target_fps,
                                None,
                                "Исходный",
                            );
                            for fps in [30, 60, 120] {
                                ui.selectable_value(
                                    &mut self.settings.export.target_fps,
                                    Some(fps),
                                    format!("{fps} FPS"),
                                );
                            }
                        });

                    ui.checkbox(
                        &mut self.settings.export.include_audio,
                        "Сохранять звук (AAC)",
                    );
                    if self.settings.export.include_audio {
                        ui.horizontal(|ui| {
                            ui.label("AAC:");
                            for br in [96, 128, 160, 192] {
                                ui.selectable_value(
                                    &mut self.settings.export.audio_bitrate_kbps,
                                    br,
                                    format!("{br}k"),
                                );
                            }
                        });
                        if let Some(meta) = &self.metadata
                            && meta.audio_tracks.len() > 1
                        {
                            egui::ComboBox::from_label("Дорожка звука")
                                .selected_text(format!("#{}", self.settings.export.audio_track + 1))
                                .show_ui(ui, |ui| {
                                    for t in &meta.audio_tracks {
                                        ui.selectable_value(
                                            &mut self.settings.export.audio_track,
                                            t.index,
                                            format!(
                                                "#{} ({}, {} Гц)",
                                                t.index + 1,
                                                t.codec,
                                                t.sample_rate.unwrap_or(0)
                                            ),
                                        );
                                    }
                                });
                        }
                    }

                    ui.label("Шаблон имени файла:");
                    ui.text_edit_singleline(&mut self.settings.export.filename_template);
                    ui.weak("Токены: {n}, {n:03}, {video}, {t}, {victim}, {killer}");

                    egui::ComboBox::from_label("Конфликт имён")
                        .selected_text(self.settings.export.conflict_policy.label())
                        .show_ui(ui, |ui| {
                            for pol in [
                                ConflictPolicy::Increment,
                                ConflictPolicy::Overwrite,
                                ConflictPolicy::Skip,
                            ] {
                                ui.selectable_value(
                                    &mut self.settings.export.conflict_policy,
                                    pol,
                                    pol.label(),
                                );
                            }
                        });
                    ui.checkbox(
                        &mut self.settings.export.write_manifest,
                        "Записывать episodes.json",
                    );

                    ui.separator();
                    ui.horizontal(|ui| {
                        if ui.button("Сброс").clicked() {
                            self.settings = AppSettings::default();
                            self.ffmpeg_detected =
                                sink::detect_ffmpeg(self.settings.export.ffmpeg_path.as_deref());
                            self.replan_episodes(false);
                        }
                        if ui.button("Сохранить пресет…").clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("JSON", &["json"])
                                .set_file_name("cs2_clips_preset.json")
                                .save_file()
                            && let Ok(text) = serde_json::to_string_pretty(&self.settings)
                        {
                            let _ = std::fs::write(path, text);
                        }
                        if ui.button("Загрузить пресет…").clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("JSON", &["json"])
                                .pick_file()
                            && let Ok(text) = std::fs::read_to_string(path)
                            && let Ok(loaded) = serde_json::from_str::<AppSettings>(&text)
                            && loaded.validate().is_ok()
                        {
                            self.settings = loaded;
                            self.ffmpeg_detected =
                                sink::detect_ffmpeg(self.settings.export.ffmpeg_path.as_deref());
                            self.replan_episodes(false);
                        }
                    });
                });
            });

        // Bottom bar: progress, errors, export button
        egui::Panel::bottom("bottom_panel").show(ui, |ui| {
            ui.add_space(4.0);
            if let Some(err) = &self.last_error {
                ui.colored_label(Color32::from_rgb(245, 95, 95), format!("Ошибка: {err}"));
            } else {
                ui.label(&self.status_message);
            }

            let enabled_count = self.episodes.iter().filter(|e| e.enabled).count();
            ui.horizontal(|ui| {
                let can_export = !busy
                    && self.metadata.is_some()
                    && self.save_dir.is_some()
                    && enabled_count > 0;
                if ui
                    .add_enabled(
                        can_export,
                        egui::Button::new(format!("Экспортировать выбранные ({enabled_count})"))
                            .min_size(Vec2::new(220.0, 28.0)),
                    )
                    .clicked()
                {
                    self.start_export(&ctx);
                }

                if busy
                    && ui.button("Отменить").clicked()
                    && let Some(flag) = &self.cancel_flag
                {
                    flag.store(true, Ordering::Relaxed);
                }

                if let Some(dir) = self.last_export_dir.as_ref().or(self.save_dir.as_ref())
                    && dir.exists()
                    && ui.button("Открыть папку").clicked()
                {
                    open_directory(dir);
                }

                if busy || self.progress_frac > 0.0 {
                    ui.add(
                        egui::ProgressBar::new(self.progress_frac)
                            .text(&self.progress_text)
                            .desired_width(ui.available_width().max(120.0)),
                    );
                }
            });
            ui.add_space(4.0);
        });

        // Central area: timeline, preview frame, and episode list
        egui::CentralPanel::default().show(ui, |ui| {
            if let Some(meta) = &self.metadata {
                let labels: Vec<String> = (0..self.episodes.len())
                    .map(|i| format!("#{}", i + 1))
                    .collect();
                let tl_eps: Vec<TimelineEpisode<'_>> = self
                    .episodes
                    .iter()
                    .enumerate()
                    .map(|(i, ep)| TimelineEpisode {
                        index: i,
                        left: ep.left,
                        right: ep.right,
                        enabled: ep.enabled,
                        selected: self.selected_episode == Some(i),
                        label: &labels[i],
                    })
                    .collect();

                if let Some(click) = show_timeline(
                    ui,
                    meta.duration_sec,
                    self.range_start,
                    self.range_end,
                    self.preview_time,
                    &self.raw_events,
                    &tl_eps,
                ) {
                    match click {
                        TimelineClick::SelectEpisode(idx, t) => {
                            self.selected_episode = Some(idx);
                            self.request_preview(&ctx, t);
                        }
                        TimelineClick::Seek(t) => {
                            self.request_preview(&ctx, t);
                        }
                    }
                }
            }

            ui.add_space(6.0);
            ui.columns(2, |cols| {
                // Left column: frame preview + selected episode controls
                cols[0].group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong("Предпросмотр кадра");
                        if let Some(status) = &self.preview_status {
                            ui.weak(status);
                        }
                    });
                    let avail = Vec2::new(ui.available_width(), 240.0);
                    if let Some(tex) = &self.preview_texture {
                        let size = tex.resolution_vec2();
                        let scale = (avail.x / size.x).min(avail.y / size.y).max(0.1);
                        ui.image((tex.id(), size * scale));
                    } else {
                        ui.allocate_ui(avail, |ui| {
                            ui.centered_and_justified(|ui| {
                                ui.weak("Нет предпросмотра");
                            });
                        });
                    }
                    if self.metadata.is_some() {
                        ui.horizontal(|ui| {
                            if ui.button("+ Добавить ручной клип здесь").clicked()
                            {
                                self.add_manual_clip();
                            }
                            if let Some(idx) = self.selected_episode
                                && let Some(ep) = self.episodes.get(idx)
                            {
                                let left = ep.left;
                                let right = ep.right;
                                let evt = ep.data.get("t").and_then(Value::as_f64).unwrap_or(left);
                                if ui.button("Начало").clicked() {
                                    self.request_preview(&ctx, left);
                                }
                                if ui.button("Событие").clicked() {
                                    self.request_preview(&ctx, evt);
                                }
                                if ui.button("Конец").clicked() {
                                    self.request_preview(&ctx, right);
                                }
                            }
                        });
                    }

                    if let Some(idx) = self.selected_episode
                        && let Some(meta) = &self.metadata
                        && let Some(ep) = self.episodes.get_mut(idx)
                    {
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.strong(format!("Клип #{}", idx + 1));
                            ui.weak(format!("({:.1} с)", ep.right - ep.left));
                            if ep.manual_window {
                                ui.weak("[ручные границы]");
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("Старт:");
                            let max_left = (ep.right - 0.5).max(0.0);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut ep.left)
                                        .speed(0.1)
                                        .range(0.0..=max_left)
                                        .suffix(" с"),
                                )
                                .changed()
                            {
                                ep.manual_window = true;
                            }
                            ui.label("Конец:");
                            let min_right = (ep.left + 0.5).min(meta.duration_sec);
                            if ui
                                .add(
                                    egui::DragValue::new(&mut ep.right)
                                        .speed(0.1)
                                        .range(min_right..=meta.duration_sec)
                                        .suffix(" с"),
                                )
                                .changed()
                            {
                                ep.manual_window = true;
                            }
                        });
                    }
                });

                // Right column: episode list
                cols[1].group(|ui| {
                    ui.horizontal(|ui| {
                        ui.strong(format!(
                            "Клипы ({}) · событий: {}",
                            self.episodes.len(),
                            self.filtered_event_count
                        ));
                        if !self.episodes.is_empty() {
                            if ui.small_button("Все").clicked() {
                                for ep in &mut self.episodes {
                                    ep.enabled = true;
                                }
                            }
                            if ui.small_button("Ни одного").clicked() {
                                for ep in &mut self.episodes {
                                    ep.enabled = false;
                                }
                            }
                            if self.episodes.iter().any(|e| e.manual_window)
                                && ui.small_button("Сбросить ручные").clicked()
                            {
                                self.replan_episodes(true);
                            }
                        }
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            let mut select_request: Option<(usize, f64)> = None;
                            let mut delete_idx: Option<usize> = None;
                            for (i, ep) in self.episodes.iter_mut().enumerate() {
                                let is_selected = self.selected_episode == Some(i);
                                let victim =
                                    ep.data.get("victim").and_then(Value::as_str).unwrap_or("—");
                                let killer =
                                    ep.data.get("killer").and_then(Value::as_str).unwrap_or("—");
                                let deaths_n = ep
                                    .data
                                    .get("deaths")
                                    .and_then(Value::as_array)
                                    .map_or(1, Vec::len);
                                let summary = format!(
                                    "#{}  {} – {} ({:.1}с) · {} ← {} (x{})",
                                    i + 1,
                                    format_time(ep.left),
                                    format_time(ep.right),
                                    ep.right - ep.left,
                                    victim,
                                    killer,
                                    deaths_n
                                );
                                ui.horizontal(|ui| {
                                    ui.checkbox(&mut ep.enabled, "");
                                    if ui.selectable_label(is_selected, summary).clicked() {
                                        let t = ep.data["t"].as_f64().unwrap_or(ep.left);
                                        select_request = Some((i, t));
                                    }
                                    if ep.manual_window && ui.small_button("x").clicked() {
                                        delete_idx = Some(i);
                                    }
                                });
                            }
                            if let Some(idx) = delete_idx {
                                self.episodes.remove(idx);
                                if self.selected_episode == Some(idx) {
                                    self.selected_episode = self.episodes.first().map(|_| 0);
                                }
                            }
                            if let Some((idx, t)) = select_request {
                                self.selected_episode = Some(idx);
                                self.request_preview(&ctx, t);
                            }
                        });
                });
            });
        });
    }
}

fn open_directory(path: &Path) {
    #[cfg(windows)]
    let _ = Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(path).spawn();
}
