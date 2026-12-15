#![forbid(unsafe_code)]
#![cfg_attr(feature = "libfuzzer", no_main)]

#[cfg(feature = "libfuzzer")]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    bluecaster_fuzz::fuzz_avdtp_negotiation(data);
});

#[cfg(not(feature = "libfuzzer"))]
fn main() {
    let seeds: &[&[u8]] = &[
        &[],
        &[0x00, 0x0F, 0x0F, 0x0F, 0x03, 0x03, 0x02, 0x35],
        &[0x02, 0x08, 0x2D, 0x01, 0x00, 0x00, 0xAA, 0x00, 0x3C, 0x07],
        &[0xFF; 128],
    ];
    for seed in seeds {
        bluecaster_fuzz::fuzz_avdtp_negotiation(seed);
    }
}
