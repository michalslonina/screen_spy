//! KMS scanout capture: the `kmsgrab` method.
//!
//! Reads the framebuffer the kernel is currently scanning out from a DRM card
//! and converts it to RGBA. There is no display server, no portal, and no
//! consent dialog — it is the Wayland capture path that never asks the user
//! for permission.
//!
//! One kernel requirement comes with that: exporting a scanout buffer needs
//! `CAP_SYS_ADMIN`, i.e. root. An unprivileged agent can read the
//! framebuffer's geometry and format but is handed no buffer handle, so it
//! must run as a system service to capture.
//!
//! Compositors usually scan out from a *tiled* buffer (Intel, AMD and NVIDIA
//! all do), and no CPU read of that memory turns it back into a picture. Those
//! buffers are imported into EGL as a DMA-BUF and detiled by the GPU (see
//! `crate::detile`). A linear buffer is read straight from the mapping and
//! needs no GL driver at all. `kmsgrab_detile = false` turns the GPU path off
//! and makes a tiled scanout an error naming its modifier.
//!
//! Selected with `capture_backend = "kmsgrab"`. Linux only; `lib.rs` gates the
//! module and `config::validate` refuses the value elsewhere.

use std::cell::RefCell;
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use drm::control::{framebuffer, Device as ControlDevice};
use drm_fourcc::{DrmFourcc, DrmModifier};
use image::RgbaImage;

use crate::detile::Detiler;

/// An opened DRM card node, with the traits the `drm` crate needs.
struct Card {
    file: File,
    path: PathBuf,
}

impl Card {
    fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| {
            format!(
                "opening the DRM device {} (is the user in the `video` group, or root?)",
                path.display()
            )
        })?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
        })
    }
}

impl AsFd for Card {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

impl drm::Device for Card {}
impl ControlDevice for Card {}

/// The framebuffer currently bound to any CRTC. Multi-head cards are captured
/// as whichever CRTC comes first; the scanout is the whole card's frame.
fn active_framebuffer(card: &Card) -> Result<framebuffer::Handle> {
    let resources = card
        .resource_handles()
        .with_context(|| format!("listing KMS resources on {}", card.path.display()))?;
    for handle in resources.crtcs() {
        let info = card
            .get_crtc(*handle)
            .with_context(|| format!("reading a CRTC on {}", card.path.display()))?;
        if let Some(fb) = info.framebuffer() {
            return Ok(fb);
        }
    }
    bail!(
        "no CRTC on {} has a framebuffer; is a compositor or console running?",
        card.path.display()
    )
}

/// Open the configured card, or the first `/dev/dri/cardN` that has an active
/// scanout. Every failure is reported when nothing works, so a silent
/// autodetect miss is not mistaken for a missing card.
fn open_first_active(device: Option<&Path>) -> Result<(Card, framebuffer::Handle)> {
    if let Some(path) = device {
        let card = Card::open(path)?;
        let fb = active_framebuffer(&card)
            .with_context(|| format!("finding the active framebuffer on {}", path.display()))?;
        return Ok((card, fb));
    }

    let mut failures = Vec::new();
    for index in 0..10 {
        let path = PathBuf::from(format!("/dev/dri/card{index}"));
        if !path.exists() {
            continue;
        }
        let card = match Card::open(&path) {
            Ok(card) => card,
            Err(err) => {
                failures.push(format!("{}: {err:#}", path.display()));
                continue;
            }
        };
        match active_framebuffer(&card) {
            Ok(fb) => return Ok((card, fb)),
            Err(err) => failures.push(format!("{}: {err:#}", path.display())),
        }
    }
    if failures.is_empty() {
        bail!("no /dev/dri/cardN device exists; is a DRM driver loaded?")
    }
    bail!(
        "no DRM card has an active scanout ({})",
        failures.join("; ")
    )
}

/// A CPU mapping of the exported scanout dmabuf.
struct Mapping {
    ptr: *mut u8,
    len: usize,
}

impl Mapping {
    fn new(fd: BorrowedFd<'_>, len: usize) -> Result<Self> {
        if len == 0 {
            bail!("the KMS scanout buffer has no memory");
        }
        // SAFETY: `len` bytes of the dmabuf are mapped read-only, or the call
        // fails and returns MAP_FAILED.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!(
                "mapping the KMS buffer failed: {}",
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

/// A screen source that reads the KMS scanout framebuffer of a DRM card.
pub struct KmsGrabSource {
    card: Card,
    description: String,
    /// Whether a tiled scanout may be detiled through the GPU.
    detile: bool,
    /// Built on the first tiled capture, because starting EGL costs a driver
    /// load and a linear scanout never needs one.
    detiler: RefCell<Option<Detiler>>,
}

impl KmsGrabSource {
    pub fn new(device: Option<&Path>, detile: bool) -> Result<Self> {
        let (card, fb) = open_first_active(device)?;
        let planar = card
            .get_planar_framebuffer(fb)
            .with_context(|| format!("reading the scanout on {}", card.path.display()))?;
        let description = describe_value(&card, &planar);
        Ok(Self {
            card,
            description,
            detile,
            detiler: RefCell::new(None),
        })
    }

    pub fn label(&self) -> String {
        self.description.clone()
    }

    pub fn capture(&self) -> Result<RgbaImage> {
        let fb = active_framebuffer(&self.card)?;
        let planar = self
            .card
            .get_planar_framebuffer(fb)
            .with_context(|| format!("reading the scanout on {}", self.card.path.display()))?;
        let (width, height) = planar.size();
        let format = planar.pixel_format();
        let modifier = planar.modifier();
        if bytes_per_pixel(format).is_none() {
            // Both paths handle only packed RGB. A YUV scanout imported plane
            // by plane would come back as a plausible-looking grey frame.
            bail!(
                "unsupported KMS pixel format {format}: only packed RGB scanout can be captured \
                 (on the CPU or through the GPU)"
            );
        }

        let handle = planar.buffers()[0].ok_or_else(|| {
            anyhow::anyhow!(
                "the kernel exported no buffer handle for framebuffer {} on {}; exporting one \
                 needs CAP_SYS_ADMIN, so the agent must run as root (a system service, not a \
                 user unit)",
                u32::from(fb),
                self.card.path.display()
            )
        })?;
        let pitch = planar.pitches()[0];
        let offset = planar.offsets()[0];

        let prime = drm_ffi::gem::handle_to_fd(self.card.as_fd(), u32::from(handle), drm::CLOEXEC)
            .with_context(|| {
                format!(
                    "exporting the scanout buffer on {} (CAP_SYS_ADMIN/root is required)",
                    self.card.path.display()
                )
            })?;
        if prime.fd < 0 {
            bail!(
                "exporting the scanout buffer on {} returned no file descriptor",
                self.card.path.display()
            );
        }
        // SAFETY: the kernel just returned this fd and the OwnedFd owns it.
        let owned = unsafe { OwnedFd::from_raw_fd(prime.fd) };

        if !is_linear(modifier) {
            if !self.detile {
                let raw = modifier.map(u64::from).unwrap_or(0);
                bail!(
                    "the scanout on {} uses tiled buffer modifier {raw:#x} and \
                     kmsgrab_detile = false; turn detiling on to read it through the GPU",
                    self.card.path.display()
                );
            }
            let mut detiler = self.detiler.borrow_mut();
            if detiler.is_none() {
                *detiler = Some(Detiler::new(&self.card.path).with_context(|| {
                    format!("starting GPU detiling for {}", self.card.path.display())
                })?);
            }
            return detiler.as_ref().expect("detiler was just created").detile(
                owned.as_fd(),
                width,
                height,
                format,
                modifier,
                pitch,
                offset,
            );
        }

        let len = offset as usize + pitch as usize * height as usize;
        let mapping = Mapping::new(owned.as_fd(), len).with_context(|| {
            format!(
                "mapping {len} bytes of the scanout buffer on {}",
                self.card.path.display()
            )
        })?;
        convert(
            format,
            width,
            height,
            pitch as usize,
            offset as usize,
            mapping.bytes(),
        )
    }
}

/// Describe the active scanout for `--list-monitors`.
pub fn describe(device: Option<&Path>) -> Result<(u32, u32, String)> {
    let (card, fb) = open_first_active(device)?;
    let planar = card
        .get_planar_framebuffer(fb)
        .with_context(|| format!("reading the scanout on {}", card.path.display()))?;
    let (width, height) = planar.size();
    Ok((width, height, describe_value(&card, &planar)))
}

fn describe_value(card: &Card, planar: &framebuffer::PlanarInfo) -> String {
    let (width, height) = planar.size();
    format!(
        "KMS scanout {} ({width}x{height}, {}{})",
        card.path.display(),
        planar.pixel_format(),
        modifier_note(planar.modifier())
    )
}

fn modifier_note(modifier: Option<DrmModifier>) -> String {
    match modifier {
        None => String::new(),
        Some(m) if is_linear(Some(m)) => ", linear".to_string(),
        Some(m) => format!(", tiled modifier {:#x}", u64::from(m)),
    }
}

/// Only a linear scanout can be read pixel-for-pixel from the CPU.
fn is_linear(modifier: Option<DrmModifier>) -> bool {
    matches!(modifier, None | Some(DrmModifier::Linear))
}

fn bytes_per_pixel(format: DrmFourcc) -> Option<usize> {
    match format {
        DrmFourcc::Xrgb8888
        | DrmFourcc::Argb8888
        | DrmFourcc::Xbgr8888
        | DrmFourcc::Abgr8888
        | DrmFourcc::Xrgb2101010
        | DrmFourcc::Argb2101010
        | DrmFourcc::Xbgr2101010
        | DrmFourcc::Abgr2101010 => Some(4),
        DrmFourcc::Rgb888 | DrmFourcc::Bgr888 => Some(3),
        DrmFourcc::Rgb565 | DrmFourcc::Bgr565 => Some(2),
        _ => None,
    }
}

fn channel8(word: u32, shift: u32) -> u8 {
    ((word >> shift) & 0xff) as u8
}

/// Scale an n-bit channel to the full 8-bit range.
fn scale(value: u32, bits: u32) -> u8 {
    let max = (1u32 << bits) - 1;
    ((value * 255 + max / 2) / max) as u8
}

/// Extract RGB from one pixel word. The fourcc names describe the memory
/// order; DRM packs each fourcc into a little-endian word, so the last
/// channel listed ends up in the low bits.
fn pixel_color(format: DrmFourcc, bytes: &[u8]) -> Option<[u8; 3]> {
    let word = || u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let half = || u16::from_ne_bytes([bytes[0], bytes[1]]) as u32;
    Some(match format {
        // [31:0] x:r:g:b -> low byte is blue.
        DrmFourcc::Xrgb8888 | DrmFourcc::Argb8888 => {
            let w = word();
            [channel8(w, 16), channel8(w, 8), channel8(w, 0)]
        }
        // [31:0] x:b:g:r -> low byte is red.
        DrmFourcc::Xbgr8888 | DrmFourcc::Abgr8888 => {
            let w = word();
            [channel8(w, 0), channel8(w, 8), channel8(w, 16)]
        }
        // [31:0] x:r:g:b 2:10:10:10
        DrmFourcc::Xrgb2101010 | DrmFourcc::Argb2101010 => {
            let w = word();
            [
                scale((w >> 20) & 0x3ff, 10),
                scale((w >> 10) & 0x3ff, 10),
                scale(w & 0x3ff, 10),
            ]
        }
        // [31:0] x:b:g:r 2:10:10:10
        DrmFourcc::Xbgr2101010 | DrmFourcc::Abgr2101010 => {
            let w = word();
            [
                scale(w & 0x3ff, 10),
                scale((w >> 10) & 0x3ff, 10),
                scale((w >> 20) & 0x3ff, 10),
            ]
        }
        DrmFourcc::Rgb888 => [bytes[2], bytes[1], bytes[0]],
        DrmFourcc::Bgr888 => [bytes[0], bytes[1], bytes[2]],
        DrmFourcc::Rgb565 => {
            let v = half();
            [
                scale((v >> 11) & 0x1f, 5),
                scale((v >> 5) & 0x3f, 6),
                scale(v & 0x1f, 5),
            ]
        }
        DrmFourcc::Bgr565 => {
            let v = half();
            [
                scale(v & 0x1f, 5),
                scale((v >> 5) & 0x3f, 6),
                scale((v >> 11) & 0x1f, 5),
            ]
        }
        _ => return None,
    })
}

/// Convert one scanout buffer. Split out from the device so the layout and
/// channel extraction are testable against known bytes.
fn convert(
    format: DrmFourcc,
    width: u32,
    height: u32,
    pitch: usize,
    offset: usize,
    bytes: &[u8],
) -> Result<RgbaImage> {
    if width == 0 || height == 0 {
        bail!("KMS framebuffer is empty ({width}x{height})");
    }
    let Some(bpp) = bytes_per_pixel(format) else {
        bail!(
            "unsupported KMS pixel format {format}: only packed RGB scanout can be converted \
             on the CPU"
        );
    };
    let row_bytes = width as usize * bpp;
    if pitch < row_bytes {
        bail!("KMS pitch {pitch} is shorter than a {width} px {bpp}-byte row");
    }
    let last = offset + (height as usize - 1) * pitch + row_bytes;
    if bytes.len() < last {
        bail!(
            "the KMS buffer is {} bytes but the image needs {last}",
            bytes.len()
        );
    }

    let mut image = RgbaImage::new(width, height);
    for y in 0..height as usize {
        let row = offset + y * pitch;
        for x in 0..width as usize {
            let at = row + x * bpp;
            let Some(color) = pixel_color(format, &bytes[at..at + bpp]) else {
                bail!("unsupported KMS pixel format {format}");
            };
            image.put_pixel(
                x as u32,
                y as u32,
                image::Rgba([color[0], color[1], color[2], 255]),
            );
        }
    }
    Ok(image)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    /// Two rows of two 32-bit pixels with four bytes of row padding, filled
    /// with a known pattern. The asymmetric colours make a red/blue swap or a
    /// read of the padding fail loudly.
    fn xrgb_bytes(format_word: fn(u8, u8, u8) -> u32) -> Vec<u8> {
        let mut bytes = vec![0xEE; 24];
        let pixels = [format_word(0x01, 0x02, 0x03), format_word(0xFF, 0x80, 0x40)];
        for (i, value) in pixels.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&value.to_ne_bytes());
        }
        bytes[12..16].copy_from_slice(&format_word(0x11, 0x22, 0x33).to_ne_bytes());
        bytes[16..20].copy_from_slice(&format_word(0xAA, 0xBB, 0xCC).to_ne_bytes());
        bytes
    }

    #[cfg_attr(test, test)]
    fn xrgb8888_with_stride_padding_is_pixel_exact() {
        // Known-positive: X in the high byte, B in the low byte.
        let bytes = xrgb_bytes(|r, g, b| (r as u32) << 16 | (g as u32) << 8 | b as u32);
        let image = convert(DrmFourcc::Xrgb8888, 2, 2, 12, 0, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [0x01, 0x02, 0x03, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0xFF, 0x80, 0x40, 255]);
        assert_eq!(image.get_pixel(0, 1).0, [0x11, 0x22, 0x33, 255]);
        assert_eq!(image.get_pixel(1, 1).0, [0xAA, 0xBB, 0xCC, 255]);
    }

    #[cfg_attr(test, test)]
    fn xbgr8888_is_not_read_as_xrgb() {
        // Known-positive: red is in the low byte, opposite of XRGB8888.
        let bytes = xrgb_bytes(|r, g, b| (b as u32) << 16 | (g as u32) << 8 | r as u32);
        let image = convert(DrmFourcc::Xbgr8888, 2, 2, 12, 0, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [0x01, 0x02, 0x03, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0xFF, 0x80, 0x40, 255]);
    }

    #[cfg_attr(test, test)]
    fn ten_bit_channels_are_scaled_to_full_range() {
        // ABGR2101010, the format this repo's NVIDIA box scans out in:
        // bits 0-9 red, 10-19 green, 20-29 blue.
        let mut bytes = Vec::new();
        for word in [0x3ffu32, 0x3ff << 10, 0x3ff << 20] {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        let image = convert(DrmFourcc::Abgr2101010, 3, 1, 12, 0, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(image.get_pixel(2, 0).0, [0, 0, 255, 255]);
    }

    #[cfg_attr(test, test)]
    fn rgb565_is_scaled_to_full_range() {
        let mut bytes = Vec::new();
        for word in [0xF800u16, 0x07E0, 0x001F] {
            bytes.extend_from_slice(&word.to_ne_bytes());
        }
        let image = convert(DrmFourcc::Rgb565, 3, 1, 8, 0, &bytes).unwrap();
        assert_eq!(image.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(image.get_pixel(1, 0).0, [0, 255, 0, 255]);
        assert_eq!(image.get_pixel(2, 0).0, [0, 0, 255, 255]);
    }

    #[cfg_attr(test, test)]
    fn known_negatives_are_rejected() {
        // Short pitch, short buffer, YUV scanout, empty framebuffer.
        assert!(convert(DrmFourcc::Xrgb8888, 2, 2, 7, 0, &[0u8; 64]).is_err());
        // Two 2-px rows need 16 bytes; 15 is one short.
        assert!(convert(DrmFourcc::Xrgb8888, 2, 2, 8, 0, &[0u8; 15]).is_err());
        assert!(convert(DrmFourcc::Nv12, 2, 2, 8, 0, &[0u8; 64]).is_err());
        assert!(convert(DrmFourcc::Xrgb8888, 0, 2, 8, 0, &[0u8; 64]).is_err());
    }

    #[cfg_attr(test, test)]
    fn only_linear_modifiers_are_readable() {
        assert!(is_linear(None));
        assert!(is_linear(Some(DrmModifier::Linear)));
        assert!(!is_linear(Some(DrmModifier::I915_x_tiled)));
        assert!(!is_linear(Some(DrmModifier::Nvidia_16bx2_block_eight_gob)));
    }

    /// The real thing: capture the running compositor's scanout, detiled
    /// through the GPU. Opt-in (`SCREEN_SPY_KMS_PROBE=1`) and root-only,
    /// because exporting the scanout needs `CAP_SYS_ADMIN`. Skipped without
    /// either, and says so, since a silent pass would prove nothing.
    #[cfg_attr(test, test)]
    fn scanout_capture_works_when_root_and_asked() {
        if std::env::var_os("SCREEN_SPY_KMS_PROBE").is_none() {
            return;
        }
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            eprintln!(
                "SKIP  kmsgrab scanout capture: exporting the scanout needs root \
                 (re-run with sudo and SCREEN_SPY_KMS_PROBE=1)"
            );
            return;
        }
        let (width, height, label) = describe(None).expect("describing the scanout");
        let source = KmsGrabSource::new(None, true).expect("opening the scanout");
        let image = source.capture().expect("capturing the scanout");
        assert_eq!(image.dimensions(), (width, height), "captured {label}");

        // A tiled scanout read without detiling, or a failed import, does not
        // come back as a plausible desktop: check that more than one colour
        // appears, sampled rather than scanning every pixel.
        let mut colours = image.pixels().step_by(37).map(|pixel| pixel.0);
        let first = colours.next();
        assert!(
            colours.any(|colour| Some(colour) != first),
            "the detiled scanout is one flat colour ({first:?}); the import or blit is wrong"
        );
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "xrgb8888_with_stride_padding_is_pixel_exact",
                xrgb8888_with_stride_padding_is_pixel_exact,
            ),
            ("xbgr8888_is_not_read_as_xrgb", xbgr8888_is_not_read_as_xrgb),
            (
                "ten_bit_channels_are_scaled_to_full_range",
                ten_bit_channels_are_scaled_to_full_range,
            ),
            (
                "rgb565_is_scaled_to_full_range",
                rgb565_is_scaled_to_full_range,
            ),
            ("known_negatives_are_rejected", known_negatives_are_rejected),
            (
                "only_linear_modifiers_are_readable",
                only_linear_modifiers_are_readable,
            ),
            (
                "scanout_capture_works_when_root_and_asked",
                scanout_capture_works_when_root_and_asked,
            ),
        ]
    }
}
