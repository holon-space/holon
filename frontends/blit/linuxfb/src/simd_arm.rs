//! NEON path of the Gray8 coverage blend; it returns how many pixels it did.
use core::arch::arm::*;

/// `value / 255` rounded per lane, the same bytes as `div_255_round` in
/// pixel.rs.
#[inline(always)]
unsafe fn div_255_round(value: uint16x8_t) -> uint8x8_t {
    // safety: target_feature = "neon" is enabled for armv7 cortex-a7 builds
    unsafe {
        let value = vaddq_u16(value, vdupq_n_u16(128));
        vshrn_n_u16::<8>(vaddq_u16(value, vshrq_n_u16::<8>(value)))
    }
}

/// `Gray8::blend_coverage_slice` on whole groups of 8 pixels, byte for byte,
/// with skips for zero and (opaque colour) full coverage.
pub fn blend_alpha_slice(pixels: &mut [u8], fg: u8, color_alpha: u8, coverage: &[u8]) -> usize {
    let len = pixels.len().min(coverage.len());
    let opaque = color_alpha == u8::MAX;
    let mut i = 0;
    // safety: target_feature = "neon" is enabled for armv7 cortex-a7 builds
    unsafe {
        let ca = vdup_n_u8(color_alpha);
        let fg_v = vdup_n_u8(fg);
        while i + 8 <= len {
            let bits =
                u64::from_ne_bytes(core::ptr::read_unaligned(coverage.as_ptr().add(i).cast()));
            if bits == 0 {
                i += 8;
                continue;
            }
            let ptr = pixels.as_mut_ptr().add(i);
            if opaque && bits == u64::MAX {
                vst1_u8(ptr, fg_v);
                i += 8;
                continue;
            }
            let cov = vld1_u8(coverage.as_ptr().add(i));
            let alpha = if opaque {
                cov
            } else {
                div_255_round(vmull_u8(cov, ca))
            };
            let dst = vld1_u8(ptr);
            let sum = vmlal_u8(vmull_u8(dst, vmvn_u8(alpha)), fg_v, alpha);
            vst1_u8(ptr, div_255_round(sum));
            i += 8;
        }
    }
    i
}
