//! Serial console log tailing and live streaming over `serial.sock`.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use crate::error::{Error, Result};
use crate::paths::RuntimePaths;

/// Return whether the VM's serial console socket exists.
pub fn is_serial_ready(runtime: &RuntimePaths) -> bool {
    runtime.serial_socket().exists()
}

/// Read the last `tail_lines` lines from the VM's `serial.log`.
///
/// If `tail_lines` is `None`, returns the entire log. If the log does not
/// exist yet, returns an empty string.
pub fn read_serial_log(runtime: &RuntimePaths, tail_lines: Option<usize>) -> Result<String> {
    let path = runtime.serial_log_file();
    if !path.exists() {
        return Ok(String::new());
    }
    let content = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
    match tail_lines {
        None => Ok(content),
        Some(0) => Ok(String::new()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::StorageLayout;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn read_serial_log_supports_full_and_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

        assert_eq!(read_serial_log(&rt, None).unwrap(), "");
        fs::write(rt.serial_log_file(), "line1\nline2\nline3\nline4\n").unwrap();

        assert_eq!(read_serial_log(&rt, Some(2)).unwrap(), "line3\nline4\n");
        assert_eq!(read_serial_log(&rt, Some(0)).unwrap(), "");
        assert_eq!(
            read_serial_log(&rt, None).unwrap(),
            "line1\nline2\nline3\nline4\n"
        );
    }

    #[test]
    fn follow_serial_streams_bytes_from_unix_socket() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = StorageLayout::with_roots(tmp.path().join("data"), tmp.path().join("state"));
        let rt = layout.ensure_runtime_dir("demo").unwrap();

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
}
