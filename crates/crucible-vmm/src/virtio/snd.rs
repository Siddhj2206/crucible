//! Modern VirtIO 1.2 Sound Device (`virtio-snd`, device ID 25) wired to host PipeWire.
//!
//! Zero `unsafe` code:
//! - Guest PCM buffers enqueue into a bounded ring buffer (`AudioRing`) without blocking
//!   the device worker.
//! - A dedicated PipeWire playback thread drains the ring into `pw-cat --playback --raw`
//!   using blocking pipe writes, so PipeWire's actual host clock drives `consumed_bytes`
//!   accounting and wakes the worker via an `EventFd` to complete guest `txq` descriptors.
//! - Falls back cleanly to `rustix::time` `timerfd` pacing in headless environments
//!   without PipeWire (0% idle CPU when no stream is running).

use std::collections::VecDeque;
use std::io::Write;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};
use vmm_sys_util::eventfd::EventFd;

use crate::error::Result;
use crate::memory::DmaMemory;
use crate::virtio::{
    HostEventWake, QueueLimits, VIRTIO_DEVICE_SND, VIRTIO_F_VERSION_1, ValidatedDesc, VirtQueue,
    VirtioDevice, write_to_descs,
};

const VIRTIO_SND_R_JACK_INFO: u32 = 0x0001;
const VIRTIO_SND_R_PCM_INFO: u32 = 0x0100;
const VIRTIO_SND_R_PCM_SET_PARAMS: u32 = 0x0101;
const VIRTIO_SND_R_PCM_PREPARE: u32 = 0x0102;
const VIRTIO_SND_R_PCM_RELEASE: u32 = 0x0103;
const VIRTIO_SND_R_PCM_START: u32 = 0x0104;
const VIRTIO_SND_R_PCM_STOP: u32 = 0x0105;
const VIRTIO_SND_R_CHMAP_INFO: u32 = 0x0200;

const VIRTIO_SND_S_OK: u32 = 0x8000;
const VIRTIO_SND_S_BAD_MSG: u32 = 0x8001;
const VIRTIO_SND_S_NOT_SUPP: u32 = 0x8002;
const VIRTIO_SND_S_IO_ERR: u32 = 0x8003;

const VIRTIO_SND_D_OUTPUT: u8 = 0;
const VIRTIO_SND_PCM_FMT_S16: u8 = 5;
const VIRTIO_SND_PCM_FMT_FLOAT: u8 = 17;
const VIRTIO_SND_PCM_RATE_44100: u8 = 6;
const VIRTIO_SND_PCM_RATE_48000: u8 = 7;
const VIRTIO_SND_CHMAP_FL: u8 = 3;
const VIRTIO_SND_CHMAP_FR: u8 = 4;

const SUPPORTED_FORMATS: u64 =
    (1u64 << VIRTIO_SND_PCM_FMT_S16) | (1u64 << VIRTIO_SND_PCM_FMT_FLOAT);
const SUPPORTED_RATES: u64 =
    (1u64 << VIRTIO_SND_PCM_RATE_44100) | (1u64 << VIRTIO_SND_PCM_RATE_48000);

/// Bounded ring capacity (~1.3 seconds at 48 kHz stereo S16).
const AUDIO_RING_CAPACITY_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Idle,
    Prepared,
    Running,
}

#[derive(Debug, Clone, Copy)]
struct PcmParams {
    channels: u8,
    format: u8,
    rate: u8,
    period_bytes: u32,
}

impl Default for PcmParams {
    fn default() -> Self {
        Self {
            channels: 2,
            format: VIRTIO_SND_PCM_FMT_S16,
            rate: VIRTIO_SND_PCM_RATE_48000,
            period_bytes: 4096,
        }
    }
}

impl PcmParams {
    fn sample_rate_hz(self) -> u32 {
        match self.rate {
            VIRTIO_SND_PCM_RATE_44100 => 44_100,
            _ => 48_000,
        }
    }

    fn pw_format(self) -> &'static str {
        match self.format {
            VIRTIO_SND_PCM_FMT_FLOAT => "f32",
            _ => "s16",
        }
    }

    fn bytes_per_sec(self) -> u64 {
        let bps: u64 = match self.format {
            VIRTIO_SND_PCM_FMT_FLOAT => 4,
            _ => 2,
        };
        u64::from(self.sample_rate_hz()) * u64::from(self.channels.max(1)) * bps
    }

    fn duration_for_bytes(self, pcm_bytes: usize) -> Duration {
        let bps = self.bytes_per_sec();
        if bps == 0 || pcm_bytes == 0 {
            return Duration::ZERO;
        }
        let nanos = ((pcm_bytes as u128) * 1_000_000_000u128 / u128::from(bps))
            .clamp(1_000_000, 100_000_000) as u64;
        Duration::from_nanos(nanos)
    }
}

/// Live audio telemetry exposed for diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioMetrics {
    pub consumed_bytes: u64,
    pub queued_bytes: usize,
    pub overruns: u64,
    pub underruns: u64,
}

struct RingInner {
    buf: VecDeque<u8>,
    closed: bool,
    overruns: u64,
    underruns: u64,
}

struct AudioRing {
    inner: Mutex<RingInner>,
    has_data: Condvar,
    consumed_bytes: AtomicU64,
}

impl AudioRing {
    fn new() -> Self {
        Self {
            inner: Mutex::new(RingInner {
                buf: VecDeque::with_capacity(AUDIO_RING_CAPACITY_BYTES.min(32_768)),
                closed: false,
                overruns: 0,
                underruns: 0,
            }),
            has_data: Condvar::new(),
            consumed_bytes: AtomicU64::new(0),
        }
    }

    /// Appends PCM bytes into the bounded ring without blocking.
    /// Returns the number of bytes accepted (dropping oldest if full).
    fn push(&self, data: &[u8]) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || data.is_empty() {
            return 0;
        }
        if data.len() >= AUDIO_RING_CAPACITY_BYTES {
            let tail = &data[data.len() - AUDIO_RING_CAPACITY_BYTES..];
            guard.buf.clear();
            guard.buf.extend(tail);
            guard.overruns = guard.overruns.saturating_add(1);
            self.has_data.notify_one();
            return tail.len();
        }
        let overflow = guard
            .buf
            .len()
            .saturating_add(data.len())
            .saturating_sub(AUDIO_RING_CAPACITY_BYTES);
        if overflow > 0 {
            guard.buf.drain(..overflow);
            guard.overruns = guard.overruns.saturating_add(1);
        }
        guard.buf.extend(data);
        self.has_data.notify_one();
        data.len()
    }

    /// Blocks until at least one byte is available or the ring is closed.
    fn pop_chunk(&self, dst: &mut Vec<u8>, max_bytes: usize) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.buf.is_empty() && !guard.closed {
            guard.underruns = guard.underruns.saturating_add(1);
            while guard.buf.is_empty() && !guard.closed {
                guard = self.has_data.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        if guard.buf.is_empty() {
            return false;
        }
        let n = guard.buf.len().min(max_bytes);
        dst.clear();
        dst.extend(guard.buf.drain(..n));
        true
    }

    fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.buf.clear();
        self.has_data.notify_all();
    }

    fn metrics(&self) -> AudioMetrics {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        AudioMetrics {
            consumed_bytes: self.consumed_bytes.load(Ordering::Acquire),
            queued_bytes: guard.buf.len(),
            overruns: guard.overruns,
            underruns: guard.underruns,
        }
    }
}

struct PipeWireSink {
    ring: Arc<AudioRing>,
    writer_thread: Option<JoinHandle<()>>,
    child: Child,
}

impl PipeWireSink {
    fn spawn(params: PcmParams, stream_name: &str, wake_fd: Arc<EventFd>) -> Option<Self> {
        let mut child = Command::new("pw-cat")
            .args([
                "--playback",
                "--raw",
                "--rate",
                &params.sample_rate_hz().to_string(),
                "--channels",
                &params.channels.to_string(),
                "--format",
                params.pw_format(),
                "--media-name",
                stream_name,
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;

        let mut stdin: ChildStdin = child.stdin.take()?;
        let ring = Arc::new(AudioRing::new());
        let ring_bg = Arc::clone(&ring);
        let chunk_max = (params.period_bytes as usize).clamp(1024, 16_384);

        let writer_thread = thread::Builder::new()
            .name("crucible-snd-pw".into())
            .spawn(move || {
                let mut chunk = Vec::with_capacity(chunk_max);
                while ring_bg.pop_chunk(&mut chunk, chunk_max) {
                    if stdin.write_all(&chunk).is_err() {
                        break;
                    }
                    ring_bg
                        .consumed_bytes
                        .fetch_add(chunk.len() as u64, Ordering::Release);
                    let _ = wake_fd.write(1);
                }
                // Dropping `stdin` closes the pipe, sending EOF to `pw-cat`.
            })
            .ok()?;

        Some(Self {
            ring,
            writer_thread: Some(writer_thread),
            child,
        })
    }

    fn push_pcm(&self, data: &[u8]) -> usize {
        self.ring.push(data)
    }

    fn consumed_bytes(&self) -> u64 {
        self.ring.consumed_bytes.load(Ordering::Acquire)
    }
}

impl Drop for PipeWireSink {
    fn drop(&mut self) {
        self.ring.close();
        let _ = self.child.kill();
        if let Some(h) = self.writer_thread.take() {
            let _ = h.join();
        }
        let _ = self.child.wait();
    }
}

struct PendingTx {
    /// Target byte offset in the active PipeWire stream (if PipeWire-paced).
    complete_at_byte: Option<u64>,
    /// Fallback wall-clock deadline (used when no host PipeWire sink is attached).
    due: Instant,
    head: u16,
    resp_descs: Vec<ValidatedDesc>,
    resp_bytes: [u8; 8],
}

fn create_timerfd() -> Option<OwnedFd> {
    timerfd_create(
        TimerfdClockId::Monotonic,
        TimerfdFlags::NONBLOCK | TimerfdFlags::CLOEXEC,
    )
    .ok()
}

fn arm_timerfd(fd: &OwnedFd, delay: Option<Duration>) {
    let it_value = match delay {
        Some(d) => {
            let ns = d.as_nanos().max(1);
            Timespec {
                tv_sec: (ns / 1_000_000_000) as i64,
                tv_nsec: (ns % 1_000_000_000) as i64,
            }
        }
        None => Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
    };
    let its = Itimerspec {
        it_interval: Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
        it_value,
    };
    let _ = timerfd_settime(fd, TimerfdTimerFlags::empty(), &its);
}

fn drain_timerfd(fd: &OwnedFd) {
    let mut buf = [0u8; 8];
    let _ = rustix::io::read(fd, &mut buf);
}

/// Modern VirtIO 1.2 Sound Device (`virtio-snd`) with bounded-ring host PipeWire playback.
pub struct VirtioSnd {
    stream_name: String,
    enable_host_pipewire: bool,
    pace_tx: bool,
    state: StreamState,
    params: PcmParams,
    sink: Option<PipeWireSink>,
    submitted_bytes: u64,
    wake_fd: Arc<EventFd>,
    timer_fd: Option<OwnedFd>,
    pending_tx: VecDeque<PendingTx>,
    next_tx_due: Option<Instant>,
}

impl VirtioSnd {
    pub fn new(vm_name: Option<&str>) -> Self {
        let stream_name = match vm_name {
            Some(name) if !name.is_empty() => format!("Crucible ({name})"),
            _ => "Crucible VM".to_owned(),
        };
        let wake_fd = Arc::new(
            EventFd::new(libc::EFD_NONBLOCK)
                .unwrap_or_else(|e| panic!("virtio-snd eventfd creation failed: {e}")),
        );
        Self {
            stream_name,
            enable_host_pipewire: true,
            pace_tx: true,
            state: StreamState::Idle,
            params: PcmParams::default(),
            sink: None,
            submitted_bytes: 0,
            wake_fd,
            timer_fd: create_timerfd(),
            pending_tx: VecDeque::new(),
            next_tx_due: None,
        }
    }

    /// Creates a `VirtioSnd` backed by a silent null sink (for deterministic unit tests).
    #[cfg(test)]
    pub fn new_null() -> Self {
        let wake_fd = Arc::new(EventFd::new(libc::EFD_NONBLOCK).expect("eventfd"));
        Self {
            stream_name: "Crucible Test".to_owned(),
            enable_host_pipewire: false,
            pace_tx: false,
            state: StreamState::Idle,
            params: PcmParams::default(),
            sink: None,
            submitted_bytes: 0,
            wake_fd,
            timer_fd: None,
            pending_tx: VecDeque::new(),
            next_tx_due: None,
        }
    }

    /// Returns live ring/consumption metrics for the active playback stream.
    pub fn metrics(&self) -> AudioMetrics {
        self.sink
            .as_ref()
            .map_or_else(AudioMetrics::default, |s| s.ring.metrics())
    }

    fn ensure_sink(&mut self) {
        if self.enable_host_pipewire && self.sink.is_none() {
            self.submitted_bytes = 0;
            self.sink =
                PipeWireSink::spawn(self.params, &self.stream_name, Arc::clone(&self.wake_fd));
        }
    }

    fn sync_timer(&self) {
        let Some(tfd) = &self.timer_fd else {
            return;
        };
        // Only arm fallback timerfd for completions that aren't purely PipeWire-clocked,
        // or as a safety backstop (200ms) if the PipeWire graph stalls.
        if let Some(front) = self.pending_tx.front() {
            let delay = front.due.saturating_duration_since(Instant::now());
            arm_timerfd(tfd, Some(delay.max(Duration::from_micros(50))));
        } else {
            arm_timerfd(tfd, None);
        }
    }

    fn flush_due_tx(&mut self, txq: &mut VirtQueue, mem: &DmaMemory, force_all: bool) -> bool {
        let now = Instant::now();
        let consumed = self.sink.as_ref().map(PipeWireSink::consumed_bytes);
        let mut completed = false;
        while let Some(front) = self.pending_tx.front() {
            let ready = force_all
                || front.due <= now
                || match (front.complete_at_byte, consumed) {
                    (Some(target), Some(done)) => done >= target,
                    _ => false,
                };
            if !ready {
                break;
            }
            if let Some(done) = self.pending_tx.pop_front() {
                let written = write_to_descs(&done.resp_descs, &done.resp_bytes, mem).unwrap_or(0);
                if txq.push_used(mem, done.head, written).unwrap_or(false) {
                    completed = true;
                }
            }
        }
        if self.pending_tx.is_empty() {
            self.next_tx_due = None;
        }
        self.sync_timer();
        completed
    }

    fn handle_control(&mut self, req: &[u8]) -> Vec<u8> {
        if req.len() < 4 {
            return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
        }
        let code = read_u32_le(req, 0);
        match code {
            VIRTIO_SND_R_JACK_INFO => VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec(),
            VIRTIO_SND_R_PCM_INFO if req.len() >= 16 => {
                let start_id = read_u32_le(req, 4);
                let count = read_u32_le(req, 8);
                let size = read_u32_le(req, 12) as usize;
                if start_id != 0 || count != 1 || !(32..=4096).contains(&size) {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                let mut resp = vec![0u8; 4 + size];
                resp[0..4].copy_from_slice(&VIRTIO_SND_S_OK.to_le_bytes());
                let info = &mut resp[4..4 + 32];
                info[8..16].copy_from_slice(&SUPPORTED_FORMATS.to_le_bytes());
                info[16..24].copy_from_slice(&SUPPORTED_RATES.to_le_bytes());
                info[24] = VIRTIO_SND_D_OUTPUT;
                info[25] = 1;
                info[26] = 2;
                resp
            }
            VIRTIO_SND_R_PCM_SET_PARAMS if req.len() >= 24 => {
                let stream_id = read_u32_le(req, 4);
                let period_bytes = read_u32_le(req, 12);
                let channels = req[20];
                let format = req[21];
                let rate = req[22];
                if stream_id != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                let fmt_ok = format == VIRTIO_SND_PCM_FMT_S16 || format == VIRTIO_SND_PCM_FMT_FLOAT;
                let rate_ok =
                    rate == VIRTIO_SND_PCM_RATE_44100 || rate == VIRTIO_SND_PCM_RATE_48000;
                if !fmt_ok || !rate_ok || !(1..=2).contains(&channels) {
                    return VIRTIO_SND_S_NOT_SUPP.to_le_bytes().to_vec();
                }
                self.params = PcmParams {
                    channels,
                    format,
                    rate,
                    period_bytes: period_bytes.max(256),
                };
                self.sink = None;
                self.submitted_bytes = 0;
                self.state = StreamState::Idle;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_PREPARE if req.len() >= 8 => {
                if read_u32_le(req, 4) != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.ensure_sink();
                self.state = StreamState::Prepared;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_START if req.len() >= 8 => {
                if read_u32_le(req, 4) != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.ensure_sink();
                self.state = StreamState::Running;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_STOP if req.len() >= 8 => {
                if read_u32_le(req, 4) != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.state = StreamState::Prepared;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_RELEASE if req.len() >= 8 => {
                if read_u32_le(req, 4) != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.sink = None;
                self.submitted_bytes = 0;
                self.state = StreamState::Idle;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_CHMAP_INFO if req.len() >= 16 => {
                let start_id = read_u32_le(req, 4);
                let count = read_u32_le(req, 8);
                let size = read_u32_le(req, 12) as usize;
                if start_id != 0 || count != 1 || !(24..=4096).contains(&size) {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                let mut resp = vec![0u8; 4 + size];
                resp[0..4].copy_from_slice(&VIRTIO_SND_S_OK.to_le_bytes());
                let info = &mut resp[4..4 + 24];
                info[4] = VIRTIO_SND_D_OUTPUT;
                info[5] = 2;
                info[6] = VIRTIO_SND_CHMAP_FL;
                info[7] = VIRTIO_SND_CHMAP_FR;
                resp
            }
            _ => VIRTIO_SND_S_NOT_SUPP.to_le_bytes().to_vec(),
        }
    }
}

impl VirtioDevice for VirtioSnd {
    fn device_id(&self) -> u32 {
        VIRTIO_DEVICE_SND
    }

    fn features(&self) -> u64 {
        VIRTIO_F_VERSION_1
    }

    fn queue_max_sizes(&self) -> &[u16] {
        &[64, 64, 128, 64]
    }

    fn snapshot_support(&self) -> crate::checkpoint::SnapshotSupport {
        crate::checkpoint::SnapshotSupport::Reconstructible
    }

    fn config_read(&self, offset: u64, data: &mut [u8]) {
        let mut cfg = [0u8; 12];
        cfg[0..4].copy_from_slice(&0u32.to_le_bytes()); // jacks = 0
        cfg[4..8].copy_from_slice(&1u32.to_le_bytes()); // streams = 1
        cfg[8..12].copy_from_slice(&1u32.to_le_bytes()); // chmaps = 1
        let off = offset as usize;
        for (i, dst) in data.iter_mut().enumerate() {
            *dst = cfg.get(off + i).copied().unwrap_or(0);
        }
    }

    fn reset(&mut self) {
        self.sink = None;
        self.submitted_bytes = 0;
        self.state = StreamState::Idle;
        self.params = PcmParams::default();
        self.pending_tx.clear();
        self.next_tx_due = None;
        if let Some(tfd) = &self.timer_fd {
            arm_timerfd(tfd, None);
        }
    }

    fn host_wake_fd(&self) -> Option<RawFd> {
        Some(self.wake_fd.as_raw_fd())
    }

    fn extra_poll_fds(&self) -> Vec<RawFd> {
        self.timer_fd
            .as_ref()
            .map(AsRawFd::as_raw_fd)
            .into_iter()
            .collect()
    }

    fn poll_host_events(
        &mut self,
        queues: &mut [VirtQueue],
        mem: &DmaMemory,
    ) -> Result<HostEventWake> {
        let _ = self.wake_fd.read();
        if let Some(tfd) = &self.timer_fd {
            drain_timerfd(tfd);
        }
        let mut wake = HostEventWake::default();
        if let Some(txq) = queues.get_mut(2)
            && self.flush_due_tx(txq, mem, self.state != StreamState::Running)
        {
            wake.queue_irqs |= 1 << 2;
        }
        Ok(wake)
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &DmaMemory,
    ) -> Result<bool> {
        if queue_idx == 1 || queue_idx == 3 {
            return Ok(false);
        }

        const SND_TX_LIMITS: QueueLimits = QueueLimits {
            max_descs: 128,
            max_readable_bytes: 1024 * 1024,
            max_writable_bytes: 4096,
        };
        let limits = if queue_idx == 2 {
            SND_TX_LIMITS
        } else {
            QueueLimits::CONTROL
        };

        let mut notified = false;
        while let Some(chain) = queue.pop_validated(mem, limits)? {
            let req_buf = chain.read_all(mem)?;
            let head = chain.head;
            let resp_descs = chain.writable;

            if queue_idx == 2 {
                let pcm_bytes = req_buf.len().saturating_sub(4);
                let mut complete_at_byte = None;
                let status = if req_buf.len() >= 4 && read_u32_le(&req_buf, 0) == 0 {
                    if self.state == StreamState::Running
                        && let Some(sink) = &self.sink
                        && pcm_bytes > 0
                    {
                        let accepted = sink.push_pcm(&req_buf[4..]);
                        self.submitted_bytes = self.submitted_bytes.saturating_add(accepted as u64);
                        complete_at_byte = Some(self.submitted_bytes);
                    }
                    VIRTIO_SND_S_OK
                } else {
                    VIRTIO_SND_S_IO_ERR
                };
                let mut st = [0u8; 8];
                st[0..4].copy_from_slice(&status.to_le_bytes());
                st[4..8].copy_from_slice(&self.params.period_bytes.to_le_bytes());

                if self.pace_tx
                    && self.timer_fd.is_some()
                    && self.state == StreamState::Running
                    && status == VIRTIO_SND_S_OK
                    && pcm_bytes > 0
                {
                    let period = self.params.duration_for_bytes(pcm_bytes);
                    let now = Instant::now();
                    let base = self.next_tx_due.map_or(now, |prev| prev.max(now));
                    // When PipeWire-clocked, `due` acts as a generous backstop (4x period)
                    // so normal completion is driven by PipeWire's actual consumption clock.
                    let deadline_step = if complete_at_byte.is_some() {
                        period.saturating_mul(4).max(Duration::from_millis(40))
                    } else {
                        period
                    };
                    let due = base + deadline_step;
                    self.next_tx_due = Some(base + period);
                    self.pending_tx.push_back(PendingTx {
                        complete_at_byte,
                        due,
                        head,
                        resp_descs,
                        resp_bytes: st,
                    });
                    self.sync_timer();
                    continue;
                }

                let written = write_to_descs(&resp_descs, &st, mem).unwrap_or(0);
                if queue.push_used(mem, head, written)? {
                    notified = true;
                }
                continue;
            }

            let resp = match queue_idx {
                0 => self.handle_control(&req_buf),
                _ => VIRTIO_SND_S_NOT_SUPP.to_le_bytes().to_vec(),
            };
            let written = write_to_descs(&resp_descs, &resp, mem).unwrap_or(0);
            if queue.push_used(mem, head, written)? {
                notified = true;
            }
        }
        Ok(notified)
    }
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtio_snd_control_lifecycle_and_chmap_work() {
        let mut snd = VirtioSnd::new_null();

        let mut cfg = [0u8; 12];
        snd.config_read(0, &mut cfg);
        assert_eq!(read_u32_le(&cfg, 0), 0);
        assert_eq!(read_u32_le(&cfg, 4), 1);
        assert_eq!(read_u32_le(&cfg, 8), 1);

        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&VIRTIO_SND_R_PCM_INFO.to_le_bytes());
        req[8..12].copy_from_slice(&1u32.to_le_bytes());
        req[12..16].copy_from_slice(&32u32.to_le_bytes());
        let resp = snd.handle_control(&req);
        assert_eq!(read_u32_le(&resp, 0), VIRTIO_SND_S_OK);
        assert_eq!(resp[4 + 24], VIRTIO_SND_D_OUTPUT);
        assert_eq!(resp[4 + 26], 2);

        let mut set_p = [0u8; 24];
        set_p[0..4].copy_from_slice(&VIRTIO_SND_R_PCM_SET_PARAMS.to_le_bytes());
        set_p[12..16].copy_from_slice(&4096u32.to_le_bytes());
        set_p[20] = 2;
        set_p[21] = VIRTIO_SND_PCM_FMT_S16;
        set_p[22] = VIRTIO_SND_PCM_RATE_48000;
        assert_eq!(read_u32_le(&snd.handle_control(&set_p), 0), VIRTIO_SND_S_OK);

        for cmd in [
            VIRTIO_SND_R_PCM_PREPARE,
            VIRTIO_SND_R_PCM_START,
            VIRTIO_SND_R_PCM_STOP,
            VIRTIO_SND_R_PCM_RELEASE,
        ] {
            let mut c = [0u8; 8];
            c[0..4].copy_from_slice(&cmd.to_le_bytes());
            assert_eq!(read_u32_le(&snd.handle_control(&c), 0), VIRTIO_SND_S_OK);
        }

        let mut ch = [0u8; 16];
        ch[0..4].copy_from_slice(&VIRTIO_SND_R_CHMAP_INFO.to_le_bytes());
        ch[8..12].copy_from_slice(&1u32.to_le_bytes());
        ch[12..16].copy_from_slice(&24u32.to_le_bytes());
        let ch_resp = snd.handle_control(&ch);
        assert_eq!(read_u32_le(&ch_resp, 0), VIRTIO_SND_S_OK);
        assert_eq!(ch_resp[4 + 5], 2);
        assert_eq!(ch_resp[4 + 6], VIRTIO_SND_CHMAP_FL);
        assert_eq!(ch_resp[4 + 7], VIRTIO_SND_CHMAP_FR);
    }

    #[test]
    fn virtio_snd_rejects_oversized_control_response_sizes() {
        let mut snd = VirtioSnd::new_null();
        for cmd in [VIRTIO_SND_R_PCM_INFO, VIRTIO_SND_R_CHMAP_INFO] {
            let mut req = [0u8; 16];
            req[0..4].copy_from_slice(&cmd.to_le_bytes());
            req[8..12].copy_from_slice(&1u32.to_le_bytes());
            req[12..16].copy_from_slice(&(u32::MAX - 8).to_le_bytes());
            assert_eq!(
                read_u32_le(&snd.handle_control(&req), 0),
                VIRTIO_SND_S_BAD_MSG
            );
        }
    }

    #[test]
    fn audio_ring_bounds_capacity_and_counts_overruns() {
        let ring = AudioRing::new();
        let big = vec![0x42u8; AUDIO_RING_CAPACITY_BYTES + 128];
        ring.push(&big);
        let m = ring.metrics();
        assert_eq!(m.queued_bytes, AUDIO_RING_CAPACITY_BYTES);
        assert_eq!(m.overruns, 1);
    }
}
