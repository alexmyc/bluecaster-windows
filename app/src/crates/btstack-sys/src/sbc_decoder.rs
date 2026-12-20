//! The Bluedroid SBC decoder for plain A2DP SBC frames (csrc/voice_codecs.c),
//! for the A2DP sink tool: SBC, SBC XQ and FastStream. A plain codec like
//! the voice ones ([`crate::voice`]): no run loop or HCI, any thread.

use std::ffi::{c_int, c_void};
use std::ptr::NonNull;

/// Most PCM samples one SBC frame gives (2 channels, 16 blocks, 8 subbands)
pub const SBC_MAX_FRAME_SAMPLES: usize = 2 * 16 * 8;

unsafe extern "C" {
    fn bluecaster_sbc_decoder_new(channels: c_int) -> *mut c_void;
    fn bluecaster_sbc_decode_frame(
        decoder: *mut c_void,
        data: *const u8,
        len: u32,
        pcm: *mut i16,
        pcm_cap: u32,
        samples: *mut u32,
        channels: *mut u32,
        rate: *mut u32,
        status: *mut c_int,
    ) -> c_int;
    fn bluecaster_sbc_decoder_free(decoder: *mut c_void);
}

/// One decoded SBC frame
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SbcFrame {
    /// Bytes of the input the frame took
    pub bytes: usize,
    /// Samples per channel written to the output
    pub samples: usize,
    pub channels: u32,
    pub rate: u32,
}

/// The Bluedroid SBC decoder
pub struct SbcDecoder(NonNull<c_void>);

// SAFETY: the decoder state is a heap block owned by this value; the
// Bluedroid decoder keeps no global state
unsafe impl Send for SbcDecoder {}

impl SbcDecoder {
    /// For a stream configured with `channels` (1: mono, the PCM one
    /// channel; otherwise interleaved stereo)
    pub fn new(channels: u32) -> SbcDecoder {
        // SAFETY: returns an owned heap state or NULL
        let p = unsafe { bluecaster_sbc_decoder_new(channels as c_int) };
        SbcDecoder(NonNull::new(p).expect("SBC decoder allocation failed"))
    }

    /// Decodes the frame at the start of `data` into `pcm` (interleaved);
    /// Err: the decoder's status (OI_STATUS)
    pub fn decode(&mut self, data: &[u8], pcm: &mut [i16; SBC_MAX_FRAME_SAMPLES]) -> Result<SbcFrame, i32> {
        let (mut samples, mut channels, mut rate, mut status) = (0u32, 0u32, 0u32, 0 as c_int);
        // SAFETY: self.0 is a live decoder; `data` has len bytes and `pcm`
        // room for pcm.len() samples, which the decoder does not exceed (it
        // checks the room it is given); the out pointers are valid
        let n = unsafe {
            bluecaster_sbc_decode_frame(
                self.0.as_ptr(),
                data.as_ptr(),
                data.len() as u32,
                pcm.as_mut_ptr(),
                pcm.len() as u32,
                &mut samples,
                &mut channels,
                &mut rate,
                &mut status,
            )
        };
        if n <= 0 {
            return Err(status);
        }
        Ok(SbcFrame { bytes: n as usize, samples: samples as usize, channels, rate })
    }
}

impl Drop for SbcDecoder {
    fn drop(&mut self) {
        // SAFETY: allocated by bluecaster_sbc_decoder_new, freed once
        unsafe { bluecaster_sbc_decoder_free(self.0.as_ptr()) };
    }
}

impl std::fmt::Debug for SbcDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SbcDecoder")
    }
}
