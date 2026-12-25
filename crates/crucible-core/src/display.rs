//! Zero-copy QEMU `-display dbus,p2p=on` display and input client.
//!
//! Connects to a running QEMU instance over a peer-to-peer Unix socketpair
//! handed off via QMP `add_client(protocol="@dbus-display")` (immediately
//! releasing the QMP connection afterward so status/control QMP clients are
//! never blocked), registers both `org.qemu.Display1.Listener` and
//! `org.qemu.Display1.Listener.Unix.ScanoutDMABUF2` on
//! `/org/qemu/Display1/Listener`, streams zero-copy DMA-BUF frames (or
//! coalesced 2D RGBA fallback frames via a latest-frame mailbox), and forwards
//! raw evdev scancodes, absolute/relative mouse motion, clicks,
//! `axis_value120` smooth scrolling, and dynamic viewport resizes (`SetUIInfo`).
//!
//! Runs on a dedicated single-threaded `tokio` runtime sleeping on `epoll`
//! (0% idle CPU when the guest is not drawing or receiving input).

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crucible_vmm::display_proto::{
    DisplayClientMsg, DisplayServerMsg, connect_display_socket, recv_server_msg, send_client_msg,
};
use tokio::sync::mpsc;
use zbus::{Connection, OwnedFd as ZbusOwnedFd, Proxy, interface};

use crate::error::{Error, Result};
use crate::qmp::QmpClient;

/// Bounded timeout for the initial p2p D-Bus handshake and `RegisterListener`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// One DMA-BUF plane received from QEMU `ScanoutDMABUF` / `ScanoutDMABUF2`.
#[derive(Debug)]
pub struct DisplayDmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// Zero-copy DMA-BUF frame descriptor received from QEMU.
#[derive(Debug)]
pub struct DisplayDmaBuf {
    /// Backing buffer width in pixels.
    pub width: u32,
    /// Backing buffer height in pixels.
    pub height: u32,
    /// Optional visible sub-rectangle `[x, y, w, h]` within the backing buffer
    /// (populated by `ScanoutDMABUF2` when cropped).
    pub crop: Option<[u32; 4]>,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
    pub planes: Vec<DisplayDmaBufPlane>,
}

/// Coalesced latest 2D RGBA framebuffer snapshot.
#[derive(Debug)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Events emitted by a live [`DbusDisplaySession`] to the GUI.
#[derive(Debug)]
pub enum DisplayEvent {
    /// Connected to QEMU's D-Bus display console and registered listener.
    Connected,
    /// Zero-copy DMA-BUF scanout (import once into `GL_TEXTURE_2D`).
    ScanoutDmaBuf(DisplayDmaBuf),
    /// In-place damage on the currently bound DMA-BUF (no copy, no re-import —
    /// bump texture revision so the GPU composites the updated region).
    DamageDmaBuf {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    /// Coalesced notification that a new 2D RGBA frame is ready in the
    /// session's latest-frame mailbox ([`DbusDisplaySession::take_latest_rgba`]).
    RgbaReady,
    /// Guest hardware cursor bitmap updated (`org.qemu.Display1.Listener.CursorDefine`).
    ///
    /// `rgba` is tightly packed RGBA8 (`width * height * 4` bytes). An empty
    /// cursor (`width == 0 || height == 0`) clears the cursor image.
    CursorDefine {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        rgba: Vec<u8>,
    },
    /// Guest hardware cursor position and visibility (`org.qemu.Display1.Listener.MouseSet`).
    MouseSet { x: i32, y: i32, visible: bool },
    /// Guest display was disabled (e.g. blanked or powered off).
    Disabled,
    /// Session ended (VM stopped or D-Bus connection closed).
    Disconnected { reason: Option<String> },
}

/// Input and resize commands sent from the GUI thread to QEMU (non-blocking).
#[derive(Debug, Clone, Copy)]
pub enum DisplayCommand {
    /// Raw Linux evdev key press (`KEY_*`).
    KeyPress(u32),
    /// Raw Linux evdev key release (`KEY_*`).
    KeyRelease(u32),
    /// Linux evdev mouse button press (`BTN_LEFT = 272`, `BTN_RIGHT = 273`, `BTN_MIDDLE = 274`, ...).
    MousePress(u32),
    /// Linux evdev mouse button release.
    MouseRelease(u32),
    /// Absolute pointer position in guest framebuffer pixels (`virtio-tablet-pci`).
    MouseAbs { x: u32, y: u32 },
    /// Relative pointer motion in unaccelerated counts (`virtio-mouse-pci`).
    MouseRel { dx: i32, dy: i32 },
    /// High-resolution smooth scroll (`wl_pointer::axis_value120`, 120 = 1 wheel detent).
    Scroll120 {
        horizontal_120: i32,
        vertical_120: i32,
    },
    /// Request guest display resolution match the embedded viewport (`SetUIInfo`).
    Resize { width: u32, height: u32 },
    /// Shut down the display session cleanly.
    Disconnect,
}

/// Coalesced single-slot mailbox for 2D RGBA fallback frames so high-rate
/// `Update` calls never queue unbounded multi-megabyte framebuffer clones.
#[derive(Default)]
struct RgbaMailbox {
    latest: Mutex<Option<RgbaFrame>>,
    notified: AtomicBool,
}

impl RgbaMailbox {
    fn publish(&self, frame: RgbaFrame) -> bool {
        if let Ok(mut guard) = self.latest.lock() {
            *guard = Some(frame);
        }
        // Only wake the GUI thread if a previous wakeup hasn't been drained yet.
        !self.notified.swap(true, Ordering::AcqRel)
    }

    fn take(&self) -> Option<RgbaFrame> {
        self.notified.store(false, Ordering::Release);
        self.latest.lock().ok().and_then(|mut g| g.take())
    }
}

/// Non-blocking handle to an active QEMU D-Bus or Crucible native `display.sock` session.
pub struct DbusDisplaySession {
    cmd_tx: mpsc::UnboundedSender<DisplayCommand>,
    native_wake_fd: Option<Arc<OwnedFd>>,
    rgba_mailbox: Arc<RgbaMailbox>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DbusDisplaySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbusDisplaySession").finish_non_exhaustive()
    }
}

impl DbusDisplaySession {
    /// Spawn a background display session attached to `qmp_socket`, forwarding
    /// display events to `on_event` (e.g. a `calloop` event sender).
    pub fn connect<F>(qmp_socket: PathBuf, on_event: F) -> Result<Self>
    where
        F: Fn(DisplayEvent) + Send + Sync + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync> = Arc::new(on_event);
        let rgba_mailbox = Arc::new(RgbaMailbox::default());
        let mailbox_worker = Arc::clone(&rgba_mailbox);

        let thread = thread::Builder::new()
            .name("crucible-dbus-display".into())
            .spawn(move || {
                let res =
                    run_display_thread(&qmp_socket, cmd_rx, Arc::clone(&on_event), mailbox_worker);
                let reason = res.err().map(|e| e.to_string());
                on_event(DisplayEvent::Disconnected { reason });
            })
            .map_err(|e| Error::CommandFailed {
                program: "crucible-dbus-display".into(),
                message: format!("failed to spawn display thread: {e}"),
            })?;
        Ok(Self {
            cmd_tx,
            native_wake_fd: None,
            rgba_mailbox,
            thread: Some(thread),
        })
    }

    /// Spawn a background display session attached directly to Crucible native VMM's
    /// `display.sock` (`AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` `memfd` / `DMA-BUF`).
    pub fn connect_native<F>(display_socket: PathBuf, on_event: F) -> Result<Self>
    where
        F: Fn(DisplayEvent) + Send + Sync + 'static,
    {
        #[allow(
            unsafe_code,
            reason = "eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC) wakes native display poll loop"
        )]
        // SAFETY: Standard Linux `eventfd` syscall with valid flags.
        let raw_wake = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if raw_wake < 0 {
            return Err(Error::Protocol {
                protocol: "native-display",
                message: format!("eventfd failed: {}", std::io::Error::last_os_error()),
            });
        }
        #[allow(
            unsafe_code,
            reason = "take ownership of newly created eventfd descriptor"
        )]
        // SAFETY: `raw_wake` is a valid newly created eventfd.
        let wake_fd = Arc::new(unsafe { OwnedFd::from_raw_fd(raw_wake) });
        let wake_worker = Arc::clone(&wake_fd);

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync> = Arc::new(on_event);
        let rgba_mailbox = Arc::new(RgbaMailbox::default());
        let mailbox_worker = Arc::clone(&rgba_mailbox);

        let thread = thread::Builder::new()
            .name("crucible-native-display".into())
            .spawn(move || {
                let res = run_native_display_thread(
                    &display_socket,
                    wake_worker,
                    cmd_rx,
                    Arc::clone(&on_event),
                    mailbox_worker,
                );
                let reason = res.err().map(|e| e.to_string());
                on_event(DisplayEvent::Disconnected { reason });
            })
            .map_err(|e| Error::CommandFailed {
                program: "crucible-native-display".into(),
                message: format!("failed to spawn native display thread: {e}"),
            })?;

        Ok(Self {
            cmd_tx,
            native_wake_fd: Some(wake_fd),
            rgba_mailbox,
            thread: Some(thread),
        })
    }

    /// Take the latest coalesced 2D RGBA frame published by the background
    /// listener, if any.
    pub fn take_latest_rgba(&self) -> Option<RgbaFrame> {
        self.rgba_mailbox.take()
    }

    /// Send an input or resize command to the VM without blocking the GUI thread.
    pub fn send(&self, cmd: DisplayCommand) {
        let _ = self.cmd_tx.send(cmd);
        if let Some(wake) = &self.native_wake_fd {
            let one: u64 = 1;
            #[allow(unsafe_code, reason = "write 8-byte increment to non-blocking eventfd")]
            // SAFETY: `wake` is a valid eventfd and `one` is an 8-byte stack integer.
            let _ = unsafe {
                libc::write(
                    wake.as_raw_fd(),
                    (&one as *const u64).cast::<libc::c_void>(),
                    8,
                )
            };
        }
    }

    /// Ask the background session to disconnect without blocking the caller.
    pub fn disconnect(&self) {
        self.send(DisplayCommand::Disconnect);
    }
}

impl Drop for DbusDisplaySession {
    fn drop(&mut self) {
        self.disconnect();
        // Detach rather than blocking the GUI thread on drop; the worker exits
        // promptly upon seeing `Disconnect` or channel close.
        let _ = self.thread.take();
    }
}

/// Validated `memfd` handle received via `SCM_RIGHTS` from `crucible-vmm`.
///
/// Validates dimensions, stride, file size, and `F_SEAL_SHRINK`, then reads frames via
/// `pread` (`FileExt::read_exact_at`) to eliminate `SIGBUS` and Rust shared-slice aliasing UB.
struct MappedMemfdScanout {
    file: File,
    len: usize,
    width: u32,
    height: u32,
}

impl MappedMemfdScanout {
    fn map(fd: OwnedFd, width: u32, height: u32, stride: u32) -> Option<Self> {
        if width == 0 || height == 0 || width > 8192 || height > 8192 {
            return None;
        }
        let min_stride = width.checked_mul(4)?;
        if stride < min_stride {
            return None;
        }
        let len = (stride as usize).checked_mul(height as usize)?;
        #[allow(
            unsafe_code,
            reason = "fcntl(F_GET_SEALS) verifies memfd cannot shrink and cause SIGBUS"
        )]
        // SAFETY: `fd` is a valid received file descriptor.
        let seals = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GET_SEALS) };
        if seals < 0 || (seals & libc::F_SEAL_SHRINK) == 0 {
            return None;
        }
        let file = File::from(fd);
        let meta = file.metadata().ok()?;
        if (meta.len() as usize) < len {
            return None;
        }
        Some(Self {
            file,
            len,
            width,
            height,
        })
    }

    fn copy_rgba(&self) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; self.len];
        self.file.read_exact_at(&mut buf, 0).ok()?;
        Some(buf)
    }
}

fn run_native_display_thread(
    display_socket: &std::path::Path,
    wake_fd: Arc<OwnedFd>,
    mut cmd_rx: mpsc::UnboundedReceiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
    rgba_mailbox: Arc<RgbaMailbox>,
) -> Result<()> {
    let sock = connect_display_socket(display_socket).map_err(|e| Error::Protocol {
        protocol: "native-display",
        message: format!("connect {} failed: {e}", display_socket.display()),
    })?;
    on_event(DisplayEvent::Connected);

    let mut scanout: Option<MappedMemfdScanout> = None;
    let mut active_dmabuf = false;
    let mut pfds = [
        libc::pollfd {
            fd: sock.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: wake_fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];

    loop {
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        #[allow(
            unsafe_code,
            reason = "poll waits with 0% idle CPU on display.sock and command eventfd"
        )]
        // SAFETY: `pfds` is a valid 2-element `pollfd` array.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(Error::Protocol {
                protocol: "native-display",
                message: format!("poll failed: {err}"),
            });
        }

        if (pfds[1].revents & libc::POLLIN) != 0 {
            let mut counter = 0u64;
            #[allow(unsafe_code, reason = "drain non-blocking command wake eventfd")]
            // SAFETY: `wake_fd` is a valid non-blocking eventfd.
            let _ = unsafe {
                libc::read(
                    wake_fd.as_raw_fd(),
                    (&mut counter as *mut u64).cast::<libc::c_void>(),
                    8,
                )
            };
            while let Ok(cmd) = cmd_rx.try_recv() {
                let wire = match cmd {
                    DisplayCommand::Disconnect => return Ok(()),
                    DisplayCommand::KeyPress(evdev) => DisplayClientMsg::Key {
                        evdev,
                        pressed: true,
                    },
                    DisplayCommand::KeyRelease(evdev) => DisplayClientMsg::Key {
                        evdev,
                        pressed: false,
                    },
                    DisplayCommand::MousePress(evdev) => DisplayClientMsg::MouseButton {
                        evdev,
                        pressed: true,
                    },
                    DisplayCommand::MouseRelease(evdev) => DisplayClientMsg::MouseButton {
                        evdev,
                        pressed: false,
                    },
                    DisplayCommand::MouseAbs { x, y } => DisplayClientMsg::MouseAbs { x, y },
                    DisplayCommand::MouseRel { dx, dy } => DisplayClientMsg::MouseRel { dx, dy },
                    DisplayCommand::Scroll120 {
                        horizontal_120,
                        vertical_120,
                    } => DisplayClientMsg::Scroll120 {
                        h120: horizontal_120,
                        v120: vertical_120,
                    },
                    DisplayCommand::Resize { width, height } => {
                        DisplayClientMsg::SetDisplayInfo { width, height }
                    }
                };
                if send_client_msg(sock.as_raw_fd(), wire).is_err() {
                    return Ok(());
                }
            }
        }

        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match recv_server_msg(sock.as_raw_fd()) {
                Ok(None) => return Ok(()),
                Ok(Some(msg)) => match msg {
                    DisplayServerMsg::ScanoutMemfd {
                        fd,
                        width,
                        height,
                        stride,
                    } => {
                        active_dmabuf = false;
                        if let Some(mapped) = MappedMemfdScanout::map(fd, width, height, stride)
                            && let Some(rgba) = mapped.copy_rgba()
                        {
                            let published = rgba_mailbox.publish(RgbaFrame {
                                width,
                                height,
                                rgba,
                            });
                            scanout = Some(mapped);
                            if published {
                                on_event(DisplayEvent::RgbaReady);
                            }
                        }
                    }
                    DisplayServerMsg::ScanoutDmaBuf {
                        fd,
                        width,
                        height,
                        stride,
                        offset,
                        fourcc,
                        modifier,
                        y0_top,
                    } => {
                        scanout = None;
                        active_dmabuf = true;
                        on_event(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
                            width,
                            height,
                            crop: None,
                            fourcc,
                            modifier,
                            y0_top,
                            planes: vec![DisplayDmaBufPlane { fd, offset, stride }],
                        }));
                    }
                    DisplayServerMsg::Damage(rect) => {
                        if active_dmabuf {
                            on_event(DisplayEvent::DamageDmaBuf {
                                x: rect.x as i32,
                                y: rect.y as i32,
                                width: rect.width as i32,
                                height: rect.height as i32,
                            });
                        } else if let Some(sc) = &scanout
                            && let Some(rgba) = sc.copy_rgba()
                            && rgba_mailbox.publish(RgbaFrame {
                                width: sc.width,
                                height: sc.height,
                                rgba,
                            })
                        {
                            on_event(DisplayEvent::RgbaReady);
                        }
                    }
                    DisplayServerMsg::CursorDefine {
                        width,
                        height,
                        hot_x,
                        hot_y,
                        rgba,
                    } => {
                        on_event(DisplayEvent::CursorDefine {
                            width,
                            height,
                            hot_x,
                            hot_y,
                            rgba,
                        });
                    }
                    DisplayServerMsg::CursorMove { x, y, visible } => {
                        on_event(DisplayEvent::MouseSet { x, y, visible });
                    }
                    DisplayServerMsg::Disabled => {
                        on_event(DisplayEvent::Disabled);
                    }
                },
                Err(e) => {
                    return Err(Error::Protocol {
                        protocol: "native-display",
                        message: format!("recv failed: {e}"),
                    });
                }
            }
        }
    }
}

fn run_display_thread(
    qmp_socket: &std::path::Path,
    cmd_rx: mpsc::UnboundedReceiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
    rgba_mailbox: Arc<RgbaMailbox>,
) -> Result<()> {
    // Open QMP, hand off the p2p D-Bus socketpair, and IMMEDIATELY drop `qmp`
    // so QEMU's single QMP monitor stays free for status/pause/stop/reset!
    let std_stream = {
        let mut qmp = QmpClient::connect(qmp_socket)?;
        qmp.add_dbus_display_client()?
    };
    std_stream
        .set_nonblocking(true)
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("set_nonblocking failed: {e}"),
        })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("tokio runtime failed: {e}"),
        })?;

    rt.block_on(run_dbus_loop(std_stream, cmd_rx, on_event, rgba_mailbox))
}

/// CPU-side 2D framebuffer backing store for `Scanout` / `Update` (Safe2d fallback).
#[derive(Default)]
struct SoftwareFramebuffer {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// `org.qemu.Display1.Listener` D-Bus object served back to QEMU on the
/// dedicated listener socketpair.
struct QemuDisplayListener {
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
    rgba_mailbox: Arc<RgbaMailbox>,
    fb: Mutex<SoftwareFramebuffer>,
}

#[interface(name = "org.qemu.Display1.Listener")]
impl QemuDisplayListener {
    /// Advertise the `ScanoutDMABUF2` extension interface per QEMU's
    /// `ui/dbus-listener.c` capability negotiation.
    #[zbus(property)]
    fn interfaces(&self) -> Vec<String> {
        vec!["org.qemu.Display1.Listener.Unix.ScanoutDMABUF2".into()]
    }

    fn scanout(&self, width: u32, height: u32, stride: u32, format: u32, data: Vec<u8>) {
        if width == 0 || height == 0 {
            return;
        }
        let mut rgba = vec![
            0u8;
            (width as usize)
                .saturating_mul(height as usize)
                .saturating_mul(4)
        ];
        convert_pixman_rect(
            &data, stride, format, 0, 0, width, height, &mut rgba, width, height,
        );
        if let Ok(mut fb) = self.fb.lock() {
            fb.width = width;
            fb.height = height;
            fb.rgba = rgba.clone();
        }
        if self.rgba_mailbox.publish(RgbaFrame {
            width,
            height,
            rgba,
        }) {
            (self.on_event)(DisplayEvent::RgbaReady);
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.Update signature"
    )]
    fn update(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        format: u32,
        data: Vec<u8>,
    ) {
        if width <= 0 || height <= 0 || x < 0 || y < 0 {
            return;
        }
        let Ok(mut fb) = self.fb.lock() else {
            return;
        };
        if fb.width == 0 || fb.height == 0 {
            return;
        }
        let (fb_w, fb_h) = (fb.width, fb.height);
        convert_pixman_rect(
            &data,
            stride,
            format,
            x as u32,
            y as u32,
            width as u32,
            height as u32,
            &mut fb.rgba,
            fb_w,
            fb_h,
        );
        let rgba = fb.rgba.clone();
        drop(fb);
        if self.rgba_mailbox.publish(RgbaFrame {
            width: fb_w,
            height: fb_h,
            rgba,
        }) {
            (self.on_event)(DisplayEvent::RgbaReady);
        }
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.ScanoutDMABUF signature"
    )]
    #[zbus(name = "ScanoutDMABUF")]
    fn scanout_dmabuf(
        &self,
        dmabuf: ZbusOwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        tracing::debug!(
            width,
            height,
            stride,
            fourcc = format_args!("0x{fourcc:08x}"),
            modifier = format_args!("0x{modifier:016x}"),
            y0_top,
            "D-Bus ScanoutDMABUF received"
        );
        let fd: OwnedFd = dmabuf.into();
        (self.on_event)(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
            width,
            height,
            crop: None,
            fourcc,
            modifier,
            y0_top,
            planes: vec![DisplayDmaBufPlane {
                fd,
                offset: 0,
                stride,
            }],
        }));
    }

    #[zbus(name = "UpdateDMABUF")]
    fn update_dmabuf(&self, x: i32, y: i32, width: i32, height: i32) {
        (self.on_event)(DisplayEvent::DamageDmaBuf {
            x,
            y,
            width,
            height,
        });
    }

    fn disable(&self) {
        tracing::debug!("D-Bus display Disable received (guest modeset or blank)");
        (self.on_event)(DisplayEvent::Disabled);
    }

    fn mouse_set(&self, x: i32, y: i32, on: i32) {
        (self.on_event)(DisplayEvent::MouseSet {
            x,
            y,
            visible: on != 0,
        });
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.CursorDefine signature"
    )]
    fn cursor_define(&self, width: i32, height: i32, hot_x: i32, hot_y: i32, data: Vec<u8>) {
        if width <= 0 || height <= 0 {
            (self.on_event)(DisplayEvent::CursorDefine {
                width: 0,
                height: 0,
                hot_x: 0,
                hot_y: 0,
                rgba: Vec::new(),
            });
            return;
        }
        let w = width as u32;
        let h = height as u32;
        let expected = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if data.len() < expected {
            return;
        }
        // QEMU's QEMUCursor stores host-endian ARGB8888 (`[B, G, R, A]` on
        // little-endian x86_64); swizzle to RGBA8 for `triton-engine`.
        let mut rgba = Vec::with_capacity(expected);
        for px in data[..expected].as_chunks::<4>().0 {
            let argb = u32::from_ne_bytes(*px);
            let a = ((argb >> 24) & 0xff) as u8;
            let r = ((argb >> 16) & 0xff) as u8;
            let g = ((argb >> 8) & 0xff) as u8;
            let b = (argb & 0xff) as u8;
            rgba.extend_from_slice(&[r, g, b, a]);
        }
        (self.on_event)(DisplayEvent::CursorDefine {
            width: w,
            height: h,
            hot_x,
            hot_y,
            rgba,
        });
    }
}

/// Separate `org.qemu.Display1.Listener.Unix.ScanoutDMABUF2` extension
/// interface exported at `/org/qemu/Display1/Listener` for multi-plane and
/// cropped DMA-BUF scanouts.
struct QemuScanoutDmabuf2Listener {
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
}

#[interface(name = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2")]
impl QemuScanoutDmabuf2Listener {
    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.Unix.ScanoutDMABUF2 signature"
    )]
    #[zbus(name = "ScanoutDMABUF2")]
    fn scanout_dmabuf2(
        &self,
        dmabuf: Vec<ZbusOwnedFd>,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        backing_width: u32,
        backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        let count = (num_planes as usize).min(4);
        if count == 0 || offset.len() < count || stride.len() < count || dmabuf.is_empty() {
            return;
        }
        // QEMU may pass a single shared backing FD when all planes live in the
        // same GEM buffer at different offsets; duplicate it for planes 1..N.
        let mut planes = Vec::with_capacity(count);
        let mut fds: Vec<OwnedFd> = dmabuf.into_iter().map(OwnedFd::from).collect();
        for idx in 0..count {
            let fd = if idx < fds.len() {
                if idx + 1 == count && idx == 0 && fds.len() == 1 {
                    fds.remove(0)
                } else {
                    match fds[idx].try_clone() {
                        Ok(dup) => dup,
                        Err(_) => return,
                    }
                }
            } else {
                match fds[0].try_clone() {
                    Ok(dup) => dup,
                    Err(_) => return,
                }
            };
            planes.push(DisplayDmaBufPlane {
                fd,
                offset: offset[idx],
                stride: stride[idx],
            });
        }

        let bw = if backing_width > 0 {
            backing_width
        } else {
            width
        };
        let bh = if backing_height > 0 {
            backing_height
        } else {
            height
        };
        let crop = if x != 0 || y != 0 || width != bw || height != bh {
            Some([x, y, width, height])
        } else {
            None
        };

        tracing::debug!(
            x,
            y,
            width,
            height,
            backing_width = bw,
            backing_height = bh,
            planes = planes.len(),
            fourcc = format_args!("0x{fourcc:08x}"),
            modifier = format_args!("0x{modifier:016x}"),
            y0_top,
            "D-Bus ScanoutDMABUF2 received"
        );

        (self.on_event)(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
            width: bw,
            height: bh,
            crop,
            fourcc,
            modifier,
            y0_top,
            planes,
        }));
    }
}

async fn run_dbus_loop(
    std_stream: StdUnixStream,
    mut cmd_rx: mpsc::UnboundedReceiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
    rgba_mailbox: Arc<RgbaMailbox>,
) -> Result<()> {
    let conn = tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        zbus::connection::Builder::unix_stream(std_stream)
            .p2p()
            .build(),
    )
    .await
    .map_err(|_| Error::Protocol {
        protocol: "dbus-display",
        message: "D-Bus p2p handshake timed out".into(),
    })?
    .map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("D-Bus p2p handshake failed: {e}"),
    })?;

    let console_path = "/org/qemu/Display1/Console_0";

    let (listener_local, listener_remote) = StdUnixStream::pair().map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("listener socketpair failed: {e}"),
    })?;
    listener_local
        .set_nonblocking(true)
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("listener set_nonblocking failed: {e}"),
        })?;

    let console_proxy = Proxy::new_owned(
        conn.clone(),
        "org.qemu",
        console_path,
        "org.qemu.Display1.Console",
    )
    .await
    .map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("Console proxy failed: {e}"),
    })?;

    let kbd_proxy = Proxy::new_owned(
        conn.clone(),
        "org.qemu",
        console_path,
        "org.qemu.Display1.Keyboard",
    )
    .await
    .map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("Keyboard proxy failed: {e}"),
    })?;

    let mouse_proxy = Proxy::new_owned(
        conn.clone(),
        "org.qemu",
        console_path,
        "org.qemu.Display1.Mouse",
    )
    .await
    .map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("Mouse proxy failed: {e}"),
    })?;

    let listener = QemuDisplayListener {
        on_event: Arc::clone(&on_event),
        rgba_mailbox,
        fb: Mutex::new(SoftwareFramebuffer::default()),
    };
    let dmabuf2_listener = QemuScanoutDmabuf2Listener {
        on_event: Arc::clone(&on_event),
    };

    // QEMU acts as the D-Bus authentication server on `remote_fd` while our
    // side authenticates as the client and exports both listener interfaces.
    let remote_fd = ZbusOwnedFd::from(OwnedFd::from(listener_remote));
    let listener_conn_fut = zbus::connection::Builder::unix_stream(listener_local)
        .p2p()
        .serve_at("/org/qemu/Display1/Listener", listener)
        .serve_at("/org/qemu/Display1/Listener", dmabuf2_listener)
        .build();

    let register_fut = async {
        console_proxy
            .call::<_, _, ()>("RegisterListener", &(remote_fd,))
            .await
    };

    let (reg_res, listener_res): (zbus::Result<()>, zbus::Result<Connection>) =
        tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
            tokio::join!(register_fut, listener_conn_fut)
        })
        .await
        .map_err(|_| Error::Protocol {
            protocol: "dbus-display",
            message: "RegisterListener handshake timed out".into(),
        })?;

    reg_res.map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("RegisterListener failed: {e}"),
    })?;
    let listener_conn = listener_res.map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("listener p2p handshake failed: {e}"),
    })?;

    on_event(DisplayEvent::Connected);

    // Accumulate sub-detent smooth scroll (`axis_value120`) so touchpad and
    // high-res wheel motion never drop fractional increments.
    let mut scroll_acc_v: i32 = 0;
    let mut scroll_acc_h: i32 = 0;
    let mut last_abs_pos: (u32, u32) = (0, 0);

    // Cache `org.qemu.Display1.Mouse.IsAbsolute` once and keep it updated via
    // `PropertiesChanged` instead of doing a synchronous D-Bus round-trip on
    // every single pointer motion event (which stalls the input loop whenever
    // QEMU's main thread is busy with GPU/virgl work).
    let mut is_absolute = mouse_proxy
        .get_property::<bool>("IsAbsolute")
        .await
        .unwrap_or(true);
    let mut is_abs_changes = mouse_proxy
        .receive_property_changed::<bool>("IsAbsolute")
        .await;

    // Monitor both D-Bus connections for peer closure alongside incoming commands.
    let mut conn_closed = Box::pin(wait_connection_closed(conn.clone()));
    let mut listener_closed = Box::pin(wait_connection_closed(listener_conn.clone()));
    let mut is_abs_stream_open = true;
    let mut pending_cmd: Option<DisplayCommand> = None;

    loop {
        let cmd = if let Some(cmd) = pending_cmd.take() {
            cmd
        } else {
            tokio::select! {
                _ = &mut conn_closed => break,
                _ = &mut listener_closed => break,
                changed = futures_util_or_next::next_property(&mut is_abs_changes), if is_abs_stream_open => {
                    match changed {
                        Some(change) => {
                            if let Ok(val) = change.get().await {
                                is_absolute = val;
                            }
                        }
                        None => is_abs_stream_open = false,
                    }
                    continue;
                }
                maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                    Some(cmd) => cmd,
                    None => break,
                }
            }
        };

        match cmd {
            DisplayCommand::Disconnect => break,
            DisplayCommand::KeyPress(evdev) => {
                if let Some(qnum) = evdev_to_qnum(evdev) {
                    let _ = kbd_proxy.call_noreply("Press", &(qnum,)).await;
                }
            }
            DisplayCommand::KeyRelease(evdev) => {
                if let Some(qnum) = evdev_to_qnum(evdev) {
                    let _ = kbd_proxy.call_noreply("Release", &(qnum,)).await;
                }
            }
            DisplayCommand::MousePress(btn) => {
                if let Some(qbtn) = evdev_button_to_qemu(btn) {
                    let _ = mouse_proxy.call_noreply("Press", &(qbtn,)).await;
                }
            }
            DisplayCommand::MouseRelease(btn) => {
                if let Some(qbtn) = evdev_button_to_qemu(btn) {
                    let _ = mouse_proxy.call_noreply("Release", &(qbtn,)).await;
                }
            }
            DisplayCommand::MouseAbs { mut x, mut y } => {
                // Coalesce consecutive queued absolute moves so high-rate
                // pointer input never builds up latency behind QEMU.
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        DisplayCommand::MouseAbs { x: nx, y: ny } => {
                            x = nx;
                            y = ny;
                        }
                        other => {
                            pending_cmd = Some(other);
                            break;
                        }
                    }
                }
                last_abs_pos = (x, y);
                if is_absolute {
                    let _ = mouse_proxy.call_noreply("SetAbsPosition", &(x, y)).await;
                }
            }
            DisplayCommand::MouseRel { mut dx, mut dy } => {
                // Coalesce consecutive queued relative deltas into one motion.
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        DisplayCommand::MouseRel { dx: ndx, dy: ndy } => {
                            dx = dx.saturating_add(ndx);
                            dy = dy.saturating_add(ndy);
                        }
                        other => {
                            pending_cmd = Some(other);
                            break;
                        }
                    }
                }
                if is_absolute {
                    // Guest still uses an absolute tablet device; synthesize
                    // clamped absolute movement so locked pointer still moves.
                    let nx = (last_abs_pos.0 as i64 + i64::from(dx)).max(0) as u32;
                    let ny = (last_abs_pos.1 as i64 + i64::from(dy)).max(0) as u32;
                    last_abs_pos = (nx, ny);
                    let _ = mouse_proxy.call_noreply("SetAbsPosition", &(nx, ny)).await;
                } else {
                    let _ = mouse_proxy.call_noreply("RelMotion", &(dx, dy)).await;
                }
            }
            DisplayCommand::Scroll120 {
                horizontal_120,
                vertical_120,
            } => {
                scroll_acc_v = scroll_acc_v.saturating_add(vertical_120);
                while scroll_acc_v >= 120 {
                    // QEMU wheel down = button 4
                    let _ = mouse_proxy.call_noreply("Press", &(4u32,)).await;
                    let _ = mouse_proxy.call_noreply("Release", &(4u32,)).await;
                    scroll_acc_v -= 120;
                }
                while scroll_acc_v <= -120 {
                    // QEMU wheel up = button 3
                    let _ = mouse_proxy.call_noreply("Press", &(3u32,)).await;
                    let _ = mouse_proxy.call_noreply("Release", &(3u32,)).await;
                    scroll_acc_v += 120;
                }
                scroll_acc_h = scroll_acc_h.saturating_add(horizontal_120);
                while scroll_acc_h >= 120 {
                    // QEMU wheel right = button 8
                    let _ = mouse_proxy.call_noreply("Press", &(8u32,)).await;
                    let _ = mouse_proxy.call_noreply("Release", &(8u32,)).await;
                    scroll_acc_h -= 120;
                }
                while scroll_acc_h <= -120 {
                    // QEMU wheel left = button 7
                    let _ = mouse_proxy.call_noreply("Press", &(7u32,)).await;
                    let _ = mouse_proxy.call_noreply("Release", &(7u32,)).await;
                    scroll_acc_h += 120;
                }
            }
            DisplayCommand::Resize {
                mut width,
                mut height,
            } => {
                while let Ok(next) = cmd_rx.try_recv() {
                    match next {
                        DisplayCommand::Resize {
                            width: nw,
                            height: nh,
                        } => {
                            width = nw;
                            height = nh;
                        }
                        other => {
                            pending_cmd = Some(other);
                            break;
                        }
                    }
                }
                if width > 0 && height > 0 {
                    tracing::debug!(width, height, "D-Bus Console.SetUIInfo resize request");
                    if let Err(err) = console_proxy
                        .call_noreply("SetUIInfo", &(0u16, 0u16, 0i32, 0i32, width, height))
                        .await
                    {
                        tracing::warn!(width, height, %err, "D-Bus SetUIInfo failed");
                    }
                }
            }
        }
    }

    let _ = listener_conn.close().await;
    let _ = conn.close().await;
    Ok(())
}

/// Resolves when `conn`'s peer closes or the underlying transport fails.
async fn wait_connection_closed(conn: Connection) {
    let mut stream = zbus::MessageStream::from(&conn);
    use futures_util_or_next::next_message;
    while next_message(&mut stream).await.is_some() {}
}

mod futures_util_or_next {
    use std::future::poll_fn;
    use std::pin::Pin;
    use std::task::Poll;

    use zbus::MessageStream;

    pub(super) async fn next_message(stream: &mut MessageStream) -> Option<()> {
        poll_fn(|cx| {
            // `zbus::MessageStream` implements `futures_core::Stream`.
            use zbus::export::futures_core::Stream as _;
            match Pin::new(&mut *stream).poll_next(cx) {
                Poll::Ready(Some(Ok(_))) => Poll::Ready(Some(())),
                Poll::Ready(Some(Err(_)) | None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }

    pub(super) async fn next_property<'a, T: Unpin>(
        stream: &mut zbus::proxy::PropertyStream<'a, T>,
    ) -> Option<zbus::proxy::PropertyChanged<'a, T>> {
        poll_fn(|cx| {
            use zbus::export::futures_core::Stream as _;
            Pin::new(&mut *stream).poll_next(cx)
        })
        .await
    }
}

/// Convert a pixman 32-bit pixel rectangle (typically `PIXMAN_x8r8g8b8` /
/// `PIXMAN_a8r8g8b8` = `0x20020888` / `0x20028888`, or BGR variants) into
/// straight RGBA8 inside `dst`.
#[allow(clippy::too_many_arguments, reason = "tight pixel-rect blit helper")]
fn convert_pixman_rect(
    src: &[u8],
    src_stride: u32,
    pixman_format: u32,
    dst_x: u32,
    dst_y: u32,
    rect_w: u32,
    rect_h: u32,
    dst: &mut [u8],
    dst_w: u32,
    dst_h: u32,
) {
    // Pixman format type nibble (bits 16..20): 2 = ARGB, 3 = ABGR, 8 = BGRA, 9 = RGBA.
    let fmt_type = (pixman_format >> 16) & 0x3f;
    let is_abgr = fmt_type == 3;
    let is_rgba = fmt_type == 9;
    let stride = src_stride as usize;

    let max_rows = rect_h.min(dst_h.saturating_sub(dst_y)) as usize;
    let max_cols = rect_w.min(dst_w.saturating_sub(dst_x)) as usize;

    for row in 0..max_rows {
        let src_row_off = row.saturating_mul(stride);
        let dst_row_off = ((dst_y as usize + row).saturating_mul(dst_w as usize) + dst_x as usize)
            .saturating_mul(4);
        for col in 0..max_cols {
            let si = src_row_off + col * 4;
            let di = dst_row_off + col * 4;
            if si + 4 > src.len() || di + 4 > dst.len() {
                break;
            }
            if is_abgr {
                // Little-endian x8b8g8r8 / a8b8g8r8 -> bytes [R, G, B, A]
                dst[di] = src[si];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si + 2];
                dst[di + 3] = 255;
            } else if is_rgba {
                // Little-endian r8g8b8a8 -> bytes [A, B, G, R]
                dst[di] = src[si + 3];
                dst[di + 1] = src[si + 2];
                dst[di + 2] = src[si + 1];
                dst[di + 3] = 255;
            } else {
                // Default PIXMAN_x8r8g8b8 / PIXMAN_a8r8g8b8 -> little-endian bytes [B, G, R, X]
                dst[di] = src[si + 2];
                dst[di + 1] = src[si + 1];
                dst[di + 2] = src[si];
                dst[di + 3] = 255;
            }
        }
    }
}

/// Map a Linux evdev mouse button (`BTN_LEFT = 272`, etc.) to QEMU's
/// `org.qemu.Display1.Mouse` button index.
pub const fn evdev_button_to_qemu(btn: u32) -> Option<u32> {
    match btn {
        272 => Some(0), // BTN_LEFT -> Left
        274 => Some(1), // BTN_MIDDLE -> Middle
        273 => Some(2), // BTN_RIGHT -> Right
        275 => Some(5), // BTN_SIDE -> Side
        276 => Some(6), // BTN_EXTRA -> Extra
        _ => None,
    }
}

/// Map a Linux evdev keycode (`KEY_*` from `<linux/input-event-codes.h>`) to
/// QEMU's QNum (XT Set 1 scancode, with `0x80 | code` for extended keys,
/// derived from QEMU `keycodemapdb`).
pub const fn evdev_to_qnum(evdev: u32) -> Option<u32> {
    let q = match evdev {
        1 => 0x01,   // KEY_ESC
        2 => 0x02,   // KEY_1
        3 => 0x03,   // KEY_2
        4 => 0x04,   // KEY_3
        5 => 0x05,   // KEY_4
        6 => 0x06,   // KEY_5
        7 => 0x07,   // KEY_6
        8 => 0x08,   // KEY_7
        9 => 0x09,   // KEY_8
        10 => 0x0a,  // KEY_9
        11 => 0x0b,  // KEY_0
        12 => 0x0c,  // KEY_MINUS
        13 => 0x0d,  // KEY_EQUAL
        14 => 0x0e,  // KEY_BACKSPACE
        15 => 0x0f,  // KEY_TAB
        16 => 0x10,  // KEY_Q
        17 => 0x11,  // KEY_W
        18 => 0x12,  // KEY_E
        19 => 0x13,  // KEY_R
        20 => 0x14,  // KEY_T
        21 => 0x15,  // KEY_Y
        22 => 0x16,  // KEY_U
        23 => 0x17,  // KEY_I
        24 => 0x18,  // KEY_O
        25 => 0x19,  // KEY_P
        26 => 0x1a,  // KEY_LEFTBRACE
        27 => 0x1b,  // KEY_RIGHTBRACE
        28 => 0x1c,  // KEY_ENTER
        29 => 0x1d,  // KEY_LEFTCTRL
        30 => 0x1e,  // KEY_A
        31 => 0x1f,  // KEY_S
        32 => 0x20,  // KEY_D
        33 => 0x21,  // KEY_F
        34 => 0x22,  // KEY_G
        35 => 0x23,  // KEY_H
        36 => 0x24,  // KEY_J
        37 => 0x25,  // KEY_K
        38 => 0x26,  // KEY_L
        39 => 0x27,  // KEY_SEMICOLON
        40 => 0x28,  // KEY_APOSTROPHE
        41 => 0x29,  // KEY_GRAVE
        42 => 0x2a,  // KEY_LEFTSHIFT
        43 => 0x2b,  // KEY_BACKSLASH
        44 => 0x2c,  // KEY_Z
        45 => 0x2d,  // KEY_X
        46 => 0x2e,  // KEY_C
        47 => 0x2f,  // KEY_V
        48 => 0x30,  // KEY_B
        49 => 0x31,  // KEY_N
        50 => 0x32,  // KEY_M
        51 => 0x33,  // KEY_COMMA
        52 => 0x34,  // KEY_DOT
        53 => 0x35,  // KEY_SLASH
        54 => 0x36,  // KEY_RIGHTSHIFT
        55 => 0x37,  // KEY_KPASTERISK
        56 => 0x38,  // KEY_LEFTALT
        57 => 0x39,  // KEY_SPACE
        58 => 0x3a,  // KEY_CAPSLOCK
        59 => 0x3b,  // KEY_F1
        60 => 0x3c,  // KEY_F2
        61 => 0x3d,  // KEY_F3
        62 => 0x3e,  // KEY_F4
        63 => 0x3f,  // KEY_F5
        64 => 0x40,  // KEY_F6
        65 => 0x41,  // KEY_F7
        66 => 0x42,  // KEY_F8
        67 => 0x43,  // KEY_F9
        68 => 0x44,  // KEY_F10
        69 => 0x45,  // KEY_NUMLOCK
        70 => 0x46,  // KEY_SCROLLLOCK
        71 => 0x47,  // KEY_KP7
        72 => 0x48,  // KEY_KP8
        73 => 0x49,  // KEY_KP9
        74 => 0x4a,  // KEY_KPMINUS
        75 => 0x4b,  // KEY_KP4
        76 => 0x4c,  // KEY_KP5
        77 => 0x4d,  // KEY_KP6
        78 => 0x4e,  // KEY_KPPLUS
        79 => 0x4f,  // KEY_KP1
        80 => 0x50,  // KEY_KP2
        81 => 0x51,  // KEY_KP3
        82 => 0x52,  // KEY_KP0
        83 => 0x53,  // KEY_KPDOT
        85 => 0x76,  // KEY_ZENKAKUHANKAKU
        86 => 0x56,  // KEY_102ND
        87 => 0x57,  // KEY_F11
        88 => 0x58,  // KEY_F12
        89 => 0x73,  // KEY_RO
        92 => 0x79,  // KEY_HENKAN
        93 => 0x70,  // KEY_KATAKANAHIRAGANA
        94 => 0x7b,  // KEY_MUHENKAN
        96 => 0x9c,  // KEY_KPENTER
        97 => 0x9d,  // KEY_RIGHTCTRL
        98 => 0xb5,  // KEY_KPSLASH
        99 => 0x54,  // KEY_SYSRQ
        100 => 0xb8, // KEY_RIGHTALT
        102 => 0xc7, // KEY_HOME
        103 => 0xc8, // KEY_UP
        104 => 0xc9, // KEY_PAGEUP
        105 => 0xcb, // KEY_LEFT
        106 => 0xcd, // KEY_RIGHT
        107 => 0xcf, // KEY_END
        108 => 0xd0, // KEY_DOWN
        109 => 0xd1, // KEY_PAGEDOWN
        110 => 0xd2, // KEY_INSERT
        111 => 0xd3, // KEY_DELETE
        113 => 0xa0, // KEY_MUTE
        114 => 0xae, // KEY_VOLUMEDOWN
        115 => 0xb0, // KEY_VOLUMEUP
        116 => 0xde, // KEY_POWER
        117 => 0x59, // KEY_KPEQUAL
        119 => 0xc6, // KEY_PAUSE
        121 => 0x7e, // KEY_KPCOMMA
        124 => 0x7d, // KEY_YEN
        125 => 0xdb, // KEY_LEFTMETA (Super)
        126 => 0xdc, // KEY_RIGHTMETA
        127 => 0xdd, // KEY_COMPOSE (Menu)
        128 => 0xe8, // KEY_STOP
        129 => 0xe5, // KEY_AGAIN
        130 => 0xe6, // KEY_PROPS
        131 => 0xe7, // KEY_UNDO
        132 => 0xec, // KEY_FRONT
        133 => 0xf8, // KEY_COPY
        134 => 0xe4, // KEY_OPEN
        135 => 0xe2, // KEY_PASTE
        136 => 0xe1, // KEY_FIND
        137 => 0xbc, // KEY_CUT
        138 => 0xf5, // KEY_HELP
        140 => 0xa1, // KEY_CALC
        142 => 0xdf, // KEY_SLEEP
        143 => 0xe3, // KEY_WAKEUP
        155 => 0xec, // KEY_MAIL
        156 => 0xe6, // KEY_BOOKMARKS
        157 => 0xeb, // KEY_COMPUTER
        158 => 0xea, // KEY_BACK
        159 => 0xe9, // KEY_FORWARD
        163 => 0x99, // KEY_NEXTSONG
        164 => 0xa2, // KEY_PLAYPAUSE
        165 => 0x90, // KEY_PREVIOUSSONG
        166 => 0xa4, // KEY_STOPCD
        172 => 0xb2, // KEY_HOMEPAGE
        173 => 0xe7, // KEY_REFRESH
        183 => 0x5d, // KEY_F13
        184 => 0x5e, // KEY_F14
        185 => 0x5f, // KEY_F15
        186 => 0x55, // KEY_F16
        187 => 0x83, // KEY_F17
        188 => 0xf7, // KEY_F18
        189 => 0x84, // KEY_F19
        190 => 0x5a, // KEY_F20
        191 => 0x74, // KEY_F21
        192 => 0xf9, // KEY_F22
        193 => 0x6d, // KEY_F23
        194 => 0x6f, // KEY_F24
        217 => 0xe5, // KEY_SEARCH
        _ => return None,
    };
    Some(q)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evdev_to_qnum_maps_core_and_extended_keys() {
        assert_eq!(evdev_to_qnum(1), Some(0x01)); // Esc
        assert_eq!(evdev_to_qnum(30), Some(0x1e)); // A
        assert_eq!(evdev_to_qnum(97), Some(0x9d)); // Right Ctrl
        assert_eq!(evdev_to_qnum(103), Some(0xc8)); // Up arrow
        assert_eq!(evdev_to_qnum(125), Some(0xdb)); // Left Super
        assert_eq!(evdev_to_qnum(164), Some(0xa2)); // Play/Pause
        assert_eq!(evdev_to_qnum(0), None);
    }

    #[test]
    fn evdev_buttons_map_to_qemu_mouse_buttons() {
        assert_eq!(evdev_button_to_qemu(272), Some(0)); // Left
        assert_eq!(evdev_button_to_qemu(274), Some(1)); // Middle
        assert_eq!(evdev_button_to_qemu(273), Some(2)); // Right
        assert_eq!(evdev_button_to_qemu(999), None);
    }

    #[test]
    fn pixman_xrgb8888_converts_to_rgba8() {
        // Little-endian x8r8g8b8 for pixel (R=10, G=20, B=30, X=0): [30, 20, 10, 0]
        let src = [30u8, 20, 10, 0, 60, 50, 40, 0];
        let mut dst = vec![0u8; 2 * 4];
        convert_pixman_rect(&src, 8, 0x2002_0888, 0, 0, 2, 1, &mut dst, 2, 1);
        assert_eq!(dst, vec![10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn live_qemu_dbus_p2p_handshake_releases_qmp_and_detects_disconnect() {
        use std::process::{Command, Stdio};
        use std::sync::mpsc as std_mpsc;

        let caps = crate::probe::HostCapabilities::probe();
        let Some(qemu) = caps.qemu else {
            return;
        };
        if !caps.graphics.supports_dbus_display() {
            return;
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let qmp_sock = tmp.path().join("qmp.sock");
        let mut child = Command::new(&qemu.path)
            .args([
                "-nodefaults",
                "-S",
                "-display",
                "dbus,p2p=on,gl=off",
                "-device",
                "virtio-vga",
                "-device",
                "virtio-keyboard-pci",
                "-device",
                "virtio-tablet-pci",
                "-device",
                "virtio-mouse-pci",
                "-qmp",
                &format!("unix:{},server=on,wait=off", qmp_sock.display()),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn qemu");

        // Event-driven inotify wait (0 busy polling).
        let (tx_ready, rx_ready) = std_mpsc::channel();
        let wait_path = qmp_sock.clone();
        let _watcher = {
            let mut w = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if res.is_ok() && wait_path.exists() {
                    let _ = tx_ready.send(());
                }
            })
            .expect("watcher");
            use notify::Watcher as _;
            w.watch(tmp.path(), notify::RecursiveMode::NonRecursive)
                .expect("watch tmp");
            w
        };
        if !qmp_sock.exists() {
            let _ = rx_ready.recv_timeout(Duration::from_secs(3));
        }
        assert!(qmp_sock.exists(), "QMP socket did not appear");

        let (tx, rx) = std_mpsc::channel();
        let session = DbusDisplaySession::connect(qmp_sock.clone(), move |ev| {
            let _ = tx.send(ev);
        })
        .expect("connect dbus display session");

        let mut connected = false;
        let wait_until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < wait_until {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DisplayEvent::Connected) => {
                    connected = true;
                    // Verify QMP was released immediately after handoff!
                    let mut qmp = QmpClient::connect(&qmp_sock)
                        .expect("QMP monitor must be free while display session is connected");
                    let st = qmp.query_status().expect("query_status");
                    assert_eq!(st.status, "prelaunch");
                    session.send(DisplayCommand::Resize {
                        width: 1024,
                        height: 768,
                    });
                    session.send(DisplayCommand::KeyPress(30));
                    session.send(DisplayCommand::KeyRelease(30));
                    break;
                }
                Ok(DisplayEvent::Disconnected { reason }) => {
                    panic!("display disconnected unexpectedly: {reason:?}");
                }
                _ => {}
            }
        }
        assert!(
            connected,
            "expected DisplayEvent::Connected from QEMU D-Bus"
        );

        // Killing QEMU must cause the display worker to observe peer closure
        // and emit DisplayEvent::Disconnected promptly.
        let _ = child.kill();
        let _ = child.wait();
        let mut saw_disconnect = false;
        let disc_until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < disc_until {
            if let Ok(DisplayEvent::Disconnected { .. }) =
                rx.recv_timeout(Duration::from_millis(200))
            {
                saw_disconnect = true;
                break;
            }
        }
        assert!(
            saw_disconnect,
            "expected DisplayEvent::Disconnected after QEMU exited"
        );
    }
}
