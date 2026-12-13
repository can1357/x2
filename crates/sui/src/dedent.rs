//! Common-indent stripping for `<script>` blocks with exact `.sui` 1-based line preservation.
//!
//! Python `<script>` blocks inside `.sui` files are often indented by one tab or several
//! spaces for readability. [`dedent_script`] strips the common leading whitespace prefix of
//! all non-blank lines while prepending empty lines matching `start_line - 1` (and tracking an
//! explicit line-offset map) so Python tracebacks and `x2` line tables point directly at the
//! exact `.sui` source line!

/// Result of dedenting an embedded script block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DedentedScript {
    /// Dedented script source ready to pass to the Python or TS compiler.
    pub source: String,
    /// 1-based line number in the `.sui` file where line 1 of `source` begins (after any
    /// leading blank-line padding).
    pub first_sui_line: u32,
    /// Number of leading whitespace bytes stripped from non-blank lines.
    pub stripped_indent: usize,
    /// Maps 0-based line index in `source` to 1-based line number in the `.sui` file.
    pub line_map: Vec<u32>,
}

impl DedentedScript {
    /// Translates a 1-based line number inside the dedented script back to its exact 1-based
    /// line number in the originating `.sui` file.
    #[must_use]
    pub fn sui_line(&self, script_line: u32) -> u32 {
        let idx = script_line.saturating_sub(1) as usize;
        self.line_map
            .get(idx)
            .copied()
            .unwrap_or_else(|| self.first_sui_line.saturating_add(script_line.saturating_sub(1)))
    }

    /// Translates a 1-based `(script_line, script_col)` inside the dedented script back to its
    /// 1-based column in the originating `.sui` file.
    #[must_use]
    pub fn sui_col(&self, script_line: u32, script_col: u32) -> u32 {
        let idx = script_line.saturating_sub(1) as usize;
        let is_non_blank = self
            .source
            .split('\n')
            .nth(idx)
            .is_some_and(|line| !line.is_empty());
        if is_non_blank {
            script_col.saturating_add(self.stripped_indent as u32)
        } else {
            script_col
        }
    }
}

/// Strips the longest common leading whitespace (`' '` / `'\t'`) prefix from `raw`.
///
/// Preserves exact 1-based `.sui` line numbers via blank-line prefixing so `CPython`/x2
/// tracebacks report exact `.sui` lines directly without needing post-processing.
#[must_use]
pub fn dedent_script(raw: &str, start_line: u32, pad_to_sui_line: bool) -> DedentedScript {
    let start_line = start_line.max(1);
    // Normalize CRLF and lone CR to LF while keeping 1:1 line count.
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    // Compute longest byte-identical leading whitespace prefix across all non-blank lines.
    // Comparing prefixes byte-for-byte avoids corrupting mixed tabs/spaces.
    let mut common_prefix: Option<&[u8]> = None;
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let ws_len = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        let ws = &line.as_bytes()[..ws_len];
        common_prefix = Some(match common_prefix {
            None => ws,
            Some(cur) => {
                let shared = cur
                    .iter()
                    .zip(ws.iter())
                    .take_while(|(a, b)| a == b)
                    .count();
                &cur[..shared]
            }
        });
    }
    let strip = common_prefix.map_or(0, <[u8]>::len);

    let mut out = String::with_capacity(normalized.len() + start_line as usize);
    let mut line_map = Vec::with_capacity(lines.len() + start_line as usize);

    let first_sui_line = if pad_to_sui_line {
        for line_no in 1..start_line {
            out.push('\n');
            line_map.push(line_no);
        }
        1
    } else {
        start_line
    };

    for (i, line) in lines.iter().enumerate() {
        let sui_no = start_line + i as u32;
        if !line.trim().is_empty() {
            let cut = strip.min(line.len());
            out.push_str(&line[cut..]);
        }
        if i + 1 < lines.len() {
            out.push('\n');
        }
        line_map.push(sui_no);
    }

    DedentedScript {
        source: out,
        first_sui_line,
        stripped_indent: strip,
        line_map,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedents_python_script_and_preserves_exact_line_numbers() {
        let raw = "\n\tcount = 0\n\tdef inc():\n\t\tglobal count\n\t\tcount += 1\n";
        let d = dedent_script(raw, 5, true);
        assert_eq!(d.stripped_indent, 1);
        assert_eq!(d.first_sui_line, 1);
        let lines: Vec<&str> = d.source.split('\n').collect();
        // Line 5 is the leading empty newline after `<script>`, line 6 is `count = 0`.
        assert_eq!(lines[5], "count = 0");
        assert_eq!(lines[6], "def inc():");
        assert_eq!(lines[7], "\tglobal count");
        assert_eq!(d.sui_line(6), 6);
        assert_eq!(d.sui_line(7), 7);
        assert_eq!(d.sui_col(6, 1), 2);
        assert_eq!(d.sui_col(5, 1), 1);
    }

    #[test]
    fn unpadded_dedent_maps_lines_accurately() {
        let raw = "    x = 1\n    y = 2";
        let d = dedent_script(raw, 10, false);
        assert_eq!(d.source, "x = 1\ny = 2");
        assert_eq!(d.first_sui_line, 10);
        assert_eq!(d.stripped_indent, 4);
        assert_eq!(d.sui_line(1), 10);
        assert_eq!(d.sui_line(2), 11);
        assert_eq!(d.sui_col(1, 3), 7);
    }

    #[test]
    fn handles_crlf_and_blank_lines_preserving_line_count() {
        let raw = "\r\n    a = 1\r\n   \r\n    if a:\r\n        b = 2\r\n";
        let d = dedent_script(raw, 3, true);
        assert_eq!(d.stripped_indent, 4);
        assert!(!d.source.contains('\r'));
        let lines: Vec<&str> = d.source.split('\n').collect();
        // 1-based line 4 -> index 3 (`a = 1`), line 5 -> index 4 (blank), line 6 -> index 5 (`if a:`)
        assert_eq!(lines[3], "a = 1");
        assert_eq!(lines[4], "");
        assert_eq!(lines[5], "if a:");
        assert_eq!(lines[6], "    b = 2");
        assert_eq!(d.sui_line(4), 4);
        assert_eq!(d.sui_line(7), 7);
    }

    #[test]
    fn mixed_tabs_and_spaces_do_not_corrupt_indentation() {
        let raw = "\n\tx = 1\n    y = 2\n";
        let d = dedent_script(raw, 2, false);
        assert_eq!(d.stripped_indent, 0);
        assert_eq!(d.source, "\n\tx = 1\n    y = 2\n");
    }

    #[test]
    fn handles_empty_and_whitespace_only_scripts() {
        let empty = dedent_script("", 4, true);
        assert_eq!(empty.stripped_indent, 0);
        assert_eq!(empty.source, "\n\n\n");
        assert_eq!(empty.sui_line(4), 4);

        let ws = dedent_script("   \n\t\t\n  ", 2, false);
        assert_eq!(ws.stripped_indent, 0);
        assert_eq!(ws.source, "\n\n");
    }

    #[test]
    fn handles_inline_single_line_script() {
        let d = dedent_script("count = 0", 1, true);
        assert_eq!(d.source, "count = 0");
        assert_eq!(d.stripped_indent, 0);
        assert_eq!(d.sui_line(1), 1);
    }
}
