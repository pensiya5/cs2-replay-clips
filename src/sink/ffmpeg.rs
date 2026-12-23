//! Cross-platform MP4 writer delegating H.264/AAC encoding to a system `ffmpeg` binary.

use std::{
    collections::HashMap,
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Mutex, OnceLock},
    thread::{self, JoinHandle},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use tempfile::NamedTempFile;

use crate::{export_audio::Audio, params::H264Profile};

use super::{ClipSink, FramePixelFormat, SinkConfig};

const NS_PER_SEC: i128 = 1_000_000_000;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn ffmpeg_command(program: &Path) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new(program);
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }
    #[cfg(not(windows))]
    Command::new(program)
}

pub fn find_ffmpeg(custom: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = custom {
        let ok = ffmpeg_command(path)
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        return ok.then(|| path.to_path_buf());
    }
    let ok = ffmpeg_command(Path::new("ffmpeg"))
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    ok.then(|| PathBuf::from("ffmpeg"))
}

fn pick_h264_encoder(ffmpeg: &Path) -> &'static str {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, &'static str>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(&encoder) = guard.get(ffmpeg)
    {
        return encoder;
    }
    let chosen = probe_h264_encoder(ffmpeg);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(ffmpeg.to_path_buf(), chosen);
    }
    chosen
}

fn probe_h264_encoder(ffmpeg: &Path) -> &'static str {
    let Ok(output) = ffmpeg_command(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output()
    else {
        return "libx264";
    };
    let text = String::from_utf8_lossy(&output.stdout);
    // Skip h264_vaapi here because it requires explicit VAAPI device + hwupload filter.
    for candidate in ["libx264", "h264_videotoolbox", "libopenh264", "h264_nvenc"] {
        if text.contains(candidate) {
            return candidate;
        }
    }
    "libx264"
}

fn cfr_frames_to_emit(frames_written: u64, fps: u32, end_ns: i128) -> u64 {
    let fps = i128::from(fps.max(1));
    let mut emitted = 0u64;
    loop {
        let idx = frames_written + emitted;
        // Emit frame `idx` while the midpoint of its CFR slot lies before `end_ns`.
        let slot_mid_ns = ((2 * i128::from(idx) + 1) * NS_PER_SEC) / (2 * fps);
        if slot_mid_ns >= end_ns {
            break;
        }
        emitted += 1;
    }
    if frames_written == 0 && emitted == 0 && end_ns > 0 {
        1
    } else {
        emitted
    }
}

pub struct FfmpegSink {
    output_path: PathBuf,
    ffmpeg_bin: PathBuf,
    config: SinkConfig,
    expected_i420_len: usize,
    audio_temp: Option<NamedTempFile>,
    child: Option<Child>,
    stdin: Option<BufWriter<ChildStdin>>,
    stderr_thread: Option<JoinHandle<String>>,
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
            stderr_thread: None,
            frames_written: 0,
        })
    }

    fn collect_stderr(&mut self) -> String {
        self.stderr_thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }

    fn ensure_started(&mut self) -> Result<(), String> {
        if self.child.is_some() {
            return Ok(());
        }
        let encoder = pick_h264_encoder(&self.ffmpeg_bin);
        let mut cmd = ffmpeg_command(&self.ffmpeg_bin);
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
        let profile = match (encoder, self.config.profile) {
            ("libopenh264", H264Profile::High) => "main",
            (_, H264Profile::Baseline) => "baseline",
            (_, H264Profile::Main) => "main",
            (_, H264Profile::High) => "high",
        };
        cmd.args(["-profile:v", profile]);
        if encoder == "libx264" {
            cmd.args(["-preset", "medium"]);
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
        if let Some(mut stderr) = child.stderr.take() {
            self.stderr_thread = Some(thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf);
                String::from_utf8_lossy(&buf).trim().to_string()
            }));
        }
        self.stdin = Some(BufWriter::with_capacity(256 * 1024, stdin));
        self.child = Some(child);
        Ok(())
    }
}

impl Drop for FfmpegSink {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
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
        let count = cfr_frames_to_emit(self.frames_written, self.config.fps, end_ns);
        for _ in 0..count {
            let write_result = self
                .stdin
                .as_mut()
                .ok_or_else(|| "ffmpeg stdin закрыт".to_string())?
                .write_all(i420);
            if let Err(err) = write_result {
                self.stdin.take();
                if let Some(mut child) = self.child.take() {
                    let _ = child.wait();
                }
                let stderr = self.collect_stderr();
                if !stderr.is_empty() {
                    return Err(format!("ffmpeg завершился с ошибкой: {stderr}"));
                }
                return Err(format!("Ошибка передачи кадра в ffmpeg: {err}"));
            }
            self.frames_written += 1;
        }
        Ok(())
    }

    fn write_audio(&mut self, _pcm: &[i16], _pts_ns: i64, _duration_ns: i64) -> Result<(), String> {
        Err("FfmpegSink требует вызова preload_audio перед видеокадрами".into())
    }

    fn finish(mut self: Box<Self>) -> Result<(), String> {
        let mut flush_err = None;
        if let Some(mut stdin) = self.stdin.take() {
            if let Err(err) = stdin.flush() {
                flush_err = Some(err);
            }
            drop(stdin);
        }
        if let Some(mut child) = self.child.take() {
            let status = child
                .wait()
                .map_err(|e| format!("Ошибка ожидания ffmpeg: {e}"))?;
            let stderr = self.collect_stderr();
            if !status.success() {
                return Err(format!(
                    "ffmpeg завершился с ошибкой: {}",
                    if stderr.is_empty() {
                        status.to_string()
                    } else {
                        stderr
                    }
                ));
            }
        }
        if let Some(err) = flush_err {
            return Err(format!("Ошибка сброса видеопотока ffmpeg: {err}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfr_midpoint_pacing_avoids_drops_and_duplicates_with_1ms_jitter() {
        // Simulated 60 FPS WebM with 1ms timestamp resolution (17, 16, 17, 17, 16, 17 ms)
        let ends_ms = [17, 33, 50, 67, 83, 100];
        let mut written = 0u64;
        let mut per_frame = Vec::new();
        for end_ms in ends_ms {
            let count = cfr_frames_to_emit(written, 60, i128::from(end_ms) * 1_000_000);
            per_frame.push(count);
            written += count;
        }
        assert_eq!(per_frame, vec![1, 1, 1, 1, 1, 1]);
        assert_eq!(written, 6);
    }

    #[test]
    fn cfr_midpoint_pacing_downsamples_60_to_30_and_upsamples_30_to_60() {
        // 60 FPS source -> 30 FPS output over 1 second (60 input frames -> 30 output frames)
        let mut written = 0u64;
        for i in 1..=60 {
            let end_ms = ((i as f64) * 1000.0 / 60.0).round() as i128;
            written += cfr_frames_to_emit(written, 30, end_ms * 1_000_000);
        }
        assert_eq!(written, 30);

        // 30 FPS source -> 60 FPS output over 1 second (30 input frames -> 60 output frames)
        let mut written = 0u64;
        for i in 1..=30 {
            let end_ms = ((i as f64) * 1000.0 / 30.0).round() as i128;
            written += cfr_frames_to_emit(written, 60, end_ms * 1_000_000);
        }
        assert_eq!(written, 60);
    }
}
