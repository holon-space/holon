use blit_cpu::Pixel;
use blit_cpu::PremultipliedRgbaColor;
use blit_gui::color::Color;

/// R, G, B, A bytes in memory (a little-endian u32): the 32 bpp layout of
/// the Kindle Colorsoft.
pub type Rgba32 = blit_cpu::PackedPixel<0, 8, 16, 0xff00_0000>;

/// An 8 bit grey pixel, 0 black and 255 white. An opaque colour becomes the
/// level nearest its luma among the 16 an e-ink panel shows without dithering
/// (multiples of 0x11), on every path: fill, blend and the NEON text blend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct Gray8(pub u8);

/// Rec. 601 luma times 256; the weights sum to 256, so a grey maps to itself.
#[inline(always)]
fn weighted_luma(red: u8, green: u8, blue: u8) -> u32 {
    77 * u32::from(red) + 150 * u32::from(green) + 29 * u32::from(blue)
}

/// `value / 255` rounded, exact for 0..=65025.
#[inline(always)]
fn div_255_round(value: u32) -> u8 {
    let value = value + 128;
    ((value + (value >> 8)) >> 8) as u8
}

impl Gray8 {
    /// The grey of an opaque colour: the panel level nearest its luma. Every
    /// Gray8 path takes an opaque colour's grey from here.
    #[inline(always)]
    pub fn luma(red: u8, green: u8, blue: u8) -> u8 {
        // Rounds the unshifted luma, so the snap sees the luma's fraction.
        let level = (weighted_luma(red, green, blue) + 0x11 * 128) / (0x11 * 256);
        level as u8 * 0x11
    }

    /// Blends grey `fg` over `pixels` by `color_alpha` times each coverage,
    /// rounding every division by 255. The NEON path of `blend_alpha_slice`
    /// writes the same bytes; this is its scalar tail and the host path.
    pub fn blend_coverage_slice(pixels: &mut [u8], fg: u8, color_alpha: u8, coverage: &[u8]) {
        for (pixel, &cov) in pixels.iter_mut().zip(coverage) {
            let alpha = u32::from(div_255_round(u32::from(color_alpha) * u32::from(cov)));
            *pixel = div_255_round(u32::from(*pixel) * (255 - alpha) + u32::from(fg) * alpha);
        }
    }
}

impl Pixel for Gray8 {
    #[inline(always)]
    fn blend_translucent(&mut self, color: PremultipliedRgbaColor) {
        let src = (weighted_luma(color.red, color.green, color.blue) >> 8) as u8;
        let inv = 255 - u16::from(color.alpha);
        self.0 = src.saturating_add(((u16::from(self.0) * inv + 127) / 255) as u8);
    }

    #[inline(always)]
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self(Self::luma(red, green, blue))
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

    fn blend_alpha_slice(pixels: &mut [Self], color: Color, alpha: &[u8]) {
        if color.alpha == 0 {
            return;
        }
        let len = pixels.len().min(alpha.len());
        let fg = Self::luma(color.red, color.green, color.blue);
        // safety: Gray8 is transparent over u8
        let raw = unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), len) };
        #[cfg(all(target_arch = "arm", target_feature = "neon"))]
        let done = crate::simd_arm::blend_alpha_slice(raw, fg, color.alpha, &alpha[..len]);
        #[cfg(not(all(target_arch = "arm", target_feature = "neon")))]
        let done = 0;
        Self::blend_coverage_slice(&mut raw[done..], fg, color.alpha, &alpha[done..len]);
    }

    fn blend_texture_slice_luma(pixels: &mut [Self], source: &[u8]) {
        let len = pixels.len().min(source.len());
        // safety: Gray8 is transparent over u8
        let dst = unsafe { std::slice::from_raw_parts_mut(pixels.as_mut_ptr().cast::<u8>(), len) };
        dst.copy_from_slice(&source[..len]);
    }
}
