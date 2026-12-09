use std::fs::File;
use std::fs::OpenOptions;
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::path::PathBuf;
use std::ptr::NonNull;

use blit_cpu::Pixel;
use blit_cpu::PixelBuffer;

use crate::Error;

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;
const GRAYSCALE_8BIT_INVERTED: u32 = 2;

/// The visible size and memory layout of a framebuffer; `stride` counts
/// bytes per line, padding included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbGeometry {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub bpp: u32,
}

#[repr(C)]
#[derive(Default)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

#[repr(C)]
#[derive(Default)]
struct FbVarScreenInfo {
    xres: u32,
    yres: u32,
    xres_virtual: u32,
    yres_virtual: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    grayscale: u32,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
    transp: FbBitfield,
    nonstd: u32,
    activate: u32,
    height: u32,
    width: u32,
    accel_flags: u32,
    pixclock: u32,
    left_margin: u32,
    right_margin: u32,
    upper_margin: u32,
    lower_margin: u32,
    hsync_len: u32,
    vsync_len: u32,
    sync: u32,
    vmode: u32,
    rotate: u32,
    colorspace: u32,
    reserved: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct FbFixScreenInfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    kind: u32,
    type_aux: u32,
    visual: u32,
    xpanstep: u16,
    ypanstep: u16,
    ywrapstep: u16,
    line_length: u32,
    mmio_start: libc::c_ulong,
    mmio_len: u32,
    accel: u32,
    capabilities: u16,
    reserved: [u16; 2],
}

/// A memory-mapped framebuffer: a Linux fbdev device, or a plain file with a
/// given geometry.
pub struct Framebuffer {
    path: PathBuf,
    _file: File,
    ptr: NonNull<u8>,
    len: usize,
    geometry: FbGeometry,
    id: String,
}

impl Framebuffer {
    /// Opens an fbdev device and reads its geometry from the driver.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let file = open_rw(path)?;
        let fd = file.as_raw_fd();
        let mut vinfo = FbVarScreenInfo::default();
        let mut finfo = FbFixScreenInfo::default();
        // safety: the ioctls fill the structs they are given
        if unsafe { libc::ioctl(fd, FBIOGET_VSCREENINFO as _, &mut vinfo) } < 0 {
            return Err(Error::os(path, "read the variable screen info of"));
        }
        // safety: as above
        if unsafe { libc::ioctl(fd, FBIOGET_FSCREENINFO as _, &mut finfo) } < 0 {
            return Err(Error::os(path, "read the fixed screen info of"));
        }
        if vinfo.grayscale == GRAYSCALE_8BIT_INVERTED {
            return Err(Error::device(path, "inverted greyscale is not supported"));
        }
        let id_len = finfo
            .id
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(finfo.id.len());
        let geometry = FbGeometry {
            width: vinfo.xres,
            height: vinfo.yres,
            stride: finfo.line_length,
            bpp: vinfo.bits_per_pixel,
        };
        let mut fb = Self::map(path, file, geometry, finfo.smem_len as usize)?;
        fb.id = String::from_utf8_lossy(&finfo.id[..id_len]).into_owned();
        Ok(fb)
    }

    /// Maps a plain file as a framebuffer of `geometry`; the file must hold
    /// `stride * height` bytes.
    pub fn map_file(path: &Path, geometry: FbGeometry) -> Result<Self, Error> {
        let file = open_rw(path)?;
        let len = file
            .metadata()
            .map_err(|e| Error::io(path, "stat", e))?
            .len() as usize;
        Self::map(path, file, geometry, len)
    }

    fn map(path: &Path, file: File, geometry: FbGeometry, len: usize) -> Result<Self, Error> {
        let needed = geometry.stride as usize * geometry.height as usize;
        if len < needed || needed == 0 {
            return Err(Error::device(
                path,
                format!("{len} bytes cannot hold {geometry:?} ({needed} bytes)"),
            ));
        }
        // safety: maps `len` bytes of the open file; Drop unmaps them
        let mapped = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(Error::os(path, "map"));
        }
        Ok(Self {
            path: path.to_path_buf(),
            _file: file,
            ptr: NonNull::new(mapped.cast::<u8>()).expect("mmap returned null without MAP_FAILED"),
            len,
            geometry,
            id: String::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn geometry(&self) -> FbGeometry {
        self.geometry
    }

    /// The driver's name for the device; empty for a mapped file.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The framebuffer as a pixel buffer of `P`, whose size must be the
    /// panel's depth and divide the line length.
    pub fn into_buffer<P: Pixel>(self) -> Result<FbBuffer<P>, Error> {
        let size = std::mem::size_of::<P>() as u32;
        let FbGeometry {
            width, stride, bpp, ..
        } = self.geometry;
        if size * 8 != bpp {
            return Err(Error::device(
                &self.path,
                format!("a {}-bit pixel type on a {bpp} bpp panel", size * 8),
            ));
        }
        if stride % size != 0 || stride < width * size {
            return Err(Error::device(
                &self.path,
                format!(
                    "line length {stride} is no whole number of {size}-byte pixels covering width {width}"
                ),
            ));
        }
        Ok(FbBuffer {
            stride: (stride / size) as usize,
            fb: self,
            _pixel: PhantomData,
        })
    }
}

impl Drop for Framebuffer {
    fn drop(&mut self) {
        // safety: unmaps exactly the mapping made in `map`
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

fn open_rw(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| Error::io(path, "open", e))
}

/// The pixels of a mapped framebuffer; `stride` counts pixels.
pub struct FbBuffer<P> {
    fb: Framebuffer,
    stride: usize,
    _pixel: PhantomData<P>,
}

impl<P> FbBuffer<P> {
    pub fn framebuffer(&self) -> &Framebuffer {
        &self.fb
    }
}

impl<P: Pixel> PixelBuffer for FbBuffer<P> {
    type Pixel = P;

    fn width(&self) -> usize {
        self.fb.geometry.width as usize
    }

    fn height(&self) -> usize {
        self.fb.geometry.height as usize
    }

    fn line_mut(&mut self, line: usize) -> &mut [P] {
        assert!(
            line < self.height(),
            "line {line} of a {}-line panel",
            self.height()
        );
        // safety: `into_buffer` checked that P matches the depth and that
        // `map` covers stride * height pixels; the mapping lives with self
        unsafe {
            std::slice::from_raw_parts_mut(
                self.fb.ptr.as_ptr().cast::<P>().add(line * self.stride),
                self.width(),
            )
        }
    }
}
