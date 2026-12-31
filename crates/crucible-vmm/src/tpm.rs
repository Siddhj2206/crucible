//! TPM 2.0 Command Response Buffer (CRB) MMIO device (`0xFED4_0000..0xFED4_5000`)
//! backed by a supervised `swtpm` emulator over Unix control/data sockets.

use std::io::{self, IoSlice, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;

use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};

use crate::error::{Result, VmmError};

pub const TPM_CRB_BASE: u64 = 0xfed4_0000;
pub const TPM_CRB_SIZE: u64 = 0x5000;
pub const TPM_CRB_CTRL_AREA_ADDR: u64 = TPM_CRB_BASE + 0x40;

const LOCALITY_SIZE: u64 = 0x1000;
const NUM_LOCALITIES: u8 = 5;
const CRB_DATA_OFFSET: usize = 0x80;
const CRB_DATA_SIZE: usize = 0x0f80;
const TPM2_HEADER_SIZE: usize = 10;

const REG_LOC_STATE: usize = 0x00;
const REG_LOC_CTRL: usize = 0x08;
const REG_LOC_STS: usize = 0x0c;
const REG_INTF_ID_LO: usize = 0x30;
const REG_INTF_ID_HI: usize = 0x34;
const REG_CTRL_REQ: usize = 0x40;
const REG_CTRL_STS: usize = 0x44;
const REG_CTRL_CANCEL: usize = 0x48;
const REG_CTRL_START: usize = 0x4c;
const REG_INT_ENABLE: usize = 0x50;
const REG_INT_STS: usize = 0x54;
const REG_CTRL_CMD_SIZE: usize = 0x58;
const REG_CTRL_CMD_LADDR: usize = 0x5c;
const REG_CTRL_RSP_SIZE: usize = 0x64;
const REG_CTRL_RSP_ADDR_LO: usize = 0x68;

const CRB_INTF_ID_LO_VAL: u32 = 1 | (1 << 4) | (3 << 11) | (1 << 14) | (1 << 17) | (1 << 19);
const CRB_INTF_ID_HI_VAL: u32 = 0x0000_1014;

const PTM_GET_CAPABILITY: u32 = 0x01;
const PTM_INIT: u32 = 0x02;
const PTM_SHUTDOWN: u32 = 0x03;
const PTM_STOP: u32 = 0x0e;
const PTM_SET_DATAFD: u32 = 0x10;
const PTM_SET_BUFFERSIZE: u32 = 0x11;

pub trait TpmBackend: Send {
    fn execute(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>>;
    fn shutdown(&mut self) {}
    fn set_shutdown_on_drop(&mut self, _enabled: bool) {}
}

pub struct SwtpmBackend {
    ctrl: UnixStream,
    data: UnixStream,
    shutdown_on_drop: bool,
}

impl SwtpmBackend {
    pub fn connect(ctrl_socket: &Path) -> Result<Self> {
        let mut ctrl = UnixStream::connect(ctrl_socket).map_err(|e| {
            VmmError::Config(format!(
                "failed to connect to swtpm control socket {}: {e}",
                ctrl_socket.display()
            ))
        })?;
        let timeout = Some(std::time::Duration::from_secs(5));
        ctrl.set_read_timeout(timeout)?;
        ctrl.set_write_timeout(timeout)?;
        ctrl.write_all(&PTM_GET_CAPABILITY.to_be_bytes())?;
        ctrl.read_exact(&mut [0u8; 8])?;

        // swtpm survives a guest reset. It rejects buffer negotiation while the
        // previous TPM instance is still initialized. STOP keeps the helper alive.
        ctrl.write_all(&PTM_STOP.to_be_bytes())?;
        check_ptm_res(&mut ctrl, "PTM_STOP", 4)?;

        let (data_host, data_swtpm) = UnixStream::pair()?;
        send_cmd_with_fd(&ctrl, PTM_SET_DATAFD, &data_swtpm)?;
        drop(data_swtpm);
        check_ptm_res(&mut ctrl, "PTM_SET_DATAFD", 4)?;

        ptm_cmd(&mut ctrl, PTM_SET_BUFFERSIZE, CRB_DATA_SIZE as u32)?;
        check_ptm_res(&mut ctrl, "PTM_SET_BUFFERSIZE", 16)?;

        ptm_cmd(&mut ctrl, PTM_INIT, 0)?;
        check_ptm_res(&mut ctrl, "PTM_INIT", 4)?;

        Ok(Self {
            ctrl,
            data: data_host,
            shutdown_on_drop: true,
        })
    }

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
        if !(TPM2_HEADER_SIZE..=CRB_DATA_SIZE).contains(&resp_size) {
            if resp_size > CRB_DATA_SIZE && resp_size - TPM2_HEADER_SIZE <= 64 * 1024 {
                let _ = self
                    .data
                    .read_exact(&mut vec![0u8; resp_size - TPM2_HEADER_SIZE]);
            }
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid TPM 2.0 response size: {resp_size}"),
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
        if self.shutdown_on_drop {
            let _ = self.ctrl.write_all(&PTM_SHUTDOWN.to_be_bytes());
            let _ = self.ctrl.read_exact(&mut [0u8; 4]);
        }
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

fn ptm_cmd(ctrl: &mut UnixStream, cmd: u32, arg: u32) -> io::Result<()> {
    let mut req = [0u8; 8];
    req[0..4].copy_from_slice(&cmd.to_be_bytes());
    req[4..8].copy_from_slice(&arg.to_be_bytes());
    ctrl.write_all(&req)
}

fn check_ptm_res(ctrl: &mut UnixStream, name: &str, resp_len: usize) -> Result<()> {
    let mut buf = [0u8; 16];
    // A failure response contains only the result word.
    ctrl.read_exact(&mut buf[..4])?;
    let res = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if res != 0 {
        return Err(VmmError::Config(format!(
            "swtpm {name} failed with status {res:#x}"
        )));
    }
    ctrl.read_exact(&mut buf[4..resp_len])?;
    Ok(())
}

fn send_cmd_with_fd(ctrl: &UnixStream, cmd: u32, fd: &impl AsFd) -> io::Result<()> {
    let payload = cmd.to_be_bytes();
    let iov = [IoSlice::new(&payload)];
    let mut cmsg_space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut anc = SendAncillaryBuffer::new(&mut cmsg_space);
    let fds = [fd.as_fd()];
    if !anc.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(io::Error::other("failed to encode SCM_RIGHTS cmsg"));
    }
    sendmsg(ctrl, &iov, &mut anc, SendFlags::empty())
        .map(|_| ())
        .map_err(io::Error::from)
}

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
    pub fn connect_swtpm(ctrl_socket: &Path) -> Result<Self> {
        Ok(Self::with_backend(Box::new(SwtpmBackend::connect(
            ctrl_socket,
        )?)))
    }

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

    pub fn set_shutdown_on_drop(&mut self, enabled: bool) {
        self.backend.set_shutdown_on_drop(enabled);
    }

    pub fn mmio_read(&self, addr: u64, out: &mut [u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let rel = addr - TPM_CRB_BASE;
        let (loc, off) = ((rel / LOCALITY_SIZE) as u8, (rel % LOCALITY_SIZE) as usize);
        if off >= CRB_DATA_OFFSET {
            let d = off - CRB_DATA_OFFSET;
            for (i, dst) in out.iter_mut().enumerate() {
                *dst = self.data_buf.get(d + i).copied().unwrap_or(0xff);
            }
            return true;
        }
        let mut cursor = 0;
        while cursor < out.len() {
            let cur = off + cursor;
            let b = self.read_reg32(loc, cur & !3).to_le_bytes();
            let take = (4 - (cur & 3)).min(out.len() - cursor);
            out[cursor..cursor + take].copy_from_slice(&b[cur & 3..(cur & 3) + take]);
            cursor += take;
        }
        true
    }

    pub fn mmio_write(&mut self, addr: u64, input: &[u8]) -> bool {
        if !self.contains(addr) {
            return false;
        }
        let rel = addr - TPM_CRB_BASE;
        let (loc, off) = ((rel / LOCALITY_SIZE) as u8, (rel % LOCALITY_SIZE) as usize);
        if off >= CRB_DATA_OFFSET {
            if self.active_locality == Some(loc) {
                let d = off - CRB_DATA_OFFSET;
                for (i, &src) in input.iter().enumerate() {
                    if let Some(dst) = self.data_buf.get_mut(d + i) {
                        *dst = src;
                    }
                }
            }
            return true;
        }
        let mut val = 0u32;
        for (i, &b) in input.iter().take(4 - (off & 3)).enumerate() {
            val |= u32::from(b) << (((off & 3) + i) * 8);
        }
        let owned = self.active_locality == Some(loc);
        match off & !3 {
            REG_LOC_CTRL => {
                if (val & 0x01) != 0
                    && loc < NUM_LOCALITIES
                    && (self.active_locality.is_none() || owned)
                {
                    self.active_locality = Some(loc);
                } else if (val & 0x02) != 0 && owned {
                    self.active_locality = None;
                } else if (val & 0x04) != 0
                    && loc < NUM_LOCALITIES
                    && self.active_locality.is_none_or(|cur| loc > cur)
                {
                    self.active_locality = Some(loc);
                }
            }
            REG_CTRL_REQ if owned => {
                if (val & 0x01) != 0 {
                    self.tpm_idle = false;
                } else if (val & 0x02) != 0 {
                    self.tpm_idle = true;
                }
                self.ctrl_req = 0;
            }
            REG_CTRL_CANCEL if owned => self.ctrl_cancel = val & 0x01,
            REG_CTRL_START if owned && (val & 0x01) != 0 && !self.tpm_idle => {
                self.ctrl_start = 1;
                self.execute_crb_command();
                self.ctrl_start = 0;
            }
            REG_INT_ENABLE if owned => self.int_enable = val,
            REG_INT_STS if owned => self.int_sts &= !val,
            _ => {}
        }
        true
    }

    fn read_reg32(&self, loc: u8, reg_base: usize) -> u32 {
        match reg_base {
            REG_LOC_STATE => {
                let mut v = (1u32 << 7) | 1;
                if let Some(active) = self.active_locality {
                    v |= (1 << 1) | (u32::from(active & 7) << 2);
                }
                v
            }
            REG_LOC_STS => u32::from(self.active_locality == Some(loc)),
            REG_INTF_ID_LO => CRB_INTF_ID_LO_VAL,
            REG_INTF_ID_HI => CRB_INTF_ID_HI_VAL,
            REG_CTRL_REQ => self.ctrl_req,
            REG_CTRL_STS => u32::from(self.tpm_fatal_error) | (u32::from(self.tpm_idle) << 1),
            REG_CTRL_CANCEL => self.ctrl_cancel,
            REG_CTRL_START => self.ctrl_start,
            REG_INT_ENABLE => self.int_enable,
            REG_INT_STS => self.int_sts,
            REG_CTRL_CMD_SIZE | REG_CTRL_RSP_SIZE => CRB_DATA_SIZE as u32,
            REG_CTRL_CMD_LADDR | REG_CTRL_RSP_ADDR_LO => (TPM_CRB_BASE as u32) + 0x80,
            _ => 0,
        }
    }

    fn execute_crb_command(&mut self) {
        let d = &self.data_buf;
        let param_size = u32::from_be_bytes([d[2], d[3], d[4], d[5]]) as usize;
        if !(TPM2_HEADER_SIZE..=CRB_DATA_SIZE).contains(&param_size) {
            self.write_tpm_error(0x0101);
            return;
        }
        let cmd = self.data_buf[..param_size].to_vec();
        match self.backend.execute(&cmd) {
            Ok(resp) if (TPM2_HEADER_SIZE..=CRB_DATA_SIZE).contains(&resp.len()) => {
                self.data_buf[..resp.len()].copy_from_slice(&resp);
            }
            _ => {
                self.tpm_fatal_error = true;
                self.write_tpm_error(0x0101);
            }
        }
    }

    fn write_tpm_error(&mut self, rc: u32) {
        self.data_buf[0..2].copy_from_slice(&0x8001u16.to_be_bytes());
        self.data_buf[2..6].copy_from_slice(&10u32.to_be_bytes());
        self.data_buf[6..10].copy_from_slice(&rc.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ptm_error_does_not_require_success_payload() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        client
            .set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        server.write_all(&10u32.to_be_bytes()).unwrap();
        let err = check_ptm_res(&mut client, "PTM_SET_BUFFERSIZE", 16).unwrap_err();
        assert!(err.to_string().contains("0xa"), "{err}");
    }

    struct MockTpmBackend;
    impl TpmBackend for MockTpmBackend {
        fn execute(&mut self, cmd: &[u8]) -> io::Result<Vec<u8>> {
            assert!(cmd.len() >= TPM2_HEADER_SIZE);
            Ok([0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0].to_vec())
        }
    }

    #[test]
    fn crb_locality_ready_and_command_roundtrip() {
        let mut tpm = TpmCrb::with_backend(Box::new(MockTpmBackend));
        let rd32 = |tpm: &TpmCrb, reg: usize| {
            let mut b = [0u8; 4];
            assert!(tpm.mmio_read(TPM_CRB_BASE + reg as u64, &mut b));
            u32::from_le_bytes(b)
        };
        assert_eq!(rd32(&tpm, REG_INTF_ID_LO) & 0xff, 0x11);
        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_LOC_CTRL as u64, &1u32.to_le_bytes()));
        assert_eq!(rd32(&tpm, REG_LOC_STS) & 1, 1);
        assert_eq!(
            rd32(&tpm, REG_LOC_STATE) & ((1 << 7) | (1 << 1)),
            (1 << 7) | (1 << 1)
        );

        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_CTRL_REQ as u64, &1u32.to_le_bytes()));
        assert_eq!(rd32(&tpm, REG_CTRL_STS), 0);

        let cmd = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
        assert!(tpm.mmio_write(TPM_CRB_BASE + CRB_DATA_OFFSET as u64, &cmd));
        assert!(tpm.mmio_write(TPM_CRB_BASE + REG_CTRL_START as u64, &1u32.to_le_bytes()));
        assert_eq!(rd32(&tpm, REG_CTRL_START), 0);

        let mut resp = [0u8; 10];
        assert!(tpm.mmio_read(TPM_CRB_BASE + CRB_DATA_OFFSET as u64, &mut resp));
        assert_eq!(resp, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0, 0]);
    }
}
