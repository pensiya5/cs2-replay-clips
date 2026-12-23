use std::{
    ffi::OsString,
    io::{self, Write},
    path::PathBuf,
};

use crate::{
    params::{
        AppSettings, ConflictPolicy, EncoderBackendChoice, FilterMode, H264Profile, ProgressStage,
    },
    pipeline,
};

pub const USAGE: &str = "\
cs2-replay-clips --video FILE.webm --save-dir DIR [OPTIONS]

Основные параметры:
  --video FILE.webm         Входной WebM (AV1)
  --save-dir DIR            Папка для сохранения MP4 и episodes.json
  --events FILE.json        Готовые события смерти вместо детектора HUD
  --start SEC               Начало отрезка в секундах (по умолчанию 0)
  --end SEC                 Конец отрезка в секундах (по умолчанию до конца)
  --gui                     Запустить графический интерфейс

Параметры клипа:
  --pre-roll SEC            Секунд до события (по умолчанию 10)
  --post-roll SEC           Секунд после события (по умолчанию 2)
  --merge-gap SEC           Макс. пауза для склейки событий (по умолчанию 5)
  --no-merge                Не склеивать соседние события
  --min-duration SEC        Минимальная длина клипа (по умолчанию 12)
  --max-duration SEC        Максимальная длина клипа (по умолчанию 20)
  --no-clamp                Разрешить добор pre/post-roll за пределы --start/--end

Детектор HUD и фильтры:
  --sample-fps FPS          Частота анализа HUD (по умолчанию 2)
  --confirm-sec SEC         Задержка подтверждения исчезновения (по умолчанию 0.4)
  --filter MODE             all | subject | subject-kills | subject-deaths | left | right
  --min-confidence VAL      Минимальная уверенность события (0.0..1.0)

Кодирование и вывод:
  --encoder BACKEND         auto | ffmpeg | builtin | mf (на Windows)
  --ffmpeg PATH             Путь к исполняемому файлу ffmpeg
  --profile PROFILE         baseline | main | high (по умолчанию main)
  --video-bitrate KBPS      Битрейт видео в кбит/с (по умолчанию авто)
  --fps FPS                 Целевой FPS (по умолчанию исходный)
  --no-audio                Отключить звук в выходных MP4
  --audio-bitrate KBPS      Битрейт AAC в кбит/с (по умолчанию 128)
  --audio-track INDEX       Номер аудиодорожки (с 0)
  --template PATTERN        Шаблон имени ({n}, {n:03}, {video}, {t}, {victim}, {killer})
  --overwrite               Перезаписывать существующие файлы
  --skip-existing           Пропускать существующие файлы
  --no-manifest             Не создавать episodes.json
  -h, --help                Показать справку
  -V, --version             Показать версию";

#[derive(Debug, Default)]
pub struct GuiLaunchOptions {
    pub video: Option<PathBuf>,
    pub save_dir: Option<PathBuf>,
    pub events: Option<PathBuf>,
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub settings: Option<AppSettings>,
}

pub enum CliAction {
    Exit,
    LaunchGui(Box<GuiLaunchOptions>),
}

#[derive(Debug)]
struct ParsedArgs {
    help: bool,
    version: bool,
    launch_gui: bool,
    path: Option<PathBuf>,
    output: Option<PathBuf>,
    events_path: Option<PathBuf>,
    start: f64,
    start_explicit: bool,
    end: Option<f64>,
    settings: AppSettings,
    settings_modified: bool,
}

fn parse_args(args: impl Iterator<Item = OsString>) -> Result<ParsedArgs, String> {
    let mut path: Option<PathBuf> = None;
    let mut output: Option<PathBuf> = None;
    let mut events_path: Option<PathBuf> = None;
    let mut start = 0.0_f64;
    let mut start_explicit = false;
    let mut end: Option<f64> = None;
    let mut launch_gui = false;
    let mut settings = AppSettings::default();
    let mut settings_modified = false;

    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        let Some(arg_str) = arg.to_str() else {
            return Err(format!("Неизвестный параметр {}", arg.to_string_lossy()));
        };
        let (flag_str, inline_value) = if arg_str.starts_with("--") {
            match arg_str.split_once('=') {
                Some((flag, val)) => (flag, Some(OsString::from(val))),
                None => (arg_str, None),
            }
        } else {
            (arg_str, None)
        };
        match flag_str {
            "--help" | "-h" => {
                if inline_value.is_some() {
                    return Err(format!("Параметр {flag_str} не принимает значение"));
                }
                return Ok(ParsedArgs {
                    help: true,
                    version: false,
                    launch_gui: false,
                    path: None,
                    output: None,
                    events_path: None,
                    start: 0.0,
                    start_explicit: false,
                    end: None,
                    settings,
                    settings_modified: false,
                });
            }
            "--version" | "-V" => {
                if inline_value.is_some() {
                    return Err(format!("Параметр {flag_str} не принимает значение"));
                }
                return Ok(ParsedArgs {
                    help: false,
                    version: true,
                    launch_gui: false,
                    path: None,
                    output: None,
                    events_path: None,
                    start: 0.0,
                    start_explicit: false,
                    end: None,
                    settings,
                    settings_modified: false,
                });
            }
            "--gui" | "--no-merge" | "--no-clamp" | "--no-audio" | "--overwrite"
            | "--skip-existing" | "--no-manifest" => {
                if inline_value.is_some() {
                    return Err(format!("Параметр {flag_str} не принимает значение"));
                }
                match flag_str {
                    "--gui" => launch_gui = true,
                    "--no-merge" => {
                        settings.clip.merge_enabled = false;
                        settings_modified = true;
                    }
                    "--no-clamp" => {
                        settings.clip.clamp_to_range = false;
                        settings_modified = true;
                    }
                    "--no-audio" => {
                        settings.export.include_audio = false;
                        settings_modified = true;
                    }
                    "--overwrite" => {
                        settings.export.conflict_policy = ConflictPolicy::Overwrite;
                        settings_modified = true;
                    }
                    "--skip-existing" => {
                        settings.export.conflict_policy = ConflictPolicy::Skip;
                        settings_modified = true;
                    }
                    "--no-manifest" => {
                        settings.export.write_manifest = false;
                        settings_modified = true;
                    }
                    _ => unreachable!(),
                }
                continue;
            }
            "--video" | "--save-dir" | "--events" | "--start" | "--end" | "--pre-roll"
            | "--post-roll" | "--merge-gap" | "--min-duration" | "--max-duration"
            | "--sample-fps" | "--confirm-sec" | "--filter" | "--min-confidence" | "--encoder"
            | "--ffmpeg" | "--profile" | "--video-bitrate" | "--fps" | "--audio-bitrate"
            | "--audio-track" | "--template" => {}
            _ => return Err(format!("Неизвестный параметр {flag_str}")),
        }

        let value = match inline_value {
            Some(val) => val,
            None => args
                .next()
                .filter(|v| {
                    !v.to_str()
                        .is_some_and(|s| s.starts_with("--") || matches!(s, "-h" | "-V"))
                })
                .ok_or_else(|| format!("Для {flag_str} нужно значение"))?,
        };
        if value.is_empty() {
            return Err(format!("Для {flag_str} нужно значение"));
        }
        match flag_str {
            "--video" => path = Some(PathBuf::from(value)),
            "--save-dir" => output = Some(PathBuf::from(value)),
            "--events" => events_path = Some(PathBuf::from(value)),
            "--start" => {
                start = parse_f64(&value, flag_str)?;
                start_explicit = true;
            }
            "--end" => end = Some(parse_f64(&value, flag_str)?),
            "--pre-roll" => {
                settings.clip.pre_roll_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--post-roll" => {
                settings.clip.post_roll_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--merge-gap" => {
                settings.clip.merge_enabled = true;
                settings.clip.merge_gap_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--min-duration" => {
                settings.clip.min_duration_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--max-duration" => {
                settings.clip.max_duration_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--sample-fps" => {
                settings.detector.sample_fps = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--confirm-sec" => {
                settings.detector.confirm_sec = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--filter" => {
                settings.filter.mode = parse_filter(&value)?;
                settings_modified = true;
            }
            "--min-confidence" => {
                settings.filter.min_confidence = parse_f64(&value, flag_str)?;
                settings_modified = true;
            }
            "--encoder" => {
                settings.export.encoder = parse_encoder(&value)?;
                settings_modified = true;
            }
            "--ffmpeg" => {
                settings.export.ffmpeg_path = Some(PathBuf::from(value));
                settings_modified = true;
            }
            "--profile" => {
                settings.export.h264_profile = parse_profile(&value)?;
                settings_modified = true;
            }
            "--video-bitrate" => {
                settings.export.video_bitrate_kbps = Some(parse_u32(&value, flag_str)?);
                settings_modified = true;
            }
            "--fps" => {
                settings.export.target_fps = Some(parse_u32(&value, flag_str)?);
                settings_modified = true;
            }
            "--audio-bitrate" => {
                settings.export.audio_bitrate_kbps = parse_u32(&value, flag_str)?;
                settings_modified = true;
            }
            "--audio-track" => {
                settings.export.audio_track = parse_u32(&value, flag_str)? as usize;
                settings_modified = true;
            }
            "--template" => {
                settings.export.filename_template = value
                    .to_str()
                    .ok_or("Некорректный шаблон имени")?
                    .to_string();
                settings_modified = true;
            }
            _ => return Err(format!("Неизвестный параметр {flag_str}")),
        }
    }

    Ok(ParsedArgs {
        help: false,
        version: false,
        launch_gui,
        path,
        output,
        events_path,
        start,
        start_explicit,
        end,
        settings,
        settings_modified,
    })
}

fn print_progress_line(line: &str, last_len: &mut usize) {
    let char_len = line.chars().count();
    let pad = last_len.saturating_sub(char_len);
    print!("\r{line}{}", " ".repeat(pad));
    let _ = io::stdout().flush();
    *last_len = char_len;
}

pub fn run(args: impl Iterator<Item = OsString>) -> Result<CliAction, String> {
    let parsed = parse_args(args)?;
    if parsed.help {
        println!("{USAGE}");
        return Ok(CliAction::Exit);
    }
    if parsed.version {
        println!("cs2-replay-clips {}", env!("CARGO_PKG_VERSION"));
        return Ok(CliAction::Exit);
    }
    if parsed.launch_gui {
        if parsed.settings_modified {
            parsed.settings.validate()?;
        }
        return Ok(CliAction::LaunchGui(Box::new(GuiLaunchOptions {
            video: parsed.path,
            save_dir: parsed.output,
            events: parsed.events_path,
            start: parsed.start_explicit.then_some(parsed.start),
            end: parsed.end,
            settings: parsed.settings_modified.then_some(parsed.settings),
        })));
    }

    parsed.settings.validate()?;
    let path = parsed.path.ok_or(USAGE)?;
    let output = parsed.output.ok_or(USAGE)?;
    let metadata = pipeline::probe_video(&path)?;
    let duration = metadata.duration_sec;
    let start = parsed.start;
    let end = parsed.end.unwrap_or(duration);
    if !(0.0 <= start && start < end && end <= duration + 1e-3) {
        return Err(format!(
            "Нужен диапазон 0 <= start < end <= {duration:.6} с"
        ));
    }
    let end = end.min(duration);

    let events = if let Some(file) = parsed.events_path {
        pipeline::load_events_file(&file)?
    } else {
        println!("Ищу смерти по HUD…");
        let mut last_pct = usize::MAX;
        let mut last_len = 0usize;
        let result = pipeline::detect_events(
            &path,
            start,
            end,
            &parsed.settings.detector,
            &mut |stage| {
                if let ProgressStage::ScanningHud {
                    current_sec,
                    start_sec,
                    end_sec,
                } = stage
                {
                    let span = (end_sec - start_sec).max(0.001);
                    let pct =
                        (((current_sec - start_sec) / span) * 100.0).clamp(0.0, 100.0) as usize;
                    if pct / 10 != last_pct / 10 {
                        last_pct = pct;
                        print_progress_line(&format!("Сканирование HUD: {pct}%"), &mut last_len);
                    }
                }
            },
            None,
        );
        if last_len > 0 {
            if result.is_ok() {
                print_progress_line("Сканирование HUD: 100%", &mut last_len);
            }
            println!();
        }
        result?
    };

    let (count, mut episodes) = pipeline::plan_episodes(
        events,
        start,
        end,
        &metadata,
        &parsed.settings.clip,
        &parsed.settings.filter,
    )?;

    let mut export_line_len = 0usize;
    let export_result = pipeline::export_episodes(
        &path,
        &metadata,
        &output,
        &mut episodes,
        &parsed.settings.export,
        &mut |stage| match stage {
            ProgressStage::LoadingAudio {
                completed_clips,
                total_clips,
            } => {
                print_progress_line(
                    &format!("Декодирование аудио: {completed_clips}/{total_clips}"),
                    &mut export_line_len,
                );
            }
            ProgressStage::ExportingClip {
                clip_index,
                total_clips,
                clip_progress,
                file_name,
            } => {
                let pct = (clip_progress * 100.0).round() as u32;
                print_progress_line(
                    &format!(
                        "Экспорт [{}/{}] {}: {}%",
                        clip_index + 1,
                        total_clips,
                        file_name,
                        pct
                    ),
                    &mut export_line_len,
                );
            }
            ProgressStage::ScanningHud { .. } => {}
        },
        None,
    );
    if export_line_len > 0 {
        println!();
    }
    let summary = export_result?;

    for path in &summary.clip_paths {
        println!("{}", path.display());
    }
    for path in &summary.skipped_paths {
        println!("Пропущен (уже существует): {}", path.display());
    }
    let manifest_label = summary
        .manifest_path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "без манифеста".into());
    println!(
        "Смертей {count} · клипов {} · {}",
        summary.episode_count, manifest_label
    );
    Ok(CliAction::Exit)
}

fn parse_f64(value: &OsString, flag: &str) -> Result<f64, String> {
    value
        .to_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|x| x.is_finite())
        .ok_or_else(|| format!("Некорректное число для {flag}: {value:?}"))
}

fn parse_u32(value: &OsString, flag: &str) -> Result<u32, String> {
    value
        .to_str()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| format!("Некорректное целое число для {flag}: {value:?}"))
}

fn parse_filter(value: &OsString) -> Result<FilterMode, String> {
    match value.to_str() {
        Some("all") => Ok(FilterMode::All),
        Some("subject") => Ok(FilterMode::OnlySubjectAny),
        Some("subject-kills") => Ok(FilterMode::OnlySubjectKills),
        Some("subject-deaths") => Ok(FilterMode::OnlySubjectDeaths),
        Some("left") => Ok(FilterMode::VictimLeft),
        Some("right") => Ok(FilterMode::VictimRight),
        _ => Err(format!("Неизвестный фильтр {value:?}")),
    }
}

fn parse_encoder(value: &OsString) -> Result<EncoderBackendChoice, String> {
    match value.to_str() {
        Some("auto") => Ok(EncoderBackendChoice::Auto),
        Some("mf") | Some("media-foundation") => Ok(EncoderBackendChoice::MediaFoundation),
        Some("ffmpeg") => Ok(EncoderBackendChoice::Ffmpeg),
        Some("builtin") => Ok(EncoderBackendChoice::BuiltIn),
        _ => Err(format!("Неизвестный энкодер {value:?}")),
    }
}

fn parse_profile(value: &OsString) -> Result<H264Profile, String> {
    match value.to_str() {
        Some("baseline") => Ok(H264Profile::Baseline),
        Some("main") => Ok(H264Profile::Main),
        Some("high") => Ok(H264Profile::High),
        _ => Err(format!("Неизвестный профиль H.264 {value:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_args(items: &[&str]) -> impl Iterator<Item = OsString> {
        items
            .iter()
            .map(OsString::from)
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn parses_clip_and_export_flags() {
        let parsed = parse_args(os_args(&[
            "--video",
            "match.webm",
            "--save-dir",
            "out",
            "--pre-roll",
            "6.5",
            "--post-roll",
            "3.5",
            "--no-merge",
            "--min-duration",
            "8",
            "--max-duration",
            "15",
            "--no-clamp",
            "--sample-fps",
            "4",
            "--filter",
            "subject-kills",
            "--min-confidence",
            "0.75",
            "--encoder",
            "builtin",
            "--profile",
            "high",
            "--video-bitrate",
            "9000",
            "--fps",
            "60",
            "--no-audio",
            "--template",
            "{video}_{n:03}",
            "--overwrite",
            "--no-manifest",
        ]))
        .unwrap();

        assert_eq!(parsed.path, Some(PathBuf::from("match.webm")));
        assert_eq!(parsed.output, Some(PathBuf::from("out")));
        assert!(!parsed.settings.clip.merge_enabled);
        assert!(!parsed.settings.clip.clamp_to_range);
        assert_eq!(parsed.settings.clip.pre_roll_sec, 6.5);
        assert_eq!(parsed.settings.clip.post_roll_sec, 3.5);
        assert_eq!(parsed.settings.filter.mode, FilterMode::OnlySubjectKills);
        assert_eq!(
            parsed.settings.export.encoder,
            EncoderBackendChoice::BuiltIn
        );
        assert_eq!(parsed.settings.export.h264_profile, H264Profile::High);
        assert_eq!(parsed.settings.export.video_bitrate_kbps, Some(9000));
        assert_eq!(parsed.settings.export.target_fps, Some(60));
        assert!(!parsed.settings.export.include_audio);
        assert_eq!(
            parsed.settings.export.conflict_policy,
            ConflictPolicy::Overwrite
        );
        assert!(!parsed.settings.export.write_manifest);
        assert!(parsed.settings.validate().is_ok());
    }

    #[test]
    fn missing_values_do_not_consume_flags() {
        for args in [
            &["--video", "--gui"][..],
            &["--save-dir", "--overwrite"],
            &["--events="],
        ] {
            assert!(parse_args(os_args(args)).is_err());
        }
        assert!(parse_args(os_args(&["--video=--demo.webm"])).is_ok());
    }

    #[test]
    fn parses_help_and_gui_flags() {
        let help = parse_args(os_args(&["--help"])).unwrap();
        assert!(help.help);

        let gui = parse_args(os_args(&["--gui", "--video", "a.webm"])).unwrap();
        assert!(gui.launch_gui);
        assert_eq!(gui.path, Some(PathBuf::from("a.webm")));
        assert!(!gui.settings_modified);

        assert!(parse_args(os_args(&["--video"])).is_err());
        assert!(parse_args(os_args(&["--unknown"])).is_err());
    }

    #[test]
    fn parses_equals_syntax_and_forwards_gui_options() {
        let parsed = parse_args(os_args(&[
            "--gui",
            "--video=match.webm",
            "--save-dir=out",
            "--events=ev.json",
            "--start=12.5",
            "--end=45.0",
            "--pre-roll=5.5",
            "--post-roll=1.5",
            "--min-duration=7",
            "--max-duration=15",
            "--encoder=mf",
        ]))
        .unwrap();
        assert!(parsed.launch_gui);
        assert_eq!(parsed.path, Some(PathBuf::from("match.webm")));
        assert_eq!(parsed.output, Some(PathBuf::from("out")));
        assert_eq!(parsed.events_path, Some(PathBuf::from("ev.json")));
        assert!(parsed.start_explicit);
        assert_eq!(parsed.start, 12.5);
        assert_eq!(parsed.end, Some(45.0));
        assert!(parsed.settings_modified);
        assert_eq!(parsed.settings.clip.pre_roll_sec, 5.5);
        assert_eq!(
            parsed.settings.export.encoder,
            EncoderBackendChoice::MediaFoundation
        );

        assert!(parse_args(os_args(&["--no-audio=true"])).is_err());
        assert!(parse_args(os_args(&["--gui=1"])).is_err());
    }
}
