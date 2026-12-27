//! Visible escapes for untrusted jobs text and incremental log chunks.
use finl_unicode::categories::CharacterCategories;

/// Characters never handed to a text renderer as themselves: controls
/// (except newline and tab), every format character (Unicode general
/// category Cf: bidirectional embeddings, overrides, isolates and marks,
/// zero-width characters, the byte order mark, invisible operators, tag
/// characters, …), and line or paragraph separators.
pub fn hostile(ch: char) -> bool {
    (ch.is_control() && !matches!(ch, '\n' | '\t'))
        || ch.is_format()
        || matches!(ch, '\u{2028}' | '\u{2029}')
}

fn push_char(out: &mut String, ch: char) {
    if hostile(ch) {
        out.extend(ch.escape_default());
    } else {
        out.push(ch);
    }
}

/// Untrusted text (a job name, a node, an error) with every hostile
/// character as a visible escape, and newlines and tabs too: one line.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '\n' | '\t') {
            out.extend(ch.escape_default());
        } else {
            push_char(&mut out, ch);
        }
    }
    out
}

/// Escape `data` into `out`: printable text, newlines and tabs as they
/// are, hostile characters as `\u{…}` and invalid bytes as `\xNN`. An
/// incomplete UTF-8 sequence at the end stays in `data` for the next
/// chunk, unless `eof`. Returns how many bytes were consumed.
pub fn escape_into(out: &mut String, data: &mut Vec<u8>, eof: bool) -> usize {
    let mut pos = 0;
    while pos < data.len() {
        let (text, error) = match std::str::from_utf8(&data[pos..]) {
            Ok(s) => (s, None),
            Err(e) => (
                std::str::from_utf8(&data[pos..pos + e.valid_up_to()]).expect("valid prefix"),
                Some(e),
            ),
        };
        for ch in text.chars() {
            push_char(out, ch);
        }
        pos += text.len();
        if let Some(e) = error {
            if e.error_len().is_none() && !eof {
                break;
            }
            let len = e.error_len().unwrap_or(data.len() - pos);
            for byte in &data[pos..pos + len] {
                out.push_str(&format!("\\x{byte:02x}"));
            }
            pos += len;
        }
    }
    data.drain(..pos);
    pos
}
