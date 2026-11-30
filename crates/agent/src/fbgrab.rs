//! Framebuffer capture: the `fbgrab` method.
//!
//! Reads a kernel framebuffer device (`/dev/fb0` by default) through the
//! fbdev ioctls and converts it to RGBA. It needs no display server and shows
//! no consent dialog, so it is the way to capture a machine whose session has
//! no usable X11/portal path. What it sees is only what the kernel's fbdev
//! layer holds: a compositor that renders straight through KMS does not write
//! `/dev/fbN`, and the frames are then stale or black. `FbGrabSource` warns
//! once when that happens rather than reporting a healthy capture of nothing.
//!
//! Selected with `capture_backend = "fbgrab"`. Linux only; `lib.rs` gates the
//! module and `config::validate` refuses the value elsewhere.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use image::RgbaImage;
use tracing::warn;

const FBIOGET_VSCREENINFO: libc::c_ulong = 0x4600;
const FBIOGET_FSCREENINFO: libc::c_ulong = 0x4602;

/// `struct fb_bitfield` from `linux/fb.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FbBitfield {
    offset: u32,
    length: u32,
    msb_right: u32,
}

/// `struct fb_var_screeninfo` from `linux/fb.h`.
///
/// The libc crate does not ship the fb types, so they are declared here. Field
/// order, widths and the `c_ulong` members must match the kernel ABI; a test
/// pins the layouts.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FbVarScreeninfo {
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

/// `struct fb_fix_screeninfo` from `linux/fb.h`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct FbFixScreeninfo {
    id: [u8; 16],
    smem_start: libc::c_ulong,
    smem_len: u32,
    type_: u32,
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

/// The parts of the two ioctl structs the conversion needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Geometry {
    width: u32,
    height: u32,
    xoffset: u32,
    yoffset: u32,
    bits_per_pixel: u32,
    line_length: u32,
    smem_len: usize,
    red: FbBitfield,
    green: FbBitfield,
    blue: FbBitfield,
}

impl Geometry {
    fn bytes_per_pixel(&self) -> usize {
        (self.bits_per_pixel as usize).div_ceil(8)
    }

    /// Offset one past the last byte the visible rectangle touches.
    fn visible_end(&self) -> usize {
        let bytes = self.bytes_per_pixel();
        let last_row =
            (self.yoffset as usize + self.height as usize - 1) * self.line_length as usize;
        last_row + (self.xoffset as usize + self.width as usize) * bytes
    }
}

/// Read the geometry, rejecting anything the conversion cannot represent
/// exactly instead of guessing.
fn read_geometry(file: &File) -> Result<Geometry> {
    let fd = file.as_raw_fd();
    let mut var = FbVarScreeninfo::default();
    let mut fix = FbFixScreeninfo::default();
    // SAFETY: both structs mirror linux/fb.h, and the kernel only writes
    // through the pointer it is handed.
    unsafe {
        if libc::ioctl(fd, FBIOGET_VSCREENINFO, &mut var) < 0 {
            bail!(
                "FBIOGET_VSCREENINFO failed: {}",
                std::io::Error::last_os_error()
            );
        }
        if libc::ioctl(fd, FBIOGET_FSCREENINFO, &mut fix) < 0 {
            bail!(
                "FBIOGET_FSCREENINFO failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    if var.xres == 0 || var.yres == 0 {
        bail!(
            "framebuffer reports an empty screen ({}x{})",
            var.xres,
            var.yres
        );
    }
    if !matches!(var.bits_per_pixel, 16 | 24 | 32) {
        bail!(
            "unsupported framebuffer depth {} bpp (need 16, 24, or 32)",
            var.bits_per_pixel
        );
    }
    if fix.line_length == 0 {
        bail!("framebuffer reports a zero stride");
    }
    let bytes_per_pixel = (var.bits_per_pixel as usize).div_ceil(8);
    let visible_row = (var.xoffset as usize + var.xres as usize) * bytes_per_pixel;
    if (fix.line_length as usize) < visible_row {
        bail!(
            "framebuffer stride {} is shorter than a {} px {} bpp row",
            fix.line_length,
            var.xres,
            var.bits_per_pixel
        );
    }

    let geometry = Geometry {
        width: var.xres,
        height: var.yres,
        xoffset: var.xoffset,
        yoffset: var.yoffset,
        bits_per_pixel: var.bits_per_pixel,
        line_length: fix.line_length,
        smem_len: fix.smem_len as usize,
        red: var.red,
        green: var.green,
        blue: var.blue,
    };
    if geometry.smem_len > 0 && geometry.smem_len < geometry.visible_end() {
        bail!(
            "framebuffer memory is {} bytes but the visible screen ends at {}",
            geometry.smem_len,
            geometry.visible_end()
        );
    }
    Ok(geometry)
}

/// How much of the device to map. `smem_len` is the driver's answer; a few
/// drivers leave it zero, so fall back to the visible extent.
fn mapping_len(geometry: &Geometry) -> usize {
    geometry.smem_len.max(geometry.visible_end())
}

/// A read-only mapping of the framebuffer device.
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(file: &File, len: usize) -> Result<Self> {
        if len == 0 {
            bail!("framebuffer has no memory to map");
        }
        // SAFETY: a read-only shared mapping of the framebuffer character
        // device; `len` bytes are mapped or the call fails.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!(
                "mapping the framebuffer failed: {}",
                std::io::Error::last_os_error()
            );
        }
        Ok(Self {
            ptr: ptr.cast(),
            len,
        })
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: `ptr`/`len` came from a successful mmap and the mapping
        // lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` are exactly what `mmap` returned.
        unsafe {
            libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

struct Inner {
    geometry: Geometry,
    mapping: Mapping,
}

/// A screen source that reads the kernel framebuffer (`/dev/fbN`).
pub struct FbGrabSource {
    device: PathBuf,
    file: File,
    inner: RefCell<Inner>,
    black_frames: Cell<u8>,
}

impl FbGrabSource {
    pub fn new(device: &Path) -> Result<Self> {
        let file = File::open(device).with_context(|| {
            format!(
                "opening the framebuffer {} (is the user in the `video` group?)",
                device.display()
            )
        })?;
        let geometry = read_geometry(&file)
            .with_context(|| format!("reading {} geometry", device.display()))?;
        let mapping = Mapping::new(&file, mapping_len(&geometry))
            .with_context(|| format!("mapping {}", device.display()))?;
        Ok(Self {
            device: device.to_path_buf(),
            file,
            inner: RefCell::new(Inner { geometry, mapping }),
            black_frames: Cell::new(0),
        })
    }

    pub fn label(&self) -> String {
        let inner = self.inner.borrow();
        format!(
            "framebuffer {} ({}x{}, {} bpp)",
            self.device.display(),
            inner.geometry.width,
            inner.geometry.height,
            inner.geometry.bits_per_pixel
        )
    }

    pub fn capture(&self) -> Result<RgbaImage> {
        let mut inner = self.inner.borrow_mut();
        let geometry = read_geometry(&self.file)?;
        if geometry != inner.geometry {
            // A mode change invalidates the old mapping; rebuild it rather
            // than indexing past its end.
            let mapping = Mapping::new(&self.file, mapping_len(&geometry))?;
            *inner = Inner { geometry, mapping };
        }
        let image = convert(&inner.geometry, inner.mapping.bytes())?;
        self.note_black(&inner.geometry, inner.mapping.bytes());
        Ok(image)
    }

    /// An fbdev buffer under a KMS compositor is all zeroes. Warn once, so a
    /// black capture is not mistaken for a working one.
    fn note_black(&self, geometry: &Geometry, bytes: &[u8]) {
        let visible = bytes.len().min(geometry.visible_end());
        // Sample rather than scan: a genuinely black frame is zero everywhere.
        let black = bytes[..visible]
            .iter()
            .step_by(97)
            .take(8192)
            .all(|&byte| byte == 0);
        if !black {
            self.black_frames.set(0);
            return;
        }
        let count = self.black_frames.get().saturating_add(1);
        self.black_frames.set(count);
        if count == 3 {
            warn!(
                device = %self.device.display(),
                "the framebuffer is all black; a compositor that renders through KMS does not \
                 mirror its scanout to /dev/fbN, so this device may not see the session"
            );
        }
    }
}

/// Describe the framebuffer for `--list-monitors`.
pub fn describe(device: &Path) -> Result<(u32, u32, String)> {
    let file = File::open(device).with_context(|| {
        format!(
            "opening the framebuffer {} (is the user in the `video` group?)",
            device.display()
        )
    })?;
    let geometry =
        read_geometry(&file).with_context(|| format!("reading {} geometry", device.display()))?;
    Ok((
        geometry.width,
        geometry.height,
        format!(
            "framebuffer {} ({} bpp)",
            device.display(),
            geometry.bits_per_pixel
        ),
    ))
}

/// Convert one framebuffer image. Split out from the device so the layout and
/// channel extraction are testable against known bytes.
fn convert(geometry: &Geometry, bytes: &[u8]) -> Result<RgbaImage> {
    let bytes_per_pixel = geometry.bytes_per_pixel();
    let stride = geometry.line_length as usize;
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let mut image = RgbaImage::new(geometry.width, geometry.height);

    for y in 0..height {
        let row = (geometry.yoffset as usize + y) * stride;
        for x in 0..width {
            let offset = row + (geometry.xoffset as usize + x) * bytes_per_pixel;
            let end = offset + bytes_per_pixel;
            if end > bytes.len() {
                bail!("framebuffer buffer is short at pixel ({x}, {y})");
            }
            let value = match bytes_per_pixel {
                2 => u16::from_ne_bytes([bytes[offset], bytes[offset + 1]]) as u32,
                3 => three_byte_value(&bytes[offset..end]),
                _ => u32::from_ne_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]),
            };
            image.put_pixel(
                x as u32,
                y as u32,
                image::Rgba([
                    channel(value, geometry.red),
                    channel(value, geometry.green),
                    channel(value, geometry.blue),
                    255,
                ]),
            );
        }
    }
    Ok(image)
}

fn three_byte_value(bytes: &[u8]) -> u32 {
    if cfg!(target_endian = "little") {
        bytes[0] as u32 | (bytes[1] as u32) << 8 | (bytes[2] as u32) << 16
    } else {
        (bytes[0] as u32) << 16 | (bytes[1] as u32) << 8 | bytes[2] as u32
    }
}

/// Pull one colour channel out of a pixel word and scale it to 8 bits using
/// the bitfields the driver reported.
fn channel(value: u32, field: FbBitfield) -> u8 {
    if field.length == 0 || field.length > 32 || field.offset >= 32 {
        return 0;
    }
    let max = (1u64 << field.length) - 1;
    let shift = if field.msb_right != 0 {
        32u32.saturating_sub(field.offset.saturating_add(field.length))
    } else {
        field.offset
    };
    let raw = ((value as u64) >> shift) & max;
    ((raw * 255 + max / 2) / max) as u8
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    fn bgrx_geometry(width: u32, height: u32, stride: u32) -> Geometry {
        Geometry {
            width,
            height,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 32,
            line_length: stride,
            smem_len: 0,
            red: FbBitfield {
                offset: 16,
                length: 8,
                ..FbBitfield::default()
            },
            green: FbBitfield {
                offset: 8,
                length: 8,
                ..FbBitfield::default()
            },
            blue: FbBitfield {
                offset: 0,
                length: 8,
                ..FbBitfield::default()
            },
        }
    }

    #[cfg_attr(test, test)]
    fn kernel_struct_layouts_are_pinned() {
        assert_eq!(std::mem::size_of::<FbVarScreeninfo>(), 160);
        // `unsigned long` widens two members on 64-bit kernels.
        let fix = if std::mem::size_of::<libc::c_ulong>() == 8 {
            80
        } else {
            64
        };
        assert_eq!(std::mem::size_of::<FbFixScreeninfo>(), fix);
    }

    #[cfg_attr(test, test)]
    fn bgrx32_with_stride_padding_is_pixel_exact() {
        // Two rows, one padding pixel each. Known-positive: asymmetric colours,
        // so a red/blue swap or a row-1 reading of the padding fails loudly.
        let geometry = bgrx_geometry(2, 2, 12);
        let mut bytes = vec![0xEE; 24];
        // Pixel (0,0) = red 0x01, green 0x02, blue 0x03.
        bytes[0..4].copy_from_slice(&0x0001_0203u32.to_ne_bytes());
        // Pixel (1,0) = red 0xFF, green 0x80, blue 0x40.
        bytes[4..8].copy_from_slice(&0x00FF_8040u32.to_ne_bytes());
        // Padding at 8..12 stays 0xEE.
        // Pixel (0,1) = red 0x11, green 0x22, blue 0x33.
        bytes[12..16].copy_from_slice(&0x0011_2233u32.to_ne_bytes());
        // Pixel (1,1) = red 0xAA, green 0xBB, blue 0xCC.
        bytes[16..20].copy_from_slice(&0x00AA_BBCCu32.to_ne_bytes());

        let image = convert(&geometry, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [0x01, 0x02, 0x03, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0xFF, 0x80, 0x40, 255]);
        assert_eq!(image.get_pixel(0, 1).0, [0x11, 0x22, 0x33, 255]);
        assert_eq!(image.get_pixel(1, 1).0, [0xAA, 0xBB, 0xCC, 255]);
    }

    #[cfg_attr(test, test)]
    fn rgb565_is_scaled_to_full_range() {
        let geometry = Geometry {
            width: 3,
            height: 1,
            xoffset: 0,
            yoffset: 0,
            bits_per_pixel: 16,
            line_length: 8,
            smem_len: 0,
            red: FbBitfield {
                offset: 11,
                length: 5,
                ..FbBitfield::default()
            },
            green: FbBitfield {
                offset: 5,
                length: 6,
                ..FbBitfield::default()
            },
            blue: FbBitfield {
                offset: 0,
                length: 5,
                ..FbBitfield::default()
            },
        };
        let mut bytes = vec![0xEE; 8];
        bytes[0..2].copy_from_slice(&0xF800u16.to_ne_bytes()); // red
        bytes[2..4].copy_from_slice(&0x07E0u16.to_ne_bytes()); // green
        bytes[4..6].copy_from_slice(&0x001Fu16.to_ne_bytes()); // blue

        let image = convert(&geometry, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(image.get_pixel(2, 0).0, [0, 0, 255, 255]);
    }

    #[cfg_attr(test, test)]
    fn short_buffer_is_rejected() {
        // Known-negative: the second row was truncated.
        let geometry = bgrx_geometry(2, 2, 8);
        assert!(convert(&geometry, &vec![0u8; 8]).is_err());
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "kernel_struct_layouts_are_pinned",
                kernel_struct_layouts_are_pinned,
            ),
            (
                "bgrx32_with_stride_padding_is_pixel_exact",
                bgrx32_with_stride_padding_is_pixel_exact,
            ),
            (
                "rgb565_is_scaled_to_full_range",
                rgb565_is_scaled_to_full_range,
            ),
            ("short_buffer_is_rejected", short_buffer_is_rejected),
        ]
    }
}
