use std::{
    fs::{self, File},
    io::{BufReader, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use serde_json::{Value, json};
use tempfile::TempPath;

use crate::{
    episodes,
    export_audio::{self, Audio},
    hud,
    params::{
        ClipParams, ConflictPolicy, DetectorParams, ExportParams, ExportedManifest, FilterParams,
        ProgressStage, VideoMetadata,
    },
    sink::{self, AudioSinkConfig, ClipSink, FramePixelFormat, SinkConfig},
    video::{
        decoder::Picture,
        frames::{write_i420, write_nv12},
        webm::{self, Video},
    },
};

const NS: i64 = 1_000_000_000;

pub fn probe_video(path: &Path) -> Result<VideoMetadata, String> {
    webm::probe_metadata(path)
}

pub fn probe_video_cancellable(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<VideoMetadata, String> {
    webm::probe_metadata_cancellable(path, cancel)
}

pub fn load_events_file(path: &Path) -> Result<Vec<Value>, String> {
    let reader = BufReader::new(File::open(path).map_err(|e| format!("{}: {e}", path.display()))?);
    let events: Vec<Value> =
        serde_json::from_reader(reader).map_err(|e| format!("{}: {e}", path.display()))?;
    for (index, item) in events.iter().enumerate() {
        if !item.is_object() || item.get("t").and_then(Value::as_f64).is_none() {
            return Err(format!(
                "{}: событие #{} должно быть объектом с числовым полем t",
                path.display(),
                index + 1
            ));
        }
    }
    Ok(events)
}

pub fn detect_events(
    path: &Path,
    start: f64,
    end: f64,
    params: &DetectorParams,
    progress: &mut dyn FnMut(ProgressStage),
    cancel: Option<&AtomicBool>,
) -> Result<Vec<Value>, String> {
    hud::detect_with(path, start, end, params, progress, cancel)
}

pub fn plan_episodes(
    events: Vec<Value>,
    start: f64,
    end: f64,
    metadata: &VideoMetadata,
    clip_params: &ClipParams,
    filter_params: &FilterParams,
) -> Result<(usize, Vec<Value>), String> {
    let selected = episodes::filter_events(events, start, end, filter_params)?;
    let count = selected.len();
    let planned = episodes::plan_with(
        selected,
        start,
        end,
        Some(metadata.duration_sec),
        clip_params,
    )?;
    Ok((count, planned))
}

pub fn render_preview(path: &Path, time_sec: f64) -> Result<(usize, usize, Vec<u8>), String> {
    webm::render_preview_frame(path, time_sec)
}

pub fn export_episodes(
    video_path: &Path,
    metadata: &VideoMetadata,
    save_dir: &Path,
    episodes: &mut [Value],
    params: &ExportParams,
    progress: &mut dyn FnMut(ProgressStage),
    cancel: Option<&AtomicBool>,
) -> Result<ExportedManifest, String> {
    params.validate()?;
    check_cancelled(cancel)?;
    if !metadata.width.is_multiple_of(2) || !metadata.height.is_multiple_of(2) {
        return Err(format!(
            "Размеры видео {}x{} должны быть чётными для кодирования H.264",
            metadata.width, metadata.height
        ));
    }
    // Fail fast if chosen encoder backend is unavailable before decoding audio.
    sink::resolve_backend(params)?;

    fs::create_dir_all(save_dir).map_err(|e| e.to_string())?;
    let staging = tempfile::Builder::new()
        .prefix(".cs2clips-export-")
        .tempdir_in(save_dir)
        .map_err(|e| e.to_string())?;

    let video_stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("replay");

    struct PlannedJob {
        episode_index: usize,
        left_ns: i64,
        right_ns: i64,
        target_path: Option<PathBuf>,
        skip_path: Option<PathBuf>,
    }

    let mut jobs = Vec::with_capacity(episodes.len());
    let mut seq = 1usize;
    let mut reserved = std::collections::HashSet::new();

    for (episode_index, episode) in episodes.iter().enumerate() {
        let window = &episode["window"];
        let left_ns = to_ns(window[0].as_f64().ok_or("отсутствует начало эпизода")?)?;
        let right_ns = to_ns(window[1].as_f64().ok_or("отсутствует конец эпизода")?)?;
        if right_ns <= left_ns {
            return Err("Пустой эпизод".into());
        }
        let resolution = resolve_output_target(
            save_dir,
            &params.filename_template,
            params.conflict_policy,
            video_stem,
            episode,
            &mut seq,
            &reserved,
        );
        match resolution {
            TargetResolution::Write(path) => {
                reserved.insert(reserve_key(&path));
                jobs.push(PlannedJob {
                    episode_index,
                    left_ns,
                    right_ns,
                    target_path: Some(path),
                    skip_path: None,
                });
            }
            TargetResolution::Skip(path) => {
                jobs.push(PlannedJob {
                    episode_index,
                    left_ns,
                    right_ns,
                    target_path: None,
                    skip_path: Some(path),
                });
            }
        }
    }

    let windows_to_export: Vec<(i64, i64)> = jobs
        .iter()
        .filter(|job| job.target_path.is_some())
        .map(|job| (job.left_ns, job.right_ns))
        .collect();

    let mut audio_buffers: Vec<Option<Audio>> = if params.include_audio
        && !windows_to_export.is_empty()
        && !metadata.audio_tracks.is_empty()
    {
        progress(ProgressStage::LoadingAudio {
            completed_clips: 0,
            total_clips: windows_to_export.len(),
        });
        export_audio::load_batch_with_progress(
            video_path,
            metadata.origin_ns,
            params.audio_track,
            &windows_to_export,
            &mut |completed_clips, total_clips| {
                progress(ProgressStage::LoadingAudio {
                    completed_clips,
                    total_clips,
                });
            },
            cancel,
        )?
    } else {
        (0..windows_to_export.len()).map(|_| None).collect()
    };

    let mut clip_paths = Vec::new();
    let mut skipped_paths = Vec::new();
    let mut audio_iter = audio_buffers.drain(..);
    let total_export = windows_to_export.len();
    let mut export_idx = 0usize;

    for job in jobs {
        check_cancelled(cancel)?;
        if let Some(skip_path) = job.skip_path {
            if let Some(name) = skip_path.file_name() {
                episodes[job.episode_index]["file"] = json!(name.to_string_lossy());
            }
            skipped_paths.push(skip_path);
            continue;
        }
        let target_path = job.target_path.expect("non-skipped job has target");
        let audio = audio_iter.next().flatten();
        let file_name = target_path
            .file_name()
            .expect("generated file name")
            .to_string_lossy()
            .into_owned();
        let temp =
            TempPath::try_from_path(staging.path().join("clip.mp4")).map_err(|e| e.to_string())?;
        export_window(
            video_path,
            metadata.origin_ns,
            &temp,
            job.left_ns,
            job.right_ns,
            metadata.fps,
            audio.as_ref(),
            params,
            &mut |clip_progress| {
                progress(ProgressStage::ExportingClip {
                    clip_index: export_idx,
                    total_clips: total_export,
                    clip_progress,
                    file_name: file_name.clone(),
                });
            },
            cancel,
        )?;
        check_cancelled(cancel)?;
        let Some(exported) = publish_path(temp, &target_path, params.conflict_policy)? else {
            episodes[job.episode_index]["file"] = json!(file_name);
            skipped_paths.push(target_path);
            export_idx += 1;
            continue;
        };
        episodes[job.episode_index]["file"] = json!(
            exported
                .file_name()
                .expect("exported file name")
                .to_string_lossy()
        );
        clip_paths.push(exported);
        export_idx += 1;
    }

    let manifest_path = if params.write_manifest {
        let existing_manifest = save_dir.join("episodes.json");
        if matches!(params.conflict_policy, ConflictPolicy::Skip)
            && clip_paths.is_empty()
            && !skipped_paths.is_empty()
            && existing_manifest.exists()
        {
            Some(existing_manifest)
        } else {
            let mut manifest = tempfile::Builder::new()
                .prefix(".cs2clips-")
                .tempfile_in(save_dir)
                .map_err(|e| e.to_string())?;
            serde_json::to_writer_pretty(
                &mut manifest,
                &json!({
                    "video": video_path,
                    "episodes": episodes,
                }),
            )
            .map_err(|e| e.to_string())?;
            manifest.flush().map_err(|e| e.to_string())?;
            Some(publish_manifest(
                manifest.into_temp_path(),
                save_dir,
                params.conflict_policy,
            )?)
        }
    } else {
        None
    };

    let event_count: usize = episodes
        .iter()
        .map(|ep| ep["deaths"].as_array().map_or(1, Vec::len))
        .sum();

    Ok(ExportedManifest {
        manifest_path,
        clip_paths,
        skipped_paths,
        event_count,
        episode_count: episodes.len(),
    })
}

enum TargetResolution {
    Write(PathBuf),
    Skip(PathBuf),
}

fn is_windows_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or(name);
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn sanitize_filename_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if trimmed.is_empty() {
        "clip".into()
    } else if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.into()
    }
}

fn strip_mp4_extension(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("mp4") => stem,
        _ => name,
    }
}

fn reserve_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn format_template(template: &str, video_stem: &str, episode: &Value, index: usize) -> String {
    let t = episode.get("t").and_then(Value::as_f64).unwrap_or(0.0);
    let victim = episode
        .get("victim")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let killer = match episode.get("killer").and_then(Value::as_str) {
        Some("не определён") | None => "unknown",
        Some(other) => other,
    };
    let padded = format!("{index:03}");
    let raw_idx = index.to_string();
    let time_tag = format!("{:.1}s", t);

    let rendered = template
        .replace("{n:03}", &padded)
        .replace("{n}", &raw_idx)
        .replace("{video}", &sanitize_filename_component(video_stem))
        .replace("{t}", &time_tag)
        .replace("{victim}", &sanitize_filename_component(victim))
        .replace("{killer}", &sanitize_filename_component(killer));
    let sanitized = sanitize_filename_component(&rendered);
    let stem = strip_mp4_extension(&sanitized);
    let stem = if stem.is_empty() {
        "clip".to_string()
    } else if is_windows_reserved_name(stem) {
        format!("_{stem}")
    } else {
        stem.to_string()
    };
    format!("{stem}.mp4")
}

fn resolve_output_target(
    output_dir: &Path,
    template: &str,
    policy: ConflictPolicy,
    video_stem: &str,
    episode: &Value,
    seq: &mut usize,
    reserved: &std::collections::HashSet<String>,
) -> TargetResolution {
    let has_counter = template.contains("{n}") || template.contains("{n:03}");
    match policy {
        ConflictPolicy::Overwrite => {
            if has_counter {
                loop {
                    let name = format_template(template, video_stem, episode, *seq);
                    *seq += 1;
                    let candidate = output_dir.join(name);
                    if !reserved.contains(&reserve_key(&candidate)) {
                        return TargetResolution::Write(candidate);
                    }
                }
            } else {
                let base = format_template(template, video_stem, episode, *seq);
                *seq += 1;
                let base_path = output_dir.join(&base);
                if !reserved.contains(&reserve_key(&base_path)) {
                    return TargetResolution::Write(base_path);
                }
                let stem = strip_mp4_extension(&base);
                let mut suffix = 2usize;
                loop {
                    let candidate = output_dir.join(format!("{stem}_{suffix:03}.mp4"));
                    suffix += 1;
                    if !reserved.contains(&reserve_key(&candidate)) {
                        return TargetResolution::Write(candidate);
                    }
                }
            }
        }
        ConflictPolicy::Skip => {
            let name = format_template(template, video_stem, episode, *seq);
            *seq += 1;
            let candidate = output_dir.join(name);
            if candidate.exists() || reserved.contains(&reserve_key(&candidate)) {
                TargetResolution::Skip(candidate)
            } else {
                TargetResolution::Write(candidate)
            }
        }
        ConflictPolicy::Increment => {
            if has_counter {
                loop {
                    let candidate_name = format_template(template, video_stem, episode, *seq);
                    *seq += 1;
                    let path = output_dir.join(candidate_name);
                    if !path.exists() && !reserved.contains(&reserve_key(&path)) {
                        return TargetResolution::Write(path);
                    }
                }
            } else {
                let base = format_template(template, video_stem, episode, *seq);
                *seq += 1;
                let base_path = output_dir.join(&base);
                if !base_path.exists() && !reserved.contains(&reserve_key(&base_path)) {
                    return TargetResolution::Write(base_path);
                }
                let stem = strip_mp4_extension(&base);
                let mut suffix = 2usize;
                loop {
                    let path = output_dir.join(format!("{stem}_{suffix:03}.mp4"));
                    suffix += 1;
                    if !path.exists() && !reserved.contains(&reserve_key(&path)) {
                        return TargetResolution::Write(path);
                    }
                }
            }
        }
    }
}

fn publish_path(
    mut temp: TempPath,
    target: &Path,
    policy: ConflictPolicy,
) -> Result<Option<PathBuf>, String> {
    if matches!(policy, ConflictPolicy::Overwrite) {
        temp.persist(target)
            .map_err(|e| format!("{}: {}", target.display(), e.error))?;
        return Ok(Some(target.to_path_buf()));
    }
    match temp.persist_noclobber(target) {
        Ok(()) => Ok(Some(target.to_path_buf())),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if matches!(policy, ConflictPolicy::Skip) {
                return Ok(None);
            }
            temp = e.path;
            let parent = target.parent().unwrap_or_else(|| Path::new("."));
            let stem = target
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("episode");
            let ext = target.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
            let mut n = 1usize;
            loop {
                let fallback = parent.join(format!("{stem}_{n:03}.{ext}"));
                n += 1;
                match temp.persist_noclobber(&fallback) {
                    Ok(()) => return Ok(Some(fallback)),
                    Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {
                        temp = err.path;
                    }
                    Err(err) => return Err(format!("{}: {}", fallback.display(), err.error)),
                }
            }
        }
        Err(e) => Err(format!("{}: {}", target.display(), e.error)),
    }
}

fn publish_manifest(
    mut temp: TempPath,
    output: &Path,
    policy: ConflictPolicy,
) -> Result<PathBuf, String> {
    if matches!(policy, ConflictPolicy::Overwrite) {
        let target = output.join("episodes.json");
        temp.persist(&target)
            .map_err(|e| format!("{}: {}", target.display(), e.error))?;
        return Ok(target);
    }
    let mut number = 1usize;
    loop {
        let name = if number == 1 {
            "episodes.json".to_string()
        } else {
            format!("episodes_{number:03}.json")
        };
        number += 1;
        let path = output.join(name);
        match temp.persist_noclobber(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => temp = e.path,
            Err(e) => return Err(format!("{}: {}", path.display(), e.error)),
        }
    }
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("Экспорт отменён".into());
    }
    Ok(())
}

pub fn to_ns(seconds: f64) -> Result<i64, String> {
    let ticks = (seconds * NS as f64).round();
    if (0.0..(i64::MAX / 2) as f64).contains(&ticks) {
        Ok(ticks as i64)
    } else {
        Err("Некорректное время эпизода".into())
    }
}

/// Compute CFR frame slot start timestamp in nanoseconds for frame `index` at `fps`.
pub(crate) fn cfr_slot_pts_ns(index: u64, fps: u32) -> i64 {
    let fps = i128::from(fps.max(1));
    ((i128::from(index) * i128::from(NS) + fps / 2) / fps) as i64
}

/// Returns `true` when the midpoint of CFR frame `index` falls strictly before `end_ns`.
pub(crate) fn cfr_slot_fits_before(index: u64, fps: u32, end_ns: i64) -> bool {
    if end_ns <= 0 {
        return false;
    }
    let fps = i128::from(fps.max(1));
    let midpoint_ns = ((2 * i128::from(index) + 1) * i128::from(NS)) / (2 * fps);
    midpoint_ns < i128::from(end_ns)
}

#[allow(clippy::too_many_arguments)]
fn export_window(
    path: &Path,
    origin_ns: i64,
    destination: &Path,
    start: i64,
    end: i64,
    source_fps: u32,
    audio: Option<&Audio>,
    params: &ExportParams,
    on_progress: &mut dyn FnMut(f32),
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let stop = end - start;
    if stop <= 0 {
        return Err("Пустой эпизод".into());
    }
    let absolute_start = origin_ns
        .checked_add(start)
        .ok_or("Переполнение времени эпизода")?;

    let (mut video, first) = match Video::open_at_keyframe(path, 8, absolute_start) {
        Ok(Some(positioned)) => positioned,
        _ => {
            let mut video = Video::open(path, 8).map_err(|e| e.to_string())?;
            let first = video
                .next_picture()
                .map_err(|e| e.to_string())?
                .ok_or("Нет кадров видео")?;
            (video, first)
        }
    };

    let (width, height) = first.dimensions();
    let out_fps = params.target_fps.unwrap_or(source_fps);
    let sink_config = SinkConfig {
        width: width as u32,
        height: height as u32,
        fps: out_fps,
        profile: params.h264_profile,
        video_bitrate_kbps: params.video_bitrate_kbps,
        audio: audio.map(|a| AudioSinkConfig {
            sample_rate: a.sample_rate,
            channels: a.channels,
            bitrate_kbps: params.audio_bitrate_kbps,
        }),
    };
    let mut sink = sink::create(destination, &sink_config, params)?;
    let pixel_format = sink.preferred_pixel_format();
    let preloaded_audio = sink.preload_audio(audio)?;
    let mut audio_cursor = if preloaded_audio {
        None
    } else {
        audio.map(|source| AudioCursor { source, index: 0 })
    };

    let mut pending = first;
    let mut previous = pending.pts_ns() - absolute_start;
    let mut frame_buf = Vec::new();
    let mut rgb_scratch = Vec::new();

    if let Some(target_fps) = params.target_fps {
        let mut frame_index = 0u64;
        while let Some(picture) = video.next_picture().map_err(|e| e.to_string())? {
            check_cancelled(cancel)?;
            let next = picture.pts_ns() - absolute_start;
            if next < previous {
                return Err("Время кадров AV1 идёт в обратном порядке".into());
            }
            previous = next;
            let interval_end = next.min(stop);
            while cfr_slot_fits_before(frame_index, target_fps, interval_end) {
                check_cancelled(cancel)?;
                let slot_start = cfr_slot_pts_ns(frame_index, target_fps);
                let slot_end = cfr_slot_pts_ns(frame_index + 1, target_fps).min(stop);
                if slot_end / 100 <= slot_start / 100 {
                    break;
                }
                write_video_sample(
                    sink.as_mut(),
                    pixel_format,
                    &mut audio_cursor,
                    &pending,
                    &mut frame_buf,
                    &mut rgb_scratch,
                    (width, height),
                    slot_start,
                    slot_end,
                )?;
                frame_index += 1;
                on_progress((slot_end as f32 / stop as f32).clamp(0.0, 1.0));
            }
            if next >= stop {
                break;
            }
            pending = picture;
        }

        while cfr_slot_fits_before(frame_index, target_fps, stop) {
            check_cancelled(cancel)?;
            let slot_start = cfr_slot_pts_ns(frame_index, target_fps);
            let slot_end = cfr_slot_pts_ns(frame_index + 1, target_fps).min(stop);
            if slot_end / 100 <= slot_start / 100 {
                break;
            }
            write_video_sample(
                sink.as_mut(),
                pixel_format,
                &mut audio_cursor,
                &pending,
                &mut frame_buf,
                &mut rgb_scratch,
                (width, height),
                slot_start,
                slot_end,
            )?;
            frame_index += 1;
        }
        if frame_index == 0 {
            write_video_sample(
                sink.as_mut(),
                pixel_format,
                &mut audio_cursor,
                &pending,
                &mut frame_buf,
                &mut rgb_scratch,
                (width, height),
                0,
                stop.max(100),
            )?;
        }
    } else {
        let mut pts = 0i64;
        while let Some(picture) = video.next_picture().map_err(|e| e.to_string())? {
            check_cancelled(cancel)?;
            let next = picture.pts_ns() - absolute_start;
            if next < previous {
                return Err("Время кадров AV1 идёт в обратном порядке".into());
            }
            previous = next;
            if next >= stop {
                break;
            }
            if next > pts && next / 100 > pts / 100 {
                write_video_sample(
                    sink.as_mut(),
                    pixel_format,
                    &mut audio_cursor,
                    &pending,
                    &mut frame_buf,
                    &mut rgb_scratch,
                    (width, height),
                    pts,
                    next,
                )?;
                pts = next;
                on_progress((pts as f32 / stop as f32).clamp(0.0, 1.0));
            }
            pending = picture;
        }

        if stop / 100 > pts / 100 {
            write_video_sample(
                sink.as_mut(),
                pixel_format,
                &mut audio_cursor,
                &pending,
                &mut frame_buf,
                &mut rgb_scratch,
                (width, height),
                pts,
                stop,
            )?;
        } else if pts == 0 {
            write_video_sample(
                sink.as_mut(),
                pixel_format,
                &mut audio_cursor,
                &pending,
                &mut frame_buf,
                &mut rgb_scratch,
                (width, height),
                0,
                stop.max(100),
            )?;
        }
    }

    if let Some(cursor) = &mut audio_cursor {
        cursor.write_until(sink.as_mut(), i64::MAX)?;
    }
    on_progress(1.0);
    sink.finish()
}

#[allow(clippy::too_many_arguments)]
fn write_video_sample(
    sink: &mut dyn ClipSink,
    format: FramePixelFormat,
    audio: &mut Option<AudioCursor<'_>>,
    picture: &Picture,
    frame_buf: &mut Vec<u8>,
    rgb_scratch: &mut Vec<u8>,
    dimensions: (usize, usize),
    pts: i64,
    next: i64,
) -> Result<(), String> {
    if picture.dimensions() != dimensions {
        return Err("Размер кадра изменился внутри эпизода".into());
    }
    if let Some(audio) = audio {
        audio.write_until(sink, pts)?;
    }
    match format {
        FramePixelFormat::Nv12 => {
            write_nv12(picture, frame_buf, rgb_scratch).map_err(|e| e.to_string())?;
        }
        FramePixelFormat::I420 => {
            write_i420(picture, frame_buf, rgb_scratch).map_err(|e| e.to_string())?;
        }
    }
    sink.write_video(frame_buf, pts, next - pts)
}

fn sample_to_ns(sample_idx: usize, sample_rate: u32) -> i64 {
    let scaled = i128::from(sample_idx as i64) * i128::from(NS);
    ((scaled + i128::from(sample_rate / 2)) / i128::from(sample_rate)) as i64
}

struct AudioCursor<'a> {
    source: &'a Audio,
    index: usize,
}

impl AudioCursor<'_> {
    fn write_until(&mut self, sink: &mut dyn ClipSink, until: i64) -> Result<(), String> {
        let channels = self.source.channels as usize;
        while self.index < self.source.pcm.len() {
            let sample_start = self.index / channels;
            let pts = sample_to_ns(sample_start, self.source.sample_rate);
            if pts > until {
                break;
            }
            let end = (self.index + channels * 1024).min(self.source.pcm.len());
            let sample_end = end / channels;
            let end_ns = sample_to_ns(sample_end, self.source.sample_rate);
            let duration_ns = (end_ns - pts).max(100);
            sink.write_audio(&self.source.pcm[self.index..end], pts, duration_ns)?;
            self.index = end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn unicode_filenames_preserve_character_boundaries_and_case_insensitive_keys() {
        let ep = json!({"victim": "Игрок1"});
        assert_eq!(format_template("{victim}", "demo", &ep, 1), "Игрок1.mp4");
        assert_eq!(strip_mp4_extension("🎬а"), "🎬а");
        assert_eq!(strip_mp4_extension("клип.Mp4"), "клип");
        assert_eq!(
            reserve_key(Path::new("Клип.mp4")),
            reserve_key(Path::new("клип.mp4"))
        );
    }

    #[test]
    fn skip_never_creates_a_copy_when_target_appears_during_export() {
        let dir = tempfile::tempdir().unwrap();
        let staged = tempfile::NamedTempFile::new_in(dir.path())
            .unwrap()
            .into_temp_path();
        let target = dir.path().join("clip.mp4");
        fs::write(&target, b"existing").unwrap();
        assert_eq!(
            publish_path(staged, &target, ConflictPolicy::Skip).unwrap(),
            None
        );
        assert_eq!(fs::read(target).unwrap(), b"existing");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn template_formats_and_sanitizes_fields() {
        let ep = json!({
            "t": 23.316,
            "victim": "Blue",
            "killer": "The:Subject/1"
        });
        let name = format_template("{video}_{n:03}_{victim}_{killer}_{t}", "demo:clip", &ep, 2);
        assert_eq!(name, "demo_clip_002_Blue_The_Subject_1_23.3s.mp4");
    }

    #[test]
    fn format_template_handles_reserved_names_case_insensitive_ext_and_unknown_killer() {
        let ep = json!({
            "t": 12.0,
            "victim": "Blue",
            "killer": "не определён"
        });
        assert_eq!(
            format_template("{video}_{killer}.MP4", "match", &ep, 1),
            "match_unknown.mp4"
        );
        assert_eq!(format_template("CON", "match", &ep, 1), "_CON.mp4");
        assert_eq!(format_template("nul.mp4", "match", &ep, 1), "_nul.mp4");
    }

    #[test]
    fn resolve_output_target_deduplicates_overwrite_and_increment_without_counter() {
        let dir = tempfile::tempdir().unwrap();
        let ep_blue = json!({"t": 10.0, "victim": "Blue", "killer": "Yellow"});
        let ep_yellow = json!({"t": 20.0, "victim": "Yellow", "killer": "Blue"});
        let ep_blue_lower = json!({"t": 30.0, "victim": "blue", "killer": "Green"});

        // Overwrite must still avoid overwriting earlier clips from the same export batch.
        let mut seq = 1usize;
        let mut reserved = HashSet::new();
        let first = resolve_output_target(
            dir.path(),
            "{video}_{victim}",
            ConflictPolicy::Overwrite,
            "match",
            &ep_blue,
            &mut seq,
            &reserved,
        );
        let TargetResolution::Write(p1) = first else {
            panic!("expected Write");
        };
        assert_eq!(p1.file_name().unwrap(), "match_Blue.mp4");
        reserved.insert(reserve_key(&p1));

        let second = resolve_output_target(
            dir.path(),
            "{video}_{victim}",
            ConflictPolicy::Overwrite,
            "match",
            &ep_blue_lower,
            &mut seq,
            &reserved,
        );
        let TargetResolution::Write(p2) = second else {
            panic!("expected Write");
        };
        assert_eq!(p2.file_name().unwrap(), "match_blue_002.mp4");

        // Increment without {n} should keep distinct names bare and only suffix collisions.
        let mut seq = 1usize;
        let mut reserved = HashSet::new();
        let r1 = resolve_output_target(
            dir.path(),
            "{video}_{victim}.MP4",
            ConflictPolicy::Increment,
            "match",
            &ep_blue,
            &mut seq,
            &reserved,
        );
        let TargetResolution::Write(q1) = r1 else {
            panic!("expected Write");
        };
        assert_eq!(q1.file_name().unwrap(), "match_Blue.mp4");
        reserved.insert(reserve_key(&q1));

        let r2 = resolve_output_target(
            dir.path(),
            "{video}_{victim}.MP4",
            ConflictPolicy::Increment,
            "match",
            &ep_yellow,
            &mut seq,
            &reserved,
        );
        let TargetResolution::Write(q2) = r2 else {
            panic!("expected Write");
        };
        assert_eq!(q2.file_name().unwrap(), "match_Yellow.mp4");
        reserved.insert(reserve_key(&q2));

        let r3 = resolve_output_target(
            dir.path(),
            "{video}_{victim}.MP4",
            ConflictPolicy::Increment,
            "match",
            &ep_blue,
            &mut seq,
            &reserved,
        );
        let TargetResolution::Write(q3) = r3 else {
            panic!("expected Write");
        };
        assert_eq!(q3.file_name().unwrap(), "match_Blue_002.mp4");
    }

    #[test]
    fn target_fps_cfr_pacing_preserves_60fps_and_resamples_accurately() {
        // 60 FPS source with 1ms WebM timestamps -> 60 FPS target must emit 1:1 (60 frames/sec).
        let mut idx = 0u64;
        let mut counts = Vec::new();
        for frame in 1..=60 {
            let end_ns = ((frame as f64) * 1000.0 / 60.0).round() as i64 * 1_000_000;
            let mut emitted = 0u64;
            while cfr_slot_fits_before(idx, 60, end_ns) {
                idx += 1;
                emitted += 1;
            }
            counts.push(emitted);
        }
        assert_eq!(idx, 60);
        assert!(counts.iter().all(|&c| c == 1));

        // 60 FPS source with 1ms timestamps -> 30 FPS target must emit 30 frames/sec (not 20).
        let mut idx = 0u64;
        for frame in 1..=60 {
            let end_ns = ((frame as f64) * 1000.0 / 60.0).round() as i64 * 1_000_000;
            while cfr_slot_fits_before(idx, 30, end_ns) {
                idx += 1;
            }
        }
        assert_eq!(idx, 30);

        // 30 FPS source with 1ms timestamps -> 60 FPS target must emit 60 frames/sec.
        let mut idx = 0u64;
        for frame in 1..=30 {
            let end_ns = ((frame as f64) * 1000.0 / 30.0).round() as i64 * 1_000_000;
            while cfr_slot_fits_before(idx, 60, end_ns) {
                idx += 1;
            }
        }
        assert_eq!(idx, 60);
        assert_eq!(cfr_slot_pts_ns(60, 60), NS);
    }
}
