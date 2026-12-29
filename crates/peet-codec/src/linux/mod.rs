//! Linux backend: H.264 through the system's FFmpeg.
//!
//! Encoding tries NVENC, then VA-API (AMD and Intel) on each GPU, then x264 on the CPU.
//! Decoding tries NVDEC, then VA-API, then the CPU. Pixels cross in system memory both ways:
//! that is how PipeWire's shared-memory frames arrive, and how the viewer uploads them.

mod ffmpeg;
mod nvenc;

use std::ffi::{c_int, c_void, CString};

use crate::{CodecError, EncodedPacket, EncoderConfig, VideoEncoder};
use ffmpeg::Message;

/// H.264 encoder.
pub struct FfmpegEncoder {
    // Before `_first`, which must be closed after it.
    raw: RawEncoder,
    _first: Option<nvenc::First>,
    name: String,
    hardware: bool,
    width: u32,
    height: u32,
    key: bool,
    /// Set when only opening it again changes the bitrate.
    reopen: Option<Reopen>,
}

/// The C encoder, closed on drop.
struct RawEncoder(*mut ffmpeg::RawEncoder);

// SAFETY: the C encoder has no thread affinity; `&mut self` keeps calls one at a time.
unsafe impl Send for RawEncoder {}

impl Drop for RawEncoder {
    fn drop(&mut self) {
        // SAFETY: opened by `FfmpegEncoder::open_raw`, closed once.
        unsafe { ffmpeg::peet_encoder_close(self.0) };
    }
}

impl std::fmt::Debug for FfmpegEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegEncoder")
            .field("name", &self.name)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// GPUs, as DRM render nodes.
fn render_nodes() -> Vec<String> {
    let mut nodes: Vec<String> = std::fs::read_dir("/dev/dri")
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("renderD"))
        .map(|name| format!("/dev/dri/{name}"))
        .collect();
    nodes.sort();
    nodes
}

impl FfmpegEncoder {
    /// The best encoder this machine has: hardware if any works, unless `hardware` is false.
    /// Width and height must be even.
    pub fn new(config: &EncoderConfig, hardware: bool) -> Result<Self, CodecError> {
        let mut tries: Vec<(&str, Option<String>)> = Vec::new();
        if hardware {
            tries.push(("h264_nvenc", None));
            tries.extend(render_nodes().into_iter().map(|n| ("h264_vaapi", Some(n))));
        }
        tries.push(("libx264", None));
        let mut reasons = Vec::new();
        for (name, device) in tries {
            match Self::open(name, device.as_deref(), config) {
                Ok(encoder) => return Ok(encoder),
                Err(err) => {
                    tracing::debug!(name, ?device, %err, "encoder unavailable");
                    reasons.push(format!("{name}: {err}"));
                }
            }
        }
        Err(CodecError::Unavailable(format!(
            "this computer needs a graphics card that encodes H.264 (NVIDIA, or AMD or Intel \
             through VA-API), or an FFmpeg that has libx264 ({})",
            reasons.join("; ")
        )))
    }

    /// One particular FFmpeg encoder, on a render node for VA-API.
    pub fn open(
        name: &str,
        device: Option<&str>,
        config: &EncoderConfig,
    ) -> Result<Self, CodecError> {
        if config.width == 0 || config.height == 0 || config.width % 2 + config.height % 2 != 0 {
            return Err(CodecError::InvalidInput(format!(
                "{}x{} is not an even, non-zero size",
                config.width, config.height
            )));
        }
        let first = match name {
            "h264_nvenc" => Some(nvenc::First::hold()?),
            _ => None,
        };
        Ok(Self {
            raw: Self::open_raw(name, device, config)?,
            _first: first,
            name: match device {
                Some(device) => format!("{name} ({device})"),
                None => name.to_string(),
            },
            hardware: name != "libx264",
            width: config.width,
            height: config.height,
            key: false,
            reopen: device.map(|device| Reopen {
                name: name.to_string(),
                device: Some(device.to_string()),
                config: *config,
            }),
        })
    }

    fn open_raw(
        name: &str,
        device: Option<&str>,
        config: &EncoderConfig,
    ) -> Result<RawEncoder, CodecError> {
        ffmpeg::quiet();
        let int = |v: u32| c_int::try_from(v).unwrap_or(c_int::MAX);
        let c_name = CString::new(name).expect("encoder names have no NUL");
        let c_device = device.map(|d| CString::new(d).expect("paths have no NUL"));
        let mut error = Message::new();
        // SAFETY: the strings outlive the call, which writes at most `error.len()` bytes.
        let raw = unsafe {
            ffmpeg::peet_encoder_open(
                c_name.as_ptr(),
                c_device.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                int(config.width),
                int(config.height),
                int(config.fps.max(1)),
                i64::from(config.bitrate_bps()),
                int(config.keyframe_interval),
                error.ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            return Err(CodecError::Encoder(error.text()));
        }
        Ok(RawEncoder(raw))
    }

    /// Changes the bitrate from the next frame on.
    ///
    /// A VA-API encoder keeps the rate it was opened with, so it is opened again, which costs a
    /// keyframe. Changes under a quarter are not worth that.
    pub fn set_bitrate(&mut self, kbps: u32) {
        if let Some(reopen) = &mut self.reopen {
            let old = reopen.config.bitrate_kbps;
            if kbps.abs_diff(old) < old / 4 {
                return;
            }
            reopen.config.bitrate_kbps = kbps;
            match Self::open_raw(&reopen.name, reopen.device.as_deref(), &reopen.config) {
                Ok(raw) => self.raw = raw,
                Err(err) => {
                    reopen.config.bitrate_kbps = old;
                    tracing::warn!(%err, kbps, "the encoder keeps its bitrate");
                }
            }
            return;
        }
        // SAFETY: `raw` is live.
        unsafe { ffmpeg::peet_encoder_set_bitrate(self.raw.0, i64::from(kbps) * 1000) };
    }
}

/// What it takes to open an encoder again, for those that cannot change their bitrate.
#[derive(Debug)]
struct Reopen {
    name: String,
    device: Option<String>,
    config: EncoderConfig,
}

unsafe extern "C" fn collect(user: *mut c_void, data: *const u8, len: usize, key: c_int, pts: i64) {
    // SAFETY: `user` is the vector `encode_bgra` passed, and the packet is valid for the call.
    let (packets, data) = unsafe {
        (
            &mut *user.cast::<Vec<EncodedPacket>>(),
            std::slice::from_raw_parts(data, len),
        )
    };
    packets.push(EncodedPacket {
        data: data.to_vec(),
        keyframe: key != 0,
        pts_us: u64::try_from(pts).unwrap_or(0),
    });
}

impl VideoEncoder for FfmpegEncoder {
    fn name(&self) -> &str {
        &self.name
    }

    fn is_hardware(&self) -> bool {
        self.hardware
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        stride: usize,
        pts_us: u64,
    ) -> Result<Vec<EncodedPacket>, CodecError> {
        if stride < self.width as usize * 4 || bgra.len() < stride * self.height as usize {
            return Err(CodecError::InvalidInput(
                "frame smaller than configured".into(),
            ));
        }
        let mut packets: Vec<EncodedPacket> = Vec::with_capacity(1);
        let mut error = Message::new();
        // SAFETY: the pixels cover `stride * height` bytes (checked above) and `packets`
        // outlives the call, during which alone `collect` runs.
        let code = unsafe {
            ffmpeg::peet_encoder_encode(
                self.raw.0,
                bgra.as_ptr(),
                c_int::try_from(stride)
                    .map_err(|_| CodecError::InvalidInput("stride too large".into()))?,
                i64::try_from(pts_us).unwrap_or(i64::MAX),
                self.key.into(),
                collect,
                (&raw mut packets).cast(),
                error.ptr(),
                error.len(),
            )
        };
        if code < 0 {
            return Err(CodecError::Encoder(error.text()));
        }
        self.key = false;
        Ok(packets)
    }

    fn request_keyframe(&mut self) {
        self.key = true;
    }
}

/// A decoded picture in system memory: 4:2:0, BT.709.
pub struct DecodedFrame {
    raw: ffmpeg::RawPicture,
}

// SAFETY: an owned, immutable picture.
unsafe impl Send for DecodedFrame {}

/// One plane of a [`DecodedFrame`].
#[derive(Debug, Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    /// Bytes per row.
    pub stride: usize,
}

impl std::fmt::Debug for DecodedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedFrame")
            .field("width", &self.width())
            .field("height", &self.height())
            .field("planar", &self.planar())
            .finish_non_exhaustive()
    }
}

impl DecodedFrame {
    pub fn width(&self) -> u32 {
        self.raw.width.max(0).cast_unsigned()
    }

    pub fn height(&self) -> u32 {
        self.raw.height.max(0).cast_unsigned()
    }

    /// Chroma in two planes (U, V) rather than one interleaved (NV12).
    pub fn planar(&self) -> bool {
        self.raw.planar != 0
    }

    /// Luma uses 0 to 255 rather than 16 to 235.
    pub fn full_range(&self) -> bool {
        self.raw.full_range != 0
    }

    /// Luma, then chroma.
    pub fn planes(&self) -> Vec<Plane<'_>> {
        let rows = self.height() as usize;
        let count = if self.planar() { 3 } else { 2 };
        (0..count)
            .map(|i| {
                let stride = usize::try_from(self.raw.strides[i]).unwrap_or(0);
                let rows = if i == 0 { rows } else { rows.div_ceil(2) };
                Plane {
                    // SAFETY: FFmpeg's planes hold `stride` bytes for each row, and live as
                    // long as the frame `handle` owns.
                    data: unsafe { std::slice::from_raw_parts(self.raw.planes[i], stride * rows) },
                    stride,
                }
            })
            .collect()
    }
}

impl Drop for DecodedFrame {
    fn drop(&mut self) {
        // SAFETY: the handle is owned by this value alone.
        unsafe { ffmpeg::peet_picture_free(self.raw.handle) };
    }
}

/// H.264 decoder. Each access unit in gives its picture out, without reordering delay.
pub struct FfmpegDecoder {
    raw: *mut ffmpeg::RawDecoder,
    name: &'static str,
}

// SAFETY: as for the encoder.
unsafe impl Send for FfmpegDecoder {}

impl std::fmt::Debug for FfmpegDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegDecoder")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl FfmpegDecoder {
    /// The best decoder this machine has.
    pub fn new() -> Result<Self, CodecError> {
        for gpu in ["cuda", "vaapi"] {
            match Self::open(Some(gpu)) {
                Ok(decoder) => return Ok(decoder),
                Err(err) => tracing::debug!(gpu, %err, "GPU decoding unavailable"),
            }
        }
        Self::open(None)
    }

    /// A decoder on one FFmpeg device type (`cuda` or `vaapi`), or the CPU.
    pub fn open(gpu: Option<&'static str>) -> Result<Self, CodecError> {
        ffmpeg::quiet();
        let c_gpu = gpu.map(|g| CString::new(g).expect("no NUL"));
        let mut error = Message::new();
        // SAFETY: as in `FfmpegEncoder::open`.
        let raw = unsafe {
            ffmpeg::peet_decoder_open(
                c_gpu.as_ref().map_or(std::ptr::null(), |g| g.as_ptr()),
                error.ptr(),
                error.len(),
            )
        };
        if raw.is_null() {
            return Err(CodecError::Unavailable(error.text()));
        }
        Ok(Self {
            raw,
            name: gpu.unwrap_or("cpu"),
        })
    }

    /// Where it decodes: `cuda`, `vaapi` or `cpu`.
    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn decode(&mut self, data: &[u8], pts_us: u64) -> Result<Vec<DecodedFrame>, CodecError> {
        let mut error = Message::new();
        // SAFETY: `data` is copied during the call.
        let code = unsafe {
            ffmpeg::peet_decoder_send(
                self.raw,
                data.as_ptr(),
                data.len(),
                i64::try_from(pts_us).unwrap_or(i64::MAX),
                error.ptr(),
                error.len(),
            )
        };
        if code < 0 {
            return Err(CodecError::Encoder(error.text()));
        }
        let mut frames = Vec::with_capacity(1);
        loop {
            let mut raw = ffmpeg::RawPicture {
                handle: std::ptr::null_mut(),
                width: 0,
                height: 0,
                planar: 0,
                full_range: 0,
                planes: [std::ptr::null(); 3],
                strides: [0; 3],
            };
            // SAFETY: `raw` is a writable out-parameter, filled when the call returns 1.
            match unsafe {
                ffmpeg::peet_decoder_receive(self.raw, &mut raw, error.ptr(), error.len())
            } {
                1 => frames.push(DecodedFrame { raw }),
                0 => return Ok(frames),
                _ => return Err(CodecError::Encoder(error.text())),
            }
        }
    }
}

impl Drop for FfmpegDecoder {
    fn drop(&mut self) {
        // SAFETY: opened by `open`, closed once.
        unsafe { ffmpeg::peet_decoder_close(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: u32 = 320;
    const H: u32 = 180;

    /// A picture that is one colour (BGRx), with a stride wider than the row.
    fn solid(bgr: [u8; 3]) -> (Vec<u8>, usize) {
        let stride = W as usize * 4 + 64;
        let row: Vec<u8> = [bgr[0], bgr[1], bgr[2], 0]
            .into_iter()
            .cycle()
            .take(stride)
            .collect();
        (row.repeat(H as usize), stride)
    }

    fn config() -> EncoderConfig {
        EncoderConfig {
            width: W,
            height: H,
            fps: 60,
            bitrate_kbps: 4000,
            keyframe_interval: 240,
        }
    }

    /// As with VA-API, which this machine may not have.
    #[test]
    fn an_encoder_with_a_fixed_rate_is_opened_again() {
        let mut enc = FfmpegEncoder::open("libx264", None, &config()).unwrap();
        enc.reopen = Some(Reopen {
            name: "libx264".into(),
            device: None,
            config: config(),
        });
        let mut dec = FfmpegDecoder::open(None).unwrap();
        let (pixels, stride) = solid([0, 0, 255]);
        let mut keyframes = Vec::new();
        for i in 0u64..6 {
            match i {
                2 => enc.set_bitrate(3500),
                4 => enc.set_bitrate(2000),
                _ => {}
            }
            let packets = enc.encode_bgra(&pixels, stride, i * 16_667).unwrap();
            assert_eq!(packets.len(), 1);
            if packets[0].keyframe {
                keyframes.push(i);
            }
            let frames = dec.decode(&packets[0].data, packets[0].pts_us).unwrap();
            assert_eq!(frames.len(), 1, "frame {i}");
        }
        assert_eq!(keyframes, [0, 4]);
    }

    /// Every frame comes straight back out, keyframes appear when asked for, and colours
    /// survive as BT.709.
    fn round_trip(mut enc: FfmpegEncoder, mut dec: FfmpegDecoder) {
        // Y, U and V of each colour in BT.709 limited range.
        let colours = [
            ([0, 0, 255], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([255, 0, 0], [32, 240, 118]),
        ];
        for (i, (bgr, yuv)) in (0u64..).zip(colours.into_iter().cycle().take(9)) {
            if i == 5 {
                enc.request_keyframe();
                enc.set_bitrate(2000);
            }
            let (pixels, stride) = solid(bgr);
            let packets = enc.encode_bgra(&pixels, stride, i * 16_667).unwrap();
            assert_eq!(packets.len(), 1, "{enc:?} held frame {i} back");
            assert_eq!(packets[0].keyframe, i == 0 || i == 5, "frame {i}");
            assert_eq!(packets[0].pts_us, i * 16_667);
            assert_eq!(crate::contains_idr(&packets[0].data), packets[0].keyframe);
            let frames = dec.decode(&packets[0].data, packets[0].pts_us).unwrap();
            assert_eq!(frames.len(), 1, "{dec:?} held frame {i} back");
            let frame = &frames[0];
            assert_eq!((frame.width(), frame.height()), (W, H));
            assert!(!frame.full_range());
            let planes = frame.planes();
            let middle = |p: usize, bytes: usize, offset: usize| {
                let plane = planes[p];
                let rows = plane.data.len() / plane.stride;
                let column = W as usize / 4 * bytes;
                i32::from(plane.data[rows / 2 * plane.stride + column + offset])
            };
            let got = if frame.planar() {
                [middle(0, 2, 0), middle(1, 1, 0), middle(2, 1, 0)]
            } else {
                [middle(0, 2, 0), middle(1, 2, 0), middle(1, 2, 1)]
            };
            for (got, want) in got.into_iter().zip(yuv) {
                assert!((got - want).abs() <= 4, "frame {i}: {got} is not {want}");
            }
        }
    }

    #[test]
    fn cpu_round_trip() {
        round_trip(
            FfmpegEncoder::new(&config(), false).unwrap(),
            FfmpegDecoder::open(None).unwrap(),
        );
    }

    /// Whatever this machine's GPU offers; the CPU again on one without.
    #[test]
    fn best_round_trip() {
        let enc = FfmpegEncoder::new(&config(), true).unwrap();
        let dec = FfmpegDecoder::new().unwrap();
        eprintln!("{} to {}", enc.name(), dec.name());
        round_trip(enc, dec);
    }

    /// Closes the encoder opened first while a later one stays open, twice, and waits for the
    /// driver to notice. See [`nvenc`].
    #[test]
    #[ignore = "needs an NVIDIA GPU and 30 seconds"]
    fn nvenc_survives_closing_the_older_encoder() {
        let open = || {
            let mut enc = FfmpegEncoder::open("h264_nvenc", None, &config()).unwrap();
            let (pixels, stride) = solid([0, 0, 255]);
            for i in 0..5 {
                enc.encode_bgra(&pixels, stride, i * 16_667).unwrap();
            }
            enc
        };
        for _ in 0..2 {
            let older = open();
            let newer = open();
            drop(older);
            std::thread::sleep(std::time::Duration::from_secs(13));
            drop(newer);
        }
    }

    #[test]
    fn odd_sizes_are_refused() {
        let odd = EncoderConfig {
            width: 321,
            ..config()
        };
        assert!(matches!(
            FfmpegEncoder::new(&odd, false),
            Err(CodecError::Unavailable(_))
        ));
    }
}
