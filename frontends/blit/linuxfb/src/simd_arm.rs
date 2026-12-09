//! NEON paths of the Gray8 blends; each returns how many pixels it did.
use core::arch::arm::*;

/// neon translucent fill on 8 bit grayscale using vmull_u8 + vrshrn_n_u16
pub fn blend_slice(pixels: &mut [u8], src_luma: u8, alpha: u8) -> usize {
    let len = pixels.len();
    let mut i = 0;
    // safety: target_feature = "neon" is enabled for armv7 cortex-a7 builds
    unsafe {
        let src = vdup_n_u8(src_luma);
        let inv = vdup_n_u8(255 - alpha);
        while i + 16 <= len {
            let ptr = pixels.as_mut_ptr().add(i);
            let dst = vld1q_u8(ptr);
            let lo = vqadd_u8(src, vrshrn_n_u16::<8>(vmull_u8(vget_low_u8(dst), inv)));
            let hi = vqadd_u8(src, vrshrn_n_u16::<8>(vmull_u8(vget_high_u8(dst), inv)));
            vst1q_u8(ptr, vcombine_u8(lo, hi));
            i += 16;
        }
        while i + 8 <= len {
            let ptr = pixels.as_mut_ptr().add(i);
            let dst = vld1_u8(ptr);
            let out = vqadd_u8(src, vrshrn_n_u16::<8>(vmull_u8(dst, inv)));
            vst1_u8(ptr, out);
            i += 8;
        }
    }
    i
}

/// neon alpha coverage blend on 8 bit grayscale with zero/opaque skips and
/// black text fast path
pub fn blend_alpha_slice(
    pixels: &mut [u8],
    fg_luma: u8,
    color_alpha: u8,
    coverage: &[u8],
) -> usize {
    let len = pixels.len().min(coverage.len());
    let opaque = color_alpha == u8::MAX;
    let mut i = 0;
    // safety: target_feature = "neon" is enabled for armv7 cortex-a7 builds
    unsafe {
        let ca = vdup_n_u8(color_alpha);
        let fg = vdup_n_u8(fg_luma);

        if fg_luma == 0 {
            while i + 8 <= len {
                let bits =
                    u64::from_ne_bytes(core::ptr::read_unaligned(coverage.as_ptr().add(i).cast()));
                if bits == 0 {
                    i += 8;
                    continue;
                }
                let ptr = pixels.as_mut_ptr().add(i);
                if opaque && bits == u64::MAX {
                    vst1_u8(ptr, fg);
                    i += 8;
                    continue;
                }
                let dst = vld1_u8(ptr);
                let cov = vld1_u8(coverage.as_ptr().add(i));
                let alpha = if opaque {
                    cov
                } else {
                    vrshrn_n_u16::<8>(vmull_u8(cov, ca))
                };
                let inv = vmvn_u8(alpha);
                vst1_u8(ptr, vrshrn_n_u16::<8>(vmull_u8(dst, inv)));
                i += 8;
            }
            return i;
        }

        while i + 8 <= len {
            let bits =
                u64::from_ne_bytes(core::ptr::read_unaligned(coverage.as_ptr().add(i).cast()));
            if bits == 0 {
                i += 8;
                continue;
            }
            let ptr = pixels.as_mut_ptr().add(i);
            if opaque && bits == u64::MAX {
                vst1_u8(ptr, fg);
                i += 8;
                continue;
            }
            let dst = vld1_u8(ptr);
            let cov = vld1_u8(coverage.as_ptr().add(i));
            let alpha = if opaque {
                cov
            } else {
                vrshrn_n_u16::<8>(vmull_u8(cov, ca))
            };
            let inv = vmvn_u8(alpha);
            let out = vrshrn_n_u16::<8>(vqaddq_u16(vmull_u8(dst, inv), vmull_u8(fg, alpha)));
            vst1_u8(ptr, out);
            i += 8;
        }
    }
    i
}
