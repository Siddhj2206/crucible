//! Crucible Native Display Protocol over `display.sock` (`AF_UNIX` `SOCK_SEQPACKET`
//! + `SCM_RIGHTS` FD passing, `postcard` binary framing).
//!
//! Zero `unsafe` code: uses `rustix::net` for `SOCK_SEQPACKET` + `SCM_RIGHTS` and
//! `vmm_sys_util::epoll::Epoll` for the 0%-idle-CPU server loop.

use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
    accept_with, bind, connect, listen, recvmsg, sendmsg, socket_with,
};
use serde::{Deserialize, Serialize};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::cua::DamageRect;
use crate::error::{Result, VmmError};
use crate::virtio::gpu::{GpuDisplayEvent, GpuEventSink, ScanoutDmaBuf, VirtioGpuHandle};
use crate::virtio::input::{InputSource, VirtioInputMux};
use crate::virtio::virgl::DmaBufPlane;

const MAX_PACKET_BYTES: usize = 64 * 1024;
const MAX_DMABUF_PLANES: usize = 4;

const EPOLL_LISTEN: u64 = 1;
const EPOLL_CLIENT: u64 = 2;
const EPOLL_EVENT_WAKE: u64 = 3;
const EPOLL_STOP: u64 = 4;

/// Messages sent from the VMM (`DisplayServer`) to the Triton GUI client.
pub type DisplayServerMsg = GpuDisplayEvent;

/// Messages sent from the Triton GUI client to the VMM (`DisplayServer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayClientMsg {
    Key { evdev: u32, pressed: bool },
    MouseButton { evdev: u32, pressed: bool },
    MouseAbs { x: u32, y: u32 },
    MouseRel { dx: i32, dy: i32 },
    Scroll120 { h120: i32, v120: i32 },
    SetDisplayInfo { width: u32, height: u32 },
}

#[derive(Serialize, Deserialize)]
enum WireServerMsg {
    ScanoutMemfd {
        generation: u64,
        width: u32,
        height: u32,
        stride: u32,
    },
    ScanoutDmaBuf {
        generation: u64,
        width: u32,
        height: u32,
        crop: Option<[u32; 4]>,
        fourcc: u32,
        modifier: u64,
        y0_top: bool,
        planes: Vec<(u32, u32)>,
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

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Connects to a VMM's `display.sock` as a `SOCK_SEQPACKET` client.
pub fn connect_display_socket(path: &Path) -> io::Result<OwnedFd> {
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::CLOEXEC,
        None,
    )
    .map_err(io::Error::from)?;
    let addr = SocketAddrUnix::new(path)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    connect(&fd, &addr).map_err(io::Error::from)?;
    Ok(fd)
}

/// Sends a [`DisplayClientMsg`] over a `SOCK_SEQPACKET` `display.sock` fd.
pub fn send_client_msg(fd: impl AsFd, msg: DisplayClientMsg) -> io::Result<()> {
    let buf = postcard::to_allocvec(&msg).map_err(|e| invalid_data(e.to_string()))?;
    send_packet(fd.as_fd(), &buf, &[])
}

/// Receives a [`DisplayServerMsg`] (including any attached `SCM_RIGHTS` FDs).
/// Returns `Ok(None)` on clean EOF.
pub fn recv_server_msg(fd: impl AsFd) -> io::Result<Option<DisplayServerMsg>> {
    let mut buf = vec![0u8; MAX_PACKET_BYTES];
    let (n, mut fds) = recv_packet(fd.as_fd(), &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    let wire: WireServerMsg =
        postcard::from_bytes(&buf[..n]).map_err(|e| invalid_data(e.to_string()))?;
    let msg = match wire {
        WireServerMsg::ScanoutMemfd {
            generation,
            width,
            height,
            stride,
        } => {
            let fd = fds
                .drain(..)
                .next()
                .ok_or_else(|| invalid_data("ScanoutMemfd missing fd"))?;
            DisplayServerMsg::ScanoutMemfd {
                generation,
                fd,
                width,
                height,
                stride,
            }
        }
        WireServerMsg::ScanoutDmaBuf {
            generation,
            width,
            height,
            crop,
            fourcc,
            modifier,
            y0_top,
            planes: meta,
        } => {
            if meta.is_empty() || meta.len() > MAX_DMABUF_PLANES || fds.len() < meta.len() {
                return Err(invalid_data("ScanoutDmaBuf plane/fd count mismatch"));
            }
            let planes = fds
                .drain(..meta.len())
                .zip(meta)
                .map(|(fd, (offset, stride))| DmaBufPlane { fd, offset, stride })
                .collect();
            DisplayServerMsg::ScanoutDmaBuf(ScanoutDmaBuf {
                generation,
                width,
                height,
                crop,
                fourcc,
                modifier,
                y0_top,
                planes,
            })
        }
        WireServerMsg::Damage(r) => DisplayServerMsg::Damage(r),
        WireServerMsg::CursorDefine {
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        } => DisplayServerMsg::CursorDefine {
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        },
        WireServerMsg::CursorMove { x, y, visible } => {
            DisplayServerMsg::CursorMove { x, y, visible }
        }
        WireServerMsg::Disabled => DisplayServerMsg::Disabled,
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
        let pending = Arc::new(Mutex::new(DisplayState::default()));
        let (updates, wake) = (Arc::clone(&pending), Arc::clone(&wake_fd));
        let sink: GpuEventSink = Arc::new(move |ev| {
            let mut state = updates.lock();
            let notify = state.is_empty();
            state.update(ev);
            drop(state);
            if notify {
                let _ = wake.write(1);
            }
        });

        let stop_bg = stop_fd.try_clone()?;
        let wake_bg = Arc::clone(&wake_fd);
        let handle = thread::Builder::new()
            .name("crucible-display-srv".into())
            .spawn(move || {
                run_display_server_loop(
                    listen_fd,
                    wake_bg,
                    stop_bg,
                    initial_size,
                    pending,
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

fn send_gpu_event(cli_fd: BorrowedFd<'_>, ev: &GpuDisplayEvent) -> io::Result<()> {
    let mut fds: Vec<BorrowedFd<'_>> = Vec::new();
    let wire = match ev {
        GpuDisplayEvent::ScanoutMemfd {
            generation,
            fd,
            width,
            height,
            stride,
        } => {
            fds.push(fd.as_fd());
            WireServerMsg::ScanoutMemfd {
                generation: *generation,
                width: *width,
                height: *height,
                stride: *stride,
            }
        }
        GpuDisplayEvent::ScanoutDmaBuf(sc) => {
            let n_planes = sc.planes.len().min(MAX_DMABUF_PLANES);
            if n_planes == 0 {
                return Ok(());
            }
            let mut planes = Vec::with_capacity(n_planes);
            for p in &sc.planes[..n_planes] {
                fds.push(p.fd.as_fd());
                planes.push((p.offset, p.stride));
            }
            WireServerMsg::ScanoutDmaBuf {
                generation: sc.generation,
                width: sc.width,
                height: sc.height,
                crop: sc.crop,
                fourcc: sc.fourcc,
                modifier: sc.modifier,
                y0_top: sc.y0_top,
                planes,
            }
        }
        GpuDisplayEvent::Damage(r) => WireServerMsg::Damage(*r),
        GpuDisplayEvent::CursorDefine {
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        } => WireServerMsg::CursorDefine {
            width: *width,
            height: *height,
            hot_x: *hot_x,
            hot_y: *hot_y,
            rgba: rgba.clone(),
        },
        GpuDisplayEvent::CursorMove { x, y, visible } => WireServerMsg::CursorMove {
            x: *x,
            y: *y,
            visible: *visible,
        },
        GpuDisplayEvent::Disabled => WireServerMsg::Disabled,
    };
    let buf = postcard::to_allocvec(&wire).map_err(|e| invalid_data(e.to_string()))?;
    if buf.len() > MAX_PACKET_BYTES {
        return Ok(());
    }
    send_packet(cli_fd, &buf, &fds)
}

/// Scanouts are live shared buffers. Keep only the latest binding and cursor
/// state, plus the union of damage since that binding was published. The same
/// representation stages producer updates and caches the last state for a
/// reconnect. Only the display thread performs socket I/O.
#[derive(Default)]
struct DisplayState {
    scanout: Option<GpuDisplayEvent>,
    damage: Option<GpuDisplayEvent>,
    cursor: Option<GpuDisplayEvent>,
    position: Option<GpuDisplayEvent>,
}

impl DisplayState {
    fn is_empty(&self) -> bool {
        self.scanout.is_none()
            && self.damage.is_none()
            && self.cursor.is_none()
            && self.position.is_none()
    }

    fn update(&mut self, event: GpuDisplayEvent) {
        use GpuDisplayEvent::*;
        match event {
            ScanoutMemfd { .. } | ScanoutDmaBuf(_) | Disabled => {
                self.scanout = Some(event);
                self.damage = None;
            }
            Damage(rect) => {
                if let Some(Damage(old)) = &mut self.damage {
                    let right = old
                        .x
                        .saturating_add(old.width)
                        .max(rect.x.saturating_add(rect.width));
                    let bottom = old
                        .y
                        .saturating_add(old.height)
                        .max(rect.y.saturating_add(rect.height));
                    old.x = old.x.min(rect.x);
                    old.y = old.y.min(rect.y);
                    old.width = right - old.x;
                    old.height = bottom - old.y;
                } else if !matches!(self.scanout, Some(Disabled)) {
                    self.damage = Some(event);
                }
            }
            CursorDefine { .. } => self.cursor = Some(event),
            CursorMove { .. } => self.position = Some(event),
        }
    }

    fn merge(&mut self, updates: Self) {
        for ev in [
            updates.scanout,
            updates.damage,
            updates.cursor,
            updates.position,
        ]
        .into_iter()
        .flatten()
        {
            self.update(ev);
        }
    }

    /// Retain unsent state on EAGAIN. Never send damage before its buffer.
    fn flush(
        &mut self,
        cache: &mut Self,
        mut send: impl FnMut(&GpuDisplayEvent) -> io::Result<()>,
    ) -> io::Result<()> {
        for slot in [
            &mut self.scanout,
            &mut self.damage,
            &mut self.cursor,
            &mut self.position,
        ] {
            if let Some(event) = slot.as_ref() {
                send(event)?;
                if let Some(sent) = slot.take()
                    && !matches!(sent, GpuDisplayEvent::Damage(_))
                {
                    cache.update(sent);
                }
            }
        }
        Ok(())
    }
}

fn run_display_server_loop(
    listen_fd: OwnedFd,
    wake_fd: Arc<EventFd>,
    stop_fd: EventFd,
    initial_size: (u32, u32),
    pending: Arc<Mutex<DisplayState>>,
    input: VirtioInputMux,
    gpu: VirtioGpuHandle,
) {
    let Ok(epoll) = Epoll::new() else { return };
    for (fd, tok) in [
        (listen_fd.as_raw_fd(), EPOLL_LISTEN),
        (wake_fd.as_raw_fd(), EPOLL_EVENT_WAKE),
        (stop_fd.as_raw_fd(), EPOLL_STOP),
    ] {
        let _ = epoll_ctl(&epoll, ControlOperation::Add, fd, tok);
    }

    let mut client: Option<OwnedFd> = None;
    let mut cache = DisplayState::default();
    let mut outgoing = DisplayState::default();
    let mut blocked = false;
    let mut scanout_size = initial_size;
    let mut events = [EpollEvent::new(EventSet::empty(), 0); 16];
    let mut recv_buf = [0u8; 256];

    loop {
        let n = match epoll.wait(-1, &mut events) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for ev in &events[..n] {
            match ev.data() {
                EPOLL_STOP => return,
                EPOLL_LISTEN => {
                    if let Ok(new_cli) =
                        accept_with(&listen_fd, SocketFlags::NONBLOCK | SocketFlags::CLOEXEC)
                    {
                        if let Some(old) = client.take() {
                            let _ = epoll_ctl(&epoll, ControlOperation::Delete, old.as_raw_fd(), 0);
                            input.release_source(InputSource::Human);
                        }
                        if epoll_ctl(
                            &epoll,
                            ControlOperation::Add,
                            new_cli.as_raw_fd(),
                            EPOLL_CLIENT,
                        )
                        .is_ok()
                        {
                            // Re-send the last successful bindings, superseded by any
                            // newer state that the previous client did not receive.
                            cache.merge(std::mem::take(&mut outgoing));
                            outgoing = std::mem::take(&mut cache);
                            blocked = false;
                            client = Some(new_cli);
                        }
                    }
                }
                EPOLL_CLIENT => {
                    let mut disconnect = false;
                    if let Some(cli) = &client {
                        loop {
                            match recv_packet(cli.as_fd(), &mut recv_buf) {
                                Ok((0, _)) => {
                                    disconnect = true;
                                    break;
                                }
                                Ok((len, _)) => {
                                    if let Ok(msg) =
                                        postcard::from_bytes::<DisplayClientMsg>(&recv_buf[..len])
                                    {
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
                        let _ = epoll_ctl(&epoll, ControlOperation::Delete, old.as_raw_fd(), 0);
                        input.release_source(InputSource::Human);
                    }
                }
                EPOLL_EVENT_WAKE => {
                    let _ = wake_fd.read();
                    let updates = std::mem::take(&mut *pending.lock());
                    match updates.scanout.as_ref() {
                        Some(GpuDisplayEvent::ScanoutMemfd { width, height, .. }) => {
                            scanout_size = (*width, *height)
                        }
                        Some(GpuDisplayEvent::ScanoutDmaBuf(sc)) => {
                            scanout_size =
                                sc.crop.map_or((sc.width, sc.height), |[_, _, w, h]| (w, h))
                        }
                        _ => {}
                    }
                    outgoing.merge(updates);
                }
                _ => {}
            }
            let Some(cli) = client.as_ref() else { continue };
            if outgoing.is_empty() || (blocked && !ev.event_set().contains(EventSet::OUT)) {
                continue;
            }
            let result = outgoing.flush(&mut cache, |event| send_gpu_event(cli.as_fd(), event));
            let waiting = match result {
                Ok(()) => false,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
                Err(_) => {
                    client = None;
                    input.release_source(InputSource::Human);
                    continue;
                }
            };
            if waiting != blocked {
                let mut interest = EventSet::IN;
                if waiting {
                    interest |= EventSet::OUT;
                }
                if epoll
                    .ctl(
                        ControlOperation::Modify,
                        cli.as_raw_fd(),
                        EpollEvent::new(interest, EPOLL_CLIENT),
                    )
                    .is_err()
                {
                    client = None;
                    input.release_source(InputSource::Human);
                }
                blocked = waiting;
            }
        }
    }
}

fn handle_client_msg(
    msg: DisplayClientMsg,
    (w, h): (u32, u32),
    input: &VirtioInputMux,
    gpu: &VirtioGpuHandle,
) {
    match msg {
        DisplayClientMsg::Key { evdev, pressed } => {
            let _ = input.key(InputSource::Human, evdev, pressed);
        }
        DisplayClientMsg::MouseButton { evdev, pressed } => {
            input.mouse_button(InputSource::Human, evdev, pressed);
        }
        DisplayClientMsg::MouseAbs { x, y } => {
            let _ = input.mouse_abs_pixel_for(InputSource::Human, x, y, w, h);
        }
        DisplayClientMsg::MouseRel { dx, dy } => {
            let _ = input.mouse_rel_for(InputSource::Human, dx, dy);
        }
        DisplayClientMsg::Scroll120 { h120, v120 } => {
            let _ = input.scroll_120_for(InputSource::Human, h120, v120);
        }
        DisplayClientMsg::SetDisplayInfo { width, height } => gpu.request_resize(width, height),
    }
}

fn bind_seqpacket_listener(path: &Path) -> io::Result<OwnedFd> {
    let fd = socket_with(
        AddressFamily::UNIX,
        SocketType::SEQPACKET,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
    .map_err(io::Error::from)?;
    let addr = SocketAddrUnix::new(path)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    bind(&fd, &addr).map_err(io::Error::from)?;
    listen(&fd, 4).map_err(io::Error::from)?;
    Ok(fd)
}

fn send_packet(
    fd: BorrowedFd<'_>,
    payload: &[u8],
    attach_fds: &[BorrowedFd<'_>],
) -> io::Result<()> {
    let iov = [IoSlice::new(payload)];
    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DMABUF_PLANES))];
    let mut anc = SendAncillaryBuffer::new(&mut cmsg_space);
    if !attach_fds.is_empty() && !anc.push(SendAncillaryMessage::ScmRights(attach_fds)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "failed to encode SCM_RIGHTS control message",
        ));
    }
    sendmsg(fd, &iov, &mut anc, SendFlags::NOSIGNAL)
        .map(|_| ())
        .map_err(io::Error::from)
}

fn recv_packet(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let mut cmsg_space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(MAX_DMABUF_PLANES))];
    let mut anc = RecvAncillaryBuffer::new(&mut cmsg_space);
    let msg = recvmsg(fd, &mut iov, &mut anc, RecvFlags::CMSG_CLOEXEC).map_err(io::Error::from)?;
    if msg.flags.contains(ReturnFlags::CTRUNC) {
        return Err(invalid_data("SCM_RIGHTS control message truncated"));
    }
    let fds: Vec<OwnedFd> = anc
        .drain()
        .filter_map(|item| match item {
            RecvAncillaryMessage::ScmRights(fds) => Some(fds),
            _ => None,
        })
        .flatten()
        .collect();
    if fds.len() > MAX_DMABUF_PLANES {
        return Err(invalid_data(format!(
            "too many SCM_RIGHTS fds: {}",
            fds.len()
        )));
    }
    Ok((msg.bytes, fds))
}

fn epoll_ctl(epoll: &Epoll, op: ControlOperation, fd: i32, token: u64) -> io::Result<()> {
    let events = if matches!(op, ControlOperation::Delete) {
        EventSet::empty()
    } else {
        EventSet::IN
    };
    epoll.ctl(op, fd, EpollEvent::new(events, token))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cua::FrameSurface;
    use crate::virtio::gpu::VirtioGpu;
    use crate::virtio::input::{VirtioInput, VirtioInputKind};
    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};

    #[test]
    fn blocked_client_gets_latest_scanout_damage_and_cursor() {
        use GpuDisplayEvent::*;
        let mut pending = DisplayState::default();
        let mut cache = DisplayState::default();
        let damage = |x| {
            Damage(DamageRect {
                x,
                y: 0,
                width: 2,
                height: 2,
            })
        };
        pending.update(damage(999));
        pending.update(ScanoutMemfd {
            generation: 2,
            fd: test_memfd(c"screen"),
            width: 640,
            height: 480,
            stride: 2560,
        });
        pending.update(damage(1));
        assert!(
            pending
                .flush(&mut cache, |_| Err(io::ErrorKind::WouldBlock.into()))
                .is_err()
        );
        for x in 2..500 {
            pending.update(damage(x));
            pending.update(CursorMove {
                x: x as i32,
                y: 0,
                visible: true,
            });
        }
        let mut sent = 0;
        pending
            .flush(&mut cache, |ev| {
                match sent {
                    0 => assert!(matches!(ev, ScanoutMemfd { generation: 2, .. })),
                    1 => assert!(matches!(
                        ev,
                        Damage(DamageRect {
                            x: 1,
                            width: 500,
                            ..
                        })
                    )),
                    2 => assert!(matches!(ev, CursorMove { x: 499, .. })),
                    _ => panic!("unexpected extra packet"),
                }
                sent += 1;
                Ok(())
            })
            .unwrap();
        assert_eq!(sent, 3);
        assert!(pending.is_empty());
        assert!(cache.scanout.is_some() && cache.position.is_some() && cache.damage.is_none());
    }

    fn start_test_server(
        size: (u32, u32),
    ) -> (tempfile::TempDir, DisplayServer, GpuEventSink, OwnedFd) {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("display.sock");
        let (_k, kh) = VirtioInput::new(VirtioInputKind::Keyboard).unwrap();
        let (_t, th) = VirtioInput::new(VirtioInputKind::Tablet).unwrap();
        let (_m, mh) = VirtioInput::new(VirtioInputKind::Mouse).unwrap();
        let mux = VirtioInputMux::new(kh, th, mh);
        let surface = Arc::new(FrameSurface::new(size.0, size.1));
        let (_gpu, gpu_h) = VirtioGpu::new_with_handle(size.0, size.1, surface, None);
        let (srv, sink) = DisplayServer::start(sock.clone(), size, mux, gpu_h).unwrap();
        let cli = connect_display_socket(&sock).unwrap();
        (tmp, srv, sink, cli)
    }

    fn test_memfd(name: &std::ffi::CStr) -> OwnedFd {
        memfd_create(name, MemfdFlags::CLOEXEC).expect("memfd_create")
    }

    #[test]
    fn reconnect_replays_current_buffer_before_cursor_and_honors_disable() {
        let (_tmp, server, sink, client) = start_test_server((640, 480));
        sink(GpuDisplayEvent::ScanoutMemfd {
            generation: 7,
            fd: test_memfd(c"frame"),
            width: 2,
            height: 2,
            stride: 8,
        });
        sink(GpuDisplayEvent::CursorMove {
            x: 1,
            y: 1,
            visible: true,
        });
        for _ in 0..2 {
            recv_server_msg(&client).unwrap().unwrap();
        }
        let next = connect_display_socket(&server.socket_path).unwrap();
        assert!(matches!(
            recv_server_msg(&next).unwrap().unwrap(),
            GpuDisplayEvent::ScanoutMemfd { generation: 7, .. }
        ));
        assert!(matches!(
            recv_server_msg(&next).unwrap().unwrap(),
            GpuDisplayEvent::CursorMove { x: 1, y: 1, .. }
        ));
        sink(GpuDisplayEvent::Disabled);
        assert!(matches!(
            recv_server_msg(&next).unwrap().unwrap(),
            GpuDisplayEvent::Disabled
        ));
        let last = connect_display_socket(&server.socket_path).unwrap();
        assert!(matches!(
            recv_server_msg(&last).unwrap().unwrap(),
            GpuDisplayEvent::Disabled
        ));
    }

    #[test]
    fn display_server_passes_scanout_memfd_and_receives_input() {
        let (_tmp, _srv, sink, cli) = start_test_server((640, 480));
        let mfd = test_memfd(c"test-fb");
        ftruncate(&mfd, 16).unwrap();
        sink(GpuDisplayEvent::ScanoutMemfd {
            generation: 7,
            fd: mfd,
            width: 2,
            height: 2,
            stride: 8,
        });
        match recv_server_msg(&cli).unwrap().unwrap() {
            DisplayServerMsg::ScanoutMemfd {
                generation,
                width,
                height,
                stride,
                ..
            } => assert_eq!((generation, width, height, stride), (7, 2, 2, 8)),
            other => panic!("unexpected msg: {other:?}"),
        }
        send_client_msg(
            &cli,
            DisplayClientMsg::Key {
                evdev: 28,
                pressed: true,
            },
        )
        .unwrap();
        send_client_msg(
            &cli,
            DisplayClientMsg::SetDisplayInfo {
                width: 1280,
                height: 720,
            },
        )
        .unwrap();
    }

    #[test]
    fn display_server_passes_multiplane_dmabuf_with_crop_and_damage() {
        let (_tmp, _srv, sink, cli) = start_test_server((1280, 720));
        let (fourcc, modifier) = (u32::from_le_bytes(*b"XR24"), 0x0100_0000_0000_0001u64);
        sink(GpuDisplayEvent::ScanoutDmaBuf(ScanoutDmaBuf {
            generation: 42,
            width: 1920,
            height: 1120,
            crop: Some([8, 16, 1900, 1080]),
            fourcc,
            modifier,
            y0_top: true,
            planes: vec![
                DmaBufPlane {
                    fd: test_memfd(c"p0"),
                    offset: 64,
                    stride: 7680,
                },
                DmaBufPlane {
                    fd: test_memfd(c"p1"),
                    offset: 16384,
                    stride: 1920,
                },
            ],
        }));
        let dmg = DamageRect {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        };
        sink(GpuDisplayEvent::Damage(dmg));

        match recv_server_msg(&cli).unwrap().unwrap() {
            DisplayServerMsg::ScanoutDmaBuf(sc) => {
                assert_eq!(
                    (sc.generation, sc.width, sc.height, sc.crop),
                    (42, 1920, 1120, Some([8, 16, 1900, 1080]))
                );
                assert_eq!(
                    (sc.fourcc, sc.modifier, sc.y0_top, sc.planes.len()),
                    (fourcc, modifier, true, 2)
                );
                assert_eq!((sc.planes[0].offset, sc.planes[0].stride), (64, 7680));
                assert_eq!((sc.planes[1].offset, sc.planes[1].stride), (16384, 1920));
            }
            other => panic!("expected ScanoutDmaBuf, got {other:?}"),
        }
        assert!(
            matches!(recv_server_msg(&cli).unwrap().unwrap(), DisplayServerMsg::Damage(r) if r == dmg)
        );
    }
}
