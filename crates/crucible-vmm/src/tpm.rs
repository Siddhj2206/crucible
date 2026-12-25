#![allow(
    unsafe_code,
    reason = "Audited sendmsg(SCM_RIGHTS) to hand the data-channel UnixStream fd to swtpm"
)]

//! TPM 2.0 Command Response Buffer (CRB) MMIO device (`0xFED4_0000..0xFED4_5000`)
//! backed by a supervised `swtpm` emulator over its Unix control/data sockets.
//!
//! Implements the TCG PC Client Platform TPM Profile (PTP) for TPM 2.0 CRB so both
//! OVMF (`Tcg2Dxe`) and Linux (`drivers/char/tpm/tpm_crb.c`) discover `/dev/tpmrm0`
//! and perform measured boot / LUKS TPM2 sealing without guest modifications.

use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use crate::error::{Result, VmmError};

/// Base guest physical address of the TPM 2.0 CRB MMIO region (5 localities × 4 KiB).
pub const TPM_CRB_BASE: u64 = 0xfed4_0000;
/// Total size of the TPM 2.0 CRB MMIO region (5 localities × 4 KiB = 20 KiB).
pub const TPM_CRB_SIZE: u64 = 0x5000;
/// Control Area physical address advertised in the ACPI `TPM2` table (`TPM_CRB_BASE + 0x40`).
pub const TPM_CRB_CTRL_AREA_ADDR: u64 = TPM_CRB_BASE + 0x40;

const LOCALITY_SIZE: u64 = 0x1000;
const NUM_LOCALITIES: u8 = 5;
const CRB_DATA_OFFSET: usize = 0x80;
const CRB_DATA_SIZE: usize = 0x0f80; // 3968 bytes (0x80..0x1000)
const TPM2_HEADER_SIZE: usize = 10;

// CRB register offsets within a 4 KiB locality window.
const REG_LOC_STATE: usize = 0x00;
const REG_LOC_CTRL: usize = 0x08;
const REG_LOC_STS: usize = 0x0c;
const REG_INTF_ID_LO: usize = 0x30;
const REG_INTF_ID_HI: usize = 0x34;
const REG_CTRL_EXT_LO: usize = 0x38;
const REG_CTRL_EXT_HI: usize = 0x3c;
const REG_CTRL_REQ: usize = 0x40;
const REG_CTRL_STS: usize = 0x44;
const REG_CTRL_CANCEL: usize = 0x48;
const REG_CTRL_START: usize = 0x4c;
const REG_INT_ENABLE: usize = 0x50;
const REG_INT_STS: usize = 0x54;
const REG_CTRL_CMD_SIZE: usize = 0x58;
const REG_CTRL_CMD_LADDR: usize = 0x5c;
const REG_CTRL_CMD_HADDR: usize = 0x60;
const REG_CTRL_RSP_SIZE: usize = 0x64;
const REG_CTRL_RSP_ADDR_LO: usize = 0x68;
const REG_CTRL_RSP_ADDR_HI: usize = 0x6c;

// `CRB_INTF_ID`: InterfaceType=1 (CRB), InterfaceVersion=1, CapDataXferSizeSupport=3 (64-bit),
// CapCRB=1 (bit 14), CapInterfaceSelector=1 (CRB, bits 18:17), IntfSelLock=1 (bit 19).
const CRB_INTF_ID_LO_VAL: u32 = 1 | (1 << 4) | (3 << 11) | (1 << 14) | (1 << 17) | (1 << 19);
const CRB_INTF_ID_HI_VAL: u32 = 0x0000_1014; // IBM / swtpm VID

// `swtpm` control-channel command opcodes (`swtpm_ioctl.h`, big-endian u32).
const PTM_GET_CAPABILITY: u32 = 0x0000_0001;
const PTM_INIT: u32 = 0x0000_0002;
const PTM_SHUTDOWN: u32 = 0x0000_0003;
const PTM_SET_DATAFD: u32 = 0x0000_0010;
const PTM_SET_BUFFERSIZE: u32 = 0x0000_0011;

/// Backend transport for executing raw TPM 2.0 command buffers.
pub trait TpmBackend: Send {
    /// Executes a TPM 2.0 command frame and returns the raw TPM 2.0 response frame.
    fn execute(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>>;
    /// Cleanly shuts down the TPM backend (flushing persistent state).
    fn shutdown(&mut self) {}
    /// Controls whether dropping the backend sends `PTM_SHUTDOWN`.
    fn set_shutdown_on_drop(&mut self, _enabled: bool) {}
}

/// Live `swtpm` emulator client using the `swtpm` control Unix socket + `SCM_RIGHTS` data socket.
pub struct SwtpmBackend {
    ctrl: UnixStream,
    data: UnixStream,
    shutdown_on_drop: bool,
}

impl SwtpmBackend {
    /// Connects to a running `swtpm socket --ctrl type=unixio,path=... --tpm2` instance,
    /// negotiates capabilities, attaches a paired data fd via `PTM_SET_DATAFD`, configures
    /// the 4096-byte buffer size, and sends `PTM_INIT`.
    pub fn connect(ctrl_socket: &Path) -> Result<Self> {
        let mut ctrl = UnixStream::connect(ctrl_socket).map_err(|e| {
            VmmError::Config(format!(
                "failed to connect to swtpm control socket {}: {e}",
                ctrl_socket.display()
            ))
        })?;

        // 1. PTM_GET_CAPABILITY -> 8-byte BE capability bitmask.
        ctrl.write_all(&PTM_GET_CAPABILITY.to_be_bytes())?;
        let mut cap_buf = [0u8; 8];
        ctrl.read_exact(&mut cap_buf)?;

        // 2. PTM_SET_DATAFD -> pass peer end of a UnixStream pair via SCM_RIGHTS.
        let (data_host, data_swtpm) = UnixStream::pair()?;
        send_cmd_with_fd(&ctrl, PTM_SET_DATAFD, data_swtpm.as_raw_fd())?;
        drop(data_swtpm);
        let res = read_ptm_res(&mut ctrl)?;
        if res != 0 {
            return Err(VmmError::Config(format!(
                "swtpm PTM_SET_DATAFD failed with status {res:#x}"
            )));
        }

        // 3. PTM_SET_BUFFERSIZE (CRB_DATA_SIZE = 3968 bytes) -> 16-byte response (res, size, min, max).
        let mut buf_req = [0u8; 8];
        buf_req[0..4].copy_from_slice(&PTM_SET_BUFFERSIZE.to_be_bytes());
        buf_req[4..8].copy_from_slice(&(CRB_DATA_SIZE as u32).to_be_bytes());
        ctrl.write_all(&buf_req)?;
        let mut buf_resp = [0u8; 16];
        ctrl.read_exact(&mut buf_resp)?;
        let res = u32::from_be_bytes([buf_resp[0], buf_resp[1], buf_resp[2], buf_resp[3]]);
        if res != 0 {
            return Err(VmmError::Config(format!(
                "swtpm PTM_SET_BUFFERSIZE failed with status {res:#x}"
            )));
        }

        // 4. PTM_INIT (init_flags = 0: preserve persistent NV state).
        let mut init_req = [0u8; 8];
        init_req[0..4].copy_from_slice(&PTM_INIT.to_be_bytes());
        init_req[4..8].copy_from_slice(&0u32.to_be_bytes());
        ctrl.write_all(&init_req)?;
        let res = read_ptm_res(&mut ctrl)?;
        if res != 0 {
            return Err(VmmError::Config(format!(
                "swtpm PTM_INIT failed with status {res:#x}"
            )));
        }

        Ok(Self {
            ctrl,
            data: data_host,
            shutdown_on_drop: true,
        })
    }

    /// Controls whether dropping this backend sends `PTM_SHUTDOWN` to `swtpm`.
    /// Call with `false` before dropping a `VmmMachine` on guest reboot so the
    /// supervisor's `swtpm` daemon remains running for the next boot.
    pub fn set_shutdown_on_drop(&mut self, enabled: bool) {
        self.shutdown_on_drop = enabled;
    }
}

impl TpmBackend for SwtpmBackend {
    fn execute(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>> {
        self.data.write_all(cmd)?;
        let mut hdr = [0u8; TPM2_HEADER_SIZE];
        self.data.read_exact(&mut hdr)?;
        let resp_size = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
        if resp_size < TPM2_HEADER_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid TPM 2.0 response size: {resp_size}"),
            ));
        }
        if resp_size > CRB_DATA_SIZE {
            // Drain oversized response body (up to 64 KiB) to preserve stream framing.
            let rem = resp_size - TPM2_HEADER_SIZE;
            if rem <= 64 * 1024 {
                let mut discard = vec![0u8; rem];
                let _ = self.data.read_exact(&mut discard);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("TPM 2.0 response size {resp_size} exceeds CRB buffer ({CRB_DATA_SIZE})"),
            ));
        }
        let mut resp = vec![0u8; resp_size];
        resp[..TPM2_HEADER_SIZE].copy_from_slice(&hdr);
        if resp_size > TPM2_HEADER_SIZE {
            self.data.read_exact(&mut resp[TPM2_HEADER_SIZE..])?;
        }
        Ok(resp)
    }

    fn shutdown(&mut self) {
        if !self.shutdown_on_drop {
            return;
        }
        let _ = self.ctrl.write_all(&PTM_SHUTDOWN.to_be_bytes());
        let _ = read_ptm_res(&mut self.ctrl);
    }

    fn set_shutdown_on_drop(&mut self, enabled: bool) {
        self.shutdown_on_drop = enabled;
    }
}

impl Drop for SwtpmBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn read_ptm_res(ctrl: &mut UnixStream) -> io::Result<u32> {
    let mut buf = [0u8; 4];
    ctrl.read_exact(&mut buf)?;
    Ok(u32::from_be_bytes(buf))
}

fn send_cmd_with_fd(ctrl: &UnixStream, cmd: u32, fd: libc::c_int) -> io::Result<()> {
    let mut payload = cmd.to_be_bytes();
    let mut iov = libc::iovec {
        iov_base: payload.as_mut_ptr().cast::<libc::c_void>(),
        iov_len: payload.len(),
    };

    // SAFETY: `CMSG_SPACE` computes the aligned control buffer size for a single `c_int` fd.
    let cmsg_space = unsafe { libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as u32) };
    let mut cmsg_buf = vec![0u8; cmsg_space as usize];

    // SAFETY: Zero-initializing `msghdr` and populating pointers to live stack/vec buffers.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = cmsg_buf.len();

    // SAFETY: `msg_control` is sized via `CMSG_SPACE(sizeof(c_int))` so `CMSG_FIRSTHDR`
    // and `CMSG_DATA` point to valid writable memory inside `cmsg_buf`.
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as u32) as _;
        std::ptr::copy_nonoverlapping(
            (&raw const fd).cast::<u8>(),
            libc::CMSG_DATA(cmsg),
            std::mem::size_of::<libc::c_int>(),
        );
    }

    // SAFETY: `ctrl.as_raw_fd()` is a connected Unix stream socket and `msg` is valid.
    let sent = unsafe { libc::sendmsg(ctrl.as_raw_fd(), &msg, 0) };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Emulated TPM 2.0 CRB MMIO device (`0xFED4_0000..0xFED4_5000`).
pub struct TpmCrb {
    backend: Box<dyn TpmBackend>,
    active_locality: Option<u8>,
    tpm_idle: bool,
    tpm_fatal_error: bool,
    ctrl_req: u32,
    ctrl_cancel: u32,
    ctrl_start: u32,
    int_enable: u32,
    int_sts: u32,
    data_buf: [u8; CRB_DATA_SIZE],
}

impl TpmCrb {
    /// Creates a new `TpmCrb` connected to a supervised `swtpm` control socket.
    pub fn connect_swtpm(ctrl_socket: &Path) -> Result<Self> {
        let backend = SwtpmBackend::connect(ctrl_socket)?;
        Ok(Self::with_backend(Box::new(backend)))
    }

    /// Creates a `TpmCrb` backed by any [`TpmBackend`] implementation.
    pub fn with_backend(backend: Box<dyn TpmBackend>) -> Self {
        Self {
            backend,
            active_locality: None,
            tpm_idle: true,
            tpm_fatal_error: false,
            ctrl_req: 0,
            ctrl_cancel: 0,
            ctrl_start: 0,
            int_enable: 0,
            int_sts: 0,
            data_buf: [0u8; CRB_DATA_SIZE],
        }
    }

    pub fn contains(&self, addr: u64) -> bool {
        (TPM_CRB_BASE..TPM_CRB_BASE + TPM_CRB_SIZE).contains(&addr)
    }

    /// Handles an MMIO read inside `[TPM_CRB_BASE, TPM_CRB_BASE + TPM_CRB_SIZE)`.
    pub fn mmio_read(&self, addr: u64, out: &mut [u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let rel = addr - TPM_CRB_BASE;
        let loc = (rel / LOCALITY_SIZE) as u8;
        let off = (rel % LOCALITY_SIZE) as usize;

        if off >= CRB_DATA_OFFSET {
            let data_off = off - CRB_DATA_OFFSET;
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = self.data_buf.get(data_off + i).copied().unwrap_or(0xff);
            }
            return true;
        }

        // Support 1/2/4/8-byte aligned or sub-register reads across the register block.
        let mut cursor = 0usize;
        while cursor < out.len() {
            let cur_off = off + cursor;
            let reg_base = cur_off & !3;
            let byte_in_reg = cur_off & 3;
            let reg_val = self.read_reg32(loc, reg_base);
            let bytes = reg_val.to_le_bytes();
            let take = (4 - byte_in_reg).min(out.len() - cursor);
            out[cursor..cursor + take].copy_from_slice(&bytes[byte_in_reg..byte_in_reg + take]);
            cursor += take;
        }
        true
    }

    /// Controls whether dropping this TPM device shuts down the underlying `swtpm` daemon.
    pub fn set_shutdown_on_drop(&mut self, enabled: bool) {
        self.backend.set_shutdown_on_drop(enabled);
    }

    /// Handles an MMIO write inside `[TPM_CRB_BASE, TPM_CRB_BASE + TPM_CRB_SIZE)`.
    pub fn mmio_write(&mut self, addr: u64, input: &[u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let rel = addr - TPM_CRB_BASE;
        let loc = (rel / LOCALITY_SIZE) as u8;
        let off = (rel % LOCALITY_SIZE) as usize;

        if off >= CRB_DATA_OFFSET {
            if self.active_locality != Some(loc) {
                return true;
            }
            let data_off = off - CRB_DATA_OFFSET;
            for (i, &src) in input.iter().enumerate() {
                if let Some(dst) = self.data_buf.get_mut(data_off + i) {
                    *dst = src;
                }
            }
            return true;
        }

        let reg_base = off & !3;
        let byte_shift = (off & 3) * 8;
        let mut val = 0u32;
        for (i, &b) in input.iter().take(4 - (off & 3)).enumerate() {
            val |= u32::from(b) << (byte_shift + i * 8);
        }

        match reg_base {
            REG_LOC_CTRL => {
                if (val & 0x01) != 0 && loc < NUM_LOCALITIES {
                    // requestAccess: grant if no locality is active (or already owned).
                    if self.active_locality.is_none() || self.active_locality == Some(loc) {
                        self.active_locality = Some(loc);
                    }
                } else if (val & 0x02) != 0 && self.active_locality == Some(loc) {
                    // relinquish
                    self.active_locality = None;
                } else if (val & 0x04) != 0
                    && loc < NUM_LOCALITIES
                    && self.active_locality.is_none_or(|cur| loc > cur)
                {
                    // seize: only a higher locality may seize a lower active locality.
                    self.active_locality = Some(loc);
                }
            }
            REG_CTRL_REQ if self.active_locality == Some(loc) => {
                // bit 0: cmdReady (exit Idle), bit 1: goIdle (enter Idle).
                // Self-clearing once transition completes synchronously.
                if (val & 0x01) != 0 {
                    self.tpm_idle = false;
                } else if (val & 0x02) != 0 {
                    self.tpm_idle = true;
                }
                self.ctrl_req = 0;
            }
            REG_CTRL_CANCEL if self.active_locality == Some(loc) => {
                self.ctrl_cancel = val & 0x01;
            }
            REG_CTRL_START if self.active_locality == Some(loc) => {
                if (val & 0x01) != 0 && !self.tpm_idle {
                    self.ctrl_start = 1;
                    self.execute_crb_command();
                    self.ctrl_start = 0;
                }
            }
            REG_INT_ENABLE if self.active_locality == Some(loc) => {
                self.int_enable = val;
            }
            REG_INT_STS if self.active_locality == Some(loc) => {
                // Write-1-to-clear.
                self.int_sts &= !val;
            }
            _ => {}
        }
        true
    }

    fn read_reg32(&self, loc: u8, reg_base: usize) -> u32 {
        match reg_base {
            REG_LOC_STATE => {
                // bit 0: tpmEstablished=1, bit 1: locAssigned, bits 4:2: activeLocality,
                // bit 7: tpmRegValidSts=1.
                let mut v = (1u32 << 7) | 1u32;
                if let Some(active) = self.active_locality {
                    v |= (1u32 << 1) | (u32::from(active & 0x07) << 2);
                }
                v
            }
            REG_LOC_STS => {
                if self.active_locality == Some(loc) {
                    0x01 // Granted
                } else {
                    0x00
                }
            }
            REG_INTF_ID_LO => CRB_INTF_ID_LO_VAL,
            REG_INTF_ID_HI => CRB_INTF_ID_HI_VAL,
            REG_CTRL_EXT_LO | REG_CTRL_EXT_HI => 0,
            REG_CTRL_REQ => self.ctrl_req,
            REG_CTRL_STS => {
                let mut v = 0u32;
                if self.tpm_fatal_error {
                    v |= 0x01;
                }
                if self.tpm_idle {
                    v |= 0x02;
                }
                v
            }
            REG_CTRL_CANCEL => self.ctrl_cancel,
            REG_CTRL_START => self.ctrl_start,
            REG_INT_ENABLE => self.int_enable,
            REG_INT_STS => self.int_sts,
            REG_CTRL_CMD_SIZE | REG_CTRL_RSP_SIZE => CRB_DATA_SIZE as u32,
            REG_CTRL_CMD_LADDR | REG_CTRL_RSP_ADDR_LO => (TPM_CRB_BASE as u32) + 0x80,
            REG_CTRL_CMD_HADDR | REG_CTRL_RSP_ADDR_HI => 0,
            _ => 0,
        }
    }

    fn execute_crb_command(&mut self) {
        let param_size = u32::from_be_bytes([
            self.data_buf[2],
            self.data_buf[3],
            self.data_buf[4],
            self.data_buf[5],
        ]) as usize;

        if !(TPM2_HEADER_SIZE..=CRB_DATA_SIZE).contains(&param_size) {
            self.write_tpm_error(0x0000_0101); // TPM_RC_FAILURE
            return;
        }

        let cmd = self.data_buf[..param_size].to_vec();
        match self.backend.execute(&cmd) {
            Ok(resp) if resp.len() >= TPM2_HEADER_SIZE && resp.len() <= CRB_DATA_SIZE => {
                self.data_buf[..resp.len()].copy_from_slice(&resp);
            }
            Ok(_) | Err(_) => {
                self.tpm_fatal_error = true;
                self.write_tpm_error(0x0000_0101);
            }
        }
    }

    fn write_tpm_error(&mut self, rc: u32) {
        // Minimal 10-byte TPM 2.0 error response (tag=0x8001 TPM_ST_NO_SESSIONS, size=10, rc).
        self.data_buf[0..2].copy_from_slice(&0x8001u16.to_be_bytes());
        self.data_buf[2..6].copy_from_slice(&10u32.to_be_bytes());
        self.data_buf[6..10].copy_from_slice(&rc.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockTpmBackend;

    impl TpmBackend for MockTpmBackend {
        fn execute(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>> {
            // Return TPM_RC_SUCCESS (10-byte response) echoing a valid TPM2 header.
            assert!(cmd.len() >= TPM2_HEADER_SIZE);
            let mut resp = vec![0u8; 10];
            resp[0..2].copy_from_slice(&0x8001u16.to_be_bytes());
            resp[2..6].copy_from_slice(&10u32.to_be_bytes());
            resp[6..10].copy_from_slice(&0u32.to_be_bytes());
            Ok(resp)
        }
    }

    #[test]
    fn crb_locality_ready_and_command_roundtrip() {
        let mut tpm = TpmCrb::with_backend(Box::new(MockTpmBackend));

        // 1. Check CRB_INTF_ID reports CRB 1.0 interface.
        let mut intf = [0u8; 4];
        assert!(tpm.mmio_read(TPM_CRB_BASE + REG_INTF_ID_LO as u64, &mut intf));
        assert_eq!(u32::from_le_bytes(intf) & 0xff, 0x11);

        // 2. Request locality 0 and verify Granted + locAssigned.
        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_LOC_CTRL as u64, &1u32.to_le_bytes()));
        let mut loc_sts = [0u8; 4];
        assert!(tpm.mmio_read(TPM_CRB_BASE + REG_LOC_STS as u64, &mut loc_sts));
        assert_eq!(u32::from_le_bytes(loc_sts) & 0x01, 1);

        let mut loc_state = [0u8; 4];
        assert!(tpm.mmio_read(TPM_CRB_BASE + REG_LOC_STATE as u64, &mut loc_state));
        let ls = u32::from_le_bytes(loc_state);
        assert_ne!(ls & (1 << 7), 0); // tpmRegValidSts
        assert_ne!(ls & (1 << 1), 0); // locAssigned

        // 3. Transition Idle -> Ready via CRB_CTRL_REQ.cmdReady.
        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_CTRL_REQ as u64, &1u32.to_le_bytes()));
        let mut ctrl_sts = [0u8; 4];
        assert!(tpm.mmio_read(TPM_CRB_BASE + REG_CTRL_STS as u64, &mut ctrl_sts));
        assert_eq!(u32::from_le_bytes(ctrl_sts), 0); // Ready, no fatal error

        // 4. Write TPM2_Startup(CLEAR) command into CRB data buffer and trigger CRB_CTRL_START.
        let mut startup_cmd = [0u8; 12];
        startup_cmd[0..2].copy_from_slice(&0x8001u16.to_be_bytes());
        startup_cmd[2..6].copy_from_slice(&12u32.to_be_bytes());
        startup_cmd[6..10].copy_from_slice(&0x0000_0144u32.to_be_bytes()); // TPM2_CC_Startup
        startup_cmd[10..12].copy_from_slice(&0x0000u16.to_be_bytes()); // TPM_SU_CLEAR
        assert!(tpm.mmio_write(TPM_CRB_BASE + CRB_DATA_OFFSET as u64, &startup_cmd));
        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_CTRL_START as u64, &1u32.to_le_bytes()));

        // CRB_CTRL_START must clear to 0 and response must be TPM_RC_SUCCESS.
        let mut start_reg = [0u8; 4];
        assert!(tpm.mmio_read(TPM_CRB_BASE + REG_CTRL_START as u64, &mut start_reg));
        assert_eq!(u32::from_le_bytes(start_reg), 0);

        let mut resp = [0u8; 10];
        assert!(tpm.mmio_read(TPM_CRB_BASE + CRB_DATA_OFFSET as u64, &mut resp));
        assert_eq!(u16::from_be_bytes([resp[0], resp[1]]), 0x8001);
        assert_eq!(u32::from_be_bytes([resp[2], resp[3], resp[4], resp[5]]), 10);
        assert_eq!(u32::from_be_bytes([resp[6], resp[7], resp[8], resp[9]]), 0);
    }
}
