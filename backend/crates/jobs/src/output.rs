//! Turns a child process's raw output into clean log lines.
//!
//! llm-subtrans (and the Python libraries under it) can print carriage-return
//! progress bars, ANSI colors, partial lines and, on some systems, text that is
//! not valid UTF-8. Reading with `lines()` stopped at the first invalid byte,
//! after which the pipe was never drained again and the process could hang.
//! This splitter never fails: it splits on `\n` and `\r`, decodes lossily,
//! drops color codes and caps very long lines.

/// Longest line kept, in bytes; the rest of a longer line is cut off.
pub const MAX_LINE_BYTES: usize = 4000;

#[derive(Default)]
pub struct LineSplitter {
    buf: Vec<u8>,
    truncated: bool,
}

impl LineSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a chunk; returns the lines it completed.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in chunk {
            if b == b'\n' || b == b'\r' {
                self.finish(&mut out);
            } else if self.buf.len() < MAX_LINE_BYTES {
                self.buf.push(b);
            } else {
                self.truncated = true;
            }
        }
        out
    }

    /// End of stream: returns the last line if it had no newline.
    pub fn finish_stream(&mut self) -> Option<String> {
        let mut out = Vec::new();
        self.finish(&mut out);
        out.pop()
    }

    fn finish(&mut self, out: &mut Vec<String>) {
        let raw = std::mem::take(&mut self.buf);
        let truncated = std::mem::take(&mut self.truncated);
        let mut line = strip_ansi(&String::from_utf8_lossy(&raw));
        let trimmed_len = line.trim_end().len();
        line.truncate(trimmed_len);
        if line.trim().is_empty() {
            return;
        }
        if truncated {
            line.push_str(" …");
        }
        out.push(line);
    }
}

/// Remove ANSI escape sequences (colors, cursor moves) and other control
/// characters except tab.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                // CSI: ESC [ params final-byte(@..~)
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ESC ] ... BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            }
        } else if c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_on_newlines_and_carriage_returns() {
        let mut s = LineSplitter::new();
        let mut lines = s.push(b"first\r\nsecond\n 10%\r 20%\rthird");
        assert_eq!(lines, vec!["first", "second", " 10%", " 20%"]);
        lines = s.push(b" part\n");
        assert_eq!(lines, vec!["third part"]);
        assert_eq!(s.finish_stream(), None);
    }

    #[test]
    fn keeps_a_final_line_without_newline() {
        let mut s = LineSplitter::new();
        assert!(s.push(b"no newline at end").is_empty());
        assert_eq!(s.finish_stream().as_deref(), Some("no newline at end"));
    }

    #[test]
    fn invalid_utf8_does_not_stop_the_stream() {
        let mut s = LineSplitter::new();
        let lines = s.push(b"bad \xff\xfe bytes\nnext line\n");
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("bad "));
        assert_eq!(lines[1], "next line");
    }

    #[test]
    fn utf8_split_across_chunks_is_kept() {
        let mut s = LineSplitter::new();
        let bytes = "Привет мир\n".as_bytes();
        let (a, b) = bytes.split_at(3);
        assert!(s.push(a).is_empty());
        assert_eq!(s.push(b), vec!["Привет мир"]);
    }

    #[test]
    fn strips_colors_and_caps_long_lines() {
        let mut s = LineSplitter::new();
        let lines = s.push(b"\x1b[32mINFO\x1b[0m: ok\x07\n");
        assert_eq!(lines, vec!["INFO: ok"]);
        let long = vec![b'a'; MAX_LINE_BYTES + 100];
        let mut lines = s.push(&long);
        lines.extend(s.push(b"\n"));
        assert_eq!(lines.len(), 1);
        assert!(lines[0].ends_with(" …"));
        assert!(lines[0].len() <= MAX_LINE_BYTES + 4);
    }

    #[test]
    fn blank_lines_are_dropped() {
        let mut s = LineSplitter::new();
        assert_eq!(s.push(b"\n\n   \r\nx\n"), vec!["x"]);
    }
}
