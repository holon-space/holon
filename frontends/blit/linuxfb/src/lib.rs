//! blit on a Linux framebuffer device: 8 bpp grey and 32 bpp RGBA panels,
//! evdev touch, fontdue text and the e-ink refresh of MediaTek Kindles.
//! Depends on blit crates and libc only, never on a Holon crate.
#![cfg_attr(
    all(target_arch = "arm", target_feature = "neon"),
    feature(stdarch_arm_neon_intrinsics)
)]

mod context;
mod error;
mod fb;
mod font;
mod pixel;
#[cfg(all(target_arch = "arm", target_feature = "neon"))]
mod simd_arm;
pub mod touch;

pub mod eink {
    pub mod mxcfb_mtk;
}

pub use context::EinkCtx;
pub use error::Error;
pub use fb::FbBuffer;
pub use fb::FbGeometry;
pub use fb::Framebuffer;
pub use font::FontdueText;
pub use pixel::Gray8;
pub use pixel::Rgba32;
