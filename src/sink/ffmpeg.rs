//! Cross-platform MP4 writer delegating H.264/AAC encoding to a system `ffmpeg` binary.

use std::{
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
};

use tempfile::NamedTempFile;

use crate::{export_audio::Audio, params::H264Profile};

use super::{ClipSink, FramePixelFormat, SinkConfig};

const NS_PER_SEC: i128 = 1_000_000_000;

pub fn find_ffmpeg(custom: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = custom {
        let ok = Command::new(path)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        return ok.then(|| path.to_path_buf());
    }
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| PathBuf::from("ffmpeg"))
}

fn pick_h264_encoder(ffmpeg: &Path) -> &'static str {
    let Ok(output) = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
    else {
        return "libx264";
    };
    let text = String::from_utf8_lossy(&output.stdout);
    for candidate in [
        "libx264",
        "h264_videotoolbox",
        "libopenh264",
        "h264_nvenc",
        "h264_vaapi",
    ] {
        if text.contains(candidate) {
            return candidate;
        }
    }
    "libx264"
}

pub struct FfmpegSink {
    output_path: PathBuf,
    ffmpeg_bin: PathBuf,
    config: SinkConfig,
    expected_i420_len: usize,
    audio_temp: Option<NamedTempFile>,
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    frames_written: u64,
}

impl FfmpegSink {
    pub fn new(path: &Path, config: &SinkConfig, ffmpeg_bin: PathBuf) -> Result<Self, String> {
        config.validate()?;
        Ok(Self {
            output_path: path.to_path_buf(),
            ffmpeg_bin,
            config: config.clone(),
            expected_i420_len: config.width as usize * config.height as usize * 3 / 2,
            audio_temp: None,
            child: None,
            stdin: None,
            frames_written: 0,
        })
    }

    fn ensure_started(&mut self) -> Result<(), String> {
        if self.child.is_some() {
            return Ok(());
        }
        let encoder = pick_h264_encoder(&self.ffmpeg_bin);
        let mut cmd = Command::new(&self.ffmpeg_bin);
        cmd.args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "yuv420p",
            "-video_size",
            &format!("{}x{}", self.config.width, self.config.height),
            "-framerate",
            &self.config.fps.to_string(),
            "-i",
            "pipe:0",
        ]);
        if let (Some(audio), Some(temp)) = (&self.config.audio, &self.audio_temp) {
            cmd.args([
                "-f",
                "s16le",
                "-ar",
                &audio.sample_rate.to_string(),
                "-ac",
                &audio.channels.to_string(),
                "-i",
            ]);
            cmd.arg(temp.path());
        }
        cmd.args(["-c:v", encoder, "-pix_fmt", "yuv420p"]);
        if encoder == "libx264" {
            let profile = match self.config.profile {
                H264Profile::Baseline => "baseline",
                H264Profile::Main => "main",
                H264Profile::High => "high",
            };
            cmd.args(["-profile:v", profile, "-preset", "medium"]);
        }
        if let Some(kbps) = self.config.video_bitrate_kbps {
            cmd.args(["-b:v", &format!("{kbps}k")]);
        } else if encoder == "libx264" {
            cmd.args(["-crf", "19"]);
        } else {
            let kbps = self.config.effective_video_bitrate_bps() / 1000;
            cmd.args(["-b:v", &format!("{kbps}k")]);
        }
        cmd.args([
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
        ]);
        if let Some(audio) = &self.config.audio
            && self.audio_temp.is_some()
        {
            cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", audio.bitrate_kbps)]);
        }
        cmd.args(["-movflags", "+faststart", "-f", "mp4"]);
        cmd.arg(&self.output_path);

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Не удалось запустить ffmpeg: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or("Не удалось открыть stdin процесса ffmpeg")?;
        self.stdin = Some(BufWriter::with_capacity(256 * 1024, stdin));
        self.child = Some(child);
        Ok(())
    }
}

impl ClipSink for FfmpegSink {
    fn preferred_pixel_format(&self) -> FramePixelFormat {
        FramePixelFormat::I420
    }

    fn preload_audio(&mut self, audio: Option<&Audio>) -> Result<bool, String> {
        let Some(audio) = audio else {
            return Ok(true);
        };
        let mut temp = NamedTempFile::new()
            .map_err(|e| format!("Не удалось создать временный аудиофайл: {e}"))?;
        {
            let mut writer = BufWriter::new(&mut temp);
            for &sample in &audio.pcm {
                writer
                    .write_all(&sample.to_le_bytes())
                    .map_err(|e| format!("Ошибка записи PCM: {e}"))?;
            }
            writer
                .flush()
                .map_err(|e| format!("Ошибка сброса PCM-буфера: {e}"))?;
        }
        self.audio_temp = Some(temp);
        self.ensure_started()?;
        Ok(true)
    }

    fn write_video(&mut self, i420: &[u8], pts_ns: i64, duration_ns: i64) -> Result<(), String> {
        if i420.len() != self.expected_i420_len {
            return Err("I420 frame size differs from the configured video size".into());
        }
        self.ensure_started()?;
        let end_ns = i128::from(pts_ns) + i128::from(duration_ns);
        let fps = i128::from(self.config.fps);
        let stdin = self.stdin.as_mut().ok_or("ffmpeg stdin закрыт")?;
        loop {
            let next_cfr_ns = (i128::from(self.frames_written) * NS_PER_SEC) / fps;
            if next_cfr_ns >= end_ns && self.frames_written > 0 {
                break;
            }
            stdin
                .write_all(i420)
                .map_err(|e| format!("Ошибка передачи кадра в ffmpeg: {e}"))?;
            self.frames_written += 1;
            if next_cfr_ns >= end_ns {
                break;
            }
        }
        Ok(())
    }

    fn write_audio(&mut self, _pcm: &[i16], _pts_ns: i64, _duration_ns: i64) -> Result<(), String> {
        Err("FfmpegSink требует вызова preload_audio перед видеокадрами".into())
    }

    fn finish(mut self: Box<Self>) -> Result<(), String> {
        if let Some(mut stdin) = self.stdin.take() {
            stdin
                .flush()
                .map_err(|e| format!("Ошибка сброса видеопотока ffmpeg: {e}"))?;
            drop(stdin);
        }
        if let Some(child) = self.child.take() {
            let output = child
                .wait_with_output()
                .map_err(|e| format!("Ошибка ожидания ffmpeg: {e}"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(format!("ffmpeg завершился с ошибкой: {}", stderr.trim()));
            }
        }
        Ok(())
    }
}
