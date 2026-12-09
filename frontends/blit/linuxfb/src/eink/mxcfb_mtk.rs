//! The e-ink refresh of MediaTek Kindles (`MXCFB_SEND_UPDATE_MTK`). Layouts
//! and request numbers follow KOReader's mxcfb_kindle_h.lua.

use std::fs::File;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::path::PathBuf;

use crate::Error;

// _IOW('F', 0x3B, uint32_t)
const MXCFB_SET_UPDATE_FLAGS_MTK: libc::c_ulong = 0x4004_463B;
const UPDATE_FLAGS_FAST_MODE: u32 = 0x8000_0000;
const UPDATE_FLAGS_MODE_FAST_FLAG: u32 = 1;
const TEMP_USE_AMBIENT: i32 = 0x1000;
const UPDATE_MODE_PARTIAL: u32 = 0;
const UPDATE_MODE_FULL: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Waveform {
    /// the driver picks the waveform for the region's content
    Auto,
    /// 16 grey levels, flashing: the clean full redraw
    Gc16,
}

impl Waveform {
    const fn to_mtk(self) -> u32 {
        match self {
            Self::Auto => 257,
            Self::Gc16 => 2,
        }
    }
}

#[repr(C)]
#[derive(Default)]
struct MxcfbRect {
    top: u32,
    left: u32,
    width: u32,
    height: u32,
}

#[repr(C)]
#[derive(Default)]
struct MxcfbAltBufferData {
    phys_addr: u32,
    width: u32,
    height: u32,
    alt_update_region: MxcfbRect,
}

#[repr(C)]
#[derive(Default)]
struct MxcfbSwipeData {
    direction: u32,
    steps: u32,
}

#[repr(C)]
#[derive(Default)]
struct MxcfbUpdateDataMtk {
    update_region: MxcfbRect,
    waveform_mode: u32,
    update_mode: u32,
    update_marker: u32,
    temp: i32,
    flags: u32,
    dither_mode: i32,
    quant_bit: i32,
    alt_buffer_data: MxcfbAltBufferData,
    swipe_data: MxcfbSwipeData,
    hist_bw_waveform_mode: u32,
    hist_gray_waveform_mode: u32,
    ts_pxp: u32,
    ts_epdc: u32,
}

// _IOW('F', 0x2E, struct mxcfb_update_data_mtk)
const MXCFB_SEND_UPDATE_MTK: libc::c_ulong = (1 << 30)
    | ((core::mem::size_of::<MxcfbUpdateDataMtk>() as libc::c_ulong) << 16)
    | ((b'F' as libc::c_ulong) << 8)
    | 0x2E;

/// The refresh channel of an MTK e-ink framebuffer. Open turns the driver's
/// fast mode on (it stops the driver from promoting refreshes to REAGL, as
/// KOReader does); drop turns it off again.
pub struct Refresh {
    path: PathBuf,
    file: File,
    marker: u32,
}

impl Refresh {
    pub fn open(path: &Path) -> Result<Self, Error> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map_err(|e| Error::io(path, "open", e))?;
        let refresh = Self {
            path: path.to_path_buf(),
            file,
            marker: 1,
        };
        refresh.set_fast_mode(true)?;
        Ok(refresh)
    }

    fn set_fast_mode(&self, on: bool) -> Result<(), Error> {
        let flags: u32 = UPDATE_FLAGS_FAST_MODE | if on { UPDATE_FLAGS_MODE_FAST_FLAG } else { 0 };
        // safety: the ioctl reads one u32
        if unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                MXCFB_SET_UPDATE_FLAGS_MTK as _,
                &flags,
            )
        } < 0
        {
            return Err(Error::os(&self.path, "set the MTK fast mode of"));
        }
        Ok(())
    }

    /// Refreshes `(left, top, width, height)`, clipped to `(width, height)` of
    /// the panel; a flashing refresh clears ghosting.
    pub fn update(
        &mut self,
        region: (u32, u32, u32, u32),
        panel: (u32, u32),
        waveform: Waveform,
        flashing: bool,
    ) -> Result<(), Error> {
        let (left, top, width, height) = region;
        let left = left.min(panel.0);
        let top = top.min(panel.1);
        let width = width.min(panel.0 - left);
        let height = height.min(panel.1 - top);
        if width == 0 || height == 0 {
            return Ok(());
        }
        let update = MxcfbUpdateDataMtk {
            update_region: MxcfbRect {
                top,
                left,
                width,
                height,
            },
            waveform_mode: waveform.to_mtk(),
            update_mode: if flashing {
                UPDATE_MODE_FULL
            } else {
                UPDATE_MODE_PARTIAL
            },
            update_marker: self.marker,
            temp: TEMP_USE_AMBIENT,
            ..MxcfbUpdateDataMtk::default()
        };
        self.marker = self.marker.wrapping_add(1).max(1);
        // safety: the ioctl reads one MxcfbUpdateDataMtk
        if unsafe { libc::ioctl(self.file.as_raw_fd(), MXCFB_SEND_UPDATE_MTK as _, &update) } < 0 {
            return Err(Error::os(&self.path, "send an MTK update to"));
        }
        Ok(())
    }
}

impl Drop for Refresh {
    fn drop(&mut self) {
        if let Err(e) = self.set_fast_mode(false) {
            eprintln!("blit-linuxfb: {e}");
        }
    }
}
