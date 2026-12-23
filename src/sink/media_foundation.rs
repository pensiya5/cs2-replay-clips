//! H.264/AAC MP4 writer backed by the Windows Media Foundation encoders.

use std::{
    marker::PhantomData,
    os::windows::ffi::OsStrExt,
    path::Path,
    ptr::{self, null_mut},
    rc::Rc,
};

use windows::{
    Win32::{
        Foundation::RPC_E_CHANGED_MODE,
        Media::MediaFoundation::*,
        System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize},
    },
    core::{GUID, PCWSTR},
};

use crate::params::H264Profile;

use super::{ClipSink, FramePixelFormat, SinkConfig};

type Result<T> = std::result::Result<T, String>;

fn mf<T>(operation: &str, result: windows::core::Result<T>) -> Result<T> {
    result.map_err(|error| format!("{operation}: {error}"))
}

struct Runtime {
    should_uninit_com: bool,
    _not_send: PhantomData<Rc<()>>,
}

impl Runtime {
    fn start() -> Result<Self> {
        // SAFETY: Thread-local COM initialization is balanced in Drop when initialized here.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            let should_uninit_com = if hr.is_ok() {
                true
            } else if hr == RPC_E_CHANGED_MODE {
                // Already initialized (e.g. GUI STA thread); do not uninitialize on drop.
                false
            } else {
                return Err(format!(
                    "CoInitializeEx: {}",
                    windows::core::Error::from_hresult(hr)
                ));
            };
            if let Err(error) = mf("MFStartup", MFStartup(MF_VERSION, MFSTARTUP_FULL)) {
                if should_uninit_com {
                    CoUninitialize();
                }
                return Err(error);
            }
            Ok(Self {
                should_uninit_com,
                _not_send: PhantomData,
            })
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: This guard is tied to the initializing thread. The writer
        // and its COM references are released before shutdown.
        unsafe {
            let _ = MFShutdown();
            if self.should_uninit_com {
                CoUninitialize();
            }
        }
    }
}

pub struct MediaFoundationSink {
    writer: IMFSinkWriter,
    video_stream: u32,
    audio_stream: Option<AudioStream>,
    expected_nv12_len: usize,
    _runtime: Runtime,
}

struct AudioStream {
    index: u32,
    channels: usize,
}

impl MediaFoundationSink {
    pub fn new(path: &Path, config: &SinkConfig) -> Result<Self> {
        config.validate()?;
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err("MP4 path contains a NUL character".into());
        }
        wide.push(0);
        let runtime = Runtime::start()?;
        // SAFETY: The URL buffer is NUL-terminated and lives through this call.
        // COM and Media Foundation have been initialized for this thread.
        let writer = unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            mf("MFCreateAttributes", MFCreateAttributes(&mut attrs, 2))?;
            if let Some(attrs) = &attrs {
                let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
                let _ = attrs.SetUINT32(&MF_SINK_WRITER_DISABLE_THROTTLING, 1);
            }
            mf(
                "MFCreateSinkWriterFromURL",
                MFCreateSinkWriterFromURL(PCWSTR(wide.as_ptr()), None, attrs.as_ref()),
            )?
        };
        let video_stream = configure_video(&writer, config)?;
        let audio_stream = config
            .audio
            .as_ref()
            .map(|audio| {
                configure_audio(
                    &writer,
                    audio.sample_rate,
                    audio.channels,
                    audio.bitrate_kbps,
                )
            })
            .transpose()?;
        // SAFETY: All stream types have been configured on this sink writer.
        unsafe { mf("BeginWriting", writer.BeginWriting())? };
        let expected_nv12_len = config.width as usize * config.height as usize * 3 / 2;
        Ok(Self {
            writer,
            video_stream,
            audio_stream,
            expected_nv12_len,
            _runtime: runtime,
        })
    }
}

impl ClipSink for MediaFoundationSink {
    fn preferred_pixel_format(&self) -> FramePixelFormat {
        FramePixelFormat::Nv12
    }

    fn write_video(&mut self, nv12: &[u8], pts_ns: i64, duration_ns: i64) -> Result<()> {
        if nv12.len() != self.expected_nv12_len {
            return Err("NV12 frame size differs from the configured video size".into());
        }
        write_sample(&self.writer, self.video_stream, nv12, pts_ns, duration_ns)
    }

    fn write_audio(&mut self, pcm: &[i16], pts_ns: i64, duration_ns: i64) -> Result<()> {
        let stream = self
            .audio_stream
            .as_ref()
            .ok_or("MP4 has no configured audio stream")?;
        if !pcm.len().is_multiple_of(stream.channels) || pcm.is_empty() {
            return Err("PCM buffer must contain complete audio frames".into());
        }
        // SAFETY: Windows uses little-endian i16. All elements are initialized,
        // and the byte view has the same bounds and lifetime as the PCM slice.
        let bytes = unsafe {
            std::slice::from_raw_parts(pcm.as_ptr().cast::<u8>(), std::mem::size_of_val(pcm))
        };
        write_sample(&self.writer, stream.index, bytes, pts_ns, duration_ns)
    }

    fn finish(self: Box<Self>) -> Result<()> {
        // SAFETY: The writer is initialized and owned by this thread.
        unsafe { mf("Finalize MP4", self.writer.Finalize()) }
    }
}

fn configure_video(writer: &IMFSinkWriter, config: &SinkConfig) -> Result<u32> {
    let (width, height, fps) = (config.width, config.height, config.fps);
    let profile = match config.profile {
        H264Profile::Baseline => eAVEncH264VProfile_Base.0 as u32,
        H264Profile::Main => eAVEncH264VProfile_Main.0 as u32,
        H264Profile::High => eAVEncH264VProfile_High.0 as u32,
    };
    let bitrate = config.effective_video_bitrate_bps();
    // SAFETY: Media Foundation is active and the media types remain alive for
    // their COM calls. Packed attributes store their numerator in the high bits.
    unsafe {
        let output = mf("create H.264 media type", MFCreateMediaType())?;
        video_type(&output, &MFVideoFormat_H264, width, height, fps)?;
        mf(
            "set H.264 bitrate",
            output.SetUINT32(&MF_MT_AVG_BITRATE, bitrate),
        )?;
        mf(
            "set H.264 profile",
            output.SetUINT32(&MF_MT_MPEG2_PROFILE, profile),
        )?;
        let stream = mf("AddStream(H.264)", writer.AddStream(&output))?;
        let input = mf("create NV12 media type", MFCreateMediaType())?;
        video_type(&input, &MFVideoFormat_NV12, width, height, fps)?;
        mf(
            "set NV12 stride",
            input.SetUINT32(&MF_MT_DEFAULT_STRIDE, width),
        )?;
        mf(
            "SetInputMediaType(NV12)",
            writer.SetInputMediaType(stream, &input, None),
        )?;
        Ok(stream)
    }
}

fn video_type(
    media_type: &IMFMediaType,
    format: &GUID,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<()> {
    // SAFETY: Attribute keys and values are valid for this Media Foundation type.
    unsafe {
        mf(
            "set video major type",
            media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video),
        )?;
        mf(
            "set video subtype",
            media_type.SetGUID(&MF_MT_SUBTYPE, format),
        )?;
        mf(
            "set video dimensions",
            media_type.SetUINT64(&MF_MT_FRAME_SIZE, pair(width, height)),
        )?;
        mf(
            "set video frame rate",
            media_type.SetUINT64(&MF_MT_FRAME_RATE, pair(fps, 1)),
        )?;
        mf(
            "set pixel aspect ratio",
            media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1)),
        )?;
        mf(
            "set progressive scan",
            media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32),
        )?;
        mf(
            "set BT.709 matrix",
            media_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32),
        )?;
        mf(
            "set BT.709 primaries",
            media_type.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32),
        )?;
        mf(
            "set BT.709 transfer",
            media_type.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32),
        )?;
        mf(
            "set nominal video range",
            media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32),
        )
    }
}

fn mf_aac_bytes_per_sec(bitrate_kbps: u32) -> u32 {
    // Windows Media Foundation AAC encoder accepts only 96, 128, 160, or 192 kbps.
    if bitrate_kbps <= 112 {
        12_000
    } else if bitrate_kbps <= 144 {
        16_000
    } else if bitrate_kbps <= 176 {
        20_000
    } else {
        24_000
    }
}

fn configure_audio(
    writer: &IMFSinkWriter,
    rate: u32,
    channels: u32,
    bitrate_kbps: u32,
) -> Result<AudioStream> {
    let bytes_per_sec = mf_aac_bytes_per_sec(bitrate_kbps);
    // SAFETY: Both types supply the attributes required by the AAC encoder.
    unsafe {
        let output = mf("create AAC media type", MFCreateMediaType())?;
        audio_type(&output, &MFAudioFormat_AAC, rate, channels)?;
        mf(
            "set AAC bitrate",
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec),
        )?;
        mf(
            "set raw AAC payload",
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0),
        )?;
        let index = mf("AddStream(AAC)", writer.AddStream(&output))?;
        let input = mf("create PCM media type", MFCreateMediaType())?;
        audio_type(&input, &MFAudioFormat_PCM, rate, channels)?;
        mf(
            "set PCM block alignment",
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2),
        )?;
        mf(
            "set PCM byte rate",
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2),
        )?;
        mf(
            "SetInputMediaType(PCM)",
            writer.SetInputMediaType(index, &input, None),
        )?;
        Ok(AudioStream {
            index,
            channels: channels as usize,
        })
    }
}

fn audio_type(media_type: &IMFMediaType, format: &GUID, rate: u32, channels: u32) -> Result<()> {
    // SAFETY: Attribute keys and values are valid for this Media Foundation type.
    unsafe {
        mf(
            "set audio major type",
            media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio),
        )?;
        mf(
            "set audio subtype",
            media_type.SetGUID(&MF_MT_SUBTYPE, format),
        )?;
        mf(
            "set audio sample rate",
            media_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate),
        )?;
        mf(
            "set audio channel count",
            media_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels),
        )?;
        mf(
            "set audio sample width",
            media_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16),
        )
    }
}

fn pair(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn write_sample(
    writer: &IMFSinkWriter,
    stream: u32,
    bytes: &[u8],
    pts_ns: i64,
    duration_ns: i64,
) -> Result<()> {
    if pts_ns < 0 || duration_ns <= 0 {
        return Err("MP4 samples require a nonnegative PTS and positive duration".into());
    }
    let end_ns = pts_ns
        .checked_add(duration_ns)
        .ok_or("MP4 sample time overflow")?;
    let time = pts_ns / 100;
    let duration = (end_ns / 100 - time).max(1);
    let size = u32::try_from(bytes.len()).map_err(|error| error.to_string())?;
    // SAFETY: A successfully locked memory buffer has at least the capacity
    // requested from MFCreateMemoryBuffer. The data is copied before unlocking.
    unsafe {
        let buffer = mf("MFCreateMemoryBuffer", MFCreateMemoryBuffer(size))?;
        let mut dest = null_mut();
        mf("lock sample buffer", buffer.Lock(&mut dest, None, None))?;
        ptr::copy_nonoverlapping(bytes.as_ptr(), dest, bytes.len());
        mf("unlock sample buffer", buffer.Unlock())?;
        mf("set sample buffer size", buffer.SetCurrentLength(size))?;
        let sample = mf("MFCreateSample", MFCreateSample())?;
        mf("add sample buffer", sample.AddBuffer(&buffer))?;
        mf("set sample PTS", sample.SetSampleTime(time))?;
        mf("set sample duration", sample.SetSampleDuration(duration))?;
        mf("WriteSample", writer.WriteSample(stream, &sample))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::AudioSinkConfig;
    use windows::Win32::System::Com::COINIT_APARTMENTTHREADED;

    #[test]
    fn media_foundation_writes_mp4_even_on_sta_thread() {
        std::thread::spawn(|| {
            // Simulate a GUI thread that already initialized COM in STA mode.
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("mf_test.mp4");
            let config = SinkConfig {
                width: 64,
                height: 64,
                fps: 30,
                profile: H264Profile::Main,
                video_bitrate_kbps: Some(600),
                audio: Some(AudioSinkConfig {
                    sample_rate: 48_000,
                    channels: 2,
                    bitrate_kbps: 192,
                }),
            };
            let mut sink = MediaFoundationSink::new(&path, &config).unwrap();
            let nv12 = vec![128_u8; 64 * 64 * 3 / 2];
            let frame_ns = 1_000_000_000 / 30;
            for i in 0..10 {
                sink.write_video(&nv12, i * frame_ns, frame_ns).unwrap();
            }
            let pcm = vec![0_i16; 2048 * 2];
            sink.write_audio(&pcm, 0, 42_666_667).unwrap();
            Box::new(sink).finish().unwrap();

            let bytes = std::fs::read(&path).unwrap();
            assert!(bytes.len() > 256);
            assert_eq!(&bytes[4..8], b"ftyp");
            unsafe {
                CoUninitialize();
            }
        })
        .join()
        .unwrap();
    }
}
