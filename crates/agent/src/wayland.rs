//! Screen capture on Wayland through the xdg-desktop-portal `ScreenCast` portal.
//!
//! xcap's Wayland paths cannot serve supervision: a single grab goes to the
//! `Screenshot` portal, which asks a human at the machine to approve *every*
//! grab and blocks until the dialog is answered, and monitor enumeration uses
//! libwayshot (`wlr-screencopy`), a protocol GNOME never implemented. So this
//! module drives the `ScreenCast` portal itself and keeps one PipeWire stream
//! for the life of the agent:
//!
//! * consent is asked once. `persist_mode` plus the saved `restore_token` make
//!   GNOME 43+ (portal 1.16+) ask once ever; GNOME 42 has no persistence, so
//!   the dialog comes back once per login -- the stream is created at agent
//!   start and kept, rather than per snapshot or per live view;
//! * a frame is copied out of the PipeWire buffer only when the capture loop
//!   is waiting for one, so an idle agent does not memcpy a screen 60 times a
//!   second;
//! * the stream is set inactive while the agent is idle, so the compositor is
//!   not rendering capture frames around the clock.
//!
//! The virtual-camera-style `StreamFlags::AUTOCONNECT` path (also used by
//! xcap) is what lets us attach to the node the portal named in the user's
//! PipeWire daemon; no `open_pipe_wire_remote` round trip is needed because
//! GNOME publishes the node in the same session.

use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::{
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Streams},
    PersistMode,
};
use image::RgbaImage;
use pipewire::{
    channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
            ParamType,
        },
        pod::{self, serialize::PodSerializer, Pod},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc},
};
use tracing::{info, warn};

/// How long a `capture()` waits for the next frame before reporting that the
/// portal has not produced one (usually: the consent dialog is still open).
const FRAME_TIMEOUT: Duration = Duration::from_millis(750);

/// True when this process runs inside a Wayland session.
pub fn session_is_wayland() -> bool {
    if let Ok(kind) = std::env::var("XDG_SESSION_TYPE") {
        if kind.eq_ignore_ascii_case("wayland") {
            return true;
        }
        if kind.eq_ignore_ascii_case("x11") {
            return false;
        }
    }
    matches!(std::env::var("WAYLAND_DISPLAY"), Ok(value) if !value.is_empty())
}

/// Resolve the `capture_backend` config value ("auto", "wayland", "x11",
/// "fbgrab", "kmsgrab"). Those two are handled before this is consulted, but
/// they must never fall through to the session default and pick the portal.
pub fn use_wayland(explicit: &str) -> bool {
    match explicit.trim().to_ascii_lowercase().as_str() {
        "wayland" | "portal" => true,
        "x11" | "xorg" => false,
        "fbgrab" | "fbdev" | "fb" | "framebuffer" => false,
        "kmsgrab" | "kms" | "drm" => false,
        _ => session_is_wayland(),
    }
}

struct Shared {
    latest: Mutex<Option<RgbaImage>>,
    frame_ready: Condvar,
    /// Set by `capture()` before it waits, consumed by the PipeWire callback so
    /// a frame is only copied when somebody will read it.
    wanted: AtomicBool,
    error: Mutex<Option<String>>,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            latest: Mutex::new(None),
            frame_ready: Condvar::new(),
            wanted: AtomicBool::new(false),
            error: Mutex::new(None),
        }
    }
}

/// A screen source backed by one live portal screencast. Construction never
/// blocks: the portal negotiation (and its consent dialog) runs on its own
/// thread, and `capture()` reports "not ready yet" until frames arrive.
pub struct WaylandSource {
    shared: Arc<Shared>,
    control: channel::Sender<bool>,
    active: AtomicBool,
}

impl WaylandSource {
    pub fn new(token_path: PathBuf) -> Self {
        let shared = Arc::new(Shared::default());
        let (control, control_rx) = channel::channel();
        let thread_shared = shared.clone();
        thread::Builder::new()
            .name("wayland-portal".into())
            .spawn(move || {
                if let Err(err) = run(&token_path, thread_shared.clone(), control_rx) {
                    let msg = format!("Wayland screen capture is unavailable: {err:#}");
                    tracing::error!(error = %msg, "wayland capture");
                    *thread_shared.error.lock().unwrap() = Some(msg);
                    thread_shared.frame_ready.notify_all();
                }
            })
            .expect("spawning the Wayland capture thread");
        Self {
            shared,
            control,
            active: AtomicBool::new(false),
        }
    }

    pub fn label(&self) -> String {
        "wayland screencast (portal)".to_string()
    }

    /// Take the most recent frame, waiting briefly for the next one. Fails with
    /// a message that says what to do when the consent dialog is unanswered.
    pub fn capture(&self) -> Result<RgbaImage> {
        if let Some(err) = self.shared.error.lock().unwrap().clone() {
            bail!("{err}");
        }
        self.set_active(true);
        self.shared.wanted.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + FRAME_TIMEOUT;
        let mut slot = self.shared.latest.lock().unwrap();
        loop {
            if let Some(frame) = slot.take() {
                return Ok(frame);
            }
            let now = Instant::now();
            if now >= deadline {
                bail!(
                    "no frame from the portal screencast yet; if a \"Share your screen\" \
                     dialog is open, answer it once (GNOME 42 asks again after each login)"
                );
            }
            let (guard, _) = self
                .shared
                .frame_ready
                .wait_timeout(slot, deadline - now)
                .expect("frame condvar");
            slot = guard;
        }
    }

    /// Pause or resume the PipeWire stream. Repeated calls are free.
    pub fn set_active(&self, active: bool) {
        if self.active.swap(active, Ordering::SeqCst) != active {
            let _ = self.control.send(active);
        }
    }
}

fn run(
    token_path: &Path,
    shared: Arc<Shared>,
    control_rx: channel::Receiver<bool>,
) -> Result<()> {
    info!(
        "asking the ScreenCast portal for the screen; a consent dialog appears once \
         (per login on GNOME 42)"
    );
    let (node_id, restore_token) = pollster::block_on(acquire(token_path))?;
    if let Some(token) = restore_token {
        match save_token(token_path, &token) {
            Ok(()) => info!(path = %token_path.display(), "saved the screencast restore token"),
            Err(err) => warn!(
                error = %format!("{err:#}"),
                "could not save the screencast restore token; the consent dialog will return"
            ),
        }
    }
    run_pipewire(node_id, shared, control_rx)
}

async fn acquire(token_path: &Path) -> Result<(u32, Option<String>)> {
    let proxy = Screencast::new()
        .await
        .context("cannot reach xdg-desktop-portal (is xdg-desktop-portal running?)")?;
    let saved = read_token(token_path);
    let response = match start_session(&proxy, saved.as_deref()).await {
        Ok(response) => response,
        Err(err) if saved.is_some() => {
            // A remembered token can be stale after a monitor or login change;
            // dropping it and asking again is the only recovery the portal
            // offers.
            warn!(
                error = %format!("{err:#}"),
                "the saved screencast restore token was rejected; asking for consent again"
            );
            let _ = std::fs::remove_file(token_path);
            start_session(&proxy, None).await?
        }
        Err(err) => return Err(err),
    };
    let stream = response
        .streams()
        .first()
        .ok_or_else(|| anyhow!("the portal granted no stream (was the dialog cancelled?)"))?;
    if let Some((width, height)) = stream.size() {
        info!(width, height, "screencast stream granted");
    }
    Ok((
        stream.pipe_wire_node_id(),
        response.restore_token().map(str::to_owned),
    ))
}

async fn start_session(proxy: &Screencast, restore: Option<&str>) -> Result<Streams> {
    let session = proxy
        .create_session(Default::default())
        .await
        .context("creating a screencast session")?;
    let mut options = SelectSourcesOptions::default()
        .set_sources(SourceType::MONITOR)
        .set_multiple(false)
        .set_cursor_mode(CursorMode::EMBEDDED)
        // Value 2, "persist until explicitly revoked". Portals older than 1.16
        // ignore the key and keep asking, which is exactly today's behaviour.
        .set_persist_mode(PersistMode::ExplicitlyRevoked);
    if let Some(token) = restore {
        options = options.set_restore_token(token);
    }
    proxy
        .select_sources(&session, options)
        .await
        .context("selecting a monitor source")?;
    let request = proxy
        .start(&session, None, Default::default())
        .await
        .context("starting the screencast")?;
    request
        .response()
        .context("the screencast request failed (consent refused?)")
}

fn read_token(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let token = text.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn save_token(path: &Path, token: &str) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        set_mode(dir, 0o700)?;
    }
    std::fs::write(path, token)?;
    set_mode(path, 0o600)
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

fn run_pipewire(
    node_id: u32,
    shared: Arc<Shared>,
    control_rx: channel::Receiver<bool>,
) -> Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).context("creating the PipeWire main loop")?;
    let context = ContextRc::new(&main_loop, None).context("creating a PipeWire context")?;
    let core = context
        .connect_rc(None)
        .context("connecting to the PipeWire daemon")?;

    let stream = StreamRc::new(
        core.clone(),
        "screen-spy",
        properties::properties! {
            *MEDIA_TYPE => "Video",
            *MEDIA_CATEGORY => "Capture",
            *MEDIA_ROLE => "Screen",
        },
    )
    .context("creating the PipeWire stream")?;

    let callback_shared = shared.clone();
    let _listener = stream
        .add_local_listener_with_user_data(VideoInfoRaw::default())
        .param_changed(|_, format, id, param| {
            let Some(param) = param else {
                return;
            };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let (media_type, media_subtype) = match format_utils::parse_format(param) {
                Ok(parsed) => parsed,
                Err(err) => {
                    warn!(error = %err, "unparseable screencast format");
                    return;
                }
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            if let Err(err) = format.parse(param) {
                warn!(error = %err, "unparseable screencast video format");
            }
        })
        .process(move |stream, format| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !callback_shared.wanted.swap(false, Ordering::SeqCst) {
                return;
            }
            let size = format.size();
            let (width, height) = (size.width as u32, size.height as u32);
            let Some(data) = buffer.datas_mut().first_mut() else {
                return;
            };
            let Some(bytes) = data.data() else {
                return;
            };
            let Some(frame) = to_rgba(format.format(), bytes, width, height) else {
                return;
            };
            *callback_shared.latest.lock().unwrap() = Some(frame);
            callback_shared.frame_ready.notify_all();
        })
        .register()
        .context("registering the PipeWire stream listener")?;

    let object = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        // Software buffers only: we never negotiate DMA-BUF, so the frames are
        // mapped into our address space (MAP_BUFFERS) and no EGL/modifier
        // handling is needed. The compositor converts for us.
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::RGBx,
            VideoFormat::RGBA,
            VideoFormat::RGB
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 128,
                height: 128
            },
            Rectangle { width: 1, height: 1 },
            Rectangle {
                width: 7680,
                height: 4320
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction {
                num: 1000,
                denom: 1
            }
        ),
    );
    let values = PodSerializer::serialize(Cursor::new(Vec::new()), &pod::Value::Object(object))
        .context("serializing the PipeWire format")?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&values).ok_or_else(|| anyhow!("invalid PipeWire format"))?];

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .context("connecting to the portal's screencast node")?;
    // Idle until the capture loop asks for a frame.
    stream.set_active(false).context("pausing the stream")?;

    let _attached = control_rx.attach(main_loop.loop_(), move |active| {
        if let Err(err) = stream.set_active(active) {
            warn!(error = %err, "could not toggle the screencast stream");
        } else if !active {
            let _ = stream.flush(true);
        }
    });

    info!(node_id, "PipeWire screencast stream connected");
    main_loop.run();
    Ok(())
}

/// Convert one mapped PipeWire frame to RGBA. `None` means "a format we did
/// not negotiate", which the caller treats as "no frame".
fn to_rgba(format: VideoFormat, bytes: &[u8], width: u32, height: u32) -> Option<RgbaImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let pixels = width as usize * height as usize;
    let mut out = Vec::with_capacity(pixels * 4);
    match format {
        VideoFormat::RGB => {
            for px in bytes.as_chunks::<3>().0.iter().take(pixels) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        VideoFormat::BGRx | VideoFormat::BGRA => {
            for px in bytes.as_chunks::<4>().0.iter().take(pixels) {
                out.extend_from_slice(&[px[2], px[1], px[0], 255]);
            }
        }
        VideoFormat::RGBx | VideoFormat::RGBA => {
            for px in bytes.as_chunks::<4>().0.iter().take(pixels) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        _ => return None,
    }
    if out.len() != pixels * 4 {
        // A short buffer (the compositor sent fewer pixels than it announced)
        // would otherwise become a corrupt image.
        return None;
    }
    RgbaImage::from_raw(width, height, out)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("bgrx_is_reordered_not_greyscaled", bgrx_is_reordered_not_greyscaled),
            ("rgb_three_byte_layout", rgb_three_byte_layout),
            ("short_buffer_is_rejected", short_buffer_is_rejected),
            ("token_round_trip_and_mode", token_round_trip_and_mode),
            ("backend_selection", backend_selection),
        ]
    }

    #[cfg_attr(test, test)]
    fn bgrx_is_reordered_not_greyscaled() {
        // Two pixels: blue and red. A naive "copy the bytes" bug shows up as a
        // swapped red/blue, so the known-positive is an asymmetric colour.
        let bytes = [255, 0, 0, 0, 0, 0, 255, 0];
        let img = to_rgba(VideoFormat::BGRx, &bytes, 2, 1).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 255, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [255, 0, 0, 255]);
    }

    #[cfg_attr(test, test)]
    fn rgb_three_byte_layout() {
        let bytes = [10, 20, 30];
        let img = to_rgba(VideoFormat::RGB, &bytes, 1, 1).unwrap();
        assert_eq!(img.get_pixel(0, 0).0, [10, 20, 30, 255]);
    }

    #[cfg_attr(test, test)]
    fn short_buffer_is_rejected() {
        // Known-negative: one pixel of RGBx where two were announced.
        assert!(to_rgba(VideoFormat::RGBx, &[1, 2, 3, 4], 2, 1).is_none());
        assert!(to_rgba(VideoFormat::I420, &[0; 64], 4, 4).is_none());
        assert!(to_rgba(VideoFormat::RGBx, &[0; 16], 0, 1).is_none());
    }

    #[cfg_attr(test, test)]
    fn token_round_trip_and_mode() {
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-wayland-token-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let path = dir.join("wayland-restore-token");
        assert!(read_token(&path).is_none(), "missing file must be no token");
        save_token(&path, "abc123").unwrap();
        assert_eq!(read_token(&path).as_deref(), Some("abc123"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "the restore token must stay private");
        }
        std::fs::write(&path, "  \n").unwrap();
        assert!(read_token(&path).is_none(), "blank token must be ignored");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(test, test)]
    fn backend_selection() {
        // The explicit values must never depend on the ambient session.
        assert!(use_wayland("wayland"));
        assert!(!use_wayland("x11"));
    }
}
