//! Zero-copy native `display.sock` client for Crucible's `crucible-vmm` display server.
//!
//! Connects directly to `<state_dir>/<vm>/display.sock` (`AF_UNIX` `SOCK_SEQPACKET` +
//! `SCM_RIGHTS` `memfd` / `DMA-BUF`), streams zero-copy DMA-BUF frames (or coalesced
//! 2D RGBA frames via a latest-frame mailbox), and forwards raw evdev scancodes,
//! absolute/relative mouse motion, clicks, `axis_value120` smooth scrolling, and
//! dynamic viewport resizes.
//!
//! Runs on a dedicated OS thread sleeping on `poll(2)` (0% idle CPU when the guest
//! is not drawing or receiving input).

use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crucible_vmm::display_proto::{
    DisplayClientMsg, DisplayServerMsg, connect_display_socket, recv_server_msg, send_client_msg,
};

use crate::error::{Error, Result};

/// One DMA-BUF plane received from `crucible-vmm`.
#[derive(Debug)]
pub struct DisplayDmaBufPlane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

/// Zero-copy DMA-BUF frame descriptor received from `crucible-vmm`.
#[derive(Debug)]
pub struct DisplayDmaBuf {
    /// Backing buffer width in pixels.
    pub width: u32,
    /// Backing buffer height in pixels.
    pub height: u32,
    /// Optional visible sub-rectangle `[x, y, w, h]` within the backing buffer.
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

/// Events emitted by a live [`DisplaySession`] to the GUI.
#[derive(Debug)]
pub enum DisplayEvent {
    /// Connected to `crucible-vmm`'s `display.sock` server.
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
    /// session's latest-frame mailbox ([`DisplaySession::take_latest_rgba`]).
    RgbaReady,
    /// Guest hardware cursor bitmap updated (`width * height * 4` RGBA8 bytes).
    /// An empty cursor (`width == 0 || height == 0`) clears the cursor image.
    CursorDefine {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        rgba: Vec<u8>,
    },
    /// Guest hardware cursor position and visibility.
    MouseSet { x: i32, y: i32, visible: bool },
    /// Guest display was disabled (e.g. blanked or powered off).
    Disabled,
    /// Session ended (VM stopped or socket closed).
    Disconnected { reason: Option<String> },
}

/// Input and resize commands sent from the GUI thread to `crucible-vmm` (non-blocking).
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
    /// Absolute pointer position in guest framebuffer pixels (`virtio-tablet`).
    MouseAbs { x: u32, y: u32 },
    /// Relative pointer motion in unaccelerated counts (`virtio-mouse`).
    MouseRel { dx: i32, dy: i32 },
    /// High-resolution smooth scroll (`wl_pointer::axis_value120`, 120 = 1 wheel detent).
    Scroll120 {
        horizontal_120: i32,
        vertical_120: i32,
    },
    /// Request guest display resolution match the embedded viewport.
    Resize { width: u32, height: u32 },
    /// Shut down the display session cleanly.
    Disconnect,
}

/// One wakeup per pending frame. Keep a reference to the live scanout instead
/// of reading a full image for each small damage packet on the input thread.
#[derive(Default)]
struct RgbaMailbox(Mutex<Option<Arc<MappedMemfdScanout>>>);

impl RgbaMailbox {
    fn publish(&self, scanout: &Arc<MappedMemfdScanout>) -> bool {
        self.0
            .lock()
            .is_ok_and(|mut slot| slot.replace(Arc::clone(scanout)).is_none())
    }

    fn take(&self) -> Option<RgbaFrame> {
        let scanout = self.0.lock().ok()?.take()?;
        Some(RgbaFrame {
            width: scanout.width,
            height: scanout.height,
            rgba: scanout.copy_rgba()?,
        })
    }

    fn clear(&self) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = None;
        }
    }
}

/// Non-blocking handle to an active `crucible-vmm` `display.sock` session.
pub struct DisplaySession {
    cmd_tx: mpsc::Sender<DisplayCommand>,
    wake_fd: Arc<OwnedFd>,
    rgba_mailbox: Arc<RgbaMailbox>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for DisplaySession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplaySession").finish_non_exhaustive()
    }
}

impl DisplaySession {
    /// Spawn a background display session attached to `crucible-vmm`'s
    /// `display.sock` (`AF_UNIX` `SOCK_SEQPACKET` + `SCM_RIGHTS` `memfd` / `DMA-BUF`).
    pub fn connect<F>(display_socket: PathBuf, on_event: F) -> Result<Self>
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

        let (cmd_tx, cmd_rx) = mpsc::channel();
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
            wake_fd,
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
        let one: u64 = 1;
        #[allow(unsafe_code, reason = "write 8-byte increment to non-blocking eventfd")]
        // SAFETY: `wake_fd` is a valid eventfd and `one` is an 8-byte stack integer.
        let _ = unsafe {
            libc::write(
                self.wake_fd.as_raw_fd(),
                (&one as *const u64).cast::<libc::c_void>(),
                8,
            )
        };
    }

    /// Ask the background session to disconnect without blocking the caller.
    pub fn disconnect(&self) {
        self.send(DisplayCommand::Disconnect);
    }
}

impl Drop for DisplaySession {
    fn drop(&mut self) {
        self.disconnect();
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

/// Snapshot outstanding writers at publication. Older kernels without
/// EXPORT_SYNC_FILE provide equivalent POLLIN readiness on the DMA-BUF itself.
#[allow(
    unsafe_code,
    reason = "Linux DMA_BUF_IOCTL_EXPORT_SYNC_FILE returns an owned sync_file"
)]
fn acquire_fence(plane: &OwnedFd) -> std::io::Result<OwnedFd> {
    #[repr(C)]
    struct Export {
        flags: u32,
        fd: i32,
    }
    const EXPORT: libc::Ioctl = libc::_IOWR::<Export>(b'b' as u32, 2);
    const READ: u32 = 1;
    let mut req = Export {
        flags: READ,
        fd: -1,
    };
    // SAFETY: plane is live, and the ioctl writes the repr(C) output fd.
    if unsafe { libc::ioctl(plane.as_raw_fd(), EXPORT, &mut req) } == 0 && req.fd >= 0 {
        // SAFETY: successful export creates a new owned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(req.fd) })
    } else {
        plane.try_clone()
    }
}

/// At most one pending binding and one acquire fence per plane. Input and
/// modesets continue through the same poll loop even if a GPU writer stalls.
#[derive(Default)]
struct GpuPresentation {
    planes: Vec<OwnedFd>,
    fences: Vec<OwnedFd>,
    pending: Option<DisplayEvent>,
}

impl GpuPresentation {
    fn stage(&mut self, event: DisplayEvent) -> Result<()> {
        let clone_error = |err: std::io::Error| Error::Protocol {
            protocol: "native-display",
            message: format!("DMA-BUF descriptor: {err}"),
        };
        if let DisplayEvent::ScanoutDmaBuf(ref buf) = event {
            self.planes = buf
                .planes
                .iter()
                .map(|p| p.fd.try_clone())
                .collect::<std::io::Result<_>>()
                .map_err(clone_error)?;
            self.pending = Some(event);
        } else if !matches!(self.pending, Some(DisplayEvent::ScanoutDmaBuf(_))) {
            self.pending = Some(event);
        }
        self.fences.clear();
        for plane in &self.planes {
            self.fences.push(acquire_fence(plane).map_err(clone_error)?);
        }
        Ok(())
    }

    fn complete(&mut self, ready: &[libc::pollfd]) -> Option<DisplayEvent> {
        self.pending.as_ref()?;
        if ready
            .iter()
            .any(|p| p.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0)
        {
            // Never publish a buffer whose writer failed. Discard damage until
            // the producer supplies a fresh binding.
            *self = Self::default();
            return None;
        }
        let mut iter = ready.iter();
        self.fences
            .retain(|_| iter.next().is_none_or(|p| p.revents & libc::POLLIN == 0));
        if self.fences.is_empty() {
            self.pending.take()
        } else {
            None
        }
    }
}

fn run_native_display_thread(
    display_socket: &std::path::Path,
    wake_fd: Arc<OwnedFd>,
    cmd_rx: mpsc::Receiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
    rgba_mailbox: Arc<RgbaMailbox>,
) -> Result<()> {
    let sock = connect_display_socket(display_socket).map_err(|e| Error::Protocol {
        protocol: "native-display",
        message: format!("connect {} failed: {e}", display_socket.display()),
    })?;
    on_event(DisplayEvent::Connected);

    let mut scanout: Option<Arc<MappedMemfdScanout>> = None;
    let mut gpu = GpuPresentation::default();
    let mut pfds = vec![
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
        pfds.truncate(2);
        pfds.extend(gpu.fences.iter().map(|f| libc::pollfd {
            fd: f.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        }));
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        #[allow(
            unsafe_code,
            reason = "poll waits with 0% idle CPU on display.sock and command eventfd"
        )]
        // SAFETY: `pfds` owns all entries and descriptors remain open for the call.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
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
                if send_client_msg(&sock, wire).is_err() {
                    return Ok(());
                }
            }
        }

        if let Some(event) = gpu.complete(&pfds[2..]) {
            on_event(event);
        }
        if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            match recv_server_msg(&sock) {
                Ok(None) => return Ok(()),
                Ok(Some(msg)) => match msg {
                    DisplayServerMsg::ScanoutMemfd {
                        fd,
                        width,
                        height,
                        stride,
                        ..
                    } => {
                        gpu = GpuPresentation::default();
                        scanout = MappedMemfdScanout::map(fd, width, height, stride).map(Arc::new);
                        if let Some(sc) = &scanout
                            && rgba_mailbox.publish(sc)
                        {
                            on_event(DisplayEvent::RgbaReady);
                        }
                    }
                    DisplayServerMsg::ScanoutDmaBuf(sc) => {
                        rgba_mailbox.clear();
                        scanout = None;
                        gpu.stage(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
                            width: sc.width,
                            height: sc.height,
                            crop: sc.crop,
                            fourcc: sc.fourcc,
                            modifier: sc.modifier,
                            y0_top: sc.y0_top,
                            planes: sc
                                .planes
                                .into_iter()
                                .map(|p| DisplayDmaBufPlane {
                                    fd: p.fd,
                                    offset: p.offset,
                                    stride: p.stride,
                                })
                                .collect(),
                        }))?;
                    }
                    DisplayServerMsg::Damage(rect) => {
                        if !gpu.planes.is_empty() {
                            gpu.stage(DisplayEvent::DamageDmaBuf {
                                x: rect.x as i32,
                                y: rect.y as i32,
                                width: rect.width as i32,
                                height: rect.height as i32,
                            })?;
                        } else if let Some(sc) = &scanout
                            && rgba_mailbox.publish(sc)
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
                        gpu = GpuPresentation::default();
                        scanout = None;
                        rgba_mailbox.clear();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_plane_scanout_waits_for_all_writers_and_supersedes_stale_frames() {
        let mut gpu = GpuPresentation::default();
        let binding = |width| {
            DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
                width,
                height: 1,
                crop: None,
                fourcc: 1,
                modifier: 0,
                y0_top: true,
                planes: (0..2)
                    .map(|_| DisplayDmaBufPlane {
                        fd: tempfile::tempfile().unwrap().into(),
                        offset: 0,
                        stride: 64,
                    })
                    .collect(),
            })
        };
        gpu.stage(binding(1)).unwrap();
        gpu.stage(binding(2)).unwrap();
        gpu.stage(DisplayEvent::DamageDmaBuf {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        })
        .unwrap();
        let status = |revents| libc::pollfd {
            fd: -1,
            events: libc::POLLIN,
            revents,
        };
        assert!(gpu.complete(&[status(0), status(libc::POLLIN)]).is_none());
        assert_eq!(gpu.fences.len(), 1);
        assert!(
            matches!(gpu.complete(&[status(libc::POLLIN)]),Some(DisplayEvent::ScanoutDmaBuf(buf)) if buf.width==2)
        );
        assert!(gpu.complete(&[]).is_none());
    }

    #[test]
    fn damage_burst_reads_latest_pixels_only_at_consumption() {
        let mailbox = RgbaMailbox::default();
        let file = tempfile::tempfile().unwrap();
        let scanout = Arc::new(MappedMemfdScanout {
            file,
            len: 4,
            width: 1,
            height: 1,
        });
        assert!(mailbox.publish(&scanout));
        for value in 0..192 {
            scanout.file.write_all_at(&[value; 4], 0).unwrap();
            assert!(!mailbox.publish(&scanout));
        }
        assert_eq!(mailbox.take().unwrap().rgba, [191; 4]);
        assert!(mailbox.take().is_none());
        assert!(mailbox.publish(&scanout));
        mailbox.clear();
        assert!(mailbox.take().is_none());
    }
}
