//! Reading the end of files that grow, transcripts and logs that reach several MB, without
//! reading them whole.

use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::time::SystemTime;

/// What a cache compares to decide whether a file changed since it was last read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub len: u64,
    pub modified: SystemTime,
}

impl Stamp {
    pub fn of(meta: &Metadata) -> io::Result<Self> {
        Ok(Self {
            len: meta.len(),
            modified: meta.modified()?,
        })
    }
}

pub fn stamp(path: &Path) -> io::Result<Stamp> {
    Stamp::of(&fs::metadata(path)?)
}

/// Calls `f` on each complete line from the last one backwards, until it breaks or `max_bytes`
/// from the end have been read. Returns whether `f` broke, so a caller can tell "not found in
/// the window" from "found". A trailing line with no newline is still being written and is
/// skipped. Invalid UTF-8 is replaced, never an error, since a log may hold anything.
pub fn rev_lines(
    path: &Path,
    max_bytes: u64,
    f: impl FnMut(&str) -> ControlFlow<()>,
) -> io::Result<bool> {
    rev_lines_of(&mut File::open(path)?, max_bytes, f)
}

/// [`rev_lines`] of a file already open, for a caller that checked what it opened.
pub fn rev_lines_of(
    file: &mut File,
    max_bytes: u64,
    f: impl FnMut(&str) -> ControlFlow<()>,
) -> io::Result<bool> {
    let len = file.metadata()?.len();
    rev_lines_in(file, len, max_bytes, f)
}

/// [`rev_lines`] over the first `len` bytes of `source`. The window is read in one go: reading
/// it in blocks copied the part of a long line seen so far once per block, which made one
/// line of several MB cost hundreds of MB of copying.
fn rev_lines_in(
    source: &mut (impl Read + Seek),
    len: u64,
    max_bytes: u64,
    mut f: impl FnMut(&str) -> ControlFlow<()>,
) -> io::Result<bool> {
    let floor = len.saturating_sub(max_bytes);
    let mut window = vec![0; usize::try_from(len - floor).map_err(io::Error::other)?];
    source.seek(SeekFrom::Start(floor))?;
    source.read_exact(&mut window)?;

    // The bytes after the last newline are a line still being written.
    let Some(mut end) = window.iter().rposition(|&b| b == b'\n') else {
        return Ok(false);
    };
    while let Some(nl) = window[..end].iter().rposition(|&b| b == b'\n') {
        if f(&String::from_utf8_lossy(&window[nl + 1..end])).is_break() {
            return Ok(true);
        }
        end = nl;
    }
    // What is left is the first line of the file, or a piece of a line the window starts in.
    Ok(floor == 0 && f(&String::from_utf8_lossy(&window[..end])).is_break())
}

/// Calls `f` on each complete line from the start, until it breaks or `max_bytes` were read.
pub fn lines(
    path: &Path,
    max_bytes: u64,
    f: impl FnMut(&str) -> ControlFlow<()>,
) -> io::Result<bool> {
    lines_of(File::open(path)?, max_bytes, f)
}

/// [`lines`] of a file already open, from where it stands.
pub fn lines_of(
    file: impl Read,
    max_bytes: u64,
    mut f: impl FnMut(&str) -> ControlFlow<()>,
) -> io::Result<bool> {
    let mut reader = BufReader::new(file.take(max_bytes));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 || buf.last() != Some(&b'\n') {
            return Ok(false);
        }
        buf.pop();
        if let ControlFlow::Break(()) = f(&String::from_utf8_lossy(&buf)) {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn file(content: &[u8]) -> tempfile::NamedTempFile {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        f.write_all(content).unwrap();
        f
    }

    fn all_rev(path: &Path, max: u64) -> Vec<String> {
        let mut out = Vec::new();
        rev_lines(path, max, |l| {
            out.push(l.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        out
    }

    #[test]
    fn reads_backwards_and_skips_the_line_being_written() {
        let f = file(b"one\ntwo\nthree\nhalf");
        assert_eq!(all_rev(f.path(), u64::MAX), ["three", "two", "one"]);
    }

    #[test]
    fn a_complete_last_line_is_read() {
        let f = file(b"one\ntwo\n");
        assert_eq!(all_rev(f.path(), u64::MAX), ["two", "one"]);
    }

    #[test]
    fn a_long_line_stays_whole() {
        let long = "x".repeat(64 * 1024 + 10);
        let content = format!("first\n{long}\nlast\n");
        let f = file(content.as_bytes());
        assert_eq!(
            all_rev(f.path(), u64::MAX),
            vec!["last", long.as_str(), "first"]
        );
    }

    #[test]
    fn the_window_cuts_older_lines() {
        let f = file(b"aaaa\nbbbb\ncccc\n");
        // The window holds "bbbb\ncccc\n" and a stray "\n" before it, so "aaaa" is never seen
        // and "bbbb" is complete.
        assert_eq!(all_rev(f.path(), 11), ["cccc", "bbbb"]);
        // A window that starts inside a line drops that line rather than return a piece of it.
        assert_eq!(all_rev(f.path(), 8), ["cccc"]);
    }

    #[test]
    fn stops_when_asked_and_says_so() {
        let f = file(b"a\nb\nc\n");
        let mut seen = Vec::new();
        let broke = rev_lines(f.path(), u64::MAX, |l| {
            seen.push(l.to_string());
            if l == "b" {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap();
        assert!(broke);
        assert_eq!(seen, ["c", "b"]);
    }

    #[test]
    fn empty_file_has_no_lines() {
        let f = file(b"");
        assert!(all_rev(f.path(), u64::MAX).is_empty());
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        let f = file(b"ok\n\xff\xfe\n");
        assert_eq!(all_rev(f.path(), u64::MAX), ["\u{fffd}\u{fffd}", "ok"]);
    }

    #[test]
    fn forward_lines_stop_and_skip_the_partial_tail() {
        let f = file(b"a\nb\npartial");
        let mut seen = Vec::new();
        let broke = lines(f.path(), u64::MAX, |l| {
            seen.push(l.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert!(!broke);
        assert_eq!(seen, ["a", "b"]);
    }

    #[test]
    fn stamp_changes_when_the_file_grows() {
        let mut f = file(b"a\n");
        let before = stamp(f.path()).unwrap();
        f.write_all(b"b\n").unwrap();
        assert_ne!(stamp(f.path()).unwrap(), before);
    }

    #[test]
    fn a_missing_file_is_an_error() {
        assert!(
            rev_lines(Path::new("/nonexistent/pitwall"), 10, |_| {
                ControlFlow::Continue(())
            })
            .is_err()
        );
    }

    /// Counts the reads a source is asked for.
    struct Counted<R> {
        inner: R,
        reads: usize,
    }

    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.inner.read(buf)
        }
    }

    impl<R: Seek> Seek for Counted<R> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn the_window_is_read_once_however_long_its_lines() {
        let line = "x".repeat(8 * 1024 * 1024);
        let content = format!("first\n{line}\nlast\n");
        let len = content.len() as u64;
        let mut source = Counted {
            inner: io::Cursor::new(content.into_bytes()),
            reads: 0,
        };
        let mut seen = Vec::new();
        rev_lines_in(&mut source, len, u64::MAX, |l| {
            seen.push(l.len());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(seen, [4, line.len(), 5]);
        assert_eq!(source.reads, 1);
    }
}
