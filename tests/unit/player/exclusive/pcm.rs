use super::*;

/// A wrong byte here is noise at full volume.
#[test]
fn each_width_keeps_the_upper_bytes_after_the_gain() {
    let (half16, half24) = ([0, 0x40], [1, 0, 0x40]);
    let mut out = Vec::new();
    // At half gain, the last of the 24 bits moves below the 24th: only a 32-bit device keeps it.
    for (src, bits, layout, stored) in [
        (&half24[..], 24, PcmLayout::Int32, &[0x80, 0, 0, 0x20][..]),
        (&half24, 24, PcmLayout::Int24, &[0, 0, 0x20]),
        (&half16, 16, PcmLayout::Int16, &[0, 0x20]),
    ] {
        convert_pcm_frame(src, bits, layout, 0.5, &mut out);
        assert_eq!(out, stored, "{bits} bits to {layout:?}");
    }
}
