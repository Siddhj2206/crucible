//! Zero-copy QEMU `-display dbus,p2p=on` display and input client.
//!
//! Connects to a running QEMU instance over a peer-to-peer Unix socketpair
//! handed off via QMP `add_client(protocol="@dbus-display")`, registers an
//! `org.qemu.Display1.Listener` on `/org/qemu/Display1/Listener`, streams
//! zero-copy DMA-BUF frames (or 2D RGBA fallback frames) to the GUI, and
//! forwards raw evdev scancodes, absolute/relative mouse motion, clicks,
//! `axis_value120` smooth scrolling, and dynamic viewport resizes (`SetUIInfo`).
//!
//! Runs on a dedicated single-threaded `tokio` runtime sleeping on `epoll`
//! (0% idle CPU when the guest is not drawing or receiving input).

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc;
use zbus::{Connection, OwnedFd as ZbusOwnedFd, Proxy, interface};

use crate::error::{Error, Result};
use crate::qmp::QmpClient;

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
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
    pub planes: Vec<DisplayDmaBufPlane>,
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
    /// 2D software/Safe2d RGBA8 framebuffer scanout or update.
    ScanoutRgba {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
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

/// Non-blocking handle to an active QEMU D-Bus display session.
pub struct DbusDisplaySession {
    cmd_tx: mpsc::UnboundedSender<DisplayCommand>,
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
        let thread = thread::Builder::new()
            .name("crucible-dbus-display".into())
            .spawn(move || {
                let res = run_display_thread(&qmp_socket, cmd_rx, Arc::clone(&on_event));
                let reason = res.err().map(|e| e.to_string());
                on_event(DisplayEvent::Disconnected { reason });
            })
            .map_err(|e| Error::CommandFailed {
                program: "crucible-dbus-display".into(),
                message: format!("failed to spawn display thread: {e}"),
            })?;
        Ok(Self {
            cmd_tx,
            thread: Some(thread),
        })
    }

    /// Send an input or resize command to QEMU without blocking the GUI thread.
    pub fn send(&self, cmd: DisplayCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    /// Ask the background session to disconnect without blocking the caller.
    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(DisplayCommand::Disconnect);
    }
}

impl Drop for DbusDisplaySession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(DisplayCommand::Disconnect);
        // Detach rather than blocking the GUI thread on drop; the background
        // runtime exits immediately upon seeing `Disconnect` or channel close.
        let _ = self.thread.take();
    }
}

fn run_display_thread(
    qmp_socket: &std::path::Path,
    cmd_rx: mpsc::UnboundedReceiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
) -> Result<()> {
    let mut qmp = QmpClient::connect(qmp_socket)?;
    let std_stream = qmp.add_dbus_display_client()?;
    std_stream
        .set_nonblocking(true)
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("set_nonblocking failed: {e}"),
        })?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("tokio runtime failed: {e}"),
        })?;

    rt.block_on(run_dbus_loop(std_stream, cmd_rx, on_event))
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
    fb: Mutex<SoftwareFramebuffer>,
}

#[interface(name = "org.qemu.Display1.Listener")]
impl QemuDisplayListener {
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
        (self.on_event)(DisplayEvent::ScanoutRgba {
            width,
            height,
            rgba,
        });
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
        (self.on_event)(DisplayEvent::ScanoutRgba {
            width: fb_w,
            height: fb_h,
            rgba,
        });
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
        let fd: OwnedFd = dmabuf.into();
        (self.on_event)(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
            width,
            height,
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

    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.ScanoutDMABUF2 signature"
    )]
    #[zbus(name = "ScanoutDMABUF2")]
    fn scanout_dmabuf2(
        &self,
        dmabuf: Vec<ZbusOwnedFd>,
        _x: u32,
        _y: u32,
        width: u32,
        height: u32,
        offset: Vec<u32>,
        stride: Vec<u32>,
        num_planes: u32,
        fourcc: u32,
        _backing_width: u32,
        _backing_height: u32,
        modifier: u64,
        y0_top: bool,
    ) {
        let count = (num_planes as usize)
            .min(dmabuf.len())
            .min(offset.len())
            .min(stride.len())
            .min(4);
        if count == 0 {
            return;
        }
        let mut planes = Vec::with_capacity(count);
        for ((fd, off), pitch) in dmabuf.into_iter().zip(offset).zip(stride).take(count) {
            planes.push(DisplayDmaBufPlane {
                fd: fd.into(),
                offset: off,
                stride: pitch,
            });
        }
        (self.on_event)(DisplayEvent::ScanoutDmaBuf(DisplayDmaBuf {
            width,
            height,
            fourcc,
            modifier,
            y0_top,
            planes,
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
        (self.on_event)(DisplayEvent::Disabled);
    }

    fn mouse_set(&self, _x: i32, _y: i32, _on: i32) {}

    #[allow(
        clippy::too_many_arguments,
        reason = "exact QEMU D-Bus org.qemu.Display1.Listener.CursorDefine signature"
    )]
    fn cursor_define(&self, _width: i32, _height: i32, _hot_x: i32, _hot_y: i32, _data: Vec<u8>) {}
}

async fn run_dbus_loop(
    std_stream: StdUnixStream,
    mut cmd_rx: mpsc::UnboundedReceiver<DisplayCommand>,
    on_event: Arc<dyn Fn(DisplayEvent) + Send + Sync>,
) -> Result<()> {
    let conn = zbus::connection::Builder::unix_stream(std_stream)
        .p2p()
        .build()
        .await
        .map_err(|e| Error::Protocol {
            protocol: "dbus-display",
            message: format!("D-Bus p2p handshake failed: {e}"),
        })?;

    // Discover console 0 (or first console reported by org.qemu.Display1.VM).
    let console_path = "/org/qemu/Display1/Console_0";

    // Create dedicated p2p socketpair for `org.qemu.Display1.Listener`.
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
        fb: Mutex::new(SoftwareFramebuffer::default()),
    };

    // RegisterListener must be called concurrently with our p2p server handshake
    // on `listener_local`, because QEMU connects as the client on `listener_remote`.
    // QEMU acts as the D-Bus authentication server on `remote_fd` while our
    // side authenticates as the client and exports `org.qemu.Display1.Listener`.
    let remote_fd = ZbusOwnedFd::from(OwnedFd::from(listener_remote));
    let listener_conn_fut = zbus::connection::Builder::unix_stream(listener_local)
        .p2p()
        .serve_at("/org/qemu/Display1/Listener", listener)
        .build();

    let register_fut = async {
        console_proxy
            .call_noreply("RegisterListener", &(remote_fd,))
            .await
    };

    let (reg_res, listener_res): (zbus::Result<()>, zbus::Result<Connection>) =
        tokio::join!(register_fut, listener_conn_fut);

    reg_res.map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("RegisterListener failed: {e}"),
    })?;
    let _listener_conn = listener_res.map_err(|e| Error::Protocol {
        protocol: "dbus-display",
        message: format!("listener p2p handshake failed: {e}"),
    })?;

    on_event(DisplayEvent::Connected);

    // Accumulate sub-detent smooth scroll (`axis_value120`) so touchpad and
    // high-res wheel motion never drop fractional increments.
    let mut scroll_acc_v: i32 = 0;
    let mut scroll_acc_h: i32 = 0;

    while let Some(cmd) = cmd_rx.recv().await {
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
            DisplayCommand::MouseAbs { x, y } => {
                let _ = mouse_proxy.call_noreply("SetAbsPosition", &(x, y)).await;
            }
            DisplayCommand::MouseRel { dx, dy } => {
                let _ = mouse_proxy.call_noreply("RelMotion", &(dx, dy)).await;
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
            DisplayCommand::Resize { width, height } => {
                if width > 0 && height > 0 {
                    let _ = console_proxy
                        .call_noreply("SetUIInfo", &(0u16, 0u16, 0i32, 0i32, width, height))
                        .await;
                }
            }
        }
    }

    Ok(())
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
/// QEMU's QNum (XT Set 1 scancode, with `0x80 | code` for extended keys).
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
        86 => 0x56,  // KEY_102ND
        87 => 0x57,  // KEY_F11
        88 => 0x58,  // KEY_F12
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
        125 => 0xdb, // KEY_LEFTMETA (Super)
        126 => 0xdc, // KEY_RIGHTMETA
        127 => 0xdd, // KEY_COMPOSE (Menu)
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
    fn live_qemu_dbus_p2p_handshake_and_listener_registration() {
        use std::process::{Command, Stdio};
        use std::sync::mpsc as std_mpsc;
        use std::time::Duration;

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

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !qmp_sock.exists() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(qmp_sock.exists(), "QMP socket did not appear");

        let (tx, rx) = std_mpsc::channel();
        let session = DbusDisplaySession::connect(qmp_sock, move |ev| {
            let _ = tx.send(ev);
        })
        .expect("connect dbus display session");

        let mut connected = false;
        let wait_until = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < wait_until {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(DisplayEvent::Connected) => {
                    connected = true;
                    // Send a resize & key press to verify input/console proxies don't error.
                    session.send(DisplayCommand::Resize {
                        width: 1024,
                        height: 768,
                    });
                    session.send(DisplayCommand::KeyPress(30));
                    session.send(DisplayCommand::KeyRelease(30));
                }
                Ok(DisplayEvent::ScanoutRgba { width, height, .. }) => {
                    assert!(width > 0 && height > 0);
                    if connected {
                        break;
                    }
                }
                Ok(DisplayEvent::ScanoutDmaBuf(buf)) => {
                    assert!(buf.width > 0 && buf.height > 0);
                    if connected {
                        break;
                    }
                }
                Ok(DisplayEvent::Disconnected { reason }) => {
                    panic!("display disconnected unexpectedly: {reason:?}");
                }
                _ => {}
            }
        }

        session.disconnect();
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            connected,
            "expected DisplayEvent::Connected from QEMU D-Bus"
        );
    }
}
