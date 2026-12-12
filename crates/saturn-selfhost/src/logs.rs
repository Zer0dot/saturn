//! Console logs for native and VM launches.

use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

pub fn rotate_prev_log(path: &Path) {
    let _ = fs::rename(path, path.with_extension("log.1"));
}

pub fn tail(path: &Path, lines: usize, follow: bool) -> io::Result<()> {
    let mut cursor = Cursor::default();
    let mut out = io::stdout().lock();
    match cursor.read(path, Some(lines)) {
        Ok(body) => {
            for line in body.lines() {
                writeln!(out, "{line}")?;
            }
        }
        Err(_) => writeln!(out, "no log yet at {}", path.display())?,
    }
    if !follow {
        return Ok(());
    }
    loop {
        std::thread::sleep(Duration::from_millis(300));
        // The file can be absent between boots or end mid-UTF-8 character.
        if let Ok(body) = cursor.read(path, None) {
            if !body.is_empty() {
                out.write_all(body.as_bytes())?;
                out.flush()?;
            }
        }
    }
}

#[derive(Default)]
struct Cursor {
    file_id: Option<(u64, u64)>,
    offset: u64,
}

impl Cursor {
    fn read(&mut self, path: &Path, lines: Option<usize>) -> io::Result<String> {
        let mut file = File::open(path).inspect_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                self.file_id = None;
            }
        })?;
        let snapshot = file.metadata()?;
        self.read_snapshot(&mut file, &snapshot, lines)
    }

    fn read_snapshot(
        &mut self,
        file: &mut File,
        snapshot: &Metadata,
        lines: Option<usize>,
    ) -> io::Result<String> {
        let id = (snapshot.dev(), snapshot.ino());
        let end = snapshot.len();
        let start = match lines {
            Some(n) => tail_start(file, end, n)?,
            None if self.file_id == Some(id) && self.offset <= end => self.offset,
            None => 0,
        };
        let mut body = String::new();
        if start < end {
            file.seek(SeekFrom::Start(start))?;
            // Leave concurrent appends for the next poll, not both polls.
            file.take(end - start).read_to_string(&mut body)?;
        }
        self.file_id = Some(id);
        self.offset = start + body.len() as u64;
        Ok(body)
    }
}

fn tail_start(file: &mut (impl Read + Seek), end: u64, mut lines: usize) -> io::Result<u64> {
    if lines == 0 {
        return Ok(end);
    }
    // A final newline terminates the last line; it doesn't start another.
    let mut pos = end.saturating_sub(1);
    let mut buf = [0; 8192];
    while pos > 0 {
        let start = pos.saturating_sub(buf.len() as u64);
        let chunk = &mut buf[..(pos - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(chunk)?;
        for (i, byte) in chunk.iter().enumerate().rev() {
            if *byte == b'\n' {
                lines -= 1;
                if lines == 0 {
                    return Ok(start + i as u64 + 1);
                }
            }
        }
        pos = start;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Log(std::path::PathBuf);

    impl Log {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU32, Ordering};
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "saturn-log-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            Self(dir.join("vm.log"))
        }
    }

    impl Drop for Log {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
            let _ = fs::remove_file(self.0.with_extension("log.1"));
            let _ = fs::remove_dir(self.0.parent().unwrap());
        }
    }

    #[test]
    fn trailing_window_matches_lines_across_chunk_boundaries() {
        for n in [0, 1, 2, 8191, 8192, 8193, 17000] {
            for suffix in ["", "\n", "\r\n", "\n\n", "🌗"] {
                let text = format!("first\n{}{}", "s".repeat(n), suffix);
                let all: Vec<_> = text.lines().collect();
                for count in [0, 1, 2, usize::MAX] {
                    let mut file = io::Cursor::new(text.as_bytes());
                    let start = tail_start(&mut file, text.len() as u64, count).unwrap();
                    let got: Vec<_> = text[start as usize..].lines().collect();
                    assert_eq!(got, all[all.len().saturating_sub(count)..]);
                }
            }
        }
    }

    #[test]
    fn tail_ignores_unreadable_lines_before_the_window() {
        let log = Log::new();
        let mut cursor = Cursor::default();
        assert!(cursor.read(&log.0, Some(1)).is_err());
        fs::write(&log.0, b"").unwrap();
        assert_eq!(cursor.read(&log.0, Some(1)).unwrap(), "");
        fs::write(&log.0, b"\xff\nlast\n").unwrap();
        assert_eq!(cursor.read(&log.0, Some(1)).unwrap(), "last\n");
    }

    #[test]
    fn follow_restarts_on_rotation_even_when_the_new_file_is_larger() {
        let log = Log::new();
        let mut cursor = Cursor::default();
        rotate_prev_log(&log.0);
        fs::write(&log.0, "boot one").unwrap();
        assert_eq!(cursor.read(&log.0, Some(1)).unwrap(), "boot one");
        rotate_prev_log(&log.0);
        assert!(!log.0.exists());
        assert_eq!(
            fs::read_to_string(log.0.with_extension("log.1")).unwrap(),
            "boot one"
        );
        fs::write(&log.0, "new boot\nready\n").unwrap();
        assert_eq!(cursor.read(&log.0, None).unwrap(), "new boot\nready\n");
        fs::write(&log.0, "short").unwrap();
        assert_eq!(cursor.read(&log.0, None).unwrap(), "short");
    }

    #[test]
    fn follow_emits_concurrent_appends_once_and_retries_split_utf8() {
        let log = Log::new();
        let mut cursor = Cursor::default();
        fs::write(&log.0, "earlier\n").unwrap();
        assert_eq!(cursor.read(&log.0, Some(0)).unwrap(), "");
        let mut writer = File::options().append(true).open(&log.0).unwrap();
        writer.write_all(b"first\n").unwrap();
        let mut file = File::open(&log.0).unwrap();
        let snapshot = file.metadata().unwrap();
        writer.write_all(b"second\n").unwrap();
        assert_eq!(
            cursor.read_snapshot(&mut file, &snapshot, None).unwrap(),
            "first\n"
        );
        assert_eq!(cursor.read(&log.0, None).unwrap(), "second\n");
        writer.write_all(&[0xc3]).unwrap();
        assert!(cursor.read(&log.0, None).is_err());
        writer.write_all(&[0xa9]).unwrap();
        assert_eq!(cursor.read(&log.0, None).unwrap(), "é");
        assert_eq!(cursor.read(&log.0, None).unwrap(), "");
    }
}
