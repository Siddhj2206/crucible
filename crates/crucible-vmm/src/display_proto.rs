//! Crucible Native Display Protocol over `display.sock` (`AF_UNIX` `SOCK_SEQPACKET`
//! + `SCM_RIGHTS` FD passing).
//!
//! Replaces D-Bus (`zbus`) with a ~300-LoC zero-copy binary protocol:
//! - Server (VMM) -> Client (Triton GUI): `ScanoutMemfd` / `ScanoutDmaBuf` (via `SCM_RIGHTS`),
//!   `Damage`, `CursorDefine`, `CursorMove`, `Disabled`.
//! - Client (Triton GUI) -> Server (VMM): `Key`, `MouseButton`, `MouseAbs`, `MouseRel`,
//!   `Scroll120`, `SetDisplayInfo`.

#![allow(
    unsafe_code,
    reason = "Audited AF_UNIX SOCK_SEQPACKET + SCM_RIGHTS sendmsg/recvmsg and epoll loop"
)]

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use vmm_sys_util::eventfd::EventFd;

use crate::cua::DamageRect;
use crate::error::{Result, VmmError};
use crate::virtio::gpu::{GpuDisplayEvent, GpuEventSink, VirtioGpuHandle};
use crate::virtio::input::{InputSource, VirtioInputMux};

const TAG_SCANOUT_MEMFD: u8 = 0x01;
const TAG_SCANOUT_DMABUF: u8 = 0x02;
const TAG_DAMAGE: u8 = 0x03;
const TAG_CURSOR_DEFINE: u8 = 0x04;
const TAG_CURSOR_MOVE: u8 = 0x05;
const TAG_DISABLED: u8 = 0x06;

const TAG_KEY: u8 = 0x10;
const TAG_MOUSE_BUTTON: u8 = 0x11;
const TAG_MOUSE_ABS: u8 = 0x12;
const TAG_MOUSE_REL: u8 = 0x13;
const TAG_SCROLL_120: u8 = 0x14;
const TAG_SET_DISPLAY_INFO: u8 = 0x15;

const MAX_PACKET_BYTES: usize = 64 * 1024;

const EPOLL_LISTEN: u64 = 1;
const EPOLL_CLIENT: u64 = 2;
const EPOLL_EVENT_WAKE: u64 = 3;
const EPOLL_STOP: u64 = 4;

/// Messages sent from the VMM (`DisplayServer`) to the Triton GUI client.
#[derive(Debug)]
pub enum DisplayServerMsg {
    ScanoutMemfd {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    ScanoutDmaBuf {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
    Damage(DamageRect),
    CursorDefine {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        rgba: Vec<u8>,
    },
    CursorMove {
        x: i32,
        y: i32,
        visible: bool,
    },
    Disabled,
}

/// Messages sent from the Triton GUI client to the VMM (`DisplayServer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayClientMsg {
    Key { evdev: u32, pressed: bool },
    MouseButton { evdev: u32, pressed: bool },
    MouseAbs { x: u32, y: u32 },
    MouseRel { dx: i32, dy: i32 },
    Scroll120 { h120: i32, v120: i32 },
    SetDisplayInfo { width: u32, height: u32 },
}

/// Connects to a VMM's `display.sock` as a `SOCK_SEQPACKET` client.
pub fn connect_display_socket(path: &Path) -> io::Result<OwnedFd> {
    // SAFETY: Standard Linux `socket(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0)`.
    let raw = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created valid socket fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (addr, addr_len) = make_unix_addr(path)?;
    // SAFETY: `fd` and `addr` are valid for `connect`.
    let rc = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

/// Sends a [`DisplayClientMsg`] over a `SOCK_SEQPACKET` `display.sock` fd.
pub fn send_client_msg(fd: RawFd, msg: DisplayClientMsg) -> io::Result<()> {
    let mut buf = [0u8; 16];
    let len = match msg {
        DisplayClientMsg::Key { evdev, pressed } => {
            buf[0] = TAG_KEY;
            buf[1..5].copy_from_slice(&evdev.to_le_bytes());
            buf[5] = u8::from(pressed);
            6
        }
        DisplayClientMsg::MouseButton { evdev, pressed } => {
            buf[0] = TAG_MOUSE_BUTTON;
            buf[1..5].copy_from_slice(&evdev.to_le_bytes());
            buf[5] = u8::from(pressed);
            6
        }
        DisplayClientMsg::MouseAbs { x, y } => {
            buf[0] = TAG_MOUSE_ABS;
            buf[1..5].copy_from_slice(&x.to_le_bytes());
            buf[5..9].copy_from_slice(&y.to_le_bytes());
            9
        }
        DisplayClientMsg::MouseRel { dx, dy } => {
            buf[0] = TAG_MOUSE_REL;
            buf[1..5].copy_from_slice(&dx.to_le_bytes());
            buf[5..9].copy_from_slice(&dy.to_le_bytes());
            9
        }
        DisplayClientMsg::Scroll120 { h120, v120 } => {
            buf[0] = TAG_SCROLL_120;
            buf[1..5].copy_from_slice(&h120.to_le_bytes());
            buf[5..9].copy_from_slice(&v120.to_le_bytes());
            9
        }
        DisplayClientMsg::SetDisplayInfo { width, height } => {
            buf[0] = TAG_SET_DISPLAY_INFO;
            buf[1..5].copy_from_slice(&width.to_le_bytes());
            buf[5..9].copy_from_slice(&height.to_le_bytes());
            9
        }
    };
    send_packet(fd, &buf[..len], None)
}

/// Receives a [`DisplayServerMsg`] (including any attached `SCM_RIGHTS` FD).
/// Returns `Ok(None)` on clean EOF.
pub fn recv_server_msg(fd: RawFd) -> io::Result<Option<DisplayServerMsg>> {
    let mut buf = vec![0u8; MAX_PACKET_BYTES];
    let (n, opt_fd) = recv_packet(fd, &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    let data = &buf[..n];
    let msg = match data[0] {
        TAG_SCANOUT_MEMFD if n >= 13 => {
            let Some(memfd) = opt_fd else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ScanoutMemfd missing SCM_RIGHTS fd",
                ));
            };
            DisplayServerMsg::ScanoutMemfd {
                fd: memfd,
                width: read_u32(data, 1),
                height: read_u32(data, 5),
                stride: read_u32(data, 9),
            }
        }
        TAG_SCANOUT_DMABUF if n >= 30 => {
            let Some(dmabuf) = opt_fd else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ScanoutDmaBuf missing SCM_RIGHTS fd",
                ));
            };
            DisplayServerMsg::ScanoutDmaBuf {
                fd: dmabuf,
                width: read_u32(data, 1),
                height: read_u32(data, 5),
                stride: read_u32(data, 9),
                offset: read_u32(data, 13),
                fourcc: read_u32(data, 17),
                modifier: read_u64(data, 21),
                y0_top: data[29] != 0,
            }
        }
        TAG_DAMAGE if n >= 17 => DisplayServerMsg::Damage(DamageRect {
            x: read_u32(data, 1),
            y: read_u32(data, 5),
            width: read_u32(data, 9),
            height: read_u32(data, 13),
        }),
        TAG_CURSOR_DEFINE if n >= 17 => DisplayServerMsg::CursorDefine {
            width: read_u32(data, 1),
            height: read_u32(data, 5),
            hot_x: read_i32(data, 9),
            hot_y: read_i32(data, 13),
            rgba: data[17..].to_vec(),
        },
        TAG_CURSOR_MOVE if n >= 10 => DisplayServerMsg::CursorMove {
            x: read_i32(data, 1),
            y: read_i32(data, 5),
            visible: data[9] != 0,
        },
        TAG_DISABLED => DisplayServerMsg::Disabled,
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unknown display server tag 0x{other:02x}"),
            ));
        }
    };
    Ok(Some(msg))
}

/// Zero-CPU-idle `epoll` display server running inside `crucible vmm-worker`.
pub struct DisplayServer {
    socket_path: PathBuf,
    stop_fd: EventFd,
    handle: Option<JoinHandle<()>>,
}

impl DisplayServer {
    /// Binds `socket_path` (`SOCK_SEQPACKET`) and returns `(server, gpu_event_sink)`.
    pub fn start(
        socket_path: PathBuf,
        initial_size: (u32, u32),
        input: VirtioInputMux,
        gpu: VirtioGpuHandle,
    ) -> Result<(Self, GpuEventSink)> {
        let _ = std::fs::remove_file(&socket_path);
        let listen_fd = bind_seqpacket_listener(&socket_path)?;
        let stop_fd = EventFd::new(libc::EFD_NONBLOCK)?;
        let wake_fd = Arc::new(EventFd::new(libc::EFD_NONBLOCK)?);
        let queue: Arc<Mutex<VecDeque<GpuDisplayEvent>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(64)));

        let sink_queue = Arc::clone(&queue);
        let sink_wake = Arc::clone(&wake_fd);
        let sink: GpuEventSink = Arc::new(move |ev: GpuDisplayEvent| {
            {
                let mut q = sink_queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= 256 {
                    // Evict oldest redundant Damage/CursorMove first; preserve ScanoutMemfd.
                    if let Some(pos) = q.iter().position(|e| {
                        matches!(
                            e,
                            GpuDisplayEvent::Damage(_) | GpuDisplayEvent::CursorMove { .. }
                        )
                    }) {
                        q.remove(pos);
                    } else {
                        q.pop_front();
                    }
                }
                q.push_back(ev);
            }
            let _ = sink_wake.write(1);
        });

        let stop_raw = stop_fd.as_raw_fd();
        let wake_raw = wake_fd.as_raw_fd();
        let handle = thread::Builder::new()
            .name("crucible-display-srv".into())
            .spawn(move || {
                run_display_server_loop(
                    listen_fd,
                    wake_raw,
                    stop_raw,
                    initial_size,
                    queue,
                    input,
                    gpu,
                );
            })
            .map_err(VmmError::Io)?;

        Ok((
            Self {
                socket_path,
                stop_fd,
                handle: Some(handle),
            },
            sink,
        ))
    }
}

impl Drop for DisplayServer {
    fn drop(&mut self) {
        let _ = self.stop_fd.write(1);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

enum CachedScanout {
    Memfd {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    DmaBuf {
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
        offset: u32,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
    },
}

impl CachedScanout {
    fn send_to(&self, cli_fd: RawFd) -> io::Result<()> {
        match self {
            Self::Memfd {
                fd,
                width,
                height,
                stride,
            } => send_scanout_memfd(cli_fd, fd.as_raw_fd(), *width, *height, *stride),
            Self::DmaBuf {
                fd,
                width,
                height,
                stride,
                offset,
                fourcc,
                modifier,
                y0_top,
            } => send_scanout_dmabuf(
                cli_fd,
                fd.as_raw_fd(),
                *width,
                *height,
                *stride,
                *offset,
                *fourcc,
                *modifier,
                *y0_top,
            ),
        }
    }
}

struct CachedCursor {
    width: u32,
    height: u32,
    hot_x: i32,
    hot_y: i32,
    rgba: Vec<u8>,
}

struct CachedCursorPos {
    x: i32,
    y: i32,
    visible: bool,
}

fn run_display_server_loop(
    listen_fd: OwnedFd,
    wake_raw: RawFd,
    stop_raw: RawFd,
    initial_size: (u32, u32),
    queue: Arc<Mutex<VecDeque<GpuDisplayEvent>>>,
    input: VirtioInputMux,
    gpu: VirtioGpuHandle,
) {
    // SAFETY: Standard Linux `epoll_create1(EPOLL_CLOEXEC)`.
    let raw_ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if raw_ep < 0 {
        return;
    }
    // SAFETY: `raw_ep` is a valid newly created epoll fd.
    let ep_fd = unsafe { OwnedFd::from_raw_fd(raw_ep) };
    let ep = ep_fd.as_raw_fd();

    let _ = epoll_add(ep, listen_fd.as_raw_fd(), EPOLL_LISTEN);
    let _ = epoll_add(ep, wake_raw, EPOLL_EVENT_WAKE);
    let _ = epoll_add(ep, stop_raw, EPOLL_STOP);

    let mut client: Option<OwnedFd> = None;
    let mut cached_scanout: Option<CachedScanout> = None;
    let mut cached_cursor: Option<CachedCursor> = None;
    let mut cached_cursor_pos: Option<CachedCursorPos> = None;
    let mut needs_scanout_resync = false;
    let mut scanout_size = initial_size;
    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 16];
    let mut recv_buf = [0u8; 256];

    loop {
        // SAFETY: `ep` is valid and `events` is a valid buffer.
        let n = unsafe { libc::epoll_wait(ep, events.as_mut_ptr(), events.len() as i32, -1) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }

        for ev in &events[..n as usize] {
            match ev.u64 {
                EPOLL_STOP => return,
                EPOLL_LISTEN => {
                    // SAFETY: `listen_fd` is a non-blocking listening socket.
                    let raw_cli = unsafe {
                        libc::accept4(
                            listen_fd.as_raw_fd(),
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                        )
                    };
                    if raw_cli >= 0 {
                        // SAFETY: `raw_cli` is a valid accepted socket fd.
                        let new_cli = unsafe { OwnedFd::from_raw_fd(raw_cli) };
                        if let Some(old) = client.take() {
                            let _ = epoll_del(ep, old.as_raw_fd());
                            input.release_source(InputSource::Human);
                        }
                        if epoll_add(ep, new_cli.as_raw_fd(), EPOLL_CLIENT).is_ok() {
                            needs_scanout_resync = false;
                            if let Some(sc) = &cached_scanout
                                && sc.send_to(new_cli.as_raw_fd()).is_err()
                            {
                                needs_scanout_resync = true;
                            }
                            if let Some(cur) = &cached_cursor {
                                let _ = send_cursor_define(
                                    new_cli.as_raw_fd(),
                                    cur.width,
                                    cur.height,
                                    cur.hot_x,
                                    cur.hot_y,
                                    &cur.rgba,
                                );
                            }
                            if let Some(pos) = &cached_cursor_pos {
                                let _ = send_cursor_move(
                                    new_cli.as_raw_fd(),
                                    pos.x,
                                    pos.y,
                                    pos.visible,
                                );
                            }
                            client = Some(new_cli);
                        }
                    }
                }
                EPOLL_CLIENT => {
                    let mut disconnect = false;
                    if let Some(cli) = &client {
                        loop {
                            match recv_packet(cli.as_raw_fd(), &mut recv_buf) {
                                Ok((0, _)) => {
                                    disconnect = true;
                                    break;
                                }
                                Ok((len, _)) => {
                                    if let Some(msg) = decode_client_msg(&recv_buf[..len]) {
                                        handle_client_msg(msg, scanout_size, &input, &gpu);
                                    }
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                                Err(_) => {
                                    disconnect = true;
                                    break;
                                }
                            }
                        }
                    }
                    if disconnect && let Some(old) = client.take() {
                        let _ = epoll_del(ep, old.as_raw_fd());
                        input.release_source(InputSource::Human);
                    }
                }
                EPOLL_EVENT_WAKE => {
                    let mut counter = 0u64;
                    // SAFETY: `wake_raw` is a valid non-blocking EventFd.
                    let _ = unsafe {
                        libc::read(
                            wake_raw,
                            (&mut counter as *mut u64).cast::<libc::c_void>(),
                            8,
                        )
                    };
                    let drained: Vec<GpuDisplayEvent> = {
                        let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                        q.drain(..).collect()
                    };
                    for gpu_ev in drained {
                        match gpu_ev {
                            GpuDisplayEvent::ScanoutMemfd {
                                fd,
                                width,
                                height,
                                stride,
                            } => {
                                scanout_size = (width, height);
                                needs_scanout_resync = false;
                                if let Some(cli) = &client
                                    && send_scanout_memfd(
                                        cli.as_raw_fd(),
                                        fd.as_raw_fd(),
                                        width,
                                        height,
                                        stride,
                                    )
                                    .is_err()
                                {
                                    needs_scanout_resync = true;
                                }
                                cached_scanout = Some(CachedScanout::Memfd {
                                    fd,
                                    width,
                                    height,
                                    stride,
                                });
                            }
                            GpuDisplayEvent::ScanoutDmaBuf {
                                fd,
                                width,
                                height,
                                stride,
                                offset,
                                fourcc,
                                modifier,
                                y0_top,
                            } => {
                                scanout_size = (width, height);
                                needs_scanout_resync = false;
                                if let Some(cli) = &client
                                    && send_scanout_dmabuf(
                                        cli.as_raw_fd(),
                                        fd.as_raw_fd(),
                                        width,
                                        height,
                                        stride,
                                        offset,
                                        fourcc,
                                        modifier,
                                        y0_top,
                                    )
                                    .is_err()
                                {
                                    needs_scanout_resync = true;
                                }
                                cached_scanout = Some(CachedScanout::DmaBuf {
                                    fd,
                                    width,
                                    height,
                                    stride,
                                    offset,
                                    fourcc,
                                    modifier,
                                    y0_top,
                                });
                            }
                            GpuDisplayEvent::Damage(rect) => {
                                if let Some(cli) = &client {
                                    if needs_scanout_resync
                                        && let Some(sc) = &cached_scanout
                                        && sc.send_to(cli.as_raw_fd()).is_ok()
                                    {
                                        needs_scanout_resync = false;
                                    }
                                    if !needs_scanout_resync {
                                        let mut p = [0u8; 17];
                                        p[0] = TAG_DAMAGE;
                                        p[1..5].copy_from_slice(&rect.x.to_le_bytes());
                                        p[5..9].copy_from_slice(&rect.y.to_le_bytes());
                                        p[9..13].copy_from_slice(&rect.width.to_le_bytes());
                                        p[13..17].copy_from_slice(&rect.height.to_le_bytes());
                                        let _ = send_packet(cli.as_raw_fd(), &p, None);
                                    }
                                }
                            }
                            GpuDisplayEvent::CursorDefine {
                                width,
                                height,
                                hot_x,
                                hot_y,
                                rgba,
                            } => {
                                if let Some(cli) = &client {
                                    let _ = send_cursor_define(
                                        cli.as_raw_fd(),
                                        width,
                                        height,
                                        hot_x,
                                        hot_y,
                                        &rgba,
                                    );
                                }
                                cached_cursor = Some(CachedCursor {
                                    width,
                                    height,
                                    hot_x,
                                    hot_y,
                                    rgba,
                                });
                            }
                            GpuDisplayEvent::CursorMove { x, y, visible } => {
                                if let Some(cli) = &client {
                                    let _ = send_cursor_move(cli.as_raw_fd(), x, y, visible);
                                }
                                cached_cursor_pos = Some(CachedCursorPos { x, y, visible });
                            }
                            GpuDisplayEvent::Disabled => {
                                if let Some(cli) = &client {
                                    let _ = send_packet(cli.as_raw_fd(), &[TAG_DISABLED], None);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn handle_client_msg(
    msg: DisplayClientMsg,
    scanout_size: (u32, u32),
    input: &VirtioInputMux,
    gpu: &VirtioGpuHandle,
) {
    match msg {
        DisplayClientMsg::Key { evdev, pressed } => {
            input.key(InputSource::Human, evdev, pressed);
        }
        DisplayClientMsg::MouseButton { evdev, pressed } => {
            input.mouse_button(InputSource::Human, evdev, pressed);
        }
        DisplayClientMsg::MouseAbs { x, y } => {
            let _ =
                input.mouse_abs_pixel_for(InputSource::Human, x, y, scanout_size.0, scanout_size.1);
        }
        DisplayClientMsg::MouseRel { dx, dy } => {
            let _ = input.mouse_rel_for(InputSource::Human, dx, dy);
        }
        DisplayClientMsg::Scroll120 { h120, v120 } => {
            let _ = input.scroll_120_for(InputSource::Human, h120, v120);
        }
        DisplayClientMsg::SetDisplayInfo { width, height } => {
            gpu.request_resize(width, height);
        }
    }
}

fn decode_client_msg(data: &[u8]) -> Option<DisplayClientMsg> {
    let tag = *data.first()?;
    match tag {
        TAG_KEY if data.len() >= 6 => Some(DisplayClientMsg::Key {
            evdev: read_u32(data, 1),
            pressed: data[5] != 0,
        }),
        TAG_MOUSE_BUTTON if data.len() >= 6 => Some(DisplayClientMsg::MouseButton {
            evdev: read_u32(data, 1),
            pressed: data[5] != 0,
        }),
        TAG_MOUSE_ABS if data.len() >= 9 => Some(DisplayClientMsg::MouseAbs {
            x: read_u32(data, 1),
            y: read_u32(data, 5),
        }),
        TAG_MOUSE_REL if data.len() >= 9 => Some(DisplayClientMsg::MouseRel {
            dx: read_i32(data, 1),
            dy: read_i32(data, 5),
        }),
        TAG_SCROLL_120 if data.len() >= 9 => Some(DisplayClientMsg::Scroll120 {
            h120: read_i32(data, 1),
            v120: read_i32(data, 5),
        }),
        TAG_SET_DISPLAY_INFO if data.len() >= 9 => Some(DisplayClientMsg::SetDisplayInfo {
            width: read_u32(data, 1),
            height: read_u32(data, 5),
        }),
        _ => None,
    }
}

fn send_scanout_memfd(
    cli_fd: RawFd,
    memfd: RawFd,
    width: u32,
    height: u32,
    stride: u32,
) -> io::Result<()> {
    let mut p = [0u8; 13];
    p[0] = TAG_SCANOUT_MEMFD;
    p[1..5].copy_from_slice(&width.to_le_bytes());
    p[5..9].copy_from_slice(&height.to_le_bytes());
    p[9..13].copy_from_slice(&stride.to_le_bytes());
    send_packet(cli_fd, &p, Some(memfd))
}

#[allow(
    clippy::too_many_arguments,
    reason = "matches DisplayServerMsg::ScanoutDmaBuf wire fields"
)]
fn send_scanout_dmabuf(
    cli_fd: RawFd,
    dmabuf_fd: RawFd,
    width: u32,
    height: u32,
    stride: u32,
    offset: u32,
    fourcc: u32,
    modifier: u64,
    y0_top: bool,
) -> io::Result<()> {
    let mut p = [0u8; 30];
    p[0] = TAG_SCANOUT_DMABUF;
    p[1..5].copy_from_slice(&width.to_le_bytes());
    p[5..9].copy_from_slice(&height.to_le_bytes());
    p[9..13].copy_from_slice(&stride.to_le_bytes());
    p[13..17].copy_from_slice(&offset.to_le_bytes());
    p[17..21].copy_from_slice(&fourcc.to_le_bytes());
    p[21..29].copy_from_slice(&modifier.to_le_bytes());
    p[29] = u8::from(y0_top);
    send_packet(cli_fd, &p, Some(dmabuf_fd))
}

fn send_cursor_define(
    cli_fd: RawFd,
    width: u32,
    height: u32,
    hot_x: i32,
    hot_y: i32,
    rgba: &[u8],
) -> io::Result<()> {
    if 17 + rgba.len() > MAX_PACKET_BYTES {
        return Ok(());
    }
    let mut p = Vec::with_capacity(17 + rgba.len());
    p.push(TAG_CURSOR_DEFINE);
    p.extend_from_slice(&width.to_le_bytes());
    p.extend_from_slice(&height.to_le_bytes());
    p.extend_from_slice(&hot_x.to_le_bytes());
    p.extend_from_slice(&hot_y.to_le_bytes());
    p.extend_from_slice(rgba);
    send_packet(cli_fd, &p, None)
}

fn send_cursor_move(cli_fd: RawFd, x: i32, y: i32, visible: bool) -> io::Result<()> {
    let mut p = [0u8; 10];
    p[0] = TAG_CURSOR_MOVE;
    p[1..5].copy_from_slice(&x.to_le_bytes());
    p[5..9].copy_from_slice(&y.to_le_bytes());
    p[9] = u8::from(visible);
    send_packet(cli_fd, &p, None)
}

fn bind_seqpacket_listener(path: &Path) -> io::Result<OwnedFd> {
    // SAFETY: Standard Linux `socket(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0)`.
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_SEQPACKET | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly created valid socket fd.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (addr, addr_len) = make_unix_addr(path)?;
    // SAFETY: `fd` and `addr` are valid for `bind`.
    if unsafe {
        libc::bind(
            fd.as_raw_fd(),
            (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
            addr_len,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a bound Unix socket.
    if unsafe { libc::listen(fd.as_raw_fd(), 4) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn make_unix_addr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `libc::sockaddr_un` is a POD C struct that is valid when zero-initialized.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unix socket path exceeds sun_path limit",
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (i, &b) in bytes.iter().enumerate() {
        addr.sun_path[i] = b as libc::c_char;
    }
    let len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;
    Ok((addr, len))
}

fn send_packet(fd: RawFd, payload: &[u8], attach_fd: Option<RawFd>) -> io::Result<()> {
    let mut iov = libc::iovec {
        iov_base: payload.as_ptr().cast_mut().cast::<libc::c_void>(),
        iov_len: payload.len(),
    };
    let mut cmsg_space = [0u64; 8];
    // SAFETY: `libc::msghdr` is a POD C struct that is valid when zero-initialized.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;

    if let Some(raw_fd) = attach_fd {
        // SAFETY: `cmsg_space` is 64-byte aligned and large enough for one `RawFd` SCM_RIGHTS.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            hdr.msg_control = cmsg_space.as_mut_ptr().cast::<libc::c_void>();
            hdr.msg_controllen = space;
            let cmsg = libc::CMSG_FIRSTHDR(&hdr);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as usize;
            std::ptr::copy_nonoverlapping(
                (&raw_fd as *const RawFd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<RawFd>(),
            );
        }
    }

    // SAFETY: `hdr` and its buffers are valid for the duration of `sendmsg`.
    let rc = unsafe { libc::sendmsg(fd, &hdr, libc::MSG_NOSIGNAL) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn recv_packet(fd: RawFd, buf: &mut [u8]) -> io::Result<(usize, Option<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: buf.len(),
    };
    let mut cmsg_space = [0u64; 8];
    // SAFETY: `libc::msghdr` is a POD C struct that is valid when zero-initialized.
    let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    hdr.msg_control = cmsg_space.as_mut_ptr().cast::<libc::c_void>();
    hdr.msg_controllen = std::mem::size_of_val(&cmsg_space);

    // SAFETY: `hdr`, `iov`, and `cmsg_space` are valid for `recvmsg`.
    let rc = unsafe { libc::recvmsg(fd, &mut hdr, libc::MSG_CMSG_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut received_fds = Vec::new();
    // SAFETY: Iterating kernel-populated ancillary control messages inside `cmsg_space`
    // and adopting every received `SCM_RIGHTS` descriptor so none can leak.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&hdr);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data_len = (*cmsg).cmsg_len.saturating_sub(libc::CMSG_LEN(0) as usize);
                let count = data_len / std::mem::size_of::<RawFd>();
                let base = libc::CMSG_DATA(cmsg);
                for i in 0..count {
                    let mut raw_fd: RawFd = -1;
                    std::ptr::copy_nonoverlapping(
                        base.add(i * std::mem::size_of::<RawFd>()),
                        (&mut raw_fd as *mut RawFd).cast::<u8>(),
                        std::mem::size_of::<RawFd>(),
                    );
                    if raw_fd >= 0 {
                        received_fds.push(OwnedFd::from_raw_fd(raw_fd));
                    }
                }
            }
            cmsg = libc::CMSG_NXTHDR(&hdr, cmsg);
        }
    }
    if (hdr.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS control message truncated",
        ));
    }
    if received_fds.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "expected at most 1 SCM_RIGHTS fd, got {}",
                received_fds.len()
            ),
        ));
    }
    Ok((rc as usize, received_fds.pop()))
}

fn epoll_add(ep: RawFd, fd: RawFd, token: u64) -> io::Result<()> {
    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: token,
    };
    // SAFETY: `ep` and `fd` are valid fds.
    if unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, fd, &mut ev) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn epoll_del(ep: RawFd, fd: RawFd) -> io::Result<()> {
    // SAFETY: `ep` and `fd` are valid fds.
    if unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cua::FrameSurface;
    use crate::virtio::gpu::VirtioGpu;
    use crate::virtio::input::{VirtioInput, VirtioInputKind};

    #[test]
    fn display_server_passes_scanout_memfd_and_receives_input() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("display.sock");

        let (_kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard).unwrap();
        let (_tab, tab_h) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        let (_ms, ms_h) = VirtioInput::new(VirtioInputKind::Mouse).unwrap();
        let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);

        let surface = Arc::new(FrameSurface::new(640, 480));
        let (_gpu, gpu_h) = VirtioGpu::new_with_handle(640, 480, surface, None);
        let (_srv, sink) = DisplayServer::start(sock.clone(), (640, 480), mux, gpu_h).unwrap();

        let cli = connect_display_socket(&sock).unwrap();

        // Create a dummy memfd and emit ScanoutMemfd through the sink.
        // SAFETY: `memfd_create` with a static C string and `MFD_CLOEXEC`.
        let raw_mfd = unsafe { libc::memfd_create(c"test-fb".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_mfd >= 0);
        // SAFETY: `raw_mfd` is a valid newly created memfd descriptor.
        let mfd = unsafe { OwnedFd::from_raw_fd(raw_mfd) };
        // SAFETY: `mfd` is a valid memfd descriptor.
        assert_eq!(unsafe { libc::ftruncate(mfd.as_raw_fd(), 16) }, 0);

        sink(GpuDisplayEvent::ScanoutMemfd {
            fd: mfd,
            width: 2,
            height: 2,
            stride: 8,
        });

        let msg = recv_server_msg(cli.as_raw_fd()).unwrap().unwrap();
        match msg {
            DisplayServerMsg::ScanoutMemfd {
                width,
                height,
                stride,
                ..
            } => {
                assert_eq!((width, height, stride), (2, 2, 8));
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        // Send a client input message and resize request.
        send_client_msg(
            cli.as_raw_fd(),
            DisplayClientMsg::Key {
                evdev: 28,
                pressed: true,
            },
        )
        .unwrap();
        send_client_msg(
            cli.as_raw_fd(),
            DisplayClientMsg::SetDisplayInfo {
                width: 1280,
                height: 720,
            },
        )
        .unwrap();
    }

    #[test]
    fn display_server_passes_scanout_dmabuf_and_damage() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("display-3d.sock");

        let (_kbd, kbd_h) = VirtioInput::new(VirtioInputKind::Keyboard).unwrap();
        let (_tab, tab_h) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        let (_ms, ms_h) = VirtioInput::new(VirtioInputKind::Mouse).unwrap();
        let mux = VirtioInputMux::new(kbd_h, tab_h, ms_h);

        let surface = Arc::new(FrameSurface::new(1280, 720));
        let (_gpu, gpu_h) = VirtioGpu::new_with_handle(1280, 720, surface, None);
        let (_srv, sink) = DisplayServer::start(sock.clone(), (1280, 720), mux, gpu_h).unwrap();

        let cli = connect_display_socket(&sock).unwrap();

        // SAFETY: `memfd_create` with a static C string and `MFD_CLOEXEC` (stand-in fd for SCM_RIGHTS).
        let raw_fd = unsafe { libc::memfd_create(c"test-dmabuf".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0);
        // SAFETY: `raw_fd` is a valid newly created descriptor.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let fourcc = u32::from_le_bytes(*b"XR24");
        let modifier = 0x0100_0000_0000_0001u64;

        sink(GpuDisplayEvent::ScanoutDmaBuf {
            fd,
            width: 1920,
            height: 1080,
            stride: 7680,
            offset: 64,
            fourcc,
            modifier,
            y0_top: true,
        });
        sink(GpuDisplayEvent::Damage(DamageRect {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        }));

        match recv_server_msg(cli.as_raw_fd()).unwrap().unwrap() {
            DisplayServerMsg::ScanoutDmaBuf {
                width,
                height,
                stride,
                offset,
                fourcc: rx_fourcc,
                modifier: rx_mod,
                y0_top,
                ..
            } => {
                assert_eq!((width, height, stride, offset), (1920, 1080, 7680, 64));
                assert_eq!((rx_fourcc, rx_mod, y0_top), (fourcc, modifier, true));
            }
            other => panic!("expected ScanoutDmaBuf, got {other:?}"),
        }

        match recv_server_msg(cli.as_raw_fd()).unwrap().unwrap() {
            DisplayServerMsg::Damage(rect) => {
                assert_eq!(
                    rect,
                    DamageRect {
                        x: 10,
                        y: 20,
                        width: 300,
                        height: 200
                    }
                );
            }
            other => panic!("expected Damage, got {other:?}"),
        }
    }
}
