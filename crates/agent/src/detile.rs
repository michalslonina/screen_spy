//! GPU detiling for non-linear KMS scanout buffers.
//!
//! A tiled framebuffer cannot be read from the CPU: the pixels are permuted by
//! the GPU's memory layout, and only the driver knows that layout. So the
//! scanout dmabuf is imported as an EGLImage (the modifier travels with the
//! import), sampled through the GPU, and copied into an ordinary RGBA8
//! framebuffer that `glReadPixels` can return as linear bytes. That is the
//! "tiling method": the same buffer, detiled by the driver that tiled it.
//!
//! The EGL display is obtained from the DRM card itself (`EGL_EXT_platform_
//! device`), not from the Wayland server, so this works from a system service
//! with no session environment. It is used only by the `kmsgrab` backend, and
//! only for buffers whose modifier is not linear; see `crate::kmsgrab`.

use std::ffi::{c_char, c_void, CStr};
use std::os::fd::{AsRawFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{anyhow, bail, Context, Result};
use drm_fourcc::{DrmFourcc, DrmModifier};
use image::RgbaImage;
use khronos_egl as egl;

type EglInstance = egl::Instance<egl::Static>;

/// `glEGLImageTargetTexture2DOES` from GL_OES_EGL_image.
type BindImageFn = unsafe extern "system" fn(u32, *const c_void);
type QueryDevicesFn =
    unsafe extern "system" fn(egl::Int, *mut *mut c_void, *mut egl::Int) -> egl::Enum;
type QueryDeviceStringFn = unsafe extern "system" fn(*mut c_void, egl::Int) -> *const c_char;

const EGL_PLATFORM_DEVICE_EXT: egl::Enum = 0x313f;
const EGL_DEVICE_EXT_MAX: usize = 16;
const EGL_DRM_DEVICE_FILE_EXT: egl::Int = 0x3233;

// Config and context attributes (`egl::Int` lists).
const EGL_SURFACE_TYPE: egl::Int = 0x3033;
const EGL_PBUFFER_BIT: egl::Int = 0x0001;
const EGL_RENDERABLE_TYPE: egl::Int = 0x3040;
const EGL_OPENGL_BIT: egl::Int = 0x0008;
const EGL_RED_SIZE: egl::Int = 0x3024;
const EGL_GREEN_SIZE: egl::Int = 0x3023;
const EGL_BLUE_SIZE: egl::Int = 0x3022;
const EGL_ALPHA_SIZE: egl::Int = 0x3021;
const EGL_WIDTH: egl::Int = 0x3057;
const EGL_HEIGHT: egl::Int = 0x3056;
const EGL_CONTEXT_MAJOR_VERSION: egl::Int = 0x3098;
const EGL_CONTEXT_MINOR_VERSION: egl::Int = 0x30fb;
const EGL_CONTEXT_OPENGL_PROFILE_MASK: egl::Int = 0x30fd;
const EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT: egl::Int = 0x0001;

// EGL_EXT_image_dma_buf_import attribute names (`egl::Attrib` lists).
const EGL_LINUX_DMA_BUF_EXT: egl::Enum = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: egl::Attrib = 0x3271;
const EGL_DMA_BUF_PLANE0_FD_EXT: egl::Attrib = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: egl::Attrib = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: egl::Attrib = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: egl::Attrib = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: egl::Attrib = 0x3444;
const EGL_DMA_BUF_WIDTH_EXT: egl::Attrib = 0x3057;
const EGL_DMA_BUF_HEIGHT_EXT: egl::Attrib = 0x3056;

/// A GPU detiler bound to one DRM card. Create it on the thread that captures;
/// the EGL context stays current there and is not shared.
pub struct Detiler {
    instance: EglInstance,
    display: egl::Display,
    surface: egl::Surface,
    context: egl::Context,
    bind_image: BindImageFn,
    imports_modifiers: bool,
    card: PathBuf,
    gl_version: String,
}

impl Detiler {
    pub fn new(card: &Path) -> Result<Self> {
        let instance = egl::Instance::new(egl::Static);
        let device = find_device(&instance, card)?;
        // SAFETY: `device` came from eglQueryDevicesEXT.
        let display = unsafe {
            instance.get_platform_display(
                EGL_PLATFORM_DEVICE_EXT,
                device,
                &[egl::ATTRIB_NONE],
            )
        }
        .map_err(|err| {
            anyhow!(
                "getting an EGL display for {}: {err} (is libEGL installed and does it see this card?)",
                card.display()
            )
        })?;
        let (major, minor) = instance
            .initialize(display)
            .map_err(|err| anyhow!("initializing EGL on {}: {err}", card.display()))?;
        // Anything created from here on belongs to `display`; terminate it on
        // failure so a retrying capture loop does not leak a display per try.
        match Self::build(&instance, display, card, (major, minor)) {
            Ok(detiler) => Ok(detiler),
            Err(err) => {
                let _ = instance.terminate(display);
                Err(err)
            }
        }
    }

    fn build(
        instance: &EglInstance,
        display: egl::Display,
        card: &Path,
        (major, minor): (egl::Int, egl::Int),
    ) -> Result<Self> {
        let extensions = instance
            .query_string(Some(display), egl::EXTENSIONS)
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !has_extension(&extensions, "EGL_EXT_image_dma_buf_import") {
            bail!(
                "EGL {major}.{minor} on {} cannot import dmabufs (no EGL_EXT_image_dma_buf_import)",
                card.display()
            );
        }
        let imports_modifiers =
            has_extension(&extensions, "EGL_EXT_image_dma_buf_import_modifiers");

        // EGL starts with the OpenGL ES API bound. Unless desktop GL is bound
        // here, the profile attribute is rejected as invalid (it is GL-only)
        // and the fallback context is created as GLES 1, which Mesa's iris
        // refuses with EGL_BAD_ALLOC.
        instance
            .bind_api(egl::OPENGL_API)
            .map_err(|err| anyhow!("binding desktop OpenGL on {}: {err}", card.display()))?;

        let config = instance
            .choose_first_config(
                display,
                &[
                    EGL_SURFACE_TYPE,
                    EGL_PBUFFER_BIT,
                    EGL_RENDERABLE_TYPE,
                    EGL_OPENGL_BIT,
                    EGL_RED_SIZE,
                    8,
                    EGL_GREEN_SIZE,
                    8,
                    EGL_BLUE_SIZE,
                    8,
                    EGL_ALPHA_SIZE,
                    8,
                    egl::NONE,
                ],
            )
            .map_err(|err| anyhow!("choosing an EGL config: {err}"))?
            .ok_or_else(|| anyhow!("no EGL config on {} offers desktop OpenGL", card.display()))?;

        let surface = instance
            .create_pbuffer_surface(display, config, &[EGL_WIDTH, 1, EGL_HEIGHT, 1, egl::NONE])
            .map_err(|err| anyhow!("creating a 1x1 EGL pbuffer: {err}"))?;

        // Desktop GL 3.3 gives BlitFramebuffer and framebuffer objects without
        // extensions; fall back to the driver's default version if it refuses.
        let context = instance
            .create_context(
                display,
                config,
                None,
                &[
                    EGL_CONTEXT_MAJOR_VERSION,
                    3,
                    EGL_CONTEXT_MINOR_VERSION,
                    3,
                    EGL_CONTEXT_OPENGL_PROFILE_MASK,
                    EGL_CONTEXT_OPENGL_CORE_PROFILE_BIT,
                    egl::NONE,
                ],
            )
            .or_else(|_| instance.create_context(display, config, None, &[egl::NONE]))
            .map_err(|err| anyhow!("creating an OpenGL context: {err}"))?;

        instance
            .make_current(display, Some(surface), Some(surface), Some(context))
            .map_err(|err| anyhow!("making the detiling context current: {err}"))?;

        // SAFETY: EGL symbol lookup; every pointer is checked by the loader.
        gl::load_with(|name| {
            instance
                .get_proc_address(name)
                .map(|f| f as *const c_void)
                .unwrap_or(ptr::null())
        });
        // SAFETY: the context is current and GL is loaded.
        let gl_version = unsafe {
            let raw = gl::GetString(gl::VERSION);
            if raw.is_null() {
                bail!(
                    "OpenGL reported no version after EGL initialization on {}",
                    card.display()
                );
            }
            CStr::from_ptr(raw.cast()).to_string_lossy().into_owned()
        };

        let bind_image: BindImageFn = instance
            .get_proc_address("glEGLImageTargetTexture2DOES")
            .map(|f| {
                // SAFETY: the EGL loader returned this address for that exact
                // entry point; the signature is fixed by GL_OES_EGL_image.
                unsafe { std::mem::transmute::<extern "system" fn(), BindImageFn>(f) }
            })
            .context("OpenGL lacks glEGLImageTargetTexture2DOES (GL_OES_EGL_image)")?;

        Ok(Self {
            instance: egl::Instance::new(egl::Static),
            display,
            surface,
            context,
            bind_image,
            imports_modifiers,
            card: card.to_path_buf(),
            gl_version,
        })
    }

    /// Import one scanout dmabuf and copy it into a linear RGBA image.
    ///
    /// `modifier` is passed to EGL when the driver advertises support, so the
    /// driver detiles the buffer as it samples it. The returned image is
    /// top-row-first, the same as every other capture source.
    pub fn detile(
        &self,
        fd: BorrowedFd<'_>,
        width: u32,
        height: u32,
        format: DrmFourcc,
        modifier: Option<DrmModifier>,
        pitch: u32,
        offset: u32,
    ) -> Result<RgbaImage> {
        if width == 0 || height == 0 {
            bail!("cannot detile an empty {width}x{height} scanout");
        }
        if fd.as_raw_fd() < 0 {
            bail!("cannot detile a scanout with no dmabuf");
        }
        self.instance
            .make_current(
                self.display,
                Some(self.surface),
                Some(self.surface),
                Some(self.context),
            )
            .map_err(|err| anyhow!("making the detiling context current: {err}"))?;
        // Clear any error left by another GL user in this process.
        while unsafe { gl::GetError() } != gl::NO_ERROR {}

        let attributes = image_attributes(
            format,
            fd.as_raw_fd(),
            width,
            height,
            pitch,
            offset,
            self.effective_modifier(modifier),
        );
        // SAFETY: EGL_LINUX_DMA_BUF_EXT images are not tied to a context.
        let image = unsafe {
            self.instance.create_image(
                self.display,
                egl::Context::from_ptr(egl::NO_CONTEXT),
                EGL_LINUX_DMA_BUF_EXT,
                egl::ClientBuffer::from_ptr(ptr::null_mut()),
                &attributes,
            )
        }
        .map_err(|err| {
            anyhow!(
                "importing the {} scanout on {} as an EGLImage: {err}",
                format,
                self.card.display()
            )
        })?;

        // SAFETY: the context is current and `image` is a live EGLImage.
        let result = unsafe { self.draw(image, width, height, format) };
        let _ = self.instance.destroy_image(self.display, image);
        result
    }

    /// The modifier to declare to EGL: never `INVALID` (means "unknown"), and
    /// only when the driver advertises modifier support.
    fn effective_modifier(&self, modifier: Option<DrmModifier>) -> Option<DrmModifier> {
        if !self.imports_modifiers {
            return None;
        }
        match modifier {
            Some(DrmModifier::Invalid) | None => None,
            other => other,
        }
    }

    /// SAFETY: a GL context must be current and `image` must be live.
    unsafe fn draw(
        &self,
        image: egl::Image,
        width: u32,
        height: u32,
        format: DrmFourcc,
    ) -> Result<RgbaImage> {
        let w =
            i32::try_from(width).map_err(|_| anyhow!("scanout width {width} overflows OpenGL"))?;
        let h = i32::try_from(height)
            .map_err(|_| anyhow!("scanout height {height} overflows OpenGL"))?;
        let mut pixels = vec![0u8; width as usize * height as usize * 4];

        let mut texture = 0u32;
        let mut blit_target = 0u32;
        let mut read_fbo = 0u32;
        let mut draw_fbo = 0u32;

        let result = (|| -> Result<()> {
            gl::GenTextures(1, &mut texture);
            gl::BindTexture(gl::TEXTURE_2D, texture);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MIN_FILTER, gl::NEAREST as i32);
            gl::TexParameteri(gl::TEXTURE_2D, gl::TEXTURE_MAG_FILTER, gl::NEAREST as i32);

            (self.bind_image)(gl::TEXTURE_2D, image.as_ptr().cast());
            check_gl("binding the scanout image to a texture")?;

            gl::GenFramebuffers(1, &mut read_fbo);
            gl::BindFramebuffer(gl::READ_FRAMEBUFFER, read_fbo);
            gl::FramebufferTexture2D(
                gl::READ_FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                texture,
                0,
            );
            let status = gl::CheckFramebufferStatus(gl::READ_FRAMEBUFFER);
            if status != gl::FRAMEBUFFER_COMPLETE {
                bail!(
                    "the {} scanout cannot be read as a framebuffer (status {status:#x}, \
                     OpenGL {}); the driver may not allow sampling this buffer",
                    format,
                    self.gl_version
                );
            }

            // A plain RGBA8 target: the driver converts the scanout's format
            // (10-bit included) while blitting, and glReadPixels then returns
            // linear bytes.
            gl::GenTextures(1, &mut blit_target);
            gl::BindTexture(gl::TEXTURE_2D, blit_target);
            gl::TexImage2D(
                gl::TEXTURE_2D,
                0,
                gl::RGBA8 as i32,
                w,
                h,
                0,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                ptr::null(),
            );
            check_gl("allocating the RGBA8 readback target")?;

            gl::GenFramebuffers(1, &mut draw_fbo);
            gl::BindFramebuffer(gl::DRAW_FRAMEBUFFER, draw_fbo);
            gl::FramebufferTexture2D(
                gl::DRAW_FRAMEBUFFER,
                gl::COLOR_ATTACHMENT0,
                gl::TEXTURE_2D,
                blit_target,
                0,
            );
            let status = gl::CheckFramebufferStatus(gl::DRAW_FRAMEBUFFER);
            if status != gl::FRAMEBUFFER_COMPLETE {
                bail!("the RGBA8 readback framebuffer is incomplete (status {status:#x})");
            }

            // No y swap: an imported dmabuf's first row is texture row 0, and
            // both the source attachment and the RGBA8 target address row 0
            // at window y = 0, so a straight blit keeps the scanout's row
            // order. `glReadPixels` then returns those rows in the same order,
            // which is what `RgbaImage` wants (top row first).
            gl::BlitFramebuffer(0, 0, w, h, 0, 0, w, h, gl::COLOR_BUFFER_BIT, gl::NEAREST);
            check_gl("blitting the scanout into linear memory")?;

            gl::BindFramebuffer(gl::READ_FRAMEBUFFER, draw_fbo);
            gl::ReadBuffer(gl::COLOR_ATTACHMENT0);
            gl::PixelStorei(gl::PACK_ALIGNMENT, 1);
            gl::ReadPixels(
                0,
                0,
                w,
                h,
                gl::RGBA,
                gl::UNSIGNED_BYTE,
                pixels.as_mut_ptr().cast(),
            );
            check_gl("reading the detiled frame back")?;
            Ok(())
        })();

        gl::BindFramebuffer(gl::FRAMEBUFFER, 0);
        if read_fbo != 0 {
            gl::DeleteFramebuffers(1, &read_fbo);
        }
        if draw_fbo != 0 {
            gl::DeleteFramebuffers(1, &draw_fbo);
        }
        if texture != 0 {
            gl::DeleteTextures(1, &texture);
        }
        if blit_target != 0 {
            gl::DeleteTextures(1, &blit_target);
        }
        result?;

        RgbaImage::from_raw(width, height, pixels).ok_or_else(|| {
            anyhow!("OpenGL returned the wrong number of bytes for {width}x{height}")
        })
    }
}

impl Drop for Detiler {
    fn drop(&mut self) {
        // These handles belong to this display and are destroyed once.
        let _ = self.instance.make_current(self.display, None, None, None);
        let _ = self.instance.destroy_context(self.display, self.context);
        let _ = self.instance.destroy_surface(self.display, self.surface);
        let _ = self.instance.terminate(self.display);
    }
}

/// Build the `EGL_LINUX_DMA_BUF_EXT` attribute list.
///
/// Kept separate from the driver calls so the modifier split (a 64-bit
/// modifier travels as two 32-bit attributes) is testable.
fn image_attributes(
    format: DrmFourcc,
    fd: i32,
    width: u32,
    height: u32,
    pitch: u32,
    offset: u32,
    modifier: Option<DrmModifier>,
) -> Vec<egl::Attrib> {
    let mut attributes = vec![
        EGL_DMA_BUF_WIDTH_EXT,
        width as egl::Attrib,
        EGL_DMA_BUF_HEIGHT_EXT,
        height as egl::Attrib,
        EGL_LINUX_DRM_FOURCC_EXT,
        format as u32 as egl::Attrib,
        EGL_DMA_BUF_PLANE0_FD_EXT,
        fd as egl::Attrib,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        offset as egl::Attrib,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        pitch as egl::Attrib,
    ];
    if let Some(modifier) = modifier {
        let raw = u64::from(modifier);
        attributes.extend_from_slice(&[
            EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
            (raw & 0xffff_ffff) as egl::Attrib,
            EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
            (raw >> 32) as egl::Attrib,
        ]);
    }
    attributes.push(egl::ATTRIB_NONE);
    attributes
}

fn has_extension(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|extension| extension == name)
}

/// Find the EGL device that owns `card` (`EGL_EXT_device_enumeration`).
fn find_device(instance: &EglInstance, card: &Path) -> Result<*mut c_void> {
    let query_devices: QueryDevicesFn = instance
        .get_proc_address("eglQueryDevicesEXT")
        .map(|f| {
            // SAFETY: the entry point's signature is fixed by the extension.
            unsafe { std::mem::transmute::<extern "system" fn(), QueryDevicesFn>(f) }
        })
        .context("EGL lacks eglQueryDevicesEXT (EGL_EXT_device_enumeration)")?;
    let query_device_string: QueryDeviceStringFn = instance
        .get_proc_address("eglQueryDeviceStringEXT")
        .map(|f| {
            // SAFETY: the entry point's signature is fixed by the extension.
            unsafe { std::mem::transmute::<extern "system" fn(), QueryDeviceStringFn>(f) }
        })
        .context("EGL lacks eglQueryDeviceStringEXT (EGL_EXT_device_query)")?;

    let wanted = std::fs::canonicalize(card).unwrap_or_else(|_| card.to_path_buf());
    let mut devices = [ptr::null_mut(); EGL_DEVICE_EXT_MAX];
    let mut count: egl::Int = 0;
    // SAFETY: the array is `EGL_DEVICE_EXT_MAX` long and `count` receives how
    // many entries EGL filled.
    let ok = unsafe {
        query_devices(
            EGL_DEVICE_EXT_MAX as egl::Int,
            devices.as_mut_ptr(),
            &mut count,
        )
    };
    if ok == 0 {
        bail!("eglQueryDevicesEXT failed");
    }
    let count = (count as usize).min(devices.len());
    let mut seen = Vec::new();
    for &device in &devices[..count] {
        // SAFETY: `device` is an EGLDeviceEXT from the enumeration above.
        let name = unsafe { query_device_string(device, EGL_DRM_DEVICE_FILE_EXT) };
        if name.is_null() {
            continue;
        }
        // SAFETY: EGL returns a NUL-terminated string for this query.
        let path = unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned();
        let candidate = std::fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(&path));
        if candidate == wanted {
            return Ok(device);
        }
        seen.push(path);
    }
    bail!(
        "EGL reports no device for {}{}",
        card.display(),
        if seen.is_empty() {
            String::new()
        } else {
            format!(" (its devices are: {})", seen.join(", "))
        }
    )
}

fn check_gl(step: &str) -> Result<()> {
    // SAFETY: glGetError has no preconditions beyond a current context.
    let error = unsafe { gl::GetError() };
    if error == gl::NO_ERROR {
        Ok(())
    } else {
        bail!("OpenGL error {error:#x} while {step}")
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;
    use std::os::fd::AsFd;

    #[cfg_attr(test, test)]
    fn modifier_travels_as_two_thirty_two_bit_attributes() {
        // Known-positive: 0x1_0000_0002 must split into LO=2, HI=1.
        let attributes = image_attributes(
            DrmFourcc::Abgr2101010,
            7,
            1920,
            1080,
            7680,
            0,
            Some(DrmModifier::Unrecognized(0x0000_0001_0000_0002)),
        );
        let pairs: Vec<(egl::Attrib, egl::Attrib)> = attributes[..attributes.len() - 1]
            .chunks_exact(2)
            .map(|pair| (pair[0], pair[1]))
            .collect();
        assert!(pairs.contains(&(
            EGL_LINUX_DRM_FOURCC_EXT,
            DrmFourcc::Abgr2101010 as u32 as usize
        )));
        assert!(pairs.contains(&(EGL_DMA_BUF_PLANE0_FD_EXT, 7)));
        assert!(pairs.contains(&(EGL_DMA_BUF_PLANE0_PITCH_EXT, 7680)));
        assert!(pairs.contains(&(EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, 2)));
        assert!(pairs.contains(&(EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, 1)));
        assert_eq!(*attributes.last().unwrap(), egl::ATTRIB_NONE);
    }

    #[cfg_attr(test, test)]
    fn linear_import_without_modifier_is_well_formed() {
        // Known-negative for the modifier attributes: absent, and the list is
        // still terminated and even in length.
        let attributes = image_attributes(DrmFourcc::Xrgb8888, 3, 640, 480, 2560, 16, None);
        assert!(!attributes.contains(&EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT));
        assert!(!attributes.contains(&EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT));
        assert_eq!(*attributes.last().unwrap(), egl::ATTRIB_NONE);
        assert_eq!(
            attributes.len() % 2,
            1,
            "attribute list must be name/value pairs then NONE"
        );
        assert_eq!(attributes.len(), 13);
    }

    #[cfg_attr(test, test)]
    fn extension_lists_are_matched_by_word() {
        let list = "EGL_KHR_image_base EGL_EXT_image_dma_buf_import EGL_EXT_image_dma_buf_import_modifiers";
        assert!(has_extension(
            list,
            "EGL_EXT_image_dma_buf_import_modifiers"
        ));
        assert!(has_extension(list, "EGL_EXT_image_dma_buf_import"));
        assert!(!has_extension(
            list,
            "EGL_EXT_image_dma_buf_import_modifier"
        ));
        assert!(!has_extension("", "EGL_EXT_image_dma_buf_import"));
    }

    /// A real EGL bring-up on a real card. Opt-in (`SCREEN_SPY_EGL_PROBE=1`)
    /// because CI machines have no DRM device, and skipped rather than failed
    /// when there is no card to probe.
    #[cfg_attr(test, test)]
    fn detiler_starts_on_a_real_card_when_asked() {
        if std::env::var_os("SCREEN_SPY_EGL_PROBE").is_none() {
            return;
        }
        let card = (0..10)
            .map(|index| PathBuf::from(format!("/dev/dri/card{index}")))
            .find(|path| path.exists())
            .expect("SCREEN_SPY_EGL_PROBE was set but no /dev/dri/cardN exists");
        let detiler = Detiler::new(&card).expect("starting EGL on the real card");
        assert!(
            !detiler.gl_version.is_empty(),
            "OpenGL reported no version on {}",
            card.display()
        );
        assert_ne!(
            detiler.bind_image as usize, 0,
            "glEGLImageTargetTexture2DOES resolved to a null pointer"
        );
    }

    /// The whole pipeline with a known answer: a linear DMA-BUF allocated by
    /// GBM, its top row red and its bottom row blue, imported and detiled.
    /// Needs no root, because allocating and exporting a buffer does not need
    /// `CAP_SYS_ADMIN` — only exporting the *scanout* does. Opt-in like the
    /// test above.
    #[cfg_attr(test, test)]
    fn detile_keeps_the_known_rows_when_asked() {
        if std::env::var_os("SCREEN_SPY_EGL_PROBE").is_none() {
            return;
        }
        let card = (0..10)
            .map(|index| PathBuf::from(format!("/dev/dri/card{index}")))
            .find(|path| path.exists())
            .expect("SCREEN_SPY_EGL_PROBE was set but no /dev/dri/cardN exists");
        let (width, height) = (2u32, 2u32);

        let device = gbm::Device::new(std::fs::File::open(&card).expect("opening the card"))
            .expect("creating a GBM device");
        // `GBM_BO_USE_LINEAR` is the portable way to ask for a tiled-less
        // layout; NVIDIA's backend rejects an explicit Linear modifier list.
        let mut buffer: gbm::BufferObject<()> = device
            .create_buffer_object(
                width,
                height,
                gbm::Format::Xrgb8888,
                gbm::BufferObjectFlags::WRITE | gbm::BufferObjectFlags::LINEAR,
            )
            .expect("allocating a linear buffer");
        assert_eq!(
            buffer.modifier(),
            gbm::Modifier::Linear,
            "the driver ignored the linear request"
        );
        let stride = buffer.stride() as usize;
        // Known-positive: XRGB8888 packs x:r:g:b, so red is 0x00FF_0000 and
        // blue 0x0000_00FF. The rows differ, so an upside-down readback fails.
        // Mapped rather than `gbm_bo_write`, which NVIDIA's backend refuses.
        let red = 0x00FF_0000u32.to_ne_bytes();
        let blue = 0x0000_00FFu32.to_ne_bytes();
        let mapped = buffer.map_mut(0, 0, width, height, |mapped| {
            let stride = mapped.stride() as usize;
            let pattern = mapped.buffer_mut();
            for x in 0..width as usize {
                pattern[x * 4..x * 4 + 4].copy_from_slice(&red);
                pattern[stride + x * 4..stride + x * 4 + 4].copy_from_slice(&blue);
            }
        });
        if let Err(err) = &mapped {
            // NVIDIA's GBM backend has no CPU mapping (EACCES). Only a
            // driver that can be written verifies the rows here; the GPU
            // path itself is still exercised by the test above. Say so
            // rather than passing silently.
            if err.raw_os_error() == Some(libc::EACCES) {
                eprintln!(
                    "SKIP  detile row check: {} refuses CPU-mapped GBM buffers; \
                     enable this on an Intel/AMD box to verify orientation",
                    card.display()
                );
                return;
            }
            panic!("mapping the buffer for writing: {err}");
        }

        let fd = buffer.fd().expect("exporting the buffer as a dmabuf");
        let detiler = Detiler::new(&card).expect("starting EGL on the real card");
        let image = detiler
            .detile(
                fd.as_fd(),
                width,
                height,
                DrmFourcc::Xrgb8888,
                Some(DrmModifier::Linear),
                stride as u32,
                0,
            )
            .expect("detiling the known buffer");

        assert_eq!(
            image.get_pixel(0, 0).0,
            [255, 0, 0, 255],
            "row 0 must be the buffer's first row (red); a blue row means the readback is flipped"
        );
        assert_eq!(
            image.get_pixel(1, 1).0,
            [0, 0, 255, 255],
            "row 1 must be the buffer's second row (blue)"
        );
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "detiler_starts_on_a_real_card_when_asked",
                detiler_starts_on_a_real_card_when_asked,
            ),
            (
                "detile_keeps_the_known_rows_when_asked",
                detile_keeps_the_known_rows_when_asked,
            ),
            (
                "modifier_travels_as_two_thirty_two_bit_attributes",
                modifier_travels_as_two_thirty_two_bit_attributes,
            ),
            (
                "linear_import_without_modifier_is_well_formed",
                linear_import_without_modifier_is_well_formed,
            ),
            (
                "extension_lists_are_matched_by_word",
                extension_lists_are_matched_by_word,
            ),
        ]
    }
}
