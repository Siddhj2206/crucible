//! Crucible Native Display Protocol over `display.sock` (`AF_UNIX` `SOCK_SEQPACKET`
//! + `SCM_RIGHTS` FD passing).
//!
//! Zero `unsafe` code: uses `rustix::net` for `SOCK_SEQPACKET` + `SCM_RIGHTS` and
//! `vmm_sys_util::epoll::Epoll` for the 0%-idle-CPU server loop.

use std::collections::VecDeque;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketAddrUnix, SocketFlags, SocketType,
    accept_with, bind, connect, listen, recvmsg, sendmsg, socket_with,
};
use vmm_sys_util::epoll::{ControlOperation, Epoll, EpollEvent, EventSet};
use vmm_sys_util::eventfd::EventFd;

use crate::cua::DamageRect;
use crate::error::{Result, VmmError};
use crate::virtio::gpu::{GpuDisplayEvent, GpuEventSink, ScanoutDmaBuf, VirtioGpuHandle};
use crate::virtio::input::{InputSource, VirtioInputMux};
use crate::virtio::virgl::DmaBufPlane;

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
const MAX_DMABUF_PLANES: usize = 4;

const EPOLL_LISTEN: u64 = 1;
const EPOLL_CLIENT: u64 = 2;
const EPOLL_EVENT_WAKE: u64 = 3;
const EPOLL_STOP: u64 = 4;

/// Messages sent from the VMM (`DisplayServer`) to the Triton GUI client.
#[derive(Debug)]
pub enum DisplayServerMsg {
    ScanoutMemfd {
        generation: u64,
        fd: OwnedFd,
        width: u32,
        height: u32,
        stride: u32,
    },
    ScanoutDmaBuf(ScanoutDmaBuf),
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
    let mut w = PacketWriter::with_capacity(16);
    match msg {
        DisplayClientMsg::Key { evdev, pressed } => w.u8(TAG_KEY).u32(evdev).bool(pressed),
        DisplayClientMsg::MouseButton { evdev, pressed } => {
            w.u8(TAG_MOUSE_BUTTON).u32(evdev).bool(pressed)
        }
        DisplayClientMsg::MouseAbs { x, y } => w.u8(TAG_MOUSE_ABS).u32(x).u32(y),
        DisplayClientMsg::MouseRel { dx, dy } => w.u8(TAG_MOUSE_REL).i32(dx).i32(dy),
        DisplayClientMsg::Scroll120 { h120, v120 } => w.u8(TAG_SCROLL_120).i32(h120).i32(v120),
        DisplayClientMsg::SetDisplayInfo { width, height } => {
            w.u8(TAG_SET_DISPLAY_INFO).u32(width).u32(height)
        }
    };
    send_packet(fd.as_fd(), &w.buf, &[])
}

/// Receives a [`DisplayServerMsg`] (including any attached `SCM_RIGHTS` FDs).
/// Returns `Ok(None)` on clean EOF.
pub fn recv_server_msg(fd: impl AsFd) -> io::Result<Option<DisplayServerMsg>> {
    let mut buf = vec![0u8; MAX_PACKET_BYTES];
    let (n, mut fds) = recv_packet(fd.as_fd(), &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    let mut r = PacketReader::new(&buf[..n]);
    let tag = r.u8()?;
    let msg = match tag {
        TAG_SCANOUT_MEMFD => {
            let (width, height, stride, generation) = (r.u32()?, r.u32()?, r.u32()?, r.u64()?);
            let fd = fds.drain(..).next().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "ScanoutMemfd missing fd")
            })?;
            DisplayServerMsg::ScanoutMemfd {
                generation,
                fd,
                width,
                height,
                stride,
            }
        }
        TAG_SCANOUT_DMABUF => {
            let (generation, width, height, fourcc, modifier) =
                (r.u64()?, r.u32()?, r.u32()?, r.u32()?, r.u64()?);
            let y0_top = r.bool()?;
            let crop = if r.bool()? {
                Some([r.u32()?, r.u32()?, r.u32()?, r.u32()?])
            } else {
                None
            };
            let n_planes = usize::from(r.u8()?);
            if n_planes == 0 || n_planes > MAX_DMABUF_PLANES || fds.len() < n_planes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ScanoutDmaBuf plane/fd count mismatch",
                ));
            }
            let mut planes = Vec::with_capacity(n_planes);
            for fd in fds.drain(..n_planes) {
                planes.push(DmaBufPlane {
                    fd,
                    offset: r.u32()?,
                    stride: r.u32()?,
                });
            }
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
        TAG_DAMAGE => DisplayServerMsg::Damage(DamageRect {
            x: r.u32()?,
            y: r.u32()?,
            width: r.u32()?,
            height: r.u32()?,
        }),
        TAG_CURSOR_DEFINE => DisplayServerMsg::CursorDefine {
            width: r.u32()?,
            height: r.u32()?,
            hot_x: r.i32()?,
            hot_y: r.i32()?,
            rgba: r.rest().to_vec(),
        },
        TAG_CURSOR_MOVE => DisplayServerMsg::CursorMove {
            x: r.i32()?,
            y: r.i32()?,
            visible: r.bool()?,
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

        let (sink_q, sink_w) = (Arc::clone(&queue), Arc::clone(&wake_fd));
        let sink: GpuEventSink = Arc::new(move |ev: GpuDisplayEvent| {
            {
                let mut q = sink_q.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= 256 {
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
            let _ = sink_w.write(1);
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

fn send_gpu_event(cli_fd: BorrowedFd<'_>, ev: &GpuDisplayEvent) -> io::Result<()> {
    match ev {
        GpuDisplayEvent::ScanoutMemfd {
            generation,
            fd,
            width,
            height,
            stride,
        } => {
            let mut w = PacketWriter::with_capacity(21);
            w.u8(TAG_SCANOUT_MEMFD)
                .u32(*width)
                .u32(*height)
                .u32(*stride)
                .u64(*generation);
            send_packet(cli_fd, &w.buf, &[fd.as_fd()])
        }
        GpuDisplayEvent::ScanoutDmaBuf(sc) => {
            let n_planes = sc.planes.len().min(MAX_DMABUF_PLANES);
            if n_planes == 0 {
                return Ok(());
            }
            let mut w = PacketWriter::with_capacity(64 + n_planes * 8);
            w.u8(TAG_SCANOUT_DMABUF)
                .u64(sc.generation)
                .u32(sc.width)
                .u32(sc.height)
                .u32(sc.fourcc)
                .u64(sc.modifier)
                .bool(sc.y0_top)
                .bool(sc.crop.is_some());
            if let Some([x, y, cw, ch]) = sc.crop {
                w.u32(x).u32(y).u32(cw).u32(ch);
            }
            w.u8(n_planes as u8);
            let mut fds = Vec::with_capacity(n_planes);
            for p in &sc.planes[..n_planes] {
                fds.push(p.fd.as_fd());
                w.u32(p.offset).u32(p.stride);
            }
            send_packet(cli_fd, &w.buf, &fds)
        }
        GpuDisplayEvent::Damage(r) => {
            let mut w = PacketWriter::with_capacity(17);
            w.u8(TAG_DAMAGE)
                .u32(r.x)
                .u32(r.y)
                .u32(r.width)
                .u32(r.height);
            send_packet(cli_fd, &w.buf, &[])
        }
        GpuDisplayEvent::CursorDefine {
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        } => {
            if 17 + rgba.len() > MAX_PACKET_BYTES {
                return Ok(());
            }
            let mut w = PacketWriter::with_capacity(17 + rgba.len());
            w.u8(TAG_CURSOR_DEFINE)
                .u32(*width)
                .u32(*height)
                .i32(*hot_x)
                .i32(*hot_y)
                .bytes(rgba);
            send_packet(cli_fd, &w.buf, &[])
        }
        GpuDisplayEvent::CursorMove { x, y, visible } => {
            let mut w = PacketWriter::with_capacity(10);
            w.u8(TAG_CURSOR_MOVE).i32(*x).i32(*y).bool(*visible);
            send_packet(cli_fd, &w.buf, &[])
        }
        GpuDisplayEvent::Disabled => send_packet(cli_fd, &[TAG_DISABLED], &[]),
    }
}

fn run_display_server_loop(
    listen_fd: OwnedFd,
    wake_fd: Arc<EventFd>,
    stop_fd: EventFd,
    initial_size: (u32, u32),
    queue: Arc<Mutex<VecDeque<GpuDisplayEvent>>>,
    input: VirtioInputMux,
    gpu: VirtioGpuHandle,
) {
    let Ok(epoll) = Epoll::new() else {
        return;
    };
    let _ = epoll_add(&epoll, listen_fd.as_raw_fd(), EPOLL_LISTEN);
    let _ = epoll_add(&epoll, wake_fd.as_raw_fd(), EPOLL_EVENT_WAKE);
    let _ = epoll_add(&epoll, stop_fd.as_raw_fd(), EPOLL_STOP);

    let mut client: Option<OwnedFd> = None;
    let mut cached_scanout: Option<GpuDisplayEvent> = None;
    let mut cached_cursor: Option<GpuDisplayEvent> = None;
    let mut cached_cursor_pos: Option<GpuDisplayEvent> = None;
    let mut needs_scanout_resync = false;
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
                            let _ = epoll_del(&epoll, old.as_raw_fd());
                            input.release_source(InputSource::Human);
                        }
                        if epoll_add(&epoll, new_cli.as_raw_fd(), EPOLL_CLIENT).is_ok() {
                            needs_scanout_resync = cached_scanout
                                .as_ref()
                                .is_some_and(|sc| send_gpu_event(new_cli.as_fd(), sc).is_err());
                            if let Some(cur) = &cached_cursor {
                                let _ = send_gpu_event(new_cli.as_fd(), cur);
                            }
                            if let Some(pos) = &cached_cursor_pos {
                                let _ = send_gpu_event(new_cli.as_fd(), pos);
                            }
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
                        let _ = epoll_del(&epoll, old.as_raw_fd());
                        input.release_source(InputSource::Human);
                    }
                }
                EPOLL_EVENT_WAKE => {
                    let _ = wake_fd.read();
                    let drained: Vec<GpuDisplayEvent> = queue
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain(..)
                        .collect();
                    for gpu_ev in drained {
                        match &gpu_ev {
                            GpuDisplayEvent::ScanoutMemfd { width, height, .. } => {
                                scanout_size = (*width, *height);
                                needs_scanout_resync = client
                                    .as_ref()
                                    .is_some_and(|c| send_gpu_event(c.as_fd(), &gpu_ev).is_err());
                                cached_scanout = Some(gpu_ev);
                            }
                            GpuDisplayEvent::ScanoutDmaBuf(sc) => {
                                scanout_size = sc
                                    .crop
                                    .map_or((sc.width, sc.height), |[_, _, cw, ch]| (cw, ch));
                                needs_scanout_resync = client
                                    .as_ref()
                                    .is_some_and(|c| send_gpu_event(c.as_fd(), &gpu_ev).is_err());
                                cached_scanout = Some(gpu_ev);
                            }
                            GpuDisplayEvent::Damage(_) => {
                                if let Some(cli) = &client {
                                    if needs_scanout_resync
                                        && let Some(sc) = &cached_scanout
                                        && send_gpu_event(cli.as_fd(), sc).is_ok()
                                    {
                                        needs_scanout_resync = false;
                                    }
                                    if !needs_scanout_resync {
                                        let _ = send_gpu_event(cli.as_fd(), &gpu_ev);
                                    }
                                }
                            }
                            GpuDisplayEvent::CursorDefine { .. } => {
                                if let Some(cli) = &client {
                                    let _ = send_gpu_event(cli.as_fd(), &gpu_ev);
                                }
                                cached_cursor = Some(gpu_ev);
                            }
                            GpuDisplayEvent::CursorMove { .. } => {
                                if let Some(cli) = &client {
                                    let _ = send_gpu_event(cli.as_fd(), &gpu_ev);
                                }
                                cached_cursor_pos = Some(gpu_ev);
                            }
                            GpuDisplayEvent::Disabled => {
                                cached_scanout = None;
                                if let Some(cli) = &client {
                                    let _ = send_gpu_event(cli.as_fd(), &gpu_ev);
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
            let _ = input.key(InputSource::Human, evdev, pressed);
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
        DisplayClientMsg::SetDisplayInfo { width, height } => gpu.request_resize(width, height),
    }
}

fn decode_client_msg(data: &[u8]) -> Option<DisplayClientMsg> {
    let mut r = PacketReader::new(data);
    match r.u8().ok()? {
        TAG_KEY => Some(DisplayClientMsg::Key {
            evdev: r.u32().ok()?,
            pressed: r.bool().ok()?,
        }),
        TAG_MOUSE_BUTTON => Some(DisplayClientMsg::MouseButton {
            evdev: r.u32().ok()?,
            pressed: r.bool().ok()?,
        }),
        TAG_MOUSE_ABS => Some(DisplayClientMsg::MouseAbs {
            x: r.u32().ok()?,
            y: r.u32().ok()?,
        }),
        TAG_MOUSE_REL => Some(DisplayClientMsg::MouseRel {
            dx: r.i32().ok()?,
            dy: r.i32().ok()?,
        }),
        TAG_SCROLL_120 => Some(DisplayClientMsg::Scroll120 {
            h120: r.i32().ok()?,
            v120: r.i32().ok()?,
        }),
        TAG_SET_DISPLAY_INFO => Some(DisplayClientMsg::SetDisplayInfo {
            width: r.u32().ok()?,
            height: r.u32().ok()?,
        }),
        _ => None,
    }
}

struct PacketWriter {
    buf: Vec<u8>,
}

impl PacketWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap),
        }
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }
    fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(u8::from(v))
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn i32(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }
}

struct PacketReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> PacketReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn take<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        if self.pos + N > self.buf.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated display packet",
            ));
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take::<1>()?[0])
    }
    fn bool(&mut self) -> io::Result<bool> {
        Ok(self.u8()? != 0)
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take::<4>()?))
    }
    fn i32(&mut self) -> io::Result<i32> {
        Ok(i32::from_le_bytes(self.take::<4>()?))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take::<8>()?))
    }
    fn rest(&self) -> &'a [u8] {
        &self.buf[self.pos..]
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
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SCM_RIGHTS control message truncated",
        ));
    }
    let mut received_fds = Vec::new();
    for item in anc.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = item {
            received_fds.extend(fds);
        }
    }
    if received_fds.len() > MAX_DMABUF_PLANES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("too many SCM_RIGHTS fds: {}", received_fds.len()),
        ));
    }
    Ok((msg.bytes, received_fds))
}

fn epoll_add(epoll: &Epoll, fd: i32, token: u64) -> io::Result<()> {
    epoll.ctl(
        ControlOperation::Add,
        fd,
        EpollEvent::new(EventSet::IN, token),
    )
}

fn epoll_del(epoll: &Epoll, fd: i32) -> io::Result<()> {
    epoll.ctl(
        ControlOperation::Delete,
        fd,
        EpollEvent::new(EventSet::empty(), 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cua::FrameSurface;
    use crate::virtio::gpu::VirtioGpu;
    use crate::virtio::input::{VirtioInput, VirtioInputKind};
    use rustix::fs::{MemfdFlags, ftruncate, memfd_create};

    fn test_memfd(name: &std::ffi::CStr) -> OwnedFd {
        memfd_create(name, MemfdFlags::CLOEXEC).expect("memfd_create")
    }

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
        let fourcc = u32::from_le_bytes(*b"XR24");
        let modifier = 0x0100_0000_0000_0001u64;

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
                    fd: test_memfd(c"plane0"),
                    offset: 64,
                    stride: 7680,
                },
                DmaBufPlane {
                    fd: test_memfd(c"plane1"),
                    offset: 16384,
                    stride: 1920,
                },
            ],
        }));
        sink(GpuDisplayEvent::Damage(DamageRect {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        }));

        match recv_server_msg(&cli).unwrap().unwrap() {
            DisplayServerMsg::ScanoutDmaBuf(sc) => {
                assert_eq!(sc.generation, 42);
                assert_eq!((sc.width, sc.height), (1920, 1120));
                assert_eq!(sc.crop, Some([8, 16, 1900, 1080]));
                assert_eq!(
                    (sc.fourcc, sc.modifier, sc.y0_top),
                    (fourcc, modifier, true)
                );
                assert_eq!(sc.planes.len(), 2);
                assert_eq!((sc.planes[0].offset, sc.planes[0].stride), (64, 7680));
                assert_eq!((sc.planes[1].offset, sc.planes[1].stride), (16384, 1920));
            }
            other => panic!("expected ScanoutDmaBuf, got {other:?}"),
        }

        match recv_server_msg(&cli).unwrap().unwrap() {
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
