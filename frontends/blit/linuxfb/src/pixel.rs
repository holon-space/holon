use blit_cpu::Pixel;
use blit_cpu::PremultipliedRgbaColor;
use blit_gui::color::Color;

/// R, G, B, A bytes in memory (a little-endian u32): the 32 bpp layout of
/// the Kindle Colorsoft.
pub type Rgba32 = blit_cpu::PackedPixel<0, 8, 16, 0xff00_0000>;

/// An 8 bit grey pixel, 0 black and 255 white. An opaque colour becomes the
/// level nearest its luma among the 16 an e-ink panel shows without dithering
/// (multiples of 0x11).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct Gray8(pub u8);

impl Gray8 {
    /// Rec. 601 luma; the weights sum to 256, so a grey maps to itself.
    #[inline(always)]
    pub fn luma(red: u8, green: u8, blue: u8) -> u8 {
        ((77 * u16::from(red) + 150 * u16::from(green) + 29 * u16::from(blue)) >> 8) as u8
    }
}

impl Pixel for Gray8 {
    #[inline(always)]
    fn blend_translucent(&mut self, color: PremultipliedRgbaColor) {
        let src = Self::luma(color.red, color.green, color.blue);
        let inv = 255 - u16::from(color.alpha);
        self.0 = src.saturating_add(((u16::from(self.0) * inv + 127) / 255) as u8);
    }

    #[inline(always)]
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        // Rounds the unshifted luma, so the snap sees the luma's fraction.
        let weighted = 77 * u32::from(red) + 150 * u32::from(green) + 29 * u32::from(blue);
        let level = (weighted + 0x11 * 128) / (0x11 * 256);
        Self(level as u8 * 0x11)
    }

    #[inline(always)]
    fn to_rgba(self) -> PremultipliedRgbaColor {
        PremultipliedRgbaColor {
            red: self.0,
            green: self.0,
            blue: self.0,
            alpha: 255,
        }
    }

    #[inline(always)]
    fn background() -> Self {
        Self(255)
    }

    fn blend_slice(pixels: &mut [Self], color: PremultipliedRgbaColor) {
        match color.alpha {
            0 => {}
            255 => pixels.fill(Self::from_rgb(color.red, color.green, color.blue)),
            alpha => {
                #[cfg(all(target_arch = "arm", target_feature = "neon"))]
                {
                    let src_luma = Self::luma(color.red, color.green, color.blue);
                    // safety: Gray8 is transparent over u8
                    let raw = unsafe {
                        std::slice::from_raw_parts_mut(
                            pixels.as_mut_ptr().cast::<u8>(),
                            pixels.len(),
                        )
                    };
                    let done = crate::simd_arm::blend_slice(raw, src_luma, alpha);
                    for pixel in &mut pixels[done..] {
                        pixel.blend_translucent(color);
                    }
                }
                #[cfg(not(all(target_arch = "arm", target_feature = "neon")))]
                {
                    let _ = alpha;
                    for pixel in pixels {
                        pixel.blend_translucent(color);
                    }
                }
            }
        }
    }

    fn blend_alpha_slice(pixels: &mut [Self], color: Color, alpha: &[u8]) {
        if color.alpha == 0 {
            return;
        }
        let len = pixels.len().min(alpha.len());
        #[cfg(all(target_arch = "arm", target_feature = "neon"))]
        {
            let fg_luma = Self::luma(color.red, color.green, color.blue);
            // safety: Gray8 is transparent over u8
            let raw =
                unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), len) };
            let done = crate::simd_arm::blend_alpha_slice(raw, fg_luma, color.alpha, &alpha[..len]);
            for (pixel, &cov) in pixels[done..len].iter_mut().zip(&alpha[done..len]) {
                pixel.blend(PremultipliedRgbaColor::new(color, cov));
            }
        }
        #[cfg(not(all(target_arch = "arm", target_feature = "neon")))]
        {
            for (pixel, &cov) in pixels[..len].iter_mut().zip(&alpha[..len]) {
                pixel.blend(PremultipliedRgbaColor::new(color, cov));
            }
        }
    }

    fn blend_texture_slice_luma(pixels: &mut [Self], source: &[u8]) {
        let len = pixels.len().min(source.len());
        // safety: Gray8 is transparent over u8
        let dst = unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), len) };
        dst.copy_from_slice(&source[..len]);
    }
}
