//! Finding one record in a growing JSONL transcript without reading all of it.
//!
//! A long session's transcript runs to hundreds of MB, and what is wanted from
//! it is one line near an end. Both searches take the byte range to look at, so
//! a caller that remembers how far it got reads only what was appended since.
//! Each answers with what it found and where the last complete line it knows of
//! ends: a line still being written is looked at, but begins the next range.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

const CHUNK: u64 = 64 * 1024;

/// The last line in `from..to` that `read` makes something of, searched
/// backwards from `to`. `from` must be the start of a line.
pub(super) fn last_record<T>(
    file: &mut File,
    from: u64,
    to: u64,
    read: impl Fn(&str) -> Option<T>,
) -> io::Result<(Option<T>, u64)> {
    let mut lines_end = None;
    let mut pos = to; // everything after this was read
    let mut cut: Vec<u8> = Vec::new(); // a line that begins before `pos`
    while pos > from {
        // As much again as the cut line has already, so that a line of many MB
        // isn't copied once per chunk.
        let start = pos.saturating_sub(CHUNK.max(cut.len() as u64)).max(from);
        let mut buf = vec![0; (pos - start) as usize];
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        buf.append(&mut cut);
        if lines_end.is_none() {
            lines_end = buf.iter().rposition(|b| *b == b'\n').map(|i| start + i as u64 + 1);
        }
        let whole = if start == from {
            &buf[..]
        } else {
            let first = buf.iter().position(|b| *b == b'\n').unwrap_or(buf.len());
            cut = buf[..first].to_vec();
            &buf[first..]
        };
        for line in whole.rsplit(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            if let Some(found) = read(&String::from_utf8_lossy(line)) {
                return Ok((Some(found), lines_end.unwrap_or(from)));
            }
        }
        pos = start;
    }
    Ok((None, lines_end.unwrap_or(from)))
}

/// The first line in `from..to` that `read` makes something of. `from` must be
/// the start of a line.
pub(super) fn first_record<T>(
    file: &mut File,
    from: u64,
    to: u64,
    read: impl Fn(&str) -> Option<T>,
) -> io::Result<(Option<T>, u64)> {
    file.seek(SeekFrom::Start(from))?;
    let mut lines = BufReader::with_capacity(CHUNK as usize, file.take(to.saturating_sub(from)));
    let mut lines_end = from;
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line)? > 0 {
        if line.ends_with(b"\n") {
            lines_end += line.len() as u64;
        }
        if let Some(found) = read(&String::from_utf8_lossy(&line)) {
            return Ok((Some(found), lines_end));
        }
        line.clear();
    }
    Ok((None, lines_end))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str, text: &str) -> (std::path::PathBuf, File) {
        let path = std::env::temp_dir().join(format!("asm-jsonl-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::write(&path, text).unwrap();
        let file = File::open(&path).unwrap();
        (path, file)
    }

    fn numbered(line: &str) -> Option<String> {
        line.trim_end().strip_prefix("hit ").map(str::to_string)
    }

    /// Lines around the chunk size and far over it, and every place a hit can
    /// be in relation to a chunk's edge.
    #[test]
    fn finds_the_last_and_the_first_wherever_the_chunks_are_cut() {
        let c = CHUNK as usize;
        for pad in [0, 1, 7, c - 8, c - 7, c - 6, c - 1, c, c + 1, 3 * c + 5, 40 * c] {
            let filler = format!("x{}\n", "y".repeat(pad));
            let text = format!("{filler}hit 1\n{filler}hit 2\n{filler}");
            let (path, mut f) = file("cut", &text);
            let end = text.len() as u64;
            assert_eq!(last_record(&mut f, 0, end, numbered).unwrap(), (Some("2".into()), end));
            let (first, at) = first_record(&mut f, 0, end, numbered).unwrap();
            assert_eq!((first.as_deref(), at), (Some("1"), filler.len() as u64 + 6));
            // From behind the first hit on, there is only the second.
            assert_eq!(first_record(&mut f, at, end, numbered).unwrap().0.as_deref(), Some("2"));
            // Nothing in the last filler.
            let after = end - filler.len() as u64;
            assert_eq!(last_record(&mut f, after, end, numbered).unwrap(), (None, end));
            assert_eq!(first_record(&mut f, after, end, numbered).unwrap(), (None, end));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_line_still_being_written_is_read_again_next_time() {
        let (path, mut f) = file("open", "hit 1\nhit 2");
        // It counts when it can be read already, but the next look starts at it.
        assert_eq!(last_record(&mut f, 0, 11, numbered).unwrap(), (Some("2".into()), 6));
        assert_eq!(last_record(&mut f, 6, 11, numbered).unwrap(), (Some("2".into()), 6));
        assert_eq!(first_record(&mut f, 0, 11, |_| None::<()>).unwrap(), (None, 6));
        assert_eq!(last_record(&mut f, 11, 11, numbered).unwrap(), (None, 11));
        std::fs::remove_file(path).unwrap();
    }
}
