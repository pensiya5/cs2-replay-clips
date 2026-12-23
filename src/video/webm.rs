use std::{
    collections::VecDeque,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use matroska_demuxer::{Frame, MatrixCoefficients, MatroskaFile, TrackType};
use rav1d::include::dav1d::headers::Dav1dMatrixCoefficients;

use crate::params::{AudioTrackInfo, VideoMetadata};

use super::{
    Result,
    decoder::{Decoder, Packet, Picture, has_sequence_header},
    frames::render_rgb24,
};

const NS_PER_SEC: i64 = 1_000_000_000;
const MAX_PREROLL_BYTES: usize = 64 * 1024 * 1024;

pub struct Video {
    demux: MatroskaFile<BufferedFile>,
    decoder: Decoder,
    frame: Frame,
    track: u64,
    timestamp_scale_ns: u64,
    matrix_hint: Option<Dav1dMatrixCoefficients>,
    pending: Option<Packet>,
    preroll: VecDeque<(Vec<u8>, i64)>,
    frame_ready: bool,
    eof: bool,
}

impl Video {
    pub fn open(path: &Path, threads: i32) -> Result<Self> {
        let demux = MatroskaFile::open(BufferedFile::open(path)?)?;
        let track = demux
            .tracks()
            .iter()
            .find(|t| t.track_type() == TrackType::Video)
            .ok_or("video track missing")?;
        if track.codec_id() != "V_AV1" {
            return Err(format!("expected AV1, got {}", track.codec_id()).into());
        }
        if track.codec_delay().unwrap_or(0) != 0 {
            return Err("nonzero video CodecDelay is unsupported".into());
        }
        let config = config_obus(track.codec_private().unwrap_or_default())?;
        let pending = if config.is_empty() {
            None
        } else {
            Some(Packet::copy_from(config, i64::MIN)?)
        };
        Ok(Self {
            decoder: Decoder::open(threads)?,
            frame: Frame::default(),
            track: track.track_number().get(),
            timestamp_scale_ns: demux.info().timestamp_scale().get(),
            matrix_hint: track
                .video()
                .and_then(|video| video.colour())
                .and_then(|colour| colour.matrix_coefficients())
                .map(matrix_code),
            pending,
            preroll: VecDeque::new(),
            frame_ready: false,
            demux,
            eof: false,
        })
    }

    /// Start on the latest validated keyframe at or before `pts_ns`, if one is found.
    pub fn open_at_keyframe(
        path: &Path,
        threads: i32,
        pts_ns: i64,
    ) -> Result<Option<(Self, Picture)>> {
        if pts_ns <= 2 * NS_PER_SEC {
            return Ok(None);
        }
        let search_start = pts_ns.saturating_sub(10 * NS_PER_SEC);
        if search_start > 0
            && let Ok(Some(positioned)) =
                Self::seek_near_keyframe(path, threads, search_start, pts_ns)
        {
            return Ok(Some(positioned));
        }
        Self::scan_for_keyframe(path, threads, pts_ns)
    }

    fn seek_near_keyframe(
        path: &Path,
        threads: i32,
        search_start: i64,
        target: i64,
    ) -> Result<Option<(Self, Picture)>> {
        let mut video = Self::open(path, threads)?;
        video
            .demux
            .seek(u64::try_from(search_start)? / video.timestamp_scale_ns)?;
        video.collect_last_keyframe_gop(target)
    }

    // A Cue can point to an unusable offset in matroska-demuxer 0.8.1.
    // Scan compressed packets and retain only the latest GOP through target.
    fn scan_for_keyframe(
        path: &Path,
        threads: i32,
        target: i64,
    ) -> Result<Option<(Self, Picture)>> {
        let video = Self::open(path, threads)?;
        video.collect_last_keyframe_gop(target)
    }

    fn collect_last_keyframe_gop(mut self, target: i64) -> Result<Option<(Self, Picture)>> {
        let mut key_pts = None;
        let mut bytes = 0_usize;
        while self.demux.next_frame(&mut self.frame)? {
            if self.frame.track != self.track {
                continue;
            }
            let pts = self.packet_pts()?;
            if pts > target {
                self.frame_ready = true;
                break;
            }
            if self.is_keyframe_candidate() {
                key_pts = Some(pts);
                bytes = 0;
                self.preroll.clear();
            }
            if key_pts.is_some() {
                bytes = bytes.saturating_add(self.frame.data.len());
                if bytes > MAX_PREROLL_BYTES {
                    key_pts = None;
                    self.preroll.clear();
                } else {
                    self.preroll.push_back((self.frame.data.clone(), pts));
                }
            }
        }
        match key_pts {
            Some(pts) => self.start_on_keyframe(pts),
            None => Ok(None),
        }
    }

    fn is_keyframe_candidate(&self) -> bool {
        if self.frame.is_invisible {
            return false;
        }
        match self.frame.is_keyframe {
            Some(true) => self.pending.is_some() || has_sequence_header(&self.frame.data),
            Some(false) => false,
            None => has_sequence_header(&self.frame.data),
        }
    }

    fn start_on_keyframe(mut self, key_pts: i64) -> Result<Option<(Self, Picture)>> {
        if let Some(first) = self.next_picture()?
            && first.pts_ns() == key_pts
            && first.is_keyframe()
        {
            return Ok(Some((self, first)));
        }
        Ok(None)
    }

    pub fn next_picture(&mut self) -> Result<Option<Picture>> {
        loop {
            if self.pending.is_none() && !self.eof {
                self.pending = self.next_packet()?;
                self.eof = self.pending.is_none();
            }
            if let Some(packet) = &mut self.pending
                && self.decoder.send(packet)?
            {
                self.pending = None;
            }
            // One receive per send attempt preserves frame-thread pipelining.
            // After demux EOF, keep receiving until EAGAIN ends the drain.
            let mut picture = self.decoder.receive()?;
            if let Some(picture) = &mut picture {
                picture.matrix_hint = self.matrix_hint;
            }
            if picture.is_some() || self.eof {
                return Ok(picture);
            }
        }
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        if let Some((bytes, pts)) = self.preroll.pop_front() {
            return Packet::copy_from(&bytes, pts).map(Some);
        }
        if std::mem::take(&mut self.frame_ready) {
            return self.current_packet().map(Some);
        }
        while self.demux.next_frame(&mut self.frame)? {
            if self.frame.track == self.track {
                return self.current_packet().map(Some);
            }
        }
        Ok(None)
    }

    fn current_packet(&self) -> Result<Packet> {
        Packet::copy_from(&self.frame.data, self.packet_pts()?)
    }

    fn packet_pts(&self) -> Result<i64> {
        let pts = self
            .frame
            .timestamp
            .checked_mul(self.timestamp_scale_ns)
            .ok_or("Matroska timestamp overflow")?;
        Ok(i64::try_from(pts)?)
    }
}

/// Inspect WebM container metadata, falling back to packet scanning when duration/FPS are missing.
pub fn probe_metadata(path: &Path) -> std::result::Result<VideoMetadata, String> {
    probe_metadata_cancellable(path, None)
}

/// Inspect WebM container metadata with optional cancellation support.
pub fn probe_metadata_cancellable(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> std::result::Result<VideoMetadata, String> {
    let mut demux = MatroskaFile::open(
        BufferedFile::open(path).map_err(|e| format!("{}: {e}", path.display()))?,
    )
    .map_err(|e| e.to_string())?;
    let scale = demux.info().timestamp_scale().get();
    let header_duration = demux
        .info()
        .duration()
        .map(|d| d * (scale as f64 / NS_PER_SEC as f64))
        .filter(|d| d.is_finite() && *d > 0.0);

    let video_track = demux
        .tracks()
        .iter()
        .find(|track| track.track_type() == TrackType::Video)
        .ok_or("В WebM отсутствует видеодорожка")?;
    let video_track_num = video_track.track_number().get();
    let codec = video_track.codec_id().to_string();
    if codec != "V_AV1" {
        return Err(format!("Ожидается видео AV1 (V_AV1), получен {codec}"));
    }
    let video_info = video_track
        .video()
        .ok_or("В WebM отсутствуют параметры видеодорожки")?;
    let width =
        u32::try_from(video_info.pixel_width().get()).map_err(|_| "Слишком большая ширина")?;
    let height =
        u32::try_from(video_info.pixel_height().get()).map_err(|_| "Слишком большая высота")?;

    let header_fps = video_track.default_duration().map(|d| {
        (NS_PER_SEC as f64 / d.get() as f64)
            .round()
            .clamp(1.0, 240.0) as u32
    });

    let audio_tracks: Vec<AudioTrackInfo> = demux
        .tracks()
        .iter()
        .filter(|track| track.track_type() == TrackType::Audio)
        .enumerate()
        .map(|(index, track)| {
            let audio = track.audio();
            AudioTrackInfo {
                index,
                track_number: track.track_number().get(),
                codec: track.codec_id().to_string(),
                sample_rate: audio.map(|a| {
                    a.output_sampling_frequency()
                        .unwrap_or_else(|| a.sampling_frequency())
                        .round() as u32
                }),
                channels: audio.map(|a| a.channels().get() as u32),
            }
        })
        .collect();

    let mut frame = Frame::default();
    let mut first_video_pts: Option<i64> = None;
    let mut last_video_pts: Option<i64> = None;
    let mut last_any_pts: Option<i64> = None;
    let mut deltas = Vec::new();
    let mut prev_video_pts: Option<i64> = None;

    let need_full_scan = header_duration.is_none();
    let need_fps = header_fps.is_none();
    while demux.next_frame(&mut frame).map_err(|e| e.to_string())? {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("Чтение метаданных отменено".into());
        }
        let pts = frame
            .timestamp
            .checked_mul(scale)
            .and_then(|ns| i64::try_from(ns).ok())
            .ok_or("Переполнение времени WebM")?;
        last_any_pts = Some(last_any_pts.map_or(pts, |prev| prev.max(pts)));
        if frame.track == video_track_num && !frame.is_invisible {
            if first_video_pts.is_none() {
                first_video_pts = Some(pts);
            }
            last_video_pts = Some(last_video_pts.map_or(pts, |prev| prev.max(pts)));
            if let Some(prev) = prev_video_pts
                && pts > prev
                && deltas.len() < 64
            {
                deltas.push(pts - prev);
            }
            prev_video_pts = Some(pts);
            if !need_full_scan && (!need_fps || deltas.len() >= 30) {
                break;
            }
        }
    }

    let origin_ns = first_video_pts.ok_or("В WebM отсутствуют видеокадры")?;
    let estimated_frame_ns = if deltas.is_empty() {
        header_fps.map_or(NS_PER_SEC / 60, |f| NS_PER_SEC / i64::from(f))
    } else {
        deltas.sort_unstable();
        deltas[deltas.len() / 2]
    };

    let fps = header_fps.unwrap_or_else(|| {
        (NS_PER_SEC as f64 / estimated_frame_ns.max(1) as f64)
            .round()
            .clamp(1.0, 240.0) as u32
    });
    let fps_estimated = header_fps.is_none();

    let (duration_sec, duration_estimated) = if let Some(dur) = header_duration {
        (dur, false)
    } else {
        let end_pts = last_video_pts
            .or(last_any_pts)
            .unwrap_or(origin_ns)
            .saturating_add(estimated_frame_ns);
        let span = (end_pts - origin_ns).max(1) as f64 / NS_PER_SEC as f64;
        (span, true)
    };

    if duration_sec <= 0.0 || !duration_sec.is_finite() {
        return Err("Некорректная длительность WebM".into());
    }

    Ok(VideoMetadata {
        duration_sec,
        duration_estimated,
        fps,
        fps_estimated,
        width,
        height,
        codec,
        origin_ns,
        audio_tracks,
    })
}

/// Decode and render a single RGB24 preview frame near `time_sec` (for GUI preview).
pub fn render_preview_frame(
    path: &Path,
    time_sec: f64,
) -> std::result::Result<(usize, usize, Vec<u8>), String> {
    let mut video = Video::open(path, 4).map_err(|e| e.to_string())?;
    let mut current = video
        .next_picture()
        .map_err(|e| e.to_string())?
        .ok_or("Нет кадров видео")?;
    let origin = current.pts_ns();
    let offset_ns = (time_sec.max(0.0) * NS_PER_SEC as f64).round() as i64;
    let target = origin.saturating_add(offset_ns);
    if let Ok(Some((positioned, picture))) = Video::open_at_keyframe(path, 4, target) {
        video = positioned;
        current = picture;
    }
    while current.pts_ns() < target {
        let Some(next) = video.next_picture().map_err(|e| e.to_string())? else {
            break;
        };
        if next.pts_ns() > target {
            break;
        }
        current = next;
    }
    let (width, height) = current.dimensions();
    let mut rgb = Vec::new();
    render_rgb24(&current, &mut rgb).map_err(|e| e.to_string())?;
    Ok((width, height, rgb))
}

fn matrix_code(matrix: MatrixCoefficients) -> Dav1dMatrixCoefficients {
    match matrix {
        MatrixCoefficients::Identity => 0,
        MatrixCoefficients::Bt709 => 1,
        MatrixCoefficients::Unknown => 2,
        MatrixCoefficients::Fcc73682 => 4,
        MatrixCoefficients::Bt470bg => 5,
        MatrixCoefficients::Smpte170 => 6,
        MatrixCoefficients::Smpte240 => 7,
        MatrixCoefficients::YCoCg => 8,
        MatrixCoefficients::Bt2020Ncl => 9,
        MatrixCoefficients::Bt2020Cl => 10,
        MatrixCoefficients::SmpteSt2085 => 11,
        MatrixCoefficients::ChromaDerivedNcl => 12,
        MatrixCoefficients::ChromaDerivedCl => 13,
        MatrixCoefficients::Bt2100 => 14,
    }
}

fn config_obus(codec_private: &[u8]) -> Result<&[u8]> {
    if codec_private.is_empty() || codec_private == [0x03, 0x00, 0x34, 0x00] {
        // Valve clips use this four-byte record and carry the sequence header in-band.
        return Ok(&[]);
    }
    if codec_private.len() < 4 || codec_private[0] != 0x81 {
        return Err("invalid AV1CodecConfigurationRecord (expected version 1)".into());
    }
    Ok(&codec_private[4..])
}

// The demuxer seeks to EOF and back to check each element's declared size.
// Delay these logical seeks so they do not invalidate the read buffer.
pub(crate) struct BufferedFile {
    reader: BufReader<File>,
    length: u64,
    position: u64,
    reader_position: u64,
}

impl BufferedFile {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        let length = file.metadata()?.len();
        Ok(Self {
            reader: BufReader::with_capacity(1024 * 1024, file),
            length,
            position: 0,
            reader_position: 0,
        })
    }
}

impl Seek for BufferedFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let position = match from {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.length.checked_add_signed(delta),
        };
        self.position = position.ok_or(io::ErrorKind::InvalidInput)?;
        Ok(self.position)
    }
}

impl Read for BufferedFile {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.reader_position != self.position {
            let delta = i128::from(self.position) - i128::from(self.reader_position);
            match i64::try_from(delta) {
                Ok(delta) => self.reader.seek_relative(delta)?,
                Err(_) => {
                    self.reader.seek(SeekFrom::Start(self.position))?;
                }
            }
            self.reader_position = self.position;
        }
        let read = self.reader.read(dst)?;
        self.position += read as u64;
        self.reader_position = self.position;
        Ok(read)
    }
}
