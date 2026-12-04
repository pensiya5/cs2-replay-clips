//! Cross-platform zero-external-dependency MP4 writer using OpenH264, zvidlib AAC-LC, and ISO BMFF muxing.

use std::{
    fs::File,
    future::Future,
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

use openh264::{
    OpenH264API,
    encoder::{
        BitRate, Encoder, EncoderConfig as OpenH264Config, FrameRate, FrameType, IntraFramePeriod,
        Profile, RateControlMode, VuiConfig,
    },
    formats::YUVSlices,
};
use zvidlib_aac_encoder::{aac_audio_encoder_factory, native_aac_audio_encoder_factory};
use zvidlib_container::mp4::{Mp4Muxer, Mp4TrackConfig, Mp4TrackFormat};
use zvidlib_core::{
    AudioBuffer, AudioEncoder, AudioEncoderConfig, AudioEncoderFactory, Codec, CodecProfile,
    EncodedSample, EncoderConfig, Error as ZError, ErrorKind as ZErrorKind, FrameIndex,
    HardwarePreference, Limits, SampleDependency, SampleRange, VideoDimensions,
    io::{ByteSink, IoFuture},
};

use crate::params::H264Profile;

use super::{ClipSink, FramePixelFormat, SinkConfig};

const VIDEO_TIMESCALE: u32 = 90_000;
const NS_PER_SEC: i128 = 1_000_000_000;

struct FileByteSink {
    writer: BufWriter<File>,
    position: u64,
}

impl FileByteSink {
    fn create(path: &Path) -> Result<Self, String> {
        let file = File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            writer: BufWriter::with_capacity(256 * 1024, file),
            position: 0,
        })
    }
}

impl ByteSink for FileByteSink {
    fn position(&self) -> u64 {
        self.position
    }

    fn write<'a>(&'a mut self, bytes: &'a [u8]) -> IoFuture<'a, ()> {
        let result = self
            .writer
            .write_all(bytes)
            .map(|()| {
                self.position += bytes.len() as u64;
            })
            .map_err(|e| ZError::new(ZErrorKind::Io, e.to_string()));
        Box::pin(async move { result })
    }

    fn seek<'a>(&'a mut self, position: u64) -> IoFuture<'a, ()> {
        let result = self
            .writer
            .seek(SeekFrom::Start(position))
            .map(|pos| {
                self.position = pos;
            })
            .map_err(|e| ZError::new(ZErrorKind::Io, e.to_string()));
        Box::pin(async move { result })
    }

    fn flush<'a>(&'a mut self) -> IoFuture<'a, ()> {
        let result = self
            .writer
            .flush()
            .map_err(|e| ZError::new(ZErrorKind::Io, e.to_string()));
        Box::pin(async move { result })
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    const VTABLE: RawWakerVTable = RawWakerVTable::new(
        |_| RawWaker::new(std::ptr::null(), &VTABLE),
        |_| {},
        |_| {},
        |_| {},
    );
    // SAFETY: Noop waker lives for the poll; all FileByteSink/codec futures complete immediately.
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = Context::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(val) => val,
        Poll::Pending => panic!("BuiltInSink expected synchronous future completion"),
    }
}

pub struct BuiltInSink {
    output_path: PathBuf,
    config: SinkConfig,
    limits: Limits,
    video_encoder: Encoder,
    audio_encoder: Option<Box<dyn AudioEncoder>>,
    muxer: Option<Mp4Muxer<FileByteSink>>,
    pending_audio: Vec<EncodedSample>,
    video_dts_ticks: i64,
    audio_input_frames: u64,
    audio_call_index: u64,
    expected_i420_len: usize,
}

impl BuiltInSink {
    pub fn new(path: &Path, config: &SinkConfig) -> Result<Self, String> {
        Self::new_with_hardware(path, config, HardwarePreference::Prefer)
    }

    fn new_with_hardware(
        path: &Path,
        config: &SinkConfig,
        hardware: HardwarePreference,
    ) -> Result<Self, String> {
        config.validate()?;
        let max_dim = config.width.max(config.height);
        let min_dim = config.width.min(config.height);
        if max_dim > 3840 || min_dim > 2160 {
            return Err(format!(
                "Встроенный энкодер OpenH264 поддерживает до 3840x2160 (получено {}x{})",
                config.width, config.height
            ));
        }

        let profile = match config.profile {
            H264Profile::Baseline => Profile::Baseline,
            H264Profile::Main => Profile::Main,
            // OpenH264 encoder supports Baseline/Main reliably across builds; clamp High to Main.
            H264Profile::High => Profile::Main,
        };
        let enc_config = OpenH264Config::new()
            .bitrate(BitRate::from_bps(config.effective_video_bitrate_bps()))
            .max_frame_rate(FrameRate::from_hz(config.fps as f32))
            .rate_control_mode(RateControlMode::Bitrate)
            .skip_frames(false)
            .profile(profile)
            .intra_frame_period(IntraFramePeriod::from_num_frames(config.fps * 2))
            .vui(VuiConfig::bt709())
            .debug(false);
        let video_encoder = Encoder::with_api_config(OpenH264API::from_source(), enc_config)
            .map_err(|e| format!("Инициализация OpenH264: {e}"))?;

        let limits = Limits::default();
        let audio_encoder = if let Some(audio) = &config.audio {
            let bitrate_bps = audio.bitrate_kbps.saturating_mul(1000).max(32_000);
            let audio_cfg = AudioEncoderConfig {
                codec: Codec::Aac,
                profile: CodecProfile::AacLowComplexity,
                sample_rate: audio.sample_rate,
                channels: audio.channels as u16,
                timescale: audio.sample_rate,
                configuration: bitrate_bps.to_be_bytes().to_vec(),
            };
            let enc = match hardware {
                HardwarePreference::Prefer => native_aac_audio_encoder_factory()
                    .create(&audio_cfg, &limits)
                    .map_err(|e| format!("Инициализация AAC-энкодера: {e}"))?,
                other => aac_audio_encoder_factory(other)
                    .create(&audio_cfg, &limits)
                    .map_err(|e| format!("Инициализация AAC-энкодера: {e}"))?,
            };
            Some(enc)
        } else {
            None
        };

        Ok(Self {
            output_path: path.to_path_buf(),
            config: config.clone(),
            limits,
            video_encoder,
            audio_encoder,
            muxer: None,
            pending_audio: Vec::new(),
            video_dts_ticks: 0,
            audio_input_frames: 0,
            audio_call_index: 0,
            expected_i420_len: config.width as usize * config.height as usize * 3 / 2,
        })
    }

    fn init_muxer(&mut self, sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Result<(), String> {
        let avcc = build_avcc_box(sps_list, pps_list)?;
        let dimensions = VideoDimensions::new(self.config.width, self.config.height, &self.limits)
            .map_err(|e| format!("Размеры видео: {e}"))?;
        let mut tracks = vec![Mp4TrackConfig {
            encoder: EncoderConfig {
                codec: Codec::H264,
                timescale: VIDEO_TIMESCALE,
                decoder_config: avcc,
            },
            format: Mp4TrackFormat::Video(dimensions),
        }];
        if let Some(audio_enc) = &self.audio_encoder {
            tracks.push(Mp4TrackConfig {
                encoder: audio_enc.config().clone(),
                format: Mp4TrackFormat::Audio {
                    channels: audio_enc.format().channels,
                },
            });
        }
        let byte_sink = FileByteSink::create(&self.output_path)?;
        let mut muxer = block_on(Mp4Muxer::new(byte_sink, tracks, 1_000_000))
            .map_err(|e| format!("Создание MP4-мультиплексора: {e}"))?;
        for sample in self.pending_audio.drain(..) {
            block_on(muxer.write_sample(1, sample))
                .map_err(|e| format!("Запись аудиосемпла MP4: {e}"))?;
        }
        self.muxer = Some(muxer);
        Ok(())
    }
}

impl ClipSink for BuiltInSink {
    fn preferred_pixel_format(&self) -> FramePixelFormat {
        FramePixelFormat::I420
    }

    fn write_video(&mut self, i420: &[u8], pts_ns: i64, duration_ns: i64) -> Result<(), String> {
        if i420.len() != self.expected_i420_len {
            return Err("I420 frame size differs from the configured video size".into());
        }
        let width = self.config.width as usize;
        let height = self.config.height as usize;
        let y_len = width * height;
        let uv_len = y_len / 4;
        let y = &i420[..y_len];
        let u = &i420[y_len..y_len + uv_len];
        let v = &i420[y_len + uv_len..];
        let yuv = YUVSlices::new((y, u, v), (width, height), (width, width / 2, width / 2));

        let bitstream = self
            .video_encoder
            .encode(&yuv)
            .map_err(|e| format!("Ошибка кодирования H.264: {e}"))?;
        let frame_type = bitstream.frame_type();
        let is_sync = matches!(frame_type, FrameType::IDR | FrameType::I);

        let mut sps_list = Vec::new();
        let mut pps_list = Vec::new();
        let mut sample_data = Vec::new();

        for l in 0..bitstream.num_layers() {
            let Some(layer) = bitstream.layer(l) else {
                continue;
            };
            for n in 0..layer.nal_count() {
                let Some(raw_nal) = layer.nal_unit(n) else {
                    continue;
                };
                let nal = strip_annex_b_start_code(raw_nal);
                if nal.is_empty() {
                    continue;
                }
                match nal[0] & 0x1f {
                    7 => sps_list.push(nal.to_vec()),
                    8 => pps_list.push(nal.to_vec()),
                    _ => {
                        let len = u32::try_from(nal.len())
                            .map_err(|_| "Слишком большой NAL-пакет H.264")?;
                        sample_data.extend_from_slice(&len.to_be_bytes());
                        sample_data.extend_from_slice(nal);
                    }
                }
            }
        }

        if self.muxer.is_none() {
            if sps_list.is_empty() || pps_list.is_empty() {
                return Err("OpenH264 не сформировал SPS/PPS для заголовка MP4".into());
            }
            self.init_muxer(&sps_list, &pps_list)?;
        }

        if sample_data.is_empty() {
            return Ok(());
        }

        let end_ns = i128::from(pts_ns) + i128::from(duration_ns);
        let end_ticks =
            ((end_ns * i128::from(VIDEO_TIMESCALE) + NS_PER_SEC / 2) / NS_PER_SEC) as i64;
        let duration_ticks = (end_ticks - self.video_dts_ticks).max(1);
        let duration_u32 =
            u32::try_from(duration_ticks).map_err(|_| "Слишком большая длительность видеокадра")?;

        let sample = EncodedSample {
            data: sample_data,
            dts: self.video_dts_ticks,
            pts: self.video_dts_ticks,
            duration: duration_u32,
            is_sync,
            dependency: if is_sync {
                SampleDependency::INDEPENDENT
            } else {
                SampleDependency::DEPENDENT
            },
        };
        self.video_dts_ticks += i64::from(duration_u32);

        let muxer = self.muxer.as_mut().expect("muxer initialized");
        block_on(muxer.write_sample(0, sample)).map_err(|e| format!("Запись видео MP4: {e}"))
    }

    fn write_audio(&mut self, pcm: &[i16], _pts_ns: i64, _duration_ns: i64) -> Result<(), String> {
        let Some(audio_enc) = &mut self.audio_encoder else {
            return Err("MP4 has no configured audio stream".into());
        };
        let format = audio_enc.format();
        let channels = usize::from(format.channels);
        if pcm.is_empty() || !pcm.len().is_multiple_of(channels) {
            return Err("PCM buffer must contain complete audio frames".into());
        }
        let frames = (pcm.len() / channels) as u64;
        let range = SampleRange::new(self.audio_input_frames, self.audio_input_frames + frames)
            .map_err(|e| e.to_string())?;
        self.audio_input_frames += frames;

        let floats: Vec<f32> = pcm.iter().map(|&s| f32::from(s) / 32_768.0).collect();
        let buf = AudioBuffer::new(
            range,
            format.sample_rate,
            format.channels,
            floats,
            &self.limits,
        )
        .map_err(|e| e.to_string())?;
        let idx = FrameIndex(self.audio_call_index);
        self.audio_call_index += 1;

        let samples = block_on(audio_enc.encode(idx, buf))
            .map_err(|e| format!("Ошибка кодирования AAC: {e}"))?;
        if let Some(muxer) = &mut self.muxer {
            for sample in samples {
                block_on(muxer.write_sample(1, sample))
                    .map_err(|e| format!("Запись аудиосемпла MP4: {e}"))?;
            }
        } else {
            self.pending_audio.extend(samples);
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<(), String> {
        let Some(mut muxer) = self.muxer.take() else {
            return Err("Не записан ни один видеокадр".into());
        };
        if let Some(audio_enc) = &mut self.audio_encoder {
            let drain =
                block_on(audio_enc.finish()).map_err(|e| format!("Финализация AAC: {e}"))?;
            for sample in drain.samples {
                block_on(muxer.write_sample(1, sample))
                    .map_err(|e| format!("Запись финального аудиосемпла MP4: {e}"))?;
            }
            muxer
                .set_audio_gapless(1, drain.gapless)
                .map_err(|e| format!("Настройка gapless-метаданных аудио: {e}"))?;
        }
        block_on(muxer.finish()).map_err(|e| format!("Финализация MP4: {e}"))?;
        Ok(())
    }
}

fn strip_annex_b_start_code(nal: &[u8]) -> &[u8] {
    if let Some(rest) = nal.strip_prefix(&[0, 0, 0, 1]) {
        rest
    } else if let Some(rest) = nal.strip_prefix(&[0, 0, 1]) {
        rest
    } else {
        nal
    }
}

fn build_avcc_box(sps_list: &[Vec<u8>], pps_list: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    let first_sps = sps_list.first().ok_or("Отсутствует SPS для avcC")?;
    if first_sps.len() < 4 || pps_list.is_empty() {
        return Err("Некорректные SPS/PPS для avcC".into());
    }
    let mut body = vec![
        1,
        first_sps[1],
        first_sps[2],
        first_sps[3],
        0xff,
        0xe0 | (sps_list.len().min(31) as u8),
    ];
    for sps in sps_list.iter().take(31) {
        let len = u16::try_from(sps.len()).map_err(|_| "SPS превышает 64 КБ")?;
        body.extend_from_slice(&len.to_be_bytes());
        body.extend_from_slice(sps);
    }
    body.push(pps_list.len().min(255) as u8);
    for pps in pps_list.iter().take(255) {
        let len = u16::try_from(pps.len()).map_err(|_| "PPS превышает 64 КБ")?;
        body.extend_from_slice(&len.to_be_bytes());
        body.extend_from_slice(pps);
    }
    let total = u32::try_from(8 + body.len()).map_err(|_| "avcC слишком большой")?;
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(b"avcC");
    out.extend_from_slice(&body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::AudioSinkConfig;

    #[test]
    fn builtin_sink_writes_valid_h264_aac_mp4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builtin_test.mp4");
        let config = SinkConfig {
            width: 64,
            height: 64,
            fps: 30,
            profile: H264Profile::Main,
            video_bitrate_kbps: Some(400),
            audio: Some(AudioSinkConfig {
                sample_rate: 48_000,
                channels: 2,
                bitrate_kbps: 128,
            }),
        };
        let mut sink = BuiltInSink::new(&path, &config).unwrap();
        let i420 = vec![128_u8; 64 * 64 * 3 / 2];
        let frame_ns = 1_000_000_000 / 30;
        for i in 0..10 {
            sink.write_video(&i420, i * frame_ns, frame_ns).unwrap();
        }
        let pcm = vec![0_i16; 2048 * 2];
        sink.write_audio(&pcm, 0, 42_666_667).unwrap();
        Box::new(sink).finish().unwrap();

        let src = zvidlib_core::io::FileSource::open(&path).unwrap();
        let demux = block_on(zvidlib_container::Mp4Demuxer::open(
            &src,
            zvidlib_container::Mp4DemuxerOptions::default(),
        ))
        .unwrap();
        assert_eq!(demux.tracks.len(), 2);
        assert_eq!(demux.tracks[0].samples.len(), 10);
        assert!(demux.tracks[1].samples.len() >= 2);
    }

    #[test]
    fn builtin_sink_software_aac_writes_valid_mp4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("builtin_sw_aac.mp4");
        let config = SinkConfig {
            width: 64,
            height: 64,
            fps: 30,
            profile: H264Profile::Baseline,
            video_bitrate_kbps: Some(400),
            audio: Some(AudioSinkConfig {
                sample_rate: 44_100,
                channels: 1,
                bitrate_kbps: 128,
            }),
        };
        let mut sink =
            BuiltInSink::new_with_hardware(&path, &config, HardwarePreference::Avoid).unwrap();
        let i420 = vec![128_u8; 64 * 64 * 3 / 2];
        let frame_ns = 1_000_000_000 / 30;
        for i in 0..6 {
            sink.write_video(&i420, i * frame_ns, frame_ns).unwrap();
        }
        let pcm = vec![100_i16; 2048];
        sink.write_audio(&pcm, 0, 46_439_909).unwrap();
        Box::new(sink).finish().unwrap();

        let src = zvidlib_core::io::FileSource::open(&path).unwrap();
        let demux = block_on(zvidlib_container::Mp4Demuxer::open(
            &src,
            zvidlib_container::Mp4DemuxerOptions::default(),
        ))
        .unwrap();
        assert_eq!(demux.tracks.len(), 2);
        assert_eq!(demux.tracks[0].samples.len(), 6);
        assert!(demux.tracks[1].samples.len() >= 2);
    }
}
