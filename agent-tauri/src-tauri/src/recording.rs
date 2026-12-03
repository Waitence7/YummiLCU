use serde::{Deserialize, Serialize};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    OnceLock,
};
use tokio::sync::broadcast;

#[derive(Clone, Debug)]
pub(crate) struct LivePreviewFrame {
    pub(crate) sequence: u64,
    pub(crate) captured_at_ms: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) jpeg: Vec<u8>,
}

static LIVE_PREVIEW_BUS: OnceLock<broadcast::Sender<LivePreviewFrame>> = OnceLock::new();
static LIVE_PREVIEW_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);

fn live_preview_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn set_live_preview_enabled(enabled: bool, ttl_ms: u64) {
    let deadline = if enabled {
        live_preview_now_ms().saturating_add(ttl_ms.clamp(500, 10_000))
    } else {
        0
    };
    LIVE_PREVIEW_DEADLINE_MS.store(deadline, Ordering::Release);
}

fn live_preview_requested() -> bool {
    let deadline = LIVE_PREVIEW_DEADLINE_MS.load(Ordering::Acquire);
    deadline > 0 && live_preview_now_ms() <= deadline
}

fn live_preview_bus() -> &'static broadcast::Sender<LivePreviewFrame> {
    LIVE_PREVIEW_BUS.get_or_init(|| {
        let (sender, _) = broadcast::channel(2);
        sender
    })
}

pub(crate) fn subscribe_live_preview() -> broadcast::Receiver<LivePreviewFrame> {
    live_preview_bus().subscribe()
}

#[derive(Clone, Debug)]
pub(crate) struct LiveStreamFrame {
    pub(crate) captured_at_ms: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) y: Vec<u8>,
    pub(crate) u: Vec<u8>,
    pub(crate) v: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LiveStreamConfig {
    pub(crate) max_width: u32,
    pub(crate) max_height: u32,
    pub(crate) fps: u32,
    pub(crate) bitrate: u64,
}

impl Default for LiveStreamConfig {
    fn default() -> Self {
        Self {
            max_width: 1280,
            max_height: 720,
            fps: 15,
            bitrate: 3_000_000,
        }
    }
}

impl LiveStreamConfig {
    pub(crate) fn new(
        max_width: u32,
        max_height: u32,
        fps: u32,
        bitrate: u64,
    ) -> Result<Self, String> {
        if !(640..=2560).contains(&max_width)
            || !(360..=1440).contains(&max_height)
            || max_width % 2 != 0
            || max_height % 2 != 0
            || !(10..=60).contains(&fps)
            || !(500_000..=20_000_000).contains(&bitrate)
        {
            return Err("실시간 중계 화질 설정이 올바르지 않습니다.".into());
        }
        Ok(Self {
            max_width,
            max_height,
            fps,
            bitrate,
        })
    }
}

static LIVE_STREAM_BUS: OnceLock<broadcast::Sender<LiveStreamFrame>> = OnceLock::new();
static LIVE_STREAM_DEADLINE_MS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn set_live_stream_enabled(enabled: bool, ttl_ms: u64) {
    let deadline = if enabled {
        live_preview_now_ms().saturating_add(ttl_ms.clamp(1_000, 15_000))
    } else {
        0
    };
    LIVE_STREAM_DEADLINE_MS.store(deadline, Ordering::Release);
}

fn live_stream_requested() -> bool {
    let deadline = LIVE_STREAM_DEADLINE_MS.load(Ordering::Acquire);
    deadline > 0 && live_preview_now_ms() <= deadline
}

fn live_stream_bus() -> &'static broadcast::Sender<LiveStreamFrame> {
    LIVE_STREAM_BUS.get_or_init(|| {
        let (sender, _) = broadcast::channel(2);
        sender
    })
}

pub(crate) fn subscribe_live_stream() -> broadcast::Receiver<LiveStreamFrame> {
    live_stream_bus().subscribe()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RecordingProfile {
    prefer_hevc: bool,
    max_width: u32,
    max_height: u32,
    fps: u32,
    hevc_bitrate: u32,
    h264_bitrate: u32,
}
impl From<crate::relay::runtime_config::Settings> for RecordingProfile {
    fn from(s: crate::relay::runtime_config::Settings) -> Self {
        Self {
            prefer_hevc: s.recording_prefer_hevc,
            max_width: s.recording_max_width as u32,
            max_height: s.recording_max_height as u32,
            fps: s.recording_fps as u32,
            hevc_bitrate: s.recording_hevc_bitrate as u32,
            h264_bitrate: s.recording_h264_bitrate as u32,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EncodingProfile {
    pub codec: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordingStatus {
    pub supported: bool,
    pub recording: bool,
    pub clip_buffer: bool,
    pub recording_path: Option<String>,
    pub recording_encoding: Option<EncodingProfile>,
    pub clip_encoding: Option<EncodingProfile>,
    pub buffered_seconds: u64,
    pub last_clip_path: Option<String>,
    pub last_error: Option<String>,
    pub video_only: bool,
    pub recording_source: String,
    pub clip_source: String,
    pub borderless_capture_requested: bool,
    pub borderless_capture_allowed: bool,
    pub borderless_capture_status: String,
    pub borderless_capture_detail: Option<String>,
    pub auto_game_recording: bool,
    pub auto_game_id: Option<String>,
    pub active_recording_metadata_path: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordedEncoding {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}
impl From<EncodingProfile> for RecordedEncoding {
    fn from(p: EncodingProfile) -> Self {
        Self { codec: p.codec.into(), width: p.width, height: p.height, fps: p.fps, bitrate: p.bitrate }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecordingSessionMetadata {
    pub schema: String,
    pub game_id: Option<String>,
    pub riot_id: Option<String>,
    pub video_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<RecordedEncoding>,
    pub source: String,
    pub automatic: bool,
    pub started_at_ms: u64,
    pub ended_at_ms: Option<u64>,
    pub game_clock_offset_ms: i64,
    pub rofl_path: Option<String>,
}

// The raw encoder buffer expects bottom-up BGRA. Resample full frames with
// checked row pitch (GPU staging textures may have padded rows).
#[cfg(any(windows, test))]
fn resize_bgra_bottom_up(src: &[u8], sw: u32, sh: u32, pitch: usize, dw: u32, dh: u32, dst: &mut Vec<u8>) -> Result<(), String> {
    let (sw, sh, dw, dh) = (sw as usize, sh as usize, dw as usize, dh as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || pitch < sw.saturating_mul(4)
        || src.len() < pitch.saturating_mul(sh - 1).saturating_add(sw.saturating_mul(4)) {
        return Err("녹화 프레임 픽셀 범위 오류".into());
    }
    let row = dw.checked_mul(4).ok_or("녹화 행 크기 오류")?;
    dst.resize(row.checked_mul(dh).ok_or("녹화 프레임 크기 오류")?, 0);
    for (y, target) in dst.chunks_exact_mut(row).enumerate() {
        let sy = (dh - 1 - y) * sh / dh;
        let source = &src[sy * pitch..sy * pitch + sw * 4];
        for (x, pixel) in target.chunks_exact_mut(4).enumerate() {
            let sx = x * sw / dw * 4;
            pixel.copy_from_slice(&source[sx..sx + 4]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod resize_tests {
    use super::resize_bgra_bottom_up;

    #[test]
    fn full_frame_bottom_up_resizing_with_padded_rows() {
        let mut source = Vec::new();
        for y in 0..4u8 {
            for x in 0..4u8 { source.extend_from_slice(&[x, y, 0, 255]); }
            source.extend_from_slice(&[99; 4]);
        }
        let mut output = Vec::new();
        resize_bgra_bottom_up(&source, 4, 4, 20, 2, 2, &mut output).unwrap();
        assert_eq!(output, [0, 2, 0, 255, 2, 2, 0, 255, 0, 0, 0, 255, 2, 0, 0, 255]);
    }

    #[test]
    fn rejects_invalid_stride_and_truncated_frame() {
        let mut output = Vec::new();
        assert!(resize_bgra_bottom_up(&[0; 64], 4, 4, 12, 2, 2, &mut output).is_err());
        assert!(resize_bgra_bottom_up(&[0; 63], 4, 4, 16, 2, 2, &mut output).is_err());
    }
}

#[cfg(windows)]
mod imp {
    use std::{
        collections::{HashSet, VecDeque},
        fs,
        path::{Path, PathBuf},
        sync::{Mutex, MutexGuard, OnceLock},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use libwebrtc::{native::yuv_helper, prelude::I420Buffer};
    use serde::{Deserialize, Serialize};
    use windows::{
        core::HSTRING,
        Foundation::TimeSpan,
        Graphics::Capture::{GraphicsCaptureAccess, GraphicsCaptureAccessKind},
        Media::{
            Editing::{MediaClip, MediaComposition},
            Transcoding::TranscodeFailureReason,
        },
        Security::Authorization::AppCapabilityAccess::AppCapabilityAccessStatus,
        Storage::StorageFile,
        Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
    };
    use windows_capture::{
        capture::{CaptureControl, Context, GraphicsCaptureApiHandler},
        encoder::{
            AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
            VideoSettingsSubType,
        },
        frame::Frame,
        graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl},
        monitor::Monitor,
        settings::{
            ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
            MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
        },
        window::Window,
    };

    use super::{
        live_preview_bus, live_preview_requested, live_stream_bus, live_stream_requested,
        LivePreviewFrame, LiveStreamConfig, LiveStreamFrame, RecordingSessionMetadata,
        RecordingStatus, RecordingProfile, EncodingProfile,
    };

    const LIVE_PREVIEW_INTERVAL: Duration = Duration::from_millis(333);
    const LIVE_PREVIEW_MAX_WIDTH: u32 = 960;
    const LIVE_PREVIEW_MAX_HEIGHT: u32 = 540;
    const LIVE_PREVIEW_JPEG_QUALITY: u8 = 52;
    const SEGMENT_DURATION: Duration = Duration::from_secs(10);
    const MAX_BUFFER_DURATION: Duration = Duration::from_secs(75);
    const MIN_SEGMENT_DURATION: Duration = Duration::from_millis(300);
    const LEAGUE_WINDOW_TITLES: [&str; 2] = ["League of Legends (TM) Client", "League of Legends"];

    type CaptureError = String;

    #[derive(Clone)]
    struct EncoderFlags {
        output_path: PathBuf,
        width: u32,
        height: u32,
        profile: RecordingProfile,
    }

    // Prefer the selected HEVC profile, then H.264 at the same geometry,
    // then progressively cheaper H.264 profiles. Clip buffering uses H.264
    // for compatibility with Windows MediaComposition export.
    fn encoder_candidates(width: u32, height: u32, profile: RecordingProfile) -> Vec<EncodingProfile> {
        let dims = |w, h| {
            let (w, h) = bounded_dimensions(width, height, w, h);
            ((w & !1).max(2), (h & !1).max(2))
        };
        let (w, h) = dims(profile.max_width, profile.max_height);
        let (sw, sh) = dims(profile.max_width.min(1280), profile.max_height.min(720));
        let make = |codec, width, height, fps, bitrate| EncodingProfile { codec, width, height, fps, bitrate };
        let mut candidates = Vec::new();
        if profile.prefer_hevc {
            candidates.push(make("hevc", w, h, profile.fps, profile.hevc_bitrate));
        }
        for candidate in [
            make("h264", w, h, profile.fps, profile.h264_bitrate),
            make("h264", w, h, profile.fps.min(30), profile.h264_bitrate.min(5_000_000)),
            make("h264", sw, sh, profile.fps.min(30), profile.h264_bitrate.min(3_000_000)),
            make("h264", sw, sh, profile.fps.min(24), profile.h264_bitrate.min(2_000_000)),
        ] {
            if !candidates.contains(&candidate) { candidates.push(candidate); }
        }
        candidates
    }

    static HEVC_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct LocalEncoder {
        encoder: VideoEncoder,
        selected: EncodingProfile,
        last_timestamp: Option<i64>,
        scratch: Vec<u8>,
    }
    impl LocalEncoder {
        fn new(path: &Path, width: u32, height: u32, profile: RecordingProfile, pinned: Option<EncodingProfile>) -> Result<Self, CaptureError> {
            if width < 2 || height < 2 {
                return Err(format!("영상 인코더 해상도 오류: {width}x{height}"));
            }
            let profile = RecordingProfile { prefer_hevc: profile.prefer_hevc && !HEVC_FAILED.load(std::sync::atomic::Ordering::Acquire), ..profile };
            let candidates = pinned.map(|p| vec![p]).unwrap_or_else(|| encoder_candidates(width, height, profile));
            let mut failures = Vec::new();
            for p in candidates {
                let codec = if p.codec == "hevc" { VideoSettingsSubType::HEVC } else { VideoSettingsSubType::H264 };
                match VideoEncoder::new(
                    VideoSettingsBuilder::new(p.width, p.height).sub_type(codec).bitrate(p.bitrate).frame_rate(p.fps),
                    AudioSettingsBuilder::new().disabled(true),
                    ContainerSettingsBuilder::new(),
                    path,
                ) {
                    Ok(encoder) => return Ok(Self { encoder, selected: p, last_timestamp: None, scratch: Vec::new() }),
                    Err(error) => failures.push(format!("{} {}x{}@{}fps/{}bps: {error}", p.codec, p.width, p.height, p.fps, p.bitrate)),
                }
            }
            if fs::metadata(path).is_ok_and(|info| info.len() == 0) { let _ = fs::remove_file(path); }
            Err(format!("영상 인코더 시작 실패 source={width}x{height} attempts=[{}]", failures.join(" | ")))
        }

        fn send(&mut self, frame: &mut Frame) -> Result<(), CaptureError> {
            let timestamp = frame.timestamp().map_err(|e| e.to_string())?.Duration;
            // Preserve source timing; don't enqueue frames faster than the selected FPS.
            let interval = 10_000_000 / i64::from(self.selected.fps);
            if self.last_timestamp.is_some_and(|last| timestamp.saturating_sub(last) < interval.saturating_sub(5_000)) {
                return Ok(());
            }
            let p = self.selected;
            if frame.width() == p.width && frame.height() == p.height {
                if let Err(error) = self.encoder.send_frame(frame) {
                    if p.codec == "hevc" { HEVC_FAILED.store(true, std::sync::atomic::Ordering::Release); }
                    return Err(error.to_string());
                }
            } else {
                // windows-capture 2.0.1 copies/crops mismatched GPU surfaces; it
                // does NOT scale them. Explicitly resize the whole image.
                let mut buffer = frame.buffer().map_err(|e| e.to_string())?;
                let (w, h, pitch) = (buffer.width(), buffer.height(), buffer.row_pitch() as usize);
                let raw = buffer.as_raw_buffer();
                super::resize_bgra_bottom_up(raw, w, h, pitch, p.width, p.height, &mut self.scratch)?;
                if let Err(error) = self.encoder.send_frame_buffer(&self.scratch, timestamp) {
                    if p.codec == "hevc" { HEVC_FAILED.store(true, std::sync::atomic::Ordering::Release); }
                    return Err(error.to_string());
                }
            }
            self.last_timestamp = Some(timestamp);
            Ok(())
        }

        fn finish(self) -> Result<(), CaptureError> {
            let result = self.encoder.finish().map_err(|e| e.to_string());
            if result.is_err() && self.selected.codec == "hevc" {
                HEVC_FAILED.store(true, std::sync::atomic::Ordering::Release);
            }
            result
        }
    }

    fn validate_recorded_video(path: &Path) -> Result<u64, CaptureError> {
        use std::io::{Read, Seek, SeekFrom};
        let size = fs::metadata(path)
            .map_err(|error| format!("녹화 파일 조회 실패: {error}"))?
            .len();
        if size < 1024 {
            return Err(format!("녹화 파일이 비었거나 너무 작습니다: bytes={size}"));
        }
        let mut file =
            fs::File::open(path).map_err(|error| format!("녹화 파일 확인 실패: {error}"))?;
        let mut position = 0_u64;
        let mut first_box = true;
        // Inspect top-level MP4 atom headers, without reading video payloads.
        // An MP4 that has ftyp/mdat but no moov cannot be played in WebView2.
        while position + 8 <= size {
            file.seek(SeekFrom::Start(position))
                .map_err(|error| format!("MP4 box 탐색 실패: {error}"))?;
            let mut header = [0_u8; 8];
            file.read_exact(&mut header)
                .map_err(|error| format!("MP4 box 헤더 읽기 실패: {error}"))?;
            let length = u32::from_be_bytes(header[..4].try_into().unwrap());
            let box_type = &header[4..8];
            if first_box && box_type != b"ftyp" {
                return Err(format!("녹화 파일 MP4 ftyp 헤더가 없습니다: bytes={size}"));
            }
            first_box = false;
            let box_size = match length {
                0 => size - position,
                1 => {
                    let mut extended = [0_u8; 8];
                    file.read_exact(&mut extended)
                        .map_err(|error| format!("MP4 extended box 오류: {error}"))?;
                    u64::from_be_bytes(extended)
                }
                length => u64::from(length),
            };
            let min_size = if length == 1 { 16 } else { 8 };
            if box_size < min_size || box_size > size - position {
                return Err(format!(
                    "잘못된 MP4 box 크기: offset={position} bytes={size}"
                ));
            }
            if box_type == b"moov" {
                return Ok(size);
            }
            position += box_size;
        }
        Err(format!("녹화 MP4 인덱스(moov)가 없습니다: bytes={size}"))
    }

    struct GeneralCapture {
        encoder: Option<LocalEncoder>,
        last_preview_at: Instant,
        preview_sequence: u64,
    }

    fn bounded_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
        if width == 0 || height == 0 {
            return (0, 0);
        }
        if width <= max_width && height <= max_height {
            return (width, height);
        }
        let width_scale = width as f64 / max_width as f64;
        let height_scale = height as f64 / max_height as f64;
        let scale = width_scale.max(height_scale).max(1.0);
        let out_width = ((width as f64 / scale).round() as u32).clamp(1, max_width);
        let out_height = ((height as f64 / scale).round() as u32).clamp(1, max_height);
        (out_width, out_height)
    }

    fn encode_jpeg_frame(
        frame: &mut Frame,
        max_width: u32,
        max_height: u32,
        quality: u8,
    ) -> Result<(u64, u32, u32, Vec<u8>), CaptureError> {
        let mut buffer = frame
            .buffer()
            .map_err(|error| format!("실시간 프리뷰 프레임 읽기 실패: {error}"))?;
        let source_width = buffer.width();
        let source_height = buffer.height();
        let row_pitch = buffer.row_pitch() as usize;
        let (width, height) =
            bounded_dimensions(source_width, source_height, max_width, max_height);
        if width == 0 || height == 0 {
            return Err("실시간 프리뷰 프레임 크기가 올바르지 않습니다.".into());
        }
        let raw = buffer.as_raw_buffer();
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for target_y in 0..height {
            let source_y =
                (u64::from(target_y) * u64::from(source_height) / u64::from(height)) as usize;
            for target_x in 0..width {
                let source_x =
                    (u64::from(target_x) * u64::from(source_width) / u64::from(width)) as usize;
                let index = source_y
                    .saturating_mul(row_pitch)
                    .saturating_add(source_x.saturating_mul(4));
                if index + 2 >= raw.len() {
                    return Err("실시간 프리뷰 픽셀 범위가 올바르지 않습니다.".into());
                }
                // Capture settings are ColorFormat::Bgra8. JPEG expects RGB.
                rgb.push(raw[index + 2]);
                rgb.push(raw[index + 1]);
                rgb.push(raw[index]);
            }
        }
        let mut jpeg = Vec::with_capacity((width as usize * height as usize).saturating_div(2));
        jpeg_encoder::Encoder::new(&mut jpeg, quality)
            .encode(
                &rgb,
                u16::try_from(width).map_err(|_| "실시간 프리뷰 너비가 너무 큽니다.")?,
                u16::try_from(height).map_err(|_| "실시간 프리뷰 높이가 너무 큽니다.")?,
                jpeg_encoder::ColorType::Rgb,
            )
            .map_err(|error| format!("실시간 프리뷰 JPEG 인코딩 실패: {error}"))?;
        Ok((timestamp_ms() as u64, width, height, jpeg))
    }

    fn encode_live_preview(
        frame: &mut Frame,
        sequence: u64,
    ) -> Result<LivePreviewFrame, CaptureError> {
        let (captured_at_ms, width, height, jpeg) = encode_jpeg_frame(
            frame,
            LIVE_PREVIEW_MAX_WIDTH,
            LIVE_PREVIEW_MAX_HEIGHT,
            LIVE_PREVIEW_JPEG_QUALITY,
        )?;
        Ok(LivePreviewFrame {
            sequence,
            captured_at_ms,
            width,
            height,
            jpeg,
        })
    }

    fn encode_live_stream(
        frame: &mut Frame,
        config: LiveStreamConfig,
    ) -> Result<LiveStreamFrame, CaptureError> {
        let mut buffer = frame
            .buffer()
            .map_err(|error| format!("실시간 중계 프레임 읽기 실패: {error}"))?;
        let source_width = buffer.width();
        let source_height = buffer.height();
        let row_pitch = buffer.row_pitch();
        let (mut width, mut height) = bounded_dimensions(
            source_width,
            source_height,
            config.max_width,
            config.max_height,
        );
        width &= !1;
        height &= !1;
        if source_width == 0 || source_height == 0 || width < 2 || height < 2 {
            return Err("실시간 중계 프레임 크기가 올바르지 않습니다.".into());
        }

        let raw = buffer.as_raw_buffer();
        let min_row_bytes = source_width as usize * 4;
        let row_pitch_usize = row_pitch as usize;
        let required_len = row_pitch_usize
            .saturating_mul(source_height.saturating_sub(1) as usize)
            .saturating_add(min_row_bytes);
        if row_pitch_usize < min_row_bytes || raw.len() < required_len {
            return Err("실시간 중계 픽셀 범위가 올바르지 않습니다.".into());
        }

        // windows-capture Bgra8 is byte-compatible with libyuv's little-endian
        // ARGB memory layout (B, G, R, A). Use libwebrtc's SIMD-optimized libyuv
        // conversion instead of doing millions of per-pixel Rust operations in
        // the GraphicsCapture callback. Downscaling is also delegated to libyuv.
        let mut source_i420 = I420Buffer::new(source_width, source_height);
        let (stride_y, stride_u, stride_v) = source_i420.strides();
        {
            let (dst_y, dst_u, dst_v) = source_i420.data_mut();
            yuv_helper::argb_to_i420(
                raw,
                row_pitch,
                dst_y,
                stride_y,
                dst_u,
                stride_u,
                dst_v,
                stride_v,
                source_width as i32,
                source_height as i32,
            );
        }

        let output_i420 = if source_width == width && source_height == height {
            source_i420
        } else {
            source_i420.scale(width as i32, height as i32)
        };
        let (y, u, v) = output_i420.data();

        Ok(LiveStreamFrame {
            captured_at_ms: timestamp_ms() as u64,
            width,
            height,
            y: y.to_vec(),
            u: u.to_vec(),
            v: v.to_vec(),
        })
    }

    impl GraphicsCaptureApiHandler for GeneralCapture {
        type Flags = EncoderFlags;
        type Error = CaptureError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self {
                encoder: Some(LocalEncoder::new(
                    &ctx.flags.output_path,
                    ctx.flags.width,
                    ctx.flags.height,
                    ctx.flags.profile, None,
                )?),
                last_preview_at: Instant::now() - LIVE_PREVIEW_INTERVAL,
                preview_sequence: 0,
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            _capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            if let Some(encoder) = self.encoder.as_mut() {
                encoder
                    .send(frame)
                    .map_err(|error| format!("녹화 프레임 인코딩 실패: {error}"))?;
            }
            let preview_bus = live_preview_bus();
            if live_preview_requested()
                && preview_bus.receiver_count() > 0
                && self.last_preview_at.elapsed() >= LIVE_PREVIEW_INTERVAL
            {
                self.last_preview_at = Instant::now();
                self.preview_sequence = self.preview_sequence.saturating_add(1);
                if let Ok(preview) = encode_live_preview(frame, self.preview_sequence) {
                    let _ = preview_bus.send(preview);
                }
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            if let Some(encoder) = self.encoder.take() {
                encoder
                    .finish()
                    .map_err(|error| format!("녹화 파일 마무리 실패: {error}"))?;
            }
            Ok(())
        }
    }

    struct LiveCapture {
        config: LiveStreamConfig,
        last_stream_at: Instant,
        last_preview_at: Instant,
        preview_sequence: u64,
    }

    impl GraphicsCaptureApiHandler for LiveCapture {
        type Flags = LiveStreamConfig;
        type Error = CaptureError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            let interval = Duration::from_secs_f64(1.0 / f64::from(ctx.flags.fps));
            Ok(Self {
                config: ctx.flags,
                last_stream_at: Instant::now() - interval,
                last_preview_at: Instant::now() - LIVE_PREVIEW_INTERVAL,
                preview_sequence: 0,
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            _capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            let stream_interval = Duration::from_secs_f64(1.0 / f64::from(self.config.fps));
            let stream_bus = live_stream_bus();
            if live_stream_requested()
                && stream_bus.receiver_count() > 0
                && self.last_stream_at.elapsed() >= stream_interval
            {
                self.last_stream_at = Instant::now();
                if let Ok(stream_frame) = encode_live_stream(frame, self.config) {
                    let _ = stream_bus.send(stream_frame);
                }
            }

            // Keep the low-bandwidth JPEG path available as a fallback even when
            // no MP4 recording is running. This capture never opens a file encoder.
            let preview_bus = live_preview_bus();
            if live_preview_requested()
                && preview_bus.receiver_count() > 0
                && self.last_preview_at.elapsed() >= LIVE_PREVIEW_INTERVAL
            {
                self.last_preview_at = Instant::now();
                self.preview_sequence = self.preview_sequence.saturating_add(1);
                if let Ok(preview) = encode_live_preview(frame, self.preview_sequence) {
                    let _ = preview_bus.send(preview);
                }
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    #[derive(Clone, Debug)]
    struct Segment {
        path: PathBuf,
        duration: Duration,
    }

    #[derive(Clone)]
    struct RollingFlags {
        directory: PathBuf,
        width: u32,
        height: u32,
        profile: RecordingProfile,
    }

    struct RollingCapture {
        directory: PathBuf,
        width: u32,
        height: u32,
        profile: RecordingProfile,
        selected: Option<EncodingProfile>,
        encoder: Option<LocalEncoder>,
        current_path: PathBuf,
        current_started: Instant,
        next_index: u64,
        segments: VecDeque<Segment>,
        protected: HashSet<PathBuf>,
    }

    impl RollingCapture {
        fn segment_path(&self, index: u64) -> PathBuf {
            self.directory.join(format!("segment-{index:06}.mp4"))
        }

        fn start_segment(&mut self) -> Result<(), CaptureError> {
            let path = self.segment_path(self.next_index);
            self.next_index = self.next_index.saturating_add(1);
            let encoder = LocalEncoder::new(&path, self.width, self.height, self.profile, self.selected)?;
            self.selected = Some(encoder.selected);
            self.encoder = Some(encoder);
            self.current_path = path;
            self.current_started = Instant::now();
            Ok(())
        }

        fn commit_current_segment(&mut self) -> Result<(), CaptureError> {
            let duration = self.current_started.elapsed();
            if let Some(encoder) = self.encoder.take() {
                encoder
                    .finish()
                    .map_err(|error| format!("클립 버퍼 세그먼트 마무리 실패: {error}"))?;
            }
            if duration >= MIN_SEGMENT_DURATION
                && fs::metadata(&self.current_path).is_ok_and(|metadata| metadata.len() > 0)
            {
                self.segments.push_back(Segment {
                    path: self.current_path.clone(),
                    duration,
                });
            } else if !self.current_path.as_os_str().is_empty() {
                let _ = fs::remove_file(&self.current_path);
            }
            Ok(())
        }

        fn rotate_segment(&mut self) -> Result<(), CaptureError> {
            self.commit_current_segment()?;
            self.start_segment()?;
            self.prune();
            Ok(())
        }

        fn buffered_duration(&self) -> Duration {
            let completed = self.segments.iter().fold(Duration::ZERO, |sum, segment| {
                sum.saturating_add(segment.duration)
            });
            let current = if self.encoder.is_some() {
                self.current_started.elapsed()
            } else {
                Duration::ZERO
            };
            completed.saturating_add(current).min(MAX_BUFFER_DURATION)
        }

        fn reserve_export(
            &mut self,
            requested: Duration,
        ) -> Result<ExportReservation, CaptureError> {
            if self.encoder.is_some() && self.current_started.elapsed() >= MIN_SEGMENT_DURATION {
                self.rotate_segment()?;
            }
            if self.segments.is_empty() {
                return Err("아직 저장할 클립 영상이 없습니다.".into());
            }

            let mut selected = Vec::new();
            let mut total = Duration::ZERO;
            for segment in self.segments.iter().rev() {
                selected.push(segment.path.clone());
                total = total.saturating_add(segment.duration);
                if total >= requested {
                    break;
                }
            }
            selected.reverse();
            for path in &selected {
                self.protected.insert(path.clone());
            }
            Ok(ExportReservation {
                paths: selected,
                requested: requested.min(total),
            })
        }

        fn release_export(&mut self, paths: &[PathBuf]) {
            for path in paths {
                self.protected.remove(path);
            }
            self.prune();
        }

        fn prune(&mut self) {
            let mut total = self.segments.iter().fold(Duration::ZERO, |sum, segment| {
                sum.saturating_add(segment.duration)
            });
            while total > MAX_BUFFER_DURATION {
                let Some(front) = self.segments.front() else {
                    break;
                };
                if self.protected.contains(&front.path) {
                    break;
                }
                let segment = self
                    .segments
                    .pop_front()
                    .expect("front segment disappeared");
                total = total.saturating_sub(segment.duration);
                let _ = fs::remove_file(segment.path);
            }
        }
    }

    impl GraphicsCaptureApiHandler for RollingCapture {
        type Flags = RollingFlags;
        type Error = CaptureError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            fs::create_dir_all(&ctx.flags.directory)
                .map_err(|error| format!("클립 버퍼 폴더 생성 실패: {error}"))?;
            let mut capture = Self {
                directory: ctx.flags.directory,
                width: ctx.flags.width,
                height: ctx.flags.height,
                profile: RecordingProfile { prefer_hevc: false, ..ctx.flags.profile },
                selected: None,
                encoder: None,
                current_path: PathBuf::new(),
                current_started: Instant::now(),
                next_index: 0,
                segments: VecDeque::new(),
                protected: HashSet::new(),
            };
            capture.start_segment()?;
            Ok(capture)
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            _capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            if self.current_started.elapsed() >= SEGMENT_DURATION {
                self.rotate_segment()?;
            }
            if let Some(encoder) = self.encoder.as_mut() {
                encoder
                    .send(frame)
                    .map_err(|error| format!("클립 버퍼 프레임 인코딩 실패: {error}"))?;
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            self.commit_current_segment()
        }
    }

    struct ExportReservation {
        paths: Vec<PathBuf>,
        requested: Duration,
    }

    struct RecordingManager {
        general: Option<CaptureControl<GeneralCapture, CaptureError>>,
        rolling: Option<CaptureControl<RollingCapture, CaptureError>>,
        live: Option<CaptureControl<LiveCapture, CaptureError>>,
        live_config: Option<LiveStreamConfig>,
        recording_path: Option<PathBuf>,
        rolling_directory: Option<PathBuf>,
        last_clip_path: Option<PathBuf>,
        last_error: Option<String>,
        clip_exporting: bool,
        recording_source: String,
        clip_source: String,
        borderless_capture_requested: bool,
        borderless_capture_allowed: bool,
        borderless_capture_status: String,
        borderless_capture_detail: Option<String>,
        auto_game_recording: bool,
        auto_game_id: Option<String>,
        active_recording_metadata_path: Option<PathBuf>,
        active_recording_metadata: Option<RecordingSessionMetadata>,
    }

    impl RecordingManager {
        fn new() -> Self {
            Self {
                general: None,
                rolling: None,
                live: None,
                live_config: None,
                recording_path: None,
                rolling_directory: None,
                last_clip_path: None,
                last_error: None,
                clip_exporting: false,
                recording_source: "monitor".into(),
                clip_source: "leagueWindow".into(),
                borderless_capture_requested: false,
                borderless_capture_allowed: false,
                borderless_capture_status: "not_requested".into(),
                borderless_capture_detail: None,
                auto_game_recording: false,
                auto_game_id: None,
                active_recording_metadata_path: None,
                active_recording_metadata: None,
            }
        }

        fn cleanup_finished(&mut self) {
            if self
                .general
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
            {
                if let Some(control) = self.general.take() {
                    if let Err(error) = control.wait() {
                        self.last_error = Some(format!("녹화 세션 종료 오류: {error}"));
                    }
                }
            }
            if self
                .rolling
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
            {
                if let Some(control) = self.rolling.take() {
                    if let Err(error) = control.wait() {
                        self.last_error = Some(format!("클립 버퍼 종료 오류: {error}"));
                    }
                }
            }
            if self.live.as_ref().is_some_and(CaptureControl::is_finished) {
                if let Some(control) = self.live.take() {
                    if let Err(error) = control.wait() {
                        self.last_error = Some(format!("실시간 중계 캡처 종료 오류: {error}"));
                    }
                }
                self.live_config = None;
            }
        }

        fn status(&mut self) -> RecordingStatus {
            self.cleanup_finished();
            let buffered_seconds = self
                .rolling
                .as_ref()
                .map(|control| control.callback().lock().buffered_duration().as_secs())
                .unwrap_or(0);
            RecordingStatus {
                supported: is_capture_supported(),
                recording: self.general.is_some(),
                clip_buffer: self.rolling.is_some(),
                recording_path: self.recording_path.as_ref().map(path_string),
                recording_encoding: self.general.as_ref().and_then(|control| control.callback().lock().encoder.as_ref().map(|e| e.selected)),
                clip_encoding: self.rolling.as_ref().and_then(|control| control.callback().lock().selected),
                buffered_seconds,
                last_clip_path: self.last_clip_path.as_ref().map(path_string),
                last_error: self.last_error.clone(),
                video_only: true,
                recording_source: self.recording_source.clone(),
                clip_source: self.clip_source.clone(),
                borderless_capture_requested: self.borderless_capture_requested,
                borderless_capture_allowed: self.borderless_capture_allowed,
                borderless_capture_status: self.borderless_capture_status.clone(),
                borderless_capture_detail: self.borderless_capture_detail.clone(),
                auto_game_recording: self.auto_game_recording,
                auto_game_id: self.auto_game_id.clone(),
                active_recording_metadata_path: self
                    .active_recording_metadata_path
                    .as_ref()
                    .map(path_string),
            }
        }
    }

    static MANAGER: OnceLock<Mutex<RecordingManager>> = OnceLock::new();

    fn manager() -> &'static Mutex<RecordingManager> {
        MANAGER.get_or_init(|| {
            let mut manager = RecordingManager::new();
            if let Some(state) = load_borderless_state() {
                manager.borderless_capture_requested = state.requested;
                manager.borderless_capture_allowed = state.allowed;
                manager.borderless_capture_status = state.status;
                manager.borderless_capture_detail = state.detail;
            }
            Mutex::new(manager)
        })
    }

    fn lock_manager() -> Result<MutexGuard<'static, RecordingManager>, String> {
        manager()
            .lock()
            .map_err(|_| "녹화 상태 잠금이 손상되었습니다.".to_string())
    }

    fn is_capture_supported() -> bool {
        let Ok(_winrt) = WinRtGuard::new() else {
            return false;
        };
        GraphicsCaptureApi::is_supported().unwrap_or(false)
    }

    fn ensure_capture_supported() -> Result<(), String> {
        if is_capture_supported() {
            Ok(())
        } else {
            Err("이 Windows 버전에서는 Windows Graphics Capture를 사용할 수 없습니다. Windows 10 1903 이상이 필요합니다.".into())
        }
    }

    fn timestamp_ms() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    }

    fn path_string(path: &PathBuf) -> String {
        path.to_string_lossy().into_owned()
    }

    fn video_root() -> PathBuf {
        dirs::video_dir()
            .or_else(|| dirs::home_dir().map(|home| home.join("Videos")))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Yummi")
    }

    fn recording_directory() -> PathBuf {
        video_root().join("Recordings")
    }

    fn clip_directory() -> PathBuf {
        video_root().join("Clips")
    }

    fn rolling_root() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Yummi")
            .join("recording-buffer")
    }

    fn borderless_state_path() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("Yummi")
            .join("capture-borderless.json")
    }

    #[derive(Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct BorderlessState {
        requested: bool,
        allowed: bool,
        status: String,
        #[serde(default)]
        detail: Option<String>,
    }

    fn load_borderless_state() -> Option<BorderlessState> {
        let raw = fs::read_to_string(borderless_state_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn save_borderless_state(state: &BorderlessState) {
        let path = borderless_state_path();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(raw) = serde_json::to_vec_pretty(state) {
            let _ = fs::write(path, raw);
        }
    }

    fn metadata_path_for_video(video: &Path) -> PathBuf {
        video.with_extension("json")
    }

    fn write_session_metadata(
        path: &Path,
        metadata: &RecordingSessionMetadata,
    ) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("녹화 메타데이터 폴더 생성 실패: {error}"))?;
        }
        let raw = serde_json::to_vec_pretty(metadata)
            .map_err(|error| format!("녹화 메타데이터 직렬화 실패: {error}"))?;
        fs::write(path, raw).map_err(|error| format!("녹화 메타데이터 저장 실패: {error}"))
    }

    fn read_session_metadata(path: &Path) -> Option<RecordingSessionMetadata> {
        let raw = fs::read(path).ok()?;
        serde_json::from_slice(&raw).ok()
    }

    fn persisted_sessions() -> Vec<(PathBuf, RecordingSessionMetadata)> {
        let Ok(entries) = fs::read_dir(recording_directory()) else {
            return Vec::new();
        };
        let mut rows = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("json") {
                    return None;
                }
                read_session_metadata(&path).map(|metadata| (path, metadata))
            })
            .collect::<Vec<_>>();
        rows.sort_by_key(|(_, metadata)| std::cmp::Reverse(metadata.started_at_ms));
        rows.truncate(100);
        rows
    }

    fn draw_border_setting(manager: &RecordingManager) -> DrawBorderSettings {
        if manager.borderless_capture_allowed {
            DrawBorderSettings::WithoutBorder
        } else {
            DrawBorderSettings::Default
        }
    }

    fn league_window() -> Result<Window, String> {
        let windows =
            Window::enumerate().map_err(|error| format!("Windows 창 목록 조회 실패: {error}"))?;
        for preferred in LEAGUE_WINDOW_TITLES {
            if let Some(window) = windows.iter().find(|window| {
                window
                    .title()
                    .is_ok_and(|title| title.eq_ignore_ascii_case(preferred))
            }) {
                return Ok(*window);
            }
        }
        windows
            .into_iter()
            .find(|window| {
                window.title().is_ok_and(|title| {
                    let title = title.to_ascii_lowercase();
                    title.contains("league of legends") && !title.contains("client")
                })
            })
            .ok_or_else(|| {
                "League of Legends 게임 창을 찾지 못했습니다. 게임에 진입한 뒤 다시 시도해 주세요."
                    .into()
            })
    }

    fn monitor_for_general_recording() -> Result<Monitor, String> {
        if let Ok(window) = league_window() {
            if let Some(monitor) = window.monitor() {
                return Ok(monitor);
            }
        }
        Monitor::primary().map_err(|error| format!("주 모니터를 찾지 못했습니다: {error}"))
    }

    fn general_monitor_settings(
        monitor: Monitor,
        output_path: PathBuf,
        draw_border: DrawBorderSettings,
        profile: RecordingProfile,
    ) -> Result<Settings<EncoderFlags, Monitor>, String> {
        let width = monitor
            .width()
            .map_err(|error| format!("모니터 너비 조회 실패: {error}"))?;
        let height = monitor
            .height()
            .map_err(|error| format!("모니터 높이 조회 실패: {error}"))?;
        Ok(Settings::new(
            monitor,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            EncoderFlags {
                output_path,
                width,
                height,
                profile,
            },
        ))
    }

    fn rolling_window_settings(
        window: Window,
        directory: PathBuf,
        draw_border: DrawBorderSettings,
        profile: RecordingProfile,
    ) -> Result<Settings<RollingFlags, Window>, String> {
        let width = u32::try_from(
            window
                .width()
                .map_err(|error| format!("게임 창 너비 조회 실패: {error}"))?,
        )
        .map_err(|_| "게임 창 너비가 올바르지 않습니다.".to_string())?;
        let height = u32::try_from(
            window
                .height()
                .map_err(|error| format!("게임 창 높이 조회 실패: {error}"))?,
        )
        .map_err(|_| "게임 창 높이가 올바르지 않습니다.".to_string())?;
        Ok(Settings::new(
            window,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            RollingFlags {
                directory,
                width,
                height,
                profile,
            },
        ))
    }

    fn general_window_settings(
        window: Window,
        output_path: PathBuf,
        draw_border: DrawBorderSettings,
        profile: RecordingProfile,
    ) -> Result<Settings<EncoderFlags, Window>, String> {
        let width = u32::try_from(
            window
                .width()
                .map_err(|error| format!("게임 창 너비 조회 실패: {error}"))?,
        )
        .map_err(|_| "게임 창 너비가 올바르지 않습니다.".to_string())?;
        let height = u32::try_from(
            window
                .height()
                .map_err(|error| format!("게임 창 높이 조회 실패: {error}"))?,
        )
        .map_err(|_| "게임 창 높이가 올바르지 않습니다.".to_string())?;
        Ok(Settings::new(
            window,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            EncoderFlags {
                output_path,
                width,
                height,
                profile,
            },
        ))
    }

    fn rolling_monitor_settings(
        monitor: Monitor,
        directory: PathBuf,
        draw_border: DrawBorderSettings,
        profile: RecordingProfile,
    ) -> Result<Settings<RollingFlags, Monitor>, String> {
        let width = monitor
            .width()
            .map_err(|error| format!("모니터 너비 조회 실패: {error}"))?;
        let height = monitor
            .height()
            .map_err(|error| format!("모니터 높이 조회 실패: {error}"))?;
        Ok(Settings::new(
            monitor,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            RollingFlags {
                directory,
                width,
                height,
                profile,
            },
        ))
    }

    fn live_window_settings(
        window: Window,
        config: LiveStreamConfig,
        draw_border: DrawBorderSettings,
    ) -> Settings<LiveStreamConfig, Window> {
        Settings::new(
            window,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            config,
        )
    }

    fn live_monitor_settings(
        monitor: Monitor,
        config: LiveStreamConfig,
        draw_border: DrawBorderSettings,
    ) -> Settings<LiveStreamConfig, Monitor> {
        Settings::new(
            monitor,
            CursorCaptureSettings::Default,
            draw_border,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            config,
        )
    }

    fn normalized_source(source: Option<&str>, default: &str) -> Result<&'static str, String> {
        match source.unwrap_or(default) {
            "monitor" => Ok("monitor"),
            "leagueWindow" => Ok("leagueWindow"),
            _ => Err("캡처 대상은 monitor 또는 leagueWindow 여야 합니다.".into()),
        }
    }

    pub(super) fn status() -> Result<RecordingStatus, String> {
        Ok(lock_manager()?.status())
    }

    pub(super) fn start_live_stream_capture(config: LiveStreamConfig) -> Result<(), String> {
        ensure_capture_supported()?;
        let existing = {
            let mut manager = lock_manager()?;
            manager.cleanup_finished();
            if manager.live.is_some() && manager.live_config == Some(config) {
                return Ok(());
            }
            manager.live.take()
        };
        if let Some(control) = existing {
            control
                .stop()
                .map_err(|error| format!("기존 실시간 중계 캡처 중지 실패: {error}"))?;
        }

        let draw_border = {
            let manager = lock_manager()?;
            draw_border_setting(&manager)
        };
        let control = if let Ok(window) = league_window() {
            LiveCapture::start_free_threaded(live_window_settings(window, config, draw_border))
                .map_err(|error| format!("실시간 게임 창 캡처 시작 실패: {error}"))?
        } else {
            LiveCapture::start_free_threaded(live_monitor_settings(
                monitor_for_general_recording()?,
                config,
                draw_border,
            ))
            .map_err(|error| format!("실시간 모니터 캡처 시작 실패: {error}"))?
        };

        let mut manager = lock_manager()?;
        manager.live = Some(control);
        manager.live_config = Some(config);
        manager.last_error = None;
        Ok(())
    }

    pub(super) fn stop_live_stream_capture() -> Result<(), String> {
        let control = {
            let mut manager = lock_manager()?;
            manager.cleanup_finished();
            manager.live_config = None;
            manager.live.take()
        };
        if let Some(control) = control {
            control
                .stop()
                .map_err(|error| format!("실시간 중계 캡처 중지 실패: {error}"))?;
        }
        Ok(())
    }

    fn start_recording_inner(
        source: Option<&str>,
        automatic: bool,
        game_id: Option<String>,
        riot_id: Option<String>,
        game_clock_offset_ms: i64,
        profile: RecordingProfile,
    ) -> Result<RecordingStatus, String> {
        ensure_capture_supported()?;
        let source = normalized_source(source, if automatic { "leagueWindow" } else { "monitor" })?;
        let mut manager = lock_manager()?;
        manager.cleanup_finished();
        if manager.general.is_some() {
            return Ok(manager.status());
        }

        let directory = recording_directory();
        fs::create_dir_all(&directory).map_err(|error| format!("녹화 폴더 생성 실패: {error}"))?;
        let started_at_ms = timestamp_ms() as u64;
        let path = if automatic {
            let game = game_id
                .as_deref()
                .unwrap_or("unknown")
                .chars()
                .filter(|value| value.is_ascii_alphanumeric() || *value == '-' || *value == '_')
                .collect::<String>();
            directory.join(format!("Yummi-game-{game}-{started_at_ms}.mp4"))
        } else {
            directory.join(format!("Yummi-recording-{started_at_ms}.mp4"))
        };
        let draw_border = draw_border_setting(&manager);
        let control = if source == "leagueWindow" {
            let settings = general_window_settings(league_window()?, path.clone(), draw_border, profile)?;
            GeneralCapture::start_free_threaded(settings)
                .map_err(|error| format!("일반 녹화 시작 실패: {error}"))?
        } else {
            let settings = general_monitor_settings(
                monitor_for_general_recording()?,
                path.clone(),
                draw_border,
                profile,
            )?;
            GeneralCapture::start_free_threaded(settings)
                .map_err(|error| format!("일반 녹화 시작 실패: {error}"))?
        };

        let metadata_path = metadata_path_for_video(&path);
        let metadata = RecordingSessionMetadata {
            schema: "yummi-recording-session/v1".into(),
            game_id: game_id.clone(),
            riot_id,
            video_path: path_string(&path),
            encoding: control.callback().lock().encoder.as_ref().map(|e| e.selected.into()),
            source: source.into(),
            automatic,
            started_at_ms,
            ended_at_ms: None,
            game_clock_offset_ms,
            rofl_path: None,
        };
        write_session_metadata(&metadata_path, &metadata)?;

        manager.general = Some(control);
        manager.recording_path = Some(path);
        manager.recording_source = source.into();
        manager.auto_game_recording = automatic;
        manager.auto_game_id = if automatic { game_id } else { None };
        manager.active_recording_metadata_path = Some(metadata_path);
        manager.active_recording_metadata = Some(metadata);
        manager.last_error = None;
        Ok(manager.status())
    }

    pub(super) fn start_recording(source: Option<&str>, profile: RecordingProfile) -> Result<RecordingStatus, String> {
        start_recording_inner(source, false, None, None, 0, profile)
    }

    pub(super) fn start_auto_game_recording(
        game_id: String,
        riot_id: Option<String>,
        game_clock_offset_ms: i64,
        profile: RecordingProfile,
    ) -> Result<RecordingStatus, String> {
        start_recording_inner(
            Some("leagueWindow"),
            true,
            Some(game_id),
            riot_id,
            game_clock_offset_ms,
            profile,
        )
    }

    pub(super) fn stop_recording() -> Result<RecordingStatus, String> {
        let control = {
            let mut manager = lock_manager()?;
            manager.cleanup_finished();
            manager.general.take()
        };
        if let Some(control) = control {
            control
                .stop()
                .map_err(|error| format!("일반 녹화 중지 실패: {error}"))?;
        }
        let integrity = {
            let manager = lock_manager()?;
            manager
                .recording_path
                .as_ref()
                .map(|path| validate_recorded_video(path))
        };
        let mut manager = lock_manager()?;
        if let Some(Err(error)) = &integrity {
            manager.last_error = Some(error.clone());
        }
        if let (Some(path), Some(mut metadata)) = (
            manager.active_recording_metadata_path.clone(),
            manager.active_recording_metadata.take(),
        ) {
            metadata.ended_at_ms = Some(timestamp_ms() as u64);
            if let Err(error) = write_session_metadata(&path, &metadata) {
                manager.last_error = Some(error);
            }
        }
        manager.auto_game_recording = false;
        manager.auto_game_id = None;
        manager.active_recording_metadata_path = None;
        let result = manager.status();
        if let Some(Err(error)) = integrity {
            return Err(error);
        }
        Ok(result)
    }

    pub(super) fn stop_auto_game_recording() -> Result<RecordingStatus, String> {
        let automatic = lock_manager()?.auto_game_recording;
        if !automatic {
            return status();
        }
        stop_recording()
    }

    pub(super) fn start_clip_buffer(source: Option<&str>, profile: RecordingProfile) -> Result<RecordingStatus, String> {
        ensure_capture_supported()?;
        let source = normalized_source(source, "leagueWindow")?;
        let mut manager = lock_manager()?;
        manager.cleanup_finished();
        if manager.rolling.is_some() {
            return Ok(manager.status());
        }

        let root = rolling_root();
        fs::create_dir_all(&root).map_err(|error| format!("클립 버퍼 루트 생성 실패: {error}"))?;
        let directory = root.join(format!("session-{}", timestamp_ms()));
        fs::create_dir_all(&directory).map_err(|error| format!("클립 버퍼 생성 실패: {error}"))?;
        let control = if source == "monitor" {
            let settings = rolling_monitor_settings(
                monitor_for_general_recording()?,
                directory.clone(),
                draw_border_setting(&manager),
                profile,
            )?;
            RollingCapture::start_free_threaded(settings)
                .map_err(|error| format!("클립 버퍼 시작 실패: {error}"))?
        } else {
            let settings = rolling_window_settings(
                league_window()?,
                directory.clone(),
                draw_border_setting(&manager),
                profile,
            )?;
            RollingCapture::start_free_threaded(settings)
                .map_err(|error| format!("클립 버퍼 시작 실패: {error}"))?
        };

        manager.rolling = Some(control);
        manager.rolling_directory = Some(directory);
        manager.clip_source = source.into();
        manager.last_error = None;
        Ok(manager.status())
    }

    pub(super) fn stop_clip_buffer() -> Result<RecordingStatus, String> {
        let (control, directory) = {
            let mut manager = lock_manager()?;
            manager.cleanup_finished();
            if manager.clip_exporting {
                return Err("클립 저장이 진행 중이라 버퍼를 중지할 수 없습니다.".into());
            }
            (manager.rolling.take(), manager.rolling_directory.take())
        };
        if let Some(control) = control {
            control
                .stop()
                .map_err(|error| format!("클립 버퍼 중지 실패: {error}"))?;
        }
        if let Some(directory) = directory {
            let _ = fs::remove_dir_all(directory);
        }
        Ok(lock_manager()?.status())
    }

    pub(super) fn save_last_clip(seconds: u64) -> Result<RecordingStatus, String> {
        if !(5..=60).contains(&seconds) {
            return Err("클립 길이는 5~60초 사이여야 합니다.".into());
        }

        let reservation = {
            let mut manager = lock_manager()?;
            manager.cleanup_finished();
            if manager.clip_exporting {
                return Err("이미 다른 클립을 저장하고 있습니다.".into());
            }
            let control = manager
                .rolling
                .as_ref()
                .ok_or_else(|| "클립 버퍼가 실행 중이 아닙니다.".to_string())?;
            let reservation = control
                .callback()
                .lock()
                .reserve_export(Duration::from_secs(seconds))?;
            manager.clip_exporting = true;
            reservation
        };

        fs::create_dir_all(clip_directory())
            .map_err(|error| format!("클립 폴더 생성 실패: {error}"))?;
        let output = clip_directory().join(format!("Yummi-clip-{seconds}s-{}.mp4", timestamp_ms()));
        let export_result = render_clip(&reservation.paths, reservation.requested, &output);

        let mut manager = lock_manager()?;
        manager.clip_exporting = false;
        if let Some(control) = manager.rolling.as_ref() {
            control.callback().lock().release_export(&reservation.paths);
        }
        match export_result {
            Ok(()) => {
                manager.last_clip_path = Some(output);
                manager.last_error = None;
            }
            Err(error) => {
                manager.last_error = Some(error.clone());
                let _ = fs::remove_file(&output);
                return Err(error);
            }
        }
        Ok(manager.status())
    }

    pub(super) fn request_borderless_access() -> Result<RecordingStatus, String> {
        {
            let manager = lock_manager()?;
            // Successful authorization is cached, but failed or unsupported
            // requests must remain retryable after a Windows/app update.
            if manager.borderless_capture_allowed {
                drop(manager);
                return status();
            }
        }
        let request_result = WinRtGuard::new().and_then(|_winrt| {
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
                .map_err(|error| format!("RequestAccessAsync 시작 실패: {error:?}"))?
                .get()
                .map_err(|error| format!("RequestAccessAsync 완료 실패: {error:?}"))
        });
        let (allowed, label, request_error) = match request_result {
            Ok(result) if result == AppCapabilityAccessStatus::Allowed => (true, "allowed", None),
            Ok(result) if result == AppCapabilityAccessStatus::DeniedByUser => {
                (false, "denied_by_user", None)
            }
            Ok(result) if result == AppCapabilityAccessStatus::NotDeclaredByApp => {
                (false, "not_declared_by_app", None)
            }
            Ok(result) if result == AppCapabilityAccessStatus::DeniedBySystem => {
                (false, "denied_by_system", None)
            }
            Ok(result) if result == AppCapabilityAccessStatus::UserPromptRequired => {
                (false, "prompt_required", None)
            }
            Ok(result) => (
                false,
                "unknown",
                Some(format!("Windows returned {result:?}")),
            ),
            Err(error) => (false, "unavailable", Some(error)),
        };
        let persisted = BorderlessState {
            requested: true,
            allowed,
            status: label.into(),
            detail: request_error.clone(),
        };
        save_borderless_state(&persisted);
        let mut manager = lock_manager()?;
        manager.borderless_capture_requested = true;
        manager.borderless_capture_allowed = allowed;
        manager.borderless_capture_status = label.into();
        manager.borderless_capture_detail = request_error.clone();
        if let Some(error) = request_error {
            manager.last_error = Some(format!(
                "테두리 없는 캡처: {error} · 기본 WGC 테두리 모드로 계속합니다."
            ));
        } else if allowed {
            manager.last_error = None;
        }
        Ok(manager.status())
    }

    pub(super) fn list_sessions() -> Result<Vec<RecordingSessionMetadata>, String> {
        Ok(persisted_sessions()
            .into_iter()
            .map(|(_, metadata)| metadata)
            .collect())
    }

    pub(super) fn session_for_game(
        game_id: &str,
    ) -> Result<Option<RecordingSessionMetadata>, String> {
        Ok(persisted_sessions()
            .into_iter()
            .map(|(_, metadata)| metadata)
            .find(|metadata| metadata.game_id.as_deref() == Some(game_id)))
    }

    pub(super) fn link_rofl(game_id: &str, rofl_path: &str) -> Result<(), String> {
        for (path, mut metadata) in persisted_sessions() {
            if metadata.game_id.as_deref() != Some(game_id) {
                continue;
            }
            metadata.rofl_path = Some(rofl_path.to_owned());
            write_session_metadata(&path, &metadata)?;
            let mut manager = lock_manager()?;
            if manager.auto_game_id.as_deref() == Some(game_id) {
                if let Some(active) = manager.active_recording_metadata.as_mut() {
                    active.rofl_path = Some(rofl_path.to_owned());
                }
            }
            return Ok(());
        }
        Ok(())
    }

    pub(super) fn auto_game_id() -> Option<String> {
        lock_manager()
            .ok()
            .and_then(|manager| manager.auto_game_id.clone())
    }

    struct WinRtGuard;

    impl WinRtGuard {
        fn new() -> Result<Self, String> {
            unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
                .map_err(|error| format!("WinRT 초기화 실패: {error}"))?;
            Ok(Self)
        }
    }

    impl Drop for WinRtGuard {
        fn drop(&mut self) {
            unsafe { RoUninitialize() };
        }
    }

    fn storage_file(path: &Path) -> Result<StorageFile, String> {
        let absolute =
            fs::canonicalize(path).map_err(|error| format!("영상 파일 경로 확인 실패: {error}"))?;
        StorageFile::GetFileFromPathAsync(&HSTRING::from(absolute.as_os_str()))
            .map_err(|error| format!("영상 파일 열기 실패: {error}"))?
            .get()
            .map_err(|error| format!("영상 파일 열기 실패: {error}"))
    }

    fn render_clip(paths: &[PathBuf], requested: Duration, output: &Path) -> Result<(), String> {
        if paths.is_empty() {
            return Err("클립으로 저장할 세그먼트가 없습니다.".into());
        }
        let _winrt = WinRtGuard::new()?;
        let composition =
            MediaComposition::new().map_err(|error| format!("클립 합성기 생성 실패: {error}"))?;
        let clips = composition
            .Clips()
            .map_err(|error| format!("클립 목록 생성 실패: {error}"))?;

        let mut total_ticks: i64 = 0;
        let mut created = Vec::with_capacity(paths.len());
        for path in paths {
            let file = storage_file(path)?;
            let clip = MediaClip::CreateFromFileAsync(&file)
                .map_err(|error| format!("클립 세그먼트 로드 실패: {error}"))?
                .get()
                .map_err(|error| format!("클립 세그먼트 로드 실패: {error}"))?;
            let duration = clip
                .OriginalDuration()
                .map_err(|error| format!("클립 길이 조회 실패: {error}"))?;
            total_ticks = total_ticks.saturating_add(duration.Duration.max(0));
            created.push(clip);
        }

        let requested_ticks = i64::try_from(requested.as_nanos() / 100)
            .unwrap_or(i64::MAX)
            .max(1);
        if total_ticks > requested_ticks {
            if let Some(first) = created.first() {
                first
                    .SetTrimTimeFromStart(TimeSpan {
                        Duration: total_ticks - requested_ticks,
                    })
                    .map_err(|error| format!("클립 시작점 자르기 실패: {error}"))?;
            }
        }
        for clip in created {
            clips
                .Append(&clip)
                .map_err(|error| format!("클립 합성 목록 추가 실패: {error}"))?;
        }

        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("클립 저장 폴더 생성 실패: {error}"))?;
        }
        fs::File::create(output).map_err(|error| format!("클립 출력 파일 생성 실패: {error}"))?;
        let destination = storage_file(output)?;
        let result = composition
            .RenderToFileAsync(&destination)
            .map_err(|error| format!("클립 렌더 시작 실패: {error}"))?
            .get()
            .map_err(|error| format!("클립 렌더 실패: {error}"))?;
        if result != TranscodeFailureReason::None {
            return Err(format!("클립 렌더 실패: {result:?}"));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{LiveStreamConfig, RecordingSessionMetadata, RecordingStatus, RecordingProfile};

    fn unsupported() -> String {
        "녹화 기능은 Windows 10 1903 이상에서 지원됩니다.".into()
    }

    pub(super) fn status() -> Result<RecordingStatus, String> {
        Ok(RecordingStatus {
            supported: false,
            video_only: true,
            recording_source: "monitor".into(),
            clip_source: "leagueWindow".into(),
            ..RecordingStatus::default()
        })
    }

    pub(super) fn start_live_stream_capture(_config: LiveStreamConfig) -> Result<(), String> {
        Err(unsupported())
    }
    pub(super) fn stop_live_stream_capture() -> Result<(), String> {
        Ok(())
    }
    pub(super) fn start_recording(_source: Option<&str>, _profile: RecordingProfile) -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn stop_recording() -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn start_clip_buffer(_source: Option<&str>, _profile: RecordingProfile) -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn stop_clip_buffer() -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn save_last_clip(_seconds: u64) -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn request_borderless_access() -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn start_auto_game_recording(
        _game_id: String,
        _riot_id: Option<String>,
        _game_clock_offset_ms: i64,
        _profile: RecordingProfile,
    ) -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn stop_auto_game_recording() -> Result<RecordingStatus, String> {
        Err(unsupported())
    }
    pub(super) fn list_sessions() -> Result<Vec<RecordingSessionMetadata>, String> {
        Ok(Vec::new())
    }
    pub(super) fn session_for_game(
        _game_id: &str,
    ) -> Result<Option<RecordingSessionMetadata>, String> {
        Ok(None)
    }
    pub(super) fn link_rofl(_game_id: &str, _rofl_path: &str) -> Result<(), String> {
        Ok(())
    }
    pub(super) fn auto_game_id() -> Option<String> {
        None
    }
}

pub(crate) fn start_live_stream_capture(config: LiveStreamConfig) -> Result<(), String> {
    imp::start_live_stream_capture(config)
}
pub(crate) fn stop_live_stream_capture() -> Result<(), String> {
    imp::stop_live_stream_capture()
}
pub(crate) fn status() -> Result<RecordingStatus, String> {
    imp::status()
}
pub(crate) fn start_recording(source: Option<&str>, profile: RecordingProfile) -> Result<RecordingStatus, String> {
    imp::start_recording(source, profile)
}
pub(crate) fn stop_recording() -> Result<RecordingStatus, String> {
    imp::stop_recording()
}
pub(crate) fn start_clip_buffer(source: Option<&str>, profile: RecordingProfile) -> Result<RecordingStatus, String> {
    imp::start_clip_buffer(source, profile)
}
pub(crate) fn stop_clip_buffer() -> Result<RecordingStatus, String> {
    imp::stop_clip_buffer()
}
pub(crate) fn save_last_clip(seconds: u64) -> Result<RecordingStatus, String> {
    imp::save_last_clip(seconds)
}
pub(crate) fn request_borderless_access() -> Result<RecordingStatus, String> {
    imp::request_borderless_access()
}
pub(crate) fn start_auto_game_recording(
    game_id: String,
    riot_id: Option<String>,
    game_clock_offset_ms: i64,
    profile: RecordingProfile,
) -> Result<RecordingStatus, String> {
    imp::start_auto_game_recording(game_id, riot_id, game_clock_offset_ms, profile)
}
pub(crate) fn stop_auto_game_recording() -> Result<RecordingStatus, String> {
    imp::stop_auto_game_recording()
}
pub(crate) fn list_sessions() -> Result<Vec<RecordingSessionMetadata>, String> {
    imp::list_sessions()
}
pub(crate) fn session_for_game(game_id: &str) -> Result<Option<RecordingSessionMetadata>, String> {
    imp::session_for_game(game_id)
}
pub(crate) fn link_rofl(game_id: &str, rofl_path: &str) -> Result<(), String> {
    imp::link_rofl(game_id, rofl_path)
}
pub(crate) fn auto_game_id() -> Option<String> {
    imp::auto_game_id()
}
