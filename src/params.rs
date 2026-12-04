use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeamSide {
    Left,
    Right,
}

impl TeamSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Левая команда (CT)",
            Self::Right => "Правая команда (T)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ClipParams {
    pub pre_roll_sec: f64,
    pub post_roll_sec: f64,
    pub merge_enabled: bool,
    pub merge_gap_sec: f64,
    pub min_duration_sec: f64,
    pub max_duration_sec: f64,
    pub clamp_to_range: bool,
}

impl Default for ClipParams {
    fn default() -> Self {
        Self {
            pre_roll_sec: 10.0,
            post_roll_sec: 2.0,
            merge_enabled: true,
            merge_gap_sec: 5.0,
            min_duration_sec: 12.0,
            max_duration_sec: 20.0,
            clamp_to_range: true,
        }
    }
}

impl ClipParams {
    pub fn validate(&self) -> Result<(), String> {
        let checks = [
            (self.pre_roll_sec, "Время до события (pre-roll)"),
            (self.post_roll_sec, "Время после события (post-roll)"),
            (self.merge_gap_sec, "Порог склейки (merge-gap)"),
        ];
        for (value, label) in checks {
            if !value.is_finite() || value < 0.0 {
                return Err(format!("{label} должно быть конечным числом >= 0"));
            }
        }
        if !self.min_duration_sec.is_finite() || self.min_duration_sec <= 0.0 {
            return Err("Минимальная длина клипа должна быть > 0".into());
        }
        if !self.max_duration_sec.is_finite() || self.max_duration_sec < self.min_duration_sec {
            return Err("Максимальная длина клипа должна быть >= минимальной".into());
        }
        if self.pre_roll_sec + self.post_roll_sec > self.max_duration_sec + 1e-6 {
            return Err(
                "Сумма pre-roll + post-roll не должна превышать максимальную длину клипа".into(),
            );
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DetectorParams {
    pub sample_fps: f64,
    pub confirm_sec: f64,
}

impl Default for DetectorParams {
    fn default() -> Self {
        Self {
            sample_fps: 2.0,
            confirm_sec: 0.40,
        }
    }
}

impl DetectorParams {
    pub fn validate(&self) -> Result<(), String> {
        if !self.sample_fps.is_finite() || !(0.5..=30.0).contains(&self.sample_fps) {
            return Err("Частота анализа HUD должна быть в диапазоне 0.5..=30 FPS".into());
        }
        if !self.confirm_sec.is_finite() || !(0.0..=5.0).contains(&self.confirm_sec) {
            return Err("Задержка подтверждения смерти должна быть в диапазоне 0..=5 с".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FilterMode {
    #[default]
    All,
    OnlySubjectAny,
    OnlySubjectKills,
    OnlySubjectDeaths,
    VictimLeft,
    VictimRight,
}

impl FilterMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "Все смерти",
            Self::OnlySubjectAny => "Убийства и смерти Subject",
            Self::OnlySubjectKills => "Только убийства Subject",
            Self::OnlySubjectDeaths => "Только смерти Subject",
            Self::VictimLeft => "Смерти левой команды",
            Self::VictimRight => "Смерти правой команды",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterParams {
    pub mode: FilterMode,
    pub min_confidence: f64,
}

impl Default for FilterParams {
    fn default() -> Self {
        Self {
            mode: FilterMode::All,
            min_confidence: 0.0,
        }
    }
}

impl FilterParams {
    pub fn validate(&self) -> Result<(), String> {
        if !self.min_confidence.is_finite() || !(0.0..=1.0).contains(&self.min_confidence) {
            return Err("Минимальная уверенность должна быть в диапазоне 0.0..=1.0".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum H264Profile {
    Baseline,
    #[default]
    Main,
    High,
}

impl H264Profile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Baseline => "Baseline",
            Self::Main => "Main",
            Self::High => "High",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackendChoice {
    #[default]
    Auto,
    #[cfg(windows)]
    MediaFoundation,
    Ffmpeg,
    BuiltIn,
}

impl EncoderBackendChoice {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто (рекомендуется)",
            #[cfg(windows)]
            Self::MediaFoundation => "Windows Media Foundation",
            Self::Ffmpeg => "FFmpeg (системный)",
            Self::BuiltIn => "Встроенный (OpenH264)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    #[default]
    Increment,
    Overwrite,
    Skip,
}

impl ConflictPolicy {
    pub fn label(self) -> &'static str {
        match self {
            Self::Increment => "Добавлять номер",
            Self::Overwrite => "Перезаписывать",
            Self::Skip => "Пропускать",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportParams {
    pub encoder: EncoderBackendChoice,
    pub ffmpeg_path: Option<PathBuf>,
    pub h264_profile: H264Profile,
    pub video_bitrate_kbps: Option<u32>,
    pub target_fps: Option<u32>,
    pub include_audio: bool,
    pub audio_bitrate_kbps: u32,
    pub audio_track: usize,
    pub filename_template: String,
    pub conflict_policy: ConflictPolicy,
    pub write_manifest: bool,
}

impl Default for ExportParams {
    fn default() -> Self {
        Self {
            encoder: EncoderBackendChoice::Auto,
            ffmpeg_path: None,
            h264_profile: H264Profile::Main,
            video_bitrate_kbps: None,
            target_fps: None,
            include_audio: true,
            audio_bitrate_kbps: 128,
            audio_track: 0,
            filename_template: "episode_{n:03}".into(),
            conflict_policy: ConflictPolicy::Increment,
            write_manifest: true,
        }
    }
}

impl ExportParams {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(kbps) = self.video_bitrate_kbps
            && !(200..=100_000).contains(&kbps)
        {
            return Err("Битрейт видео должен быть в диапазоне 200..=100000 кбит/с".into());
        }
        if let Some(fps) = self.target_fps
            && !(1..=240).contains(&fps)
        {
            return Err("Целевой FPS должен быть в диапазоне 1..=240".into());
        }
        if !(32..=512).contains(&self.audio_bitrate_kbps) {
            return Err("Битрейт аудио должен быть в диапазоне 32..=512 кбит/с".into());
        }
        if self.filename_template.trim().is_empty() {
            return Err("Шаблон имени файла не может быть пустым".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub clip: ClipParams,
    pub detector: DetectorParams,
    pub filter: FilterParams,
    pub export: ExportParams,
}

impl AppSettings {
    pub fn validate(&self) -> Result<(), String> {
        self.clip.validate()?;
        self.detector.validate()?;
        self.filter.validate()?;
        self.export.validate()?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioTrackInfo {
    pub index: usize,
    pub track_number: u64,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoMetadata {
    pub duration_sec: f64,
    pub duration_estimated: bool,
    pub fps: u32,
    pub fps_estimated: bool,
    pub width: u32,
    pub height: u32,
    pub codec: String,
    pub origin_ns: i64,
    pub audio_tracks: Vec<AudioTrackInfo>,
}

#[derive(Debug, Clone)]
pub enum ProgressStage {
    ScanningHud {
        current_sec: f64,
        start_sec: f64,
        end_sec: f64,
    },
    LoadingAudio {
        completed_clips: usize,
        total_clips: usize,
    },
    ExportingClip {
        clip_index: usize,
        total_clips: usize,
        clip_progress: f32,
        file_name: String,
    },
}

#[derive(Debug, Clone)]
pub struct ExportedManifest {
    pub manifest_path: Option<PathBuf>,
    pub clip_paths: Vec<PathBuf>,
    pub skipped_paths: Vec<PathBuf>,
    pub event_count: usize,
    pub episode_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_validate() {
        assert!(AppSettings::default().validate().is_ok());
    }

    #[test]
    fn rejects_invalid_clip_bounds() {
        let bad_min_max = ClipParams {
            min_duration_sec: 25.0,
            max_duration_sec: 20.0,
            ..ClipParams::default()
        };
        assert!(bad_min_max.validate().is_err());

        let bad_rolls = ClipParams {
            pre_roll_sec: 15.0,
            post_roll_sec: 8.0,
            max_duration_sec: 20.0,
            ..ClipParams::default()
        };
        assert!(bad_rolls.validate().is_err());
    }

    #[test]
    fn rejects_invalid_export_and_detector_params() {
        let bad_fps = DetectorParams {
            sample_fps: 0.1,
            ..DetectorParams::default()
        };
        assert!(bad_fps.validate().is_err());

        let bad_template = ExportParams {
            filename_template: "   ".into(),
            ..ExportParams::default()
        };
        assert!(bad_template.validate().is_err());
    }
}
