//! The C interface of `ffmpeg.c`.

use std::ffi::{c_char, c_int, c_void, CStr};

#[repr(C)]
pub struct RawEncoder {
    _private: [u8; 0],
}

#[repr(C)]
pub struct RawDecoder {
    _private: [u8; 0],
}

#[repr(C)]
pub struct RawPicture {
    pub handle: *mut c_void,
    pub width: c_int,
    pub height: c_int,
    pub planar: c_int,
    pub full_range: c_int,
    pub planes: [*const u8; 3],
    pub strides: [c_int; 3],
}

pub type Emit = unsafe extern "C" fn(*mut c_void, *const u8, usize, c_int, i64);

extern "C" {
    pub fn peet_encoder_open(
        name: *const c_char,
        device: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
        bits_per_second: i64,
        gop: c_int,
        error: *mut c_char,
        error_len: usize,
    ) -> *mut RawEncoder;
    pub fn peet_encoder_close(encoder: *mut RawEncoder);
    pub fn peet_encoder_set_bitrate(encoder: *mut RawEncoder, bits_per_second: i64);
    pub fn peet_encoder_encode(
        encoder: *mut RawEncoder,
        bgra: *const u8,
        stride: c_int,
        pts_us: i64,
        key: c_int,
        emit: Emit,
        user: *mut c_void,
        error: *mut c_char,
        error_len: usize,
    ) -> c_int;
    pub fn peet_decoder_open(
        gpu: *const c_char,
        error: *mut c_char,
        error_len: usize,
    ) -> *mut RawDecoder;
    pub fn peet_decoder_close(decoder: *mut RawDecoder);
    pub fn peet_decoder_send(
        decoder: *mut RawDecoder,
        data: *const u8,
        len: usize,
        pts_us: i64,
        error: *mut c_char,
        error_len: usize,
    ) -> c_int;
    pub fn peet_decoder_receive(
        decoder: *mut RawDecoder,
        out: *mut RawPicture,
        error: *mut c_char,
        error_len: usize,
    ) -> c_int;
    pub fn peet_picture_free(handle: *mut c_void);
    pub fn peet_ffmpeg_quiet(verbose: c_int);
}

/// A buffer for the message a failed call leaves.
pub struct Message([c_char; 256]);

impl Message {
    pub fn new() -> Self {
        Self([0; 256])
    }

    pub fn ptr(&mut self) -> *mut c_char {
        self.0.as_mut_ptr()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn text(&self) -> String {
        // SAFETY: zeroed at first, and only written by snprintf, which terminates it.
        unsafe { CStr::from_ptr(self.0.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    }
}

/// Stops FFmpeg printing to stderr by itself, once. `PEET_FFMPEG_LOG=1` lets it talk.
pub fn quiet() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let verbose = std::env::var_os("PEET_FFMPEG_LOG").is_some();
        // SAFETY: sets a global level; no preconditions.
        unsafe { peet_ffmpeg_quiet(verbose.into()) };
    });
}
