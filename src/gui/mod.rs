mod theme;
mod timeline;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, ColorImage, TextureHandle, TextureOptions, Vec2};
use serde_json::{Value, json};

use crate::{
    cli::GuiLaunchOptions,
    episodes,
    params::{
        AppSettings, ClipParams, ConflictPolicy, EncoderBackendChoice, ExportedManifest,
        FilterMode, H264Profile, ProgressStage, VideoMetadata,
    },
    pipeline, sink,
};

use timeline::{TimelineClick, TimelineEpisode, format_time, show_timeline};

const STORAGE_SETTINGS_KEY: &str = "cs2_replay_clips_settings_v1";
const STORAGE_SAVE_DIR_KEY: &str = "cs2_replay_clips_save_dir_v1";
const PREVIEW_DRAG_DEBOUNCE: Duration = Duration::from_millis(140);

pub fn run(
    initial_video: Option<PathBuf>,
    initial_save_dir: Option<PathBuf>,
) -> Result<(), String> {
    run_with_options(GuiLaunchOptions {
        video: initial_video,
        save_dir: initial_save_dir,
        ..GuiLaunchOptions::default()
    })
}

pub fn run_with_options(options: GuiLaunchOptions) -> Result<(), String> {
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("CS2 Replay Clips")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([920.0, 620.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "cs2-replay-clips",
        native_options,
        Box::new(move |cc| Ok(Box::new(ReplayClipsApp::new(cc, options)))),
    )
    .map_err(|e| format!("Не удалось запустить окно GUI: {e}"))
}

#[derive(Clone)]
struct EditableEpisode {
    enabled: bool,
    user_created: bool,
    manual_window: bool,
    left: f64,
    right: f64,
    data: Value,
}

fn normalize_encoder(choice: EncoderBackendChoice) -> EncoderBackendChoice {
    match choice {
        #[cfg(not(windows))]
        EncoderBackendChoice::MediaFoundation => EncoderBackendChoice::Auto,
        #[cfg(not(feature = "builtin-encoder"))]
        EncoderBackendChoice::BuiltIn => EncoderBackendChoice::Auto,
        other => other,
    }
}

struct PreviewRequest {
    generation: u64,
    video_path: PathBuf,
    time_sec: f64,
}

struct PreviewQueue {
    pending: Option<PreviewRequest>,
    shutdown: bool,
}

struct PreviewWorker {
    queue: Arc<(Mutex<PreviewQueue>, Condvar)>,
}

impl PreviewWorker {
    fn spawn(ctx: egui::Context, tx: Sender<WorkerEvent>) -> Self {
        let queue = Arc::new((
            Mutex::new(PreviewQueue {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_queue = Arc::clone(&queue);
        thread::spawn(move || {
            let (lock, cvar) = &*worker_queue;
            loop {
                let req = {
                    let mut guard = match lock.lock() {
                        Ok(g) => g,
                        Err(_) => return,
                    };
                    while guard.pending.is_none() && !guard.shutdown {
                        guard = match cvar.wait(guard) {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                    }
                    if guard.shutdown {
                        return;
                    }
                    guard.pending.take()
                };
                if let Some(req) = req {
                    let result = pipeline::render_preview(&req.video_path, req.time_sec);
                    let _ = tx.send(WorkerEvent::PreviewLoaded {
                        generation: req.generation,
                        time_sec: req.time_sec,
                        result,
                    });
                    ctx.request_repaint();
                }
            }
        });
        Self { queue }
    }

    fn submit(&self, req: PreviewRequest) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut guard) = lock.lock() {
            guard.pending = Some(req);
            cvar.notify_one();
        }
    }
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            guard.pending = None;
            cvar.notify_one();
        }
    }
}

enum WorkerEvent {
    Probed {
        generation: u64,
        result: Result<VideoMetadata, String>,
    },
    HudProgress {
        generation: u64,
        stage: ProgressStage,
    },
    HudFinished {
        generation: u64,
        scanned_range: (f64, f64),
        result: Result<Vec<Value>, String>,
    },
    PreviewLoaded {
        generation: u64,
        time_sec: f64,
        result: Result<(usize, usize, Vec<u8>), String>,
    },
    ExportProgress {
        generation: u64,
        stage: ProgressStage,
    },
    ExportFinished {
        generation: u64,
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
    video_input: String,
    save_dir: Option<PathBuf>,
    events_path: Option<PathBuf>,
    pending_auto_load_events: bool,
    pending_start: Option<f64>,
    pending_end: Option<f64>,

    metadata: Option<VideoMetadata>,
    range_start: f64,
    range_end: f64,
    scanned_range: Option<(f64, f64)>,

    settings: AppSettings,
    ffmpeg_detected: Option<PathBuf>,

    raw_events: Vec<Value>,
    filtered_events: Vec<Value>,
    filtered_event_count: usize,
    episodes: Vec<EditableEpisode>,
    selected_episode: Option<usize>,

    preview_time: f64,
    preview_texture: Option<TextureHandle>,
    preview_status: Option<String>,
    preview_generation: u64,
    last_preview_dispatch: Instant,
    pending_preview_time: Option<f64>,

    active_task: ActiveTask,
    probe_generation: u64,
    hud_generation: u64,
    export_generation: u64,
    progress_frac: f32,
    progress_text: String,
    status_message: String,
    last_error: Option<String>,
    last_export_dir: Option<PathBuf>,

    cancel_flag: Option<Arc<AtomicBool>>,
    rx: Option<Receiver<WorkerEvent>>,
    preview_rx: Receiver<WorkerEvent>,
    preview_worker: PreviewWorker,
}

impl ReplayClipsApp {
    fn new(cc: &eframe::CreationContext<'_>, options: GuiLaunchOptions) -> Self {
        theme::apply(&cc.egui_ctx);

        let mut settings = options
            .settings
            .or_else(|| {
                cc.storage
                    .and_then(|s| s.get_string(STORAGE_SETTINGS_KEY))
                    .and_then(|raw| serde_json::from_str::<AppSettings>(&raw).ok())
                    .filter(|s| s.validate().is_ok())
            })
            .unwrap_or_default();
        settings.export.encoder = normalize_encoder(settings.export.encoder);

        let saved_dir = options.save_dir.or_else(|| {
            cc.storage
                .and_then(|s| s.get_string(STORAGE_SAVE_DIR_KEY))
                .map(PathBuf::from)
        });

        let ffmpeg_detected = sink::detect_ffmpeg(settings.export.ffmpeg_path.as_deref());
        let (preview_tx, preview_rx) = mpsc::channel();
        let preview_worker = PreviewWorker::spawn(cc.egui_ctx.clone(), preview_tx);
        let has_initial_events = options.events.is_some();

        let mut app = Self {
            video_path: None,
            video_input: String::new(),
            save_dir: saved_dir,
            events_path: options.events,
            pending_auto_load_events: has_initial_events,
            pending_start: options.start,
            pending_end: options.end,
            metadata: None,
            range_start: 0.0,
            range_end: 0.0,
            scanned_range: None,
            settings,
            ffmpeg_detected,
            raw_events: Vec::new(),
            filtered_events: Vec::new(),
            filtered_event_count: 0,
            episodes: Vec::new(),
            selected_episode: None,
            preview_time: 0.0,
            preview_texture: None,
            preview_status: None,
            preview_generation: 0,
            last_preview_dispatch: Instant::now() - PREVIEW_DRAG_DEBOUNCE,
            pending_preview_time: None,
            active_task: ActiveTask::Idle,
            probe_generation: 0,
            hud_generation: 0,
            export_generation: 0,
            progress_frac: 0.0,
            progress_text: String::new(),
            status_message: "Выберите или перетащите WebM-файл (AV1) для начала работы.".into(),
            last_error: None,
            last_export_dir: None,
            cancel_flag: None,
            rx: None,
            preview_rx,
            preview_worker,
        };

        if let Some(video) = options.video {
            app.set_video_path(&cc.egui_ctx, video);
        }
        app
    }

    fn set_video_path(&mut self, ctx: &egui::Context, path: PathBuf) {
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
        }
        if self.save_dir.is_none()
            && let Some(parent) = path.parent()
        {
            self.save_dir = Some(parent.join("clips"));
        }
        self.video_input = path.to_string_lossy().into_owned();
        self.video_path = Some(path.clone());
        if !self.pending_auto_load_events {
            self.events_path = None;
        }
        self.metadata = None;
        self.scanned_range = None;
        self.raw_events.clear();
        self.filtered_events.clear();
        self.filtered_event_count = 0;
        self.episodes.clear();
        self.selected_episode = None;
        self.preview_generation += 1;
        self.preview_time = 0.0;
        self.preview_texture = None;
        self.preview_status = None;
        self.pending_preview_time = None;
        self.last_error = None;
        self.start_probe(ctx, path);
    }

    fn start_probe(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.probe_generation += 1;
        let generation = self.probe_generation;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(cancel.clone());
        self.active_task = ActiveTask::Probing;
        self.progress_text = "Чтение метаданных WebM…".into();
        self.progress_frac = 0.0;

        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = pipeline::probe_video_cancellable(&path, Some(&cancel));
            let _ = tx.send(WorkerEvent::Probed { generation, result });
            ctx.request_repaint();
        });
    }

    fn select_events_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.events_path = Some(path);
        self.pending_auto_load_events = self.metadata.is_none();
        if self.pending_auto_load_events {
            self.status_message =
                "Файл событий JSON выбран. Откройте WebM для загрузки клипов.".into();
            return;
        }
        if self.active_task == ActiveTask::DetectingHud {
            if let Some(flag) = self.cancel_flag.take() {
                flag.store(true, Ordering::Relaxed);
            }
            self.rx = None;
            self.active_task = ActiveTask::Idle;
            self.progress_frac = 0.0;
        }
        self.start_detect_events(ctx);
    }

    fn start_detect_events(&mut self, ctx: &egui::Context) {
        let Some(video_path) = self.video_path.clone() else {
            return;
        };
        if let Some(events_path) = self.events_path.clone() {
            match pipeline::load_events_file(&events_path) {
                Ok(events) => {
                    self.raw_events = events;
                    self.scanned_range = None;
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
            let mut last_tick = Instant::now();
            let result = pipeline::detect_events(
                &video_path,
                start,
                end,
                &detector_params,
                &mut |stage| {
                    if last_tick.elapsed().as_millis() >= 80 {
                        last_tick = Instant::now();
                        let _ = tx.send(WorkerEvent::HudProgress { generation, stage });
                        ctx.request_repaint();
                    }
                },
                Some(&cancel),
            );
            let _ = tx.send(WorkerEvent::HudFinished {
                generation,
                scanned_range: (start, end),
                result,
            });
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

        self.export_generation += 1;
        let generation = self.export_generation;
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
            let mut last_tick = Instant::now();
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
                        last_tick = Instant::now();
                        let _ = tx.send(WorkerEvent::ExportProgress { generation, stage });
                        ctx.request_repaint();
                    }
                },
                Some(&cancel),
            );
            let _ = tx.send(WorkerEvent::ExportFinished { generation, result });
            ctx.request_repaint();
        });
    }

    fn request_preview(&mut self, ctx: &egui::Context, time_sec: f64) {
        self.pending_preview_time = None;
        self.dispatch_preview(ctx, time_sec);
    }

    fn request_preview_throttled(&mut self, ctx: &egui::Context, time_sec: f64, dragging: bool) {
        let duration = self.metadata.as_ref().map_or(0.0, |m| m.duration_sec);
        let clamped = time_sec.clamp(0.0, duration.max(0.0));
        self.preview_time = clamped;
        if !dragging || self.last_preview_dispatch.elapsed() >= PREVIEW_DRAG_DEBOUNCE {
            self.pending_preview_time = None;
            self.dispatch_preview(ctx, clamped);
        } else {
            self.pending_preview_time = Some(clamped);
            ctx.request_repaint_after(PREVIEW_DRAG_DEBOUNCE);
        }
    }

    fn flush_pending_preview(&mut self, ctx: &egui::Context) {
        if let Some(time_sec) = self.pending_preview_time
            && self.last_preview_dispatch.elapsed() >= PREVIEW_DRAG_DEBOUNCE
        {
            self.pending_preview_time = None;
            self.dispatch_preview(ctx, time_sec);
        }
    }

    fn dispatch_preview(&mut self, _ctx: &egui::Context, time_sec: f64) {
        let Some(video_path) = self.video_path.clone() else {
            return;
        };
        let duration = self.metadata.as_ref().map_or(0.0, |m| m.duration_sec);
        let clamped = time_sec.clamp(0.0, duration.max(0.0));
        self.preview_time = clamped;
        self.preview_generation += 1;
        let generation = self.preview_generation;
        self.last_preview_dispatch = Instant::now();
        self.preview_status = Some(format!("Загрузка кадра {}…", format_time(clamped)));
        self.preview_worker.submit(PreviewRequest {
            generation,
            video_path,
            time_sec: clamped,
        });
    }

    fn replan_episodes(&mut self, reset_manual: bool) {
        let Some(metadata) = &self.metadata else {
            return;
        };
        if self.settings.clip.validate().is_err() || self.settings.filter.validate().is_err() {
            return;
        }
        let user_clips: Vec<EditableEpisode> = if reset_manual {
            Vec::new()
        } else {
            self.episodes
                .iter()
                .filter(|ep| ep.user_created)
                .cloned()
                .collect()
        };
        // Multiple deaths can share a HUD timestamp. Match the first original
        // event and consume each saved edit once, even for identical JSON rows.
        let mut auto_overrides: HashMap<&Value, Vec<&EditableEpisode>> = HashMap::new();
        if !reset_manual {
            for ep in self.episodes.iter().rev().filter(|ep| !ep.user_created) {
                auto_overrides
                    .entry(&ep.data["deaths"][0])
                    .or_default()
                    .push(ep);
            }
        }

        let Ok(filtered) = episodes::filter_events(
            self.raw_events.clone(),
            self.range_start,
            self.range_end,
            &self.settings.filter,
        ) else {
            return;
        };
        let count = filtered.len();
        if let Ok(planned) = episodes::plan_with(
            filtered.clone(),
            self.range_start,
            self.range_end,
            Some(metadata.duration_sec),
            &self.settings.clip,
        ) {
            self.filtered_events = filtered;
            self.filtered_event_count = count;
            let max_dur = metadata.duration_sec;
            let mut rebuilt: Vec<EditableEpisode> = planned
                .into_iter()
                .map(|data| {
                    let mut left = data["window"][0].as_f64().unwrap_or(0.0);
                    let mut right = data["window"][1].as_f64().unwrap_or(0.0);
                    let mut enabled = true;
                    let mut manual_window = false;
                    if let Some(saved) = auto_overrides
                        .get_mut(&data["deaths"][0])
                        .and_then(Vec::pop)
                    {
                        enabled = saved.enabled;
                        if saved.manual_window {
                            let clamped_left = saved.left.clamp(0.0, max_dur);
                            let clamped_right = saved.right.clamp(0.0, max_dur);
                            if clamped_right > clamped_left {
                                left = clamped_left;
                                right = clamped_right;
                                manual_window = true;
                            }
                        }
                    }
                    EditableEpisode {
                        enabled,
                        user_created: false,
                        manual_window,
                        left,
                        right,
                        data,
                    }
                })
                .collect();
            rebuilt.extend(user_clips);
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
                            let start = self
                                .pending_start
                                .take()
                                .unwrap_or(0.0)
                                .clamp(0.0, (meta.duration_sec - 0.1).max(0.0));
                            let end = self
                                .pending_end
                                .take()
                                .unwrap_or(meta.duration_sec)
                                .clamp((start + 0.1).min(meta.duration_sec), meta.duration_sec);
                            self.range_start = start;
                            self.range_end = end;
                            if meta.audio_tracks.is_empty()
                                || self.settings.export.audio_track >= meta.audio_tracks.len()
                            {
                                self.settings.export.audio_track = 0;
                            }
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
                            if self.pending_auto_load_events && self.events_path.is_some() {
                                self.pending_auto_load_events = false;
                                self.start_detect_events(ctx);
                            } else {
                                self.request_preview(ctx, start);
                            }
                        }
                        Err(err) => {
                            self.pending_start = None;
                            self.pending_end = None;
                            self.last_error = Some(err);
                        }
                    }
                }
                WorkerEvent::HudProgress {
                    generation,
                    stage:
                        ProgressStage::ScanningHud {
                            current_sec,
                            start_sec,
                            end_sec,
                        },
                } => {
                    if generation != self.hud_generation {
                        continue;
                    }
                    let span = (end_sec - start_sec).max(0.001);
                    self.progress_frac = ((current_sec - start_sec) / span).clamp(0.0, 1.0) as f32;
                    self.progress_text = format!(
                        "Сканирование HUD: {} / {} ({:.0}%)",
                        format_time(current_sec),
                        format_time(end_sec),
                        self.progress_frac * 100.0
                    );
                }
                WorkerEvent::HudProgress { .. } => {}
                WorkerEvent::HudFinished {
                    generation,
                    scanned_range,
                    result,
                } => {
                    if generation != self.hud_generation {
                        continue;
                    }
                    self.active_task = ActiveTask::Idle;
                    self.cancel_flag = None;
                    self.progress_frac = 1.0;
                    match result {
                        Ok(events) => {
                            self.raw_events = events;
                            self.scanned_range = Some(scanned_range);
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
                WorkerEvent::ExportProgress { generation, stage } => {
                    if generation != self.export_generation {
                        continue;
                    }
                    match stage {
                        ProgressStage::LoadingAudio {
                            completed_clips,
                            total_clips,
                        } => {
                            let frac = if total_clips == 0 {
                                0.05
                            } else {
                                0.02 + 0.08 * (completed_clips as f32 / total_clips as f32)
                            };
                            self.progress_frac = frac.clamp(0.0, 0.10);
                            self.progress_text = format!(
                                "Декодирование аудиодорожки ({completed_clips}/{total_clips})…"
                            );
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
                    }
                }
                WorkerEvent::ExportFinished { generation, result } => {
                    if generation != self.export_generation {
                        continue;
                    }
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

        for msg in self.preview_rx.try_iter() {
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
        if dropped.is_empty() {
            return;
        }
        if self.active_task == ActiveTask::Exporting {
            self.last_error =
                Some("Сначала дождитесь завершения или отмените текущий экспорт".into());
            return;
        }
        let mut video_drop: Option<PathBuf> = None;
        let mut events_drop: Option<PathBuf> = None;
        for path in dropped {
            let ext = path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ext == "json" {
                events_drop = Some(path);
            } else if matches!(ext.as_str(), "webm" | "mkv") {
                video_drop = Some(path);
            }
        }
        if let Some(video) = video_drop {
            if let Some(ev) = events_drop {
                self.events_path = Some(ev);
                self.pending_auto_load_events = true;
            }
            self.set_video_path(ctx, video);
        } else if let Some(ev) = events_drop {
            self.select_events_file(ctx, ev);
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
            user_created: true,
            manual_window: true,
            left,
            right,
            data,
        });
        self.episodes.sort_by(|a, b| a.left.total_cmp(&b.left));
        if let Some(pos) = self.episodes.iter().rposition(|e| {
            e.user_created && (e.left - left).abs() < 1e-6 && (e.right - right).abs() < 1e-6
        }) {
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
        self.flush_pending_preview(&ctx);
        self.handle_dropped_files(&ctx);

        let busy = self.active_task != ActiveTask::Idle;

        // Top bar: file pickers, metadata, and analyze action
        egui::Panel::top("top_panel")
            .frame(theme::panel_frame(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.heading(
                        egui::RichText::new("CS2 Replay Clips")
                            .strong()
                            .color(theme::TEXT),
                    );
                    ui.add_space(8.0);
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
                        ui.weak(format!(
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

                ui.add_space(8.0);
                egui::Grid::new("paths_grid")
                    .num_columns(4)
                    .spacing([10.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Видео (WebM):");
                        let resp = ui.add_enabled(
                            !busy,
                            egui::TextEdit::singleline(&mut self.video_input)
                                .desired_width(420.0)
                                .hint_text("Путь к .webm файлу…"),
                        );
                        let commit_video = (resp.lost_focus()
                            || (resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))))
                            && !busy;
                        if commit_video {
                            let trimmed = self.video_input.trim().trim_matches('"').trim();
                            if !trimmed.is_empty() {
                                let candidate = PathBuf::from(trimmed);
                                if self.video_path.as_ref() != Some(&candidate) {
                                    if candidate.exists() {
                                        self.set_video_path(&ctx, candidate);
                                    } else {
                                        self.last_error = Some(format!(
                                            "Файл не найден: {}",
                                            candidate.display()
                                        ));
                                    }
                                }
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
                                theme::primary_button(if self.events_path.is_some() {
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
                            [420.0, 28.0],
                            egui::TextEdit::singleline(&mut dir_str)
                                .interactive(!busy)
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
                                self.select_events_file(&ctx, picked);
                            }
                            if self.events_path.is_some() && ui.button("Авто HUD").clicked() {
                                self.events_path = None;
                                self.pending_auto_load_events = false;
                            }
                        });
                        ui.end_row();
                    });

                if let Some(duration_sec) = self.metadata.as_ref().map(|m| m.duration_sec) {
                    ui.add_space(6.0);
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
                                    .range(
                                        (self.range_start + 0.1).min(duration_sec)..=duration_sec,
                                    )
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
                        if let Some((scan_start, scan_end)) = self.scanned_range
                            && (self.range_start + 0.5 < scan_start
                                || self.range_end > scan_end + 0.5)
                        {
                            ui.colored_label(
                                theme::ACCENT,
                                "Отрезок шире просканированного — запустите поиск HUD снова",
                            );
                        }
                        ui.add_space(8.0);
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
            });

        // Right panel: Clip parameters & export settings
        egui::Panel::right("params_panel")
            .resizable(true)
            .default_size(360.0)
            .min_size(300.0)
            .frame(theme::panel_frame(14, 12))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading("Параметры клипа");
                    ui.add_space(2.0);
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

                    ui.add_space(6.0);
                    let mut clip_changed = false;
                    theme::section_label(ui, "ТАЙМИНГИ ОКНА");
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

                    ui.add_space(6.0);
                    theme::section_label(ui, "ФИЛЬТР СОБЫТИЙ");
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

                    ui.add_space(6.0);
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

                    ui.add_space(6.0);
                    theme::section_label(ui, "КОДИРОВАНИЕ И ВЫВОД MP4");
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
                            #[cfg(feature = "builtin-encoder")]
                            ui.selectable_value(
                                &mut self.settings.export.encoder,
                                EncoderBackendChoice::BuiltIn,
                                EncoderBackendChoice::BuiltIn.label(),
                            );
                        });
                    if let Some(ff) = &self.ffmpeg_detected {
                        ui.weak(format!("ffmpeg найден: {}", ff.display()));
                    } else {
                        #[cfg(feature = "builtin-encoder")]
                        ui.weak("ffmpeg в PATH не найден (доступен встроенный энкодер)");
                        #[cfg(not(feature = "builtin-encoder"))]
                        ui.weak("ffmpeg в PATH не найден");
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

                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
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
                        {
                            match serde_json::to_string_pretty(&self.settings) {
                                Ok(text) => match std::fs::write(&path, text) {
                                    Ok(()) => {
                                        self.last_error = None;
                                        self.status_message =
                                            format!("Пресет сохранён: {}", path.display());
                                    }
                                    Err(err) => {
                                        self.last_error =
                                            Some(format!("Не удалось сохранить пресет: {err}"));
                                    }
                                },
                                Err(err) => {
                                    self.last_error =
                                        Some(format!("Ошибка сериализации пресета: {err}"));
                                }
                            }
                        }
                        if ui.button("Загрузить пресет…").clicked()
                            && let Some(path) = rfd::FileDialog::new()
                                .add_filter("JSON", &["json"])
                                .pick_file()
                        {
                            match std::fs::read_to_string(&path) {
                                Ok(text) => match serde_json::from_str::<AppSettings>(&text) {
                                    Ok(mut loaded) => {
                                        loaded.export.encoder =
                                            normalize_encoder(loaded.export.encoder);
                                        match loaded.validate() {
                                            Ok(()) => {
                                                if let Some(meta) = &self.metadata
                                                    && (meta.audio_tracks.is_empty()
                                                        || loaded.export.audio_track
                                                            >= meta.audio_tracks.len())
                                                {
                                                    loaded.export.audio_track = 0;
                                                }
                                                self.settings = loaded;
                                                self.ffmpeg_detected = sink::detect_ffmpeg(
                                                    self.settings.export.ffmpeg_path.as_deref(),
                                                );
                                                self.replan_episodes(false);
                                                self.last_error = None;
                                                self.status_message =
                                                    format!("Пресет загружен: {}", path.display());
                                            }
                                            Err(err) => {
                                                self.last_error = Some(format!(
                                                    "Некорректные параметры в пресете: {err}"
                                                ));
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        self.last_error = Some(format!(
                                            "Не удалось разобрать JSON пресета: {err}"
                                        ));
                                    }
                                },
                                Err(err) => {
                                    self.last_error =
                                        Some(format!("Не удалось прочитать пресет: {err}"));
                                }
                            }
                        }
                    });
                });
            });

        // Bottom bar: progress, errors, export button
        egui::Panel::bottom("bottom_panel")
            .frame(theme::panel_frame(14, 10))
            .show(ui, |ui| {
                if let Some(err) = &self.last_error {
                    ui.colored_label(theme::ERROR_TEXT, format!("Ошибка: {err}"));
                } else {
                    ui.weak(&self.status_message);
                }
                ui.add_space(2.0);

                let enabled_count = self.episodes.iter().filter(|e| e.enabled).count();
                ui.horizontal(|ui| {
                    let can_export = !busy
                        && self.metadata.is_some()
                        && self.save_dir.is_some()
                        && enabled_count > 0;
                    if ui
                        .add_enabled(
                            can_export,
                            theme::primary_button(format!(
                                "Экспортировать выбранные ({enabled_count})"
                            ))
                            .min_size(Vec2::new(240.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.start_export(&ctx);
                    }

                    if busy
                        && ui
                            .add(theme::danger_button("Отменить").min_size(Vec2::new(0.0, 34.0)))
                            .clicked()
                        && let Some(flag) = &self.cancel_flag
                    {
                        flag.store(true, Ordering::Relaxed);
                    }

                    if let Some(dir) = self.last_export_dir.as_ref().or(self.save_dir.as_ref())
                        && dir.exists()
                        && ui
                            .add(egui::Button::new("Открыть папку").min_size(Vec2::new(0.0, 34.0)))
                            .clicked()
                    {
                        open_directory(dir);
                    }

                    if busy || self.progress_frac > 0.0 {
                        ui.add(
                            egui::ProgressBar::new(self.progress_frac)
                                .text(
                                    egui::RichText::new(&self.progress_text)
                                        .color(Color32::WHITE)
                                        .strong(),
                                )
                                .fill(Color32::from_rgb(198, 108, 28))
                                .corner_radius(egui::CornerRadius::same(8))
                                .desired_height(34.0)
                                .desired_width(ui.available_width().max(120.0)),
                        );
                    }
                });
            });

        // Central area: timeline, preview frame, and episode list
        egui::CentralPanel::default()
            .frame(theme::panel_frame(14, 12).fill(theme::BG_WINDOW))
            .show(ui, |ui| {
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
                        &self.filtered_events,
                        &tl_eps,
                    ) {
                        match click {
                            TimelineClick::SelectEpisode(idx, t) => {
                                self.selected_episode = Some(idx);
                                self.request_preview(&ctx, t);
                            }
                            TimelineClick::Seek { time_sec, dragging } => {
                                self.request_preview_throttled(&ctx, time_sec, dragging);
                            }
                        }
                    }
                }

                ui.add_space(10.0);
                ui.columns(2, |cols| {
                    // Left column: frame preview + selected episode controls
                    theme::card().show(&mut cols[0], |ui| {
                        ui.horizontal(|ui| {
                            ui.strong("Предпросмотр кадра");
                            if let Some(status) = &self.preview_status {
                                ui.weak(status);
                            }
                        });
                        let avail = Vec2::new(ui.available_width(), 240.0);
                        if let Some(tex) = &self.preview_texture {
                            let size = tex.resolution_vec2();
                            let scale = (avail.x / size.x).min(avail.y / size.y).max(0.01);
                            ui.add(
                                egui::Image::new((tex.id(), size * scale))
                                    .corner_radius(egui::CornerRadius::same(8)),
                            );
                        } else {
                            egui::Frame::new()
                                .fill(theme::BG_INPUT)
                                .corner_radius(egui::CornerRadius::same(8))
                                .show(ui, |ui| {
                                    ui.allocate_ui(avail, |ui| {
                                        ui.centered_and_justified(|ui| {
                                            ui.weak("Нет предпросмотра");
                                        });
                                    });
                                });
                        }
                        if self.metadata.is_some() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("+ Добавить ручной клип здесь").clicked()
                                {
                                    self.add_manual_clip();
                                }
                                if let Some(idx) = self.selected_episode
                                    && let Some(ep) = self.episodes.get(idx)
                                {
                                    let left = ep.left;
                                    let right = ep.right;
                                    let evt =
                                        ep.data.get("t").and_then(Value::as_f64).unwrap_or(left);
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
                    theme::card().show(&mut cols[1], |ui| {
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
                                let mut reset_bounds_idx: Option<usize> = None;
                                for (i, ep) in self.episodes.iter_mut().enumerate() {
                                    let is_selected = self.selected_episode == Some(i);
                                    let victim = ep
                                        .data
                                        .get("victim")
                                        .and_then(Value::as_str)
                                        .unwrap_or("—");
                                    let killer = ep
                                        .data
                                        .get("killer")
                                        .and_then(Value::as_str)
                                        .unwrap_or("—");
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
                                        if ep.user_created && ui.small_button("×").clicked() {
                                            delete_idx = Some(i);
                                        } else if ep.manual_window
                                            && ui
                                                .small_button("↺")
                                                .on_hover_text("Сбросить ручные границы клипа")
                                                .clicked()
                                        {
                                            reset_bounds_idx = Some(i);
                                        }
                                    });
                                }
                                if let Some(idx) = reset_bounds_idx {
                                    if let Some(ep) = self.episodes.get_mut(idx) {
                                        ep.manual_window = false;
                                    }
                                    self.replan_episodes(false);
                                }
                                if let Some(idx) = delete_idx {
                                    self.episodes.remove(idx);
                                    self.selected_episode = match self.selected_episode {
                                        Some(sel) if sel == idx => {
                                            if self.episodes.is_empty() {
                                                None
                                            } else {
                                                Some(idx.min(self.episodes.len() - 1))
                                            }
                                        }
                                        Some(sel) if sel > idx => Some(sel - 1),
                                        other => other,
                                    };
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
    {
        let normalized = std::fs::canonicalize(path)
            .ok()
            .map(|p| {
                let s = p.to_string_lossy();
                PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
            })
            .unwrap_or_else(|| path.to_path_buf());
        let _ = Command::new("explorer").arg(normalized).spawn();
    }
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = Command::new("xdg-open").arg(path).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_deaths_keep_independent_edits_after_replanning() {
        let cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        let mut app = ReplayClipsApp::new(&cc, GuiLaunchOptions::default());
        app.metadata = Some(VideoMetadata {
            duration_sec: 60.0,
            duration_estimated: false,
            fps: 60,
            fps_estimated: false,
            width: 1920,
            height: 1080,
            codec: "V_AV1".into(),
            origin_ns: 0,
            audio_tracks: vec![],
        });
        app.range_end = 60.0;
        app.settings.clip.merge_enabled = false;
        app.raw_events = vec![
            json!({"t":23.316,"victim":"Blue"}),
            json!({"t":23.316,"victim":"Orange"}),
        ];
        app.replan_episodes(true);
        app.episodes[0].enabled = false;
        app.episodes[0].manual_window = true;
        app.episodes[0].left = 12.0;
        app.replan_episodes(false);
        assert!(!app.episodes[0].enabled);
        assert_eq!(app.episodes[0].left, 12.0);
        assert!(app.episodes[1].enabled);
        assert!(!app.episodes[1].manual_window);
    }

    #[test]
    fn events_selected_before_video_survive_video_selection() {
        let cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        let mut app = ReplayClipsApp::new(&cc, GuiLaunchOptions::default());
        let events = PathBuf::from("examples/events.json");
        app.select_events_file(&cc.egui_ctx, events.clone());
        app.set_video_path(&cc.egui_ctx, PathBuf::from("test.webm"));
        assert_eq!(app.events_path, Some(events));
        assert!(app.pending_auto_load_events);
    }
}
