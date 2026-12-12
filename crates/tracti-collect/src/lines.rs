//! Incremental reading of append-only JSONL files, and whole reads of
//! zstd-compressed ones.

use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

/// Call `f` with every complete line from `offset` on (without the trailing
/// newline) and return the offset just past the last complete line. A
/// trailing partial line (still being written) is left for the next pass.
pub fn for_each_line(path: &Path, offset: u64, mut f: impl FnMut(&[u8])) -> std::io::Result<u64> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    // A file that shrank was replaced or truncated: callers detect that via
    // metadata and restart at 0, but never seek past the end here.
    let start = offset.min(len);
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(1 << 20, file);
    let mut pos = start;
    let mut buf = Vec::with_capacity(64 * 1024);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 || buf.last() != Some(&b'\n') {
            break;
        }
        pos += n as u64;
        let line = &buf[..buf.len() - 1];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() {
            f(line);
        }
    }
    Ok(pos)
}

/// Call `f` with every line of a zstd-compressed JSONL file (without the
/// trailing newline) and return the file's compressed size.
///
/// A compressed file is finished (Codex compresses rollouts once they are
/// done), so it is read whole, including a last line without a newline. The
/// returned size becomes the scan cursor: the engine compares it with the
/// file's size, so an unchanged file is skipped on later passes and a
/// rewritten one is read again from the start.
pub fn for_each_line_zst(path: &Path, mut f: impl FnMut(&[u8])) -> std::io::Result<u64> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(1 << 20, zstd::stream::read::Decoder::new(file)?);
    let mut buf = Vec::with_capacity(64 * 1024);
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let line = buf.strip_suffix(b"\n").unwrap_or(&buf);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.is_empty() {
            f(line);
        }
    }
    Ok(len)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn stops_before_partial_line_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jsonl");
        let mut f = File::create(&p).unwrap();
        write!(f, "one\ntwo\nthr").unwrap();
        f.flush().unwrap();

        let mut seen = Vec::new();
        let end =
            for_each_line(&p, 0, |l| seen.push(String::from_utf8_lossy(l).to_string())).unwrap();
        assert_eq!(seen, ["one", "two"]);
        assert_eq!(end, 8);

        write!(f, "ee\nfour\n").unwrap();
        f.flush().unwrap();
        let mut seen = Vec::new();
        let end2 = for_each_line(&p, end, |l| {
            seen.push(String::from_utf8_lossy(l).to_string())
        })
        .unwrap();
        assert_eq!(seen, ["three", "four"]);
        assert_eq!(end2, std::fs::metadata(&p).unwrap().len());
    }

    #[test]
    fn compressed_files_are_read_whole_including_an_unterminated_last_line() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jsonl.zst");
        std::fs::write(
            &p,
            zstd::stream::encode_all(&b"one\r\n\ntwo\nthree"[..], 0).unwrap(),
        )
        .unwrap();

        let mut seen = Vec::new();
        let end =
            for_each_line_zst(&p, |l| seen.push(String::from_utf8_lossy(l).to_string())).unwrap();
        assert_eq!(seen, ["one", "two", "three"]);
        assert_eq!(
            end,
            std::fs::metadata(&p).unwrap().len(),
            "the compressed size"
        );
    }

    #[test]
    fn a_damaged_compressed_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jsonl.zst");
        let mut z = zstd::stream::encode_all(&b"one\ntwo\n"[..], 0).unwrap();
        z.truncate(z.len() - 3);
        std::fs::write(&p, z).unwrap();
        assert!(for_each_line_zst(&p, |_| {}).is_err());
    }
}
