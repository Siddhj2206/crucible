//! Modern VirtIO 1.2 Sound Device (`virtio-snd`, device ID 25) wired to host PipeWire.
//!
//! Exposes a stereo PCM playback stream (`44100 Hz` / `48000 Hz`, `S16_LE` / `FLOAT32`,
//! 1–2 channels) backed by an on-demand PipeWire `pw-cat --playback --raw` helper tied to
//! the VMM lifecycle via `PR_SET_PDEATHSIG(SIGTERM)` (0% idle CPU when no audio stream is
//! active, and graceful null-sink fallback in headless environments).

#![allow(
    unsafe_code,
    reason = "Audited PR_SET_PDEATHSIG in pre_exec and O_NONBLOCK on PipeWire stdin pipe"
)]

use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

use crate::error::Result;
use crate::memory::GuestMemory;
use crate::virtio::{
    VIRTIO_DEVICE_SND, VIRTIO_F_VERSION_1, VIRTQ_DESC_F_WRITE, VirtQueue, VirtioDevice,
};

// VirtIO-SND control request codes (VirtIO 1.2 §5.14.6)
const VIRTIO_SND_R_JACK_INFO: u32 = 0x0001;
const VIRTIO_SND_R_PCM_INFO: u32 = 0x0100;
const VIRTIO_SND_R_PCM_SET_PARAMS: u32 = 0x0101;
const VIRTIO_SND_R_PCM_PREPARE: u32 = 0x0102;
const VIRTIO_SND_R_PCM_RELEASE: u32 = 0x0103;
const VIRTIO_SND_R_PCM_START: u32 = 0x0104;
const VIRTIO_SND_R_PCM_STOP: u32 = 0x0105;
const VIRTIO_SND_R_CHMAP_INFO: u32 = 0x0200;

// VirtIO-SND status codes
const VIRTIO_SND_S_OK: u32 = 0x8000;
const VIRTIO_SND_S_BAD_MSG: u32 = 0x8001;
const VIRTIO_SND_S_NOT_SUPP: u32 = 0x8002;
const VIRTIO_SND_S_IO_ERR: u32 = 0x8003;

// Stream direction
const VIRTIO_SND_D_OUTPUT: u8 = 0;

// PCM sample formats (VirtIO 1.2 §5.14.6.6.2.1)
const VIRTIO_SND_PCM_FMT_S16: u8 = 5;
const VIRTIO_SND_PCM_FMT_FLOAT: u8 = 17;

// PCM sample rates (VirtIO 1.2 §5.14.6.6.2.1)
const VIRTIO_SND_PCM_RATE_44100: u8 = 6;
const VIRTIO_SND_PCM_RATE_48000: u8 = 7;

// Channel positions (VirtIO 1.2 §5.14.6.8)
const VIRTIO_SND_CHMAP_FL: u8 = 3;
const VIRTIO_SND_CHMAP_FR: u8 = 4;

const SUPPORTED_FORMATS: u64 =
    (1u64 << VIRTIO_SND_PCM_FMT_S16) | (1u64 << VIRTIO_SND_PCM_FMT_FLOAT);
const SUPPORTED_RATES: u64 =
    (1u64 << VIRTIO_SND_PCM_RATE_44100) | (1u64 << VIRTIO_SND_PCM_RATE_48000);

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
}

struct PipeWireSink {
    child: Child,
    stdin: ChildStdin,
}

impl PipeWireSink {
    fn spawn(params: PcmParams, stream_name: &str) -> Option<Self> {
        let parent_pid = std::process::id();
        let mut cmd = Command::new("pw-cat");
        cmd.args([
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
        .stderr(Stdio::null());

        // SAFETY: `pre_exec` only calls async-signal-safe `prctl`, `getppid`, and `_exit`.
        unsafe {
            cmd.pre_exec(move || {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                if libc::getppid() as u32 != parent_pid {
                    libc::_exit(0);
                }
                Ok(())
            });
        }

        let mut child = cmd.spawn().ok()?;
        let stdin = child.stdin.take()?;

        // Set O_NONBLOCK so a stalled PipeWire graph can never block the virtio-snd worker.
        let fd = stdin.as_raw_fd();
        // SAFETY: `fd` is a valid pipe file descriptor owned by `stdin`.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            if flags >= 0 {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
        }

        Some(Self { child, stdin })
    }

    fn write_pcm(&mut self, data: &[u8]) {
        // Best-effort non-blocking write; drop excess frames on EAGAIN to keep guest timing smooth.
        let _ = self.stdin.write(data);
    }
}

impl Drop for PipeWireSink {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Modern VirtIO 1.2 Sound Device (`virtio-snd`) with host PipeWire playback.
pub struct VirtioSnd {
    stream_name: String,
    enable_host_pipewire: bool,
    state: StreamState,
    params: PcmParams,
    sink: Option<PipeWireSink>,
}

impl VirtioSnd {
    pub fn new(vm_name: Option<&str>) -> Self {
        let stream_name = match vm_name {
            Some(name) if !name.is_empty() => format!("Crucible ({name})"),
            _ => "Crucible VM".to_owned(),
        };
        Self {
            stream_name,
            enable_host_pipewire: true,
            state: StreamState::Idle,
            params: PcmParams::default(),
            sink: None,
        }
    }

    /// Creates a `VirtioSnd` backed by a silent null sink (for deterministic unit tests).
    #[cfg(test)]
    pub fn new_null() -> Self {
        Self {
            stream_name: "Crucible Test".to_owned(),
            enable_host_pipewire: false,
            state: StreamState::Idle,
            params: PcmParams::default(),
            sink: None,
        }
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
                if start_id != 0 || count != 1 || size < 32 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                let mut resp = vec![0u8; 4 + size];
                resp[0..4].copy_from_slice(&VIRTIO_SND_S_OK.to_le_bytes());
                // virtio_snd_pcm_info (32 bytes):
                // [0..4]   hdr.hda_fn_nid = 0
                // [4..8]   features = 0
                // [8..16]  formats
                // [16..24] rates
                // [24]     direction = OUTPUT (0)
                // [25]     channels_min = 1
                // [26]     channels_max = 2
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
                let ch_ok = (1..=2).contains(&channels);
                if !fmt_ok || !rate_ok || !ch_ok {
                    return VIRTIO_SND_S_NOT_SUPP.to_le_bytes().to_vec();
                }
                self.params = PcmParams {
                    channels,
                    format,
                    rate,
                    period_bytes: period_bytes.max(256),
                };
                self.sink = None;
                self.state = StreamState::Idle;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_PREPARE if req.len() >= 8 => {
                let stream_id = read_u32_le(req, 4);
                if stream_id != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                if self.enable_host_pipewire && self.sink.is_none() {
                    self.sink = PipeWireSink::spawn(self.params, &self.stream_name);
                }
                self.state = StreamState::Prepared;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_START if req.len() >= 8 => {
                let stream_id = read_u32_le(req, 4);
                if stream_id != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                if self.enable_host_pipewire && self.sink.is_none() {
                    self.sink = PipeWireSink::spawn(self.params, &self.stream_name);
                }
                self.state = StreamState::Running;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_STOP if req.len() >= 8 => {
                let stream_id = read_u32_le(req, 4);
                if stream_id != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.state = StreamState::Prepared;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_PCM_RELEASE if req.len() >= 8 => {
                let stream_id = read_u32_le(req, 4);
                if stream_id != 0 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                self.sink = None;
                self.state = StreamState::Idle;
                VIRTIO_SND_S_OK.to_le_bytes().to_vec()
            }
            VIRTIO_SND_R_CHMAP_INFO if req.len() >= 16 => {
                let start_id = read_u32_le(req, 4);
                let count = read_u32_le(req, 8);
                let size = read_u32_le(req, 12) as usize;
                if start_id != 0 || count != 1 || size < 24 {
                    return VIRTIO_SND_S_BAD_MSG.to_le_bytes().to_vec();
                }
                let mut resp = vec![0u8; 4 + size];
                resp[0..4].copy_from_slice(&VIRTIO_SND_S_OK.to_le_bytes());
                // virtio_snd_chmap_info (24 bytes):
                // [0..4]  hdr.hda_fn_nid = 0
                // [4]     direction = OUTPUT (0)
                // [5]     channels = 2
                // [6..24] positions[18] = [FL, FR, ...]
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
        // 0: controlq, 1: eventq, 2: txq, 3: rxq
        &[64, 64, 128, 64]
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
        self.state = StreamState::Idle;
        self.params = PcmParams::default();
    }

    fn process_queue(
        &mut self,
        queue_idx: usize,
        queue: &mut VirtQueue,
        mem: &GuestMemory,
    ) -> Result<bool> {
        // eventq (1) and rxq (3) hold guest-supplied buffers until an event/capture occurs.
        if queue_idx == 1 || queue_idx == 3 {
            return Ok(false);
        }

        let mut notified = false;
        while let Some((head, chain)) = queue.pop_avail(mem)? {
            let mut req_buf = Vec::new();
            let mut resp_descs = Vec::new();
            for desc in chain {
                if (desc.flags & VIRTQ_DESC_F_WRITE) != 0 {
                    resp_descs.push(desc);
                } else if desc.len > 0 {
                    let mut chunk = vec![0u8; desc.len as usize];
                    if mem.read_slice(desc.addr, &mut chunk).is_ok() {
                        req_buf.extend_from_slice(&chunk);
                    }
                }
            }

            let resp = match queue_idx {
                0 => self.handle_control(&req_buf),
                2 => {
                    // txq: virtio_snd_pcm_xfer (4 bytes stream_id) + PCM payload
                    let status = if req_buf.len() >= 4 && read_u32_le(&req_buf, 0) == 0 {
                        if self.state == StreamState::Running
                            && let Some(sink) = &mut self.sink
                            && req_buf.len() > 4
                        {
                            sink.write_pcm(&req_buf[4..]);
                        }
                        VIRTIO_SND_S_OK
                    } else {
                        VIRTIO_SND_S_IO_ERR
                    };
                    let mut st = [0u8; 8];
                    st[0..4].copy_from_slice(&status.to_le_bytes());
                    st[4..8].copy_from_slice(&self.params.period_bytes.to_le_bytes());
                    st.to_vec()
                }
                _ => VIRTIO_SND_S_NOT_SUPP.to_le_bytes().to_vec(),
            };

            let mut written = 0usize;
            for desc in resp_descs {
                if written >= resp.len() {
                    break;
                }
                let n = (desc.len as usize).min(resp.len() - written);
                if mem
                    .write_slice(desc.addr, &resp[written..written + n])
                    .is_ok()
                {
                    written += n;
                }
            }
            queue.push_used(mem, head, written as u32)?;
            notified = true;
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

        // Query config: 0 jacks, 1 stream, 1 chmap.
        let mut cfg = [0u8; 12];
        snd.config_read(0, &mut cfg);
        assert_eq!(read_u32_le(&cfg, 0), 0);
        assert_eq!(read_u32_le(&cfg, 4), 1);
        assert_eq!(read_u32_le(&cfg, 8), 1);

        // PCM_INFO
        let mut req = [0u8; 16];
        req[0..4].copy_from_slice(&VIRTIO_SND_R_PCM_INFO.to_le_bytes());
        req[4..8].copy_from_slice(&0u32.to_le_bytes());
        req[8..12].copy_from_slice(&1u32.to_le_bytes());
        req[12..16].copy_from_slice(&32u32.to_le_bytes());
        let resp = snd.handle_control(&req);
        assert_eq!(read_u32_le(&resp, 0), VIRTIO_SND_S_OK);
        assert_eq!(resp[4 + 24], VIRTIO_SND_D_OUTPUT);
        assert_eq!(resp[4 + 26], 2);

        // PCM_SET_PARAMS -> PREPARE -> START -> STOP -> RELEASE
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

        // CHMAP_INFO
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
}
