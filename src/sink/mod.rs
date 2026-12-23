#[cfg(feature = "builtin-encoder")]
pub mod builtin;
pub mod ffmpeg;
#[cfg(windows)]
pub mod media_foundation;

use std::path::{Path, PathBuf};

use crate::{
    export_audio::Audio,
    params::{EncoderBackendChoice, ExportParams, H264Profile},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramePixelFormat {
    Nv12,
    I420,
}

#[derive(Debug, Clone)]
pub struct AudioSinkConfig {
    pub sample_rate: u32,
    pub channels: u32,
    pub bitrate_kbps: u32,
}

#[derive(Debug, Clone)]
pub struct SinkConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub profile: H264Profile,
    pub video_bitrate_kbps: Option<u32>,
    pub audio: Option<AudioSinkConfig>,
}

impl SinkConfig {
    pub fn validate(&self) -> Result<(), String> {
        if !(2..=8192).contains(&self.width)
            || !(2..=8192).contains(&self.height)
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
            || self.fps == 0
        {
            return Err("H.264 требует чётные размеры кадра (2..=8192) и FPS > 0".into());
        }
        if let Some(audio) = &self.audio
            && (!matches!(audio.sample_rate, 44_100 | 48_000) || !matches!(audio.channels, 1 | 2))
        {
            return Err("AAC поддерживает только 44.1 или 48 кГц, моно/стерео".into());
        }
        Ok(())
    }

    pub fn effective_video_bitrate_bps(&self) -> u32 {
        if let Some(kbps) = self.video_bitrate_kbps {
            return (u64::from(kbps) * 1000).clamp(200_000, 100_000_000) as u32;
        }
        ((u64::from(self.width) * u64::from(self.height)).saturating_mul(u64::from(self.fps)) / 8)
            .clamp(500_000, 24_000_000) as u32
    }
}

pub trait ClipSink {
    fn preferred_pixel_format(&self) -> FramePixelFormat;

    /// Optionally ingest the full audio buffer before video frames are written.
    /// Returns `true` if the sink consumed `audio` and `write_audio` should not be called.
    fn preload_audio(&mut self, _audio: Option<&Audio>) -> Result<bool, String> {
        Ok(false)
    }

    fn write_video(&mut self, frame: &[u8], pts_ns: i64, duration_ns: i64) -> Result<(), String>;
    fn write_audio(&mut self, pcm: &[i16], pts_ns: i64, duration_ns: i64) -> Result<(), String>;
    fn finish(self: Box<Self>) -> Result<(), String>;
}

pub fn detect_ffmpeg(custom: Option<&Path>) -> Option<PathBuf> {
    ffmpeg::find_ffmpeg(custom)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedBackend {
    #[cfg(windows)]
    MediaFoundation,
    Ffmpeg,
    #[cfg(feature = "builtin-encoder")]
    BuiltIn,
}

impl ResolvedBackend {
    pub fn label(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::MediaFoundation => "Windows Media Foundation",
            Self::Ffmpeg => "FFmpeg",
            #[cfg(feature = "builtin-encoder")]
            Self::BuiltIn => "Встроенный (OpenH264)",
        }
    }
}

pub fn resolve_backend(params: &ExportParams) -> Result<ResolvedBackend, String> {
    match params.encoder {
        EncoderBackendChoice::MediaFoundation => {
            #[cfg(windows)]
            {
                Ok(ResolvedBackend::MediaFoundation)
            }
            #[cfg(not(windows))]
            {
                Err(
                    "Windows Media Foundation доступен только на Windows (выберите auto, ffmpeg или builtin)"
                        .into(),
                )
            }
        }
        EncoderBackendChoice::Ffmpeg => {
            if detect_ffmpeg(params.ffmpeg_path.as_deref()).is_some() {
                Ok(ResolvedBackend::Ffmpeg)
            } else {
                Err("Выбран FFmpeg, но исполняемый файл ffmpeg не найден".into())
            }
        }
        EncoderBackendChoice::BuiltIn => {
            #[cfg(feature = "builtin-encoder")]
            {
                Ok(ResolvedBackend::BuiltIn)
            }
            #[cfg(not(feature = "builtin-encoder"))]
            {
                Err("Встроенный энкодер отключён при сборке (нет фичи builtin-encoder)".into())
            }
        }
        EncoderBackendChoice::Auto => {
            #[cfg(windows)]
            {
                let _ = params;
                Ok(ResolvedBackend::MediaFoundation)
            }
            #[cfg(not(windows))]
            {
                if detect_ffmpeg(params.ffmpeg_path.as_deref()).is_some() {
                    Ok(ResolvedBackend::Ffmpeg)
                } else {
                    #[cfg(feature = "builtin-encoder")]
                    {
                        Ok(ResolvedBackend::BuiltIn)
                    }
                    #[cfg(not(feature = "builtin-encoder"))]
                    {
                        Err(
                            "На этой ОС не найден ffmpeg в PATH, а встроенный энкодер отключён"
                                .into(),
                        )
                    }
                }
            }
        }
    }
}

pub fn create(
    path: &Path,
    config: &SinkConfig,
    params: &ExportParams,
) -> Result<Box<dyn ClipSink>, String> {
    config.validate()?;
    match resolve_backend(params)? {
        #[cfg(windows)]
        ResolvedBackend::MediaFoundation => Ok(Box::new(
            media_foundation::MediaFoundationSink::new(path, config)?,
        )),
        ResolvedBackend::Ffmpeg => {
            let bin = detect_ffmpeg(params.ffmpeg_path.as_deref()).ok_or("Не найден ffmpeg")?;
            Ok(Box::new(ffmpeg::FfmpegSink::new(path, config, bin)?))
        }
        #[cfg(feature = "builtin-encoder")]
        ResolvedBackend::BuiltIn => Ok(Box::new(builtin::BuiltInSink::new(path, config)?)),
    }
}
