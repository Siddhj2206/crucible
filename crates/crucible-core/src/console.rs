//! Serial console log tailing and live streaming over `serial.sock`.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;

use crate::error::{Error, Result};
use crate::paths::RuntimePaths;

/// Maximum bytes read from the tail of `serial.log` when `--tail` is used so
/// long-running VMs never exhaust memory.
const MAX_TAIL_WINDOW_BYTES: u64 = 256 * 1024;

/// Default maximum buffered bytes for a single newline-free serial line before
/// emitting a bounded partial line.
pub const DEFAULT_MAX_LINE_BYTES: usize = 4096;

/// Bounded line-splitter for streaming serial output without unbounded memory
/// growth when a guest emits continuous newline-free bytes.
#[derive(Debug, Clone)]
pub struct BoundedLineBuffer {
    pending: String,
    max_bytes: usize,
}

impl Default for BoundedLineBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_LINE_BYTES)
    }
}

impl BoundedLineBuffer {
    /// Create a bounded line buffer capping pending partial lines at `max_bytes`.
    pub fn new(max_bytes: usize) -> Self {
        Self {
            pending: String::new(),
            max_bytes: max_bytes.max(1),
        }
    }

    /// Push a chunk of UTF-8 text and return all complete (or size-bounded) lines.
    pub fn push(&mut self, chunk: &str) -> Vec<String> {
        self.pending.push_str(chunk);
        let mut ready = Vec::new();
        while let Some(pos) = self.pending.find('\n') {
            let line = self.pending[..pos].trim_end_matches('\r').to_owned();
            self.pending.drain(..=pos);
            ready.push(line);
        }
        while self.pending.len() > self.max_bytes {
            let mut split_at = self.max_bytes;
            while split_at > 0 && !self.pending.is_char_boundary(split_at) {
                split_at -= 1;
            }
            if split_at == 0 {
                break;
            }
            let part = self.pending[..split_at].to_owned();
            self.pending.drain(..split_at);
            ready.push(part);
        }
        ready
    }

    /// Flush any remaining partial line at EOF.
    pub fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.pending))
        }
    }
}

/// Return whether the VM's serial console Unix socket exists and is a socket.
pub fn is_serial_ready(runtime: &RuntimePaths) -> bool {
    fs::metadata(runtime.serial_socket())
        .map(|meta| meta.file_type().is_socket())
        .unwrap_or(false)
}

/// Read the last `tail_lines` lines from the VM's `serial.log` (lossy UTF-8 so
/// binary/ANSI serial bytes never error).
///
/// If `tail_lines` is `None`, reads up to the full log. If the log does not
/// exist yet, returns an empty string.
pub fn read_serial_log(runtime: &RuntimePaths, tail_lines: Option<usize>) -> Result<String> {
    let path = runtime.serial_log_file();
    if !path.exists() {
        return Ok(String::new());
    }
    if tail_lines == Some(0) {
        return Ok(String::new());
    }

    let mut file = File::open(&path).map_err(|e| Error::io(&path, e))?;
    let len = file.metadata().map_err(|e| Error::io(&path, e))?.len();

    let mut bytes = Vec::new();
    if tail_lines.is_some() && len > MAX_TAIL_WINDOW_BYTES {
        file.seek(SeekFrom::End(-(MAX_TAIL_WINDOW_BYTES as i64)))
            .map_err(|e| Error::io(&path, e))?;
    }
    file.read_to_end(&mut bytes)
        .map_err(|e| Error::io(&path, e))?;

    let content = String::from_utf8_lossy(&bytes);
    match tail_lines {
        None => Ok(content.into_owned()),
        Some(n) => {
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(n);
            let mut out = lines[start..].join("\n");
            if !out.is_empty() && content.ends_with('\n') {
                out.push('\n');
            }
            Ok(out)
        }
    }
}

/// Connect to `serial.sock` and stream live serial output to `writer` until
/// the VM closes the socket.
pub fn follow_serial<W: Write>(runtime: &RuntimePaths, writer: &mut W) -> Result<()> {
    let sock_path = runtime.serial_socket();
    let mut stream = UnixStream::connect(&sock_path).map_err(|e| Error::io(&sock_path, e))?;
    let mut buf = [0u8; 4096];

    loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| Error::io(&sock_path, e))?;
        if n == 0 {
            break;
        }
        writer
            .write_all(&buf[..n])
            .map_err(|e| Error::io(&sock_path, e))?;
        writer.flush().map_err(|e| Error::io(&sock_path, e))?;
    }

    Ok(())
}

/// Connect to `serial.sock` and invoke `on_chunk` for each received chunk
/// (used by `--follow --json` NDJSON streaming).
pub fn follow_serial_chunks<F>(runtime: &RuntimePaths, mut on_chunk: F) -> Result<()>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let sock_path = runtime.serial_socket();
    let mut stream = UnixStream::connect(&sock_path).map_err(|e| Error::io(&sock_path, e))?;
    let mut buf = [0u8; 4096];

    loop {
        let n = stream
            .read(&mut buf)
            .map_err(|e| Error::io(&sock_path, e))?;
        if n == 0 {
            break;
        }
        on_chunk(&buf[..n])?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::StorageLayout;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn read_serial_log_supports_full_tail_and_non_utf8_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

        assert_eq!(read_serial_log(&rt, None).unwrap(), "");
        fs::write(rt.serial_log_file(), b"line1\nline2\n\xffbad\nline4\n").unwrap();

        let tail2 = read_serial_log(&rt, Some(2)).unwrap();
        assert!(tail2.ends_with("line4\n"));
        assert_eq!(read_serial_log(&rt, Some(0)).unwrap(), "");
    }

    #[test]
    fn follow_serial_streams_bytes_from_unix_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

        assert!(!is_serial_ready(&rt));
        let listener = UnixListener::bind(rt.serial_socket()).unwrap();
        assert!(is_serial_ready(&rt));

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"booting kernel...\nlogin: ").unwrap();
        });

        let mut captured = Vec::new();
        follow_serial(&rt, &mut captured).unwrap();
        server.join().unwrap();

        assert_eq!(
            String::from_utf8(captured).unwrap(),
            "booting kernel...\nlogin: "
        );
    }

    #[test]
    fn bounded_line_buffer_flushes_newline_free_output() {
        let mut buf = BoundedLineBuffer::new(1024);
        let blob = "x".repeat(1024 * 2 + 128);
        let lines = buf.push(&blob);
        assert_eq!(lines.len(), 2);
        assert_eq!(buf.finish().as_deref().map(str::len), Some(128));
        assert!(buf.finish().is_none());
    }
}
