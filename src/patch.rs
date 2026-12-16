//! Unified diff (git style) parsing and application.
//!
//! The engine is deliberately strict: a hunk is applied only when its old block
//! can be located unambiguously in the source.  A relaxed match is only used when
//! it yields exactly one candidate, and it is reported as a warning.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HunkLineKind {
    Context,
    Delete,
    Add,
}

#[derive(Debug, Clone)]
pub struct HunkLine {
    pub kind: HunkLineKind,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub heading: String,
    pub lines: Vec<HunkLine>,
    /// The old side of the hunk has no trailing newline.
    pub no_newline_old: bool,
    /// The new side of the hunk has no trailing newline.
    pub no_newline_new: bool,
    /// Set when the line counts in the hunk header did not match the body and
    /// were recomputed from the body (like `git apply --recount`).
    /// Holds the counts as they were declared in the header.
    pub recounted: Option<(usize, usize)>,
}

impl Hunk {
    /// Lines that must be present in the source (context + removed).
    pub fn old_block(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|l| l.kind != HunkLineKind::Add)
            .map(|l| l.text.as_str())
            .collect()
    }

    /// Lines the source is expected to contain after applying.
    pub fn new_block(&self) -> Vec<&str> {
        self.lines
            .iter()
            .filter(|l| l.kind != HunkLineKind::Delete)
            .map(|l| l.text.as_str())
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileMode {
    Modify,
    New,
    Delete,
}

#[derive(Debug, Clone)]
pub struct FilePatch {
    /// `None` when the section creates a file (`/dev/null`).
    pub old_path: Option<String>,
    /// `None` when the section deletes a file.
    pub new_path: Option<String>,
    pub mode: FileMode,
    pub hunks: Vec<Hunk>,
}

impl FilePatch {
    /// Best-effort human label for the file a section belongs to.
    pub fn display_name(&self) -> String {
        let raw = self
            .new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or("(unknown)");
        let trimmed = strip_dir_prefix(raw);
        if trimmed.is_empty() {
            raw.to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// File name used to match a source file against this section.
    pub fn match_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for p in [self.old_path.as_deref(), self.new_path.as_deref()].into_iter().flatten() {
            let base = strip_dir_prefix(p);
            let base = base.rsplit('/').next().unwrap_or(base).to_string();
            if !base.is_empty() && !names.contains(&base) {
                names.push(base);
            }
        }
        names
    }
}

#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub section: String,
    pub hunks_applied: usize,
    pub hunks_total: usize,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
}

impl fmt::Display for ApplyReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}：应用 {}/{} 个 hunk",
            self.section, self.hunks_applied, self.hunks_total
        )?;
        for n in &self.notes {
            write!(f, "\n· {n}")?;
        }
        for w in &self.warnings {
            write!(f, "\n⚠ {w}")?;
        }
        Ok(())
    }
}

/// A source line plus its original line terminator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub eol: String,
}

/// Split text into lines, remembering each line's terminator.
pub fn split_lines(text: &str) -> Vec<Line> {
    let mut out = Vec::new();
    for part in text.split_inclusive('\n') {
        if let Some(body) = part.strip_suffix('\n') {
            match body.strip_suffix('\r') {
                Some(head) => out.push(Line {
                    text: head.to_string(),
                    eol: "\r\n".to_string(),
                }),
                None => out.push(Line {
                    text: body.to_string(),
                    eol: "\n".to_string(),
                }),
            }
        } else {
            out.push(Line {
                text: part.to_string(),
                eol: String::new(),
            });
        }
    }
    out
}

/// The dominant line terminator of a file (used for newly inserted lines).
fn dominant_eol(lines: &[Line]) -> &'static str {
    let crlf = lines.iter().filter(|l| l.eol == "\r\n").count();
    let lf = lines.iter().filter(|l| l.eol == "\n").count();
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Parse a unified diff into per-file sections.
pub fn parse_patch(text: &str) -> Result<Vec<FilePatch>, String> {
    let mut raw_lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    // A trailing newline must not turn into a spurious empty last line.
    if raw_lines.last() == Some(&"") {
        raw_lines.pop();
    }
    let mut sections: Vec<FilePatch> = Vec::new();
    let mut pending_old: Option<String> = None;
    let mut pending_mode = FileMode::Modify;
    let mut i = 0usize;

    while i < raw_lines.len() {
        let line = raw_lines[i];

        if let Some(rest) = line.strip_prefix("diff --git ") {
            pending_old = None;
            pending_mode = FileMode::Modify;
            if let Some(p) = parse_git_header_paths(rest) {
                pending_old = Some(p);
            }
            i += 1;
            continue;
        }

        if line.starts_with("new file mode") {
            pending_mode = FileMode::New;
            i += 1;
            continue;
        }
        if line.starts_with("deleted file mode") {
            pending_mode = FileMode::Delete;
            i += 1;
            continue;
        }
        if line.starts_with("index ")
            || line.starts_with("similarity index")
            || line.starts_with("rename from")
            || line.starts_with("rename to")
            || line.starts_with("old mode")
            || line.starts_with("new mode")
            || line.starts_with("Binary files")
            || line.starts_with("GIT binary patch")
            || line.starts_with("\\\\ No newline")
        {
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("--- ") {
            let path = parse_header_path(rest);
            pending_old = path;
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let new_path = parse_header_path(rest);
            let old_path = pending_old.take().filter(|p| p != "/dev/null");
            let mode = match pending_mode {
                FileMode::New => FileMode::New,
                FileMode::Delete => FileMode::Delete,
                FileMode::Modify => FileMode::Modify,
            };
            pending_mode = FileMode::Modify;
            let new_path = new_path.filter(|p| p != "/dev/null");
            let mut section = FilePatch {
                old_path,
                new_path,
                mode,
                hunks: Vec::new(),
            };

            // Collect the hunks belonging to this section.
            i += 1;
            while i < raw_lines.len() {
                let l = raw_lines[i];
                if l.starts_with("@@") {
                    let (hunk, next) = parse_hunk(&raw_lines, i)?;
                    section.hunks.push(hunk);
                    i = next;
                } else if l.starts_with("--- ") {
                    break;
                } else if l.starts_with("diff --git ") {
                    break;
                } else {
                    i += 1;
                }
            }
            sections.push(section);
            continue;
        }

        i += 1;
    }

    if sections.is_empty() {
        return Err("补丁里没有找到任何 `--- / +++` 文件段落，是否粘贴了完整的 unified diff？".into());
    }
    Ok(sections)
}

/// Parse `@@ -a,b +c,d @@ optional heading` and the hunk body that follows.
fn parse_hunk(lines: &[&str], start: usize) -> Result<(Hunk, usize), String> {
    let header = lines[start];
    let mut it = header.split_whitespace();
    if it.next() != Some("@@") {
        return Err(format!("无法解析 hunk 头：{header}"));
    }
    let old_part = it.next().unwrap_or("");
    let new_part = it.next().unwrap_or("");
    let (old_start, old_len) = parse_range(old_part.trim_start_matches('-'))?;
    let (new_start, new_len) = parse_range(new_part.trim_start_matches('+'))?;
    // The heading is whatever follows the *second* `@@` of the header line.
    let heading = header
        .rsplit_once("@@")
        .map(|(_, rest)| rest.trim().to_string())
        .unwrap_or_default();

    let declared = (old_len, new_len);

    // Strict reading first: the body must contain exactly as many lines as the
    // header declares.  When it does not, the hunk is read again in "recount"
    // mode, where the counts are derived from the body itself (the same
    // fallback `git apply --recount` performs) and the discrepancy is
    // reported to the user.
    match read_body(lines, start, old_len, new_len, false) {
        BodyRead::Read {
            lines: body,
            end,
            no_newline_old,
            no_newline_new,
            ..
        } => {
            let hunk = Hunk {
                old_start,
                old_len,
                new_start,
                new_len,
                heading,
                lines: body,
                no_newline_old,
                no_newline_new,
                recounted: None,
            };
            Ok((hunk, end))
        }
        BodyRead::TooLong => {
            let (body, end, no_newline_old, no_newline_new, actual_old, actual_new) =
                read_recounted(lines, start, header)?;

            // The body is longer than the header claims: every declared line
            // was consumed, so the real counts can only be larger.
            if actual_old < old_len || actual_new < new_len {
                return Err(format!(
                    "hunk `{header}` 正文长度不符（正文 {actual_old} 行旧内容 / {actual_new} 行新内容，头部声明 {old_len} / {new_len}），补丁可能被截断"
                ));
            }

            let hunk = Hunk {
                old_start,
                old_len: actual_old,
                new_start,
                new_len: actual_new,
                heading,
                lines: body,
                no_newline_old,
                no_newline_new,
                recounted: Some(declared),
            };
            Ok((hunk, end))
        }
        BodyRead::TooShort {
            missing_old,
            missing_new,
            stop,
        } => {
            let (body, end, no_newline_old, no_newline_new, actual_old, actual_new) =
                read_recounted(lines, start, header)?;

            // The body is shorter than the header claims.  Two very different
            // situations share this shape:
            //
            //  (a) the hunk header was edited by hand and one of the two
            //      counts is already correct — the body itself is complete;
            //  (b) the patch was cut off and lines are missing.
            //
            // Case (a) is recognised by the body ending at a structural
            // boundary (the next hunk header, a file header or git
            // metadata): nothing follows that could have been lost.  At the
            // end of the patch file such a boundary does not exist, so there
            // the counts must agree on at least one side before the body is
            // accepted — otherwise a truncated patch would be applied
            // silently.
            let one_side_exact = actual_old == old_len || actual_new == new_len;
            if stop != Stop::Boundary && !one_side_exact {
                return Err(format!(
                    "hunk `{header}` 正文长度不符（还缺 {missing_old} 行旧内容 / {missing_new} 行新内容），补丁可能被截断"
                ));
            }

            let hunk = Hunk {
                old_start,
                old_len: actual_old,
                new_start,
                new_len: actual_new,
                heading,
                lines: body,
                no_newline_old,
                no_newline_new,
                recounted: Some(declared),
            };
            Ok((hunk, end))
        }
        BodyRead::Malformed(l) => Err(format!(
            "无法解析补丁正文（hunk `{header}`）附近的行：{l:?}"
        )),
    }
}

/// Read a hunk body in recount mode and report the real line counts.
fn read_recounted(
    lines: &[&str],
    start: usize,
    header: &str,
) -> Result<(Vec<HunkLine>, usize, bool, bool, usize, usize), String> {
    match read_body(lines, start, 0, 0, true) {
        BodyRead::Read {
            lines: body,
            end,
            no_newline_old,
            no_newline_new,
            ..
        } => {
            let actual_old = body
                .iter()
                .filter(|l| l.kind != HunkLineKind::Add)
                .count();
            let actual_new = body
                .iter()
                .filter(|l| l.kind != HunkLineKind::Delete)
                .count();
            Ok((
                body,
                end,
                no_newline_old,
                no_newline_new,
                actual_old,
                actual_new,
            ))
        }
        BodyRead::Malformed(l) => Err(format!(
            "无法解析补丁正文（hunk `{header}`）附近的行：{l:?}"
        )),
        BodyRead::TooShort { .. } | BodyRead::TooLong => Err(format!(
            "hunk `{header}` 正文长度不符，补丁可能被截断"
        )),
    }
}

/// Does the line at `i` start a new file section (`--- a/x` / `+++ b/x`)?
///
/// Body lines that merely look like that (`-- x` deleted, `++ y` added, or
/// even a git-style path pair) must not be mistaken for a header, otherwise a
/// recounted hunk would be cut in half and lines would silently disappear.
/// A real header is always followed by the next hunk header, another file
/// header or git metadata — so that is what decides.
fn looks_like_file_header(lines: &[&str], i: usize) -> bool {
    let is_old = lines.get(i).is_some_and(|l| l.starts_with("--- "));
    let is_new = lines.get(i + 1).is_some_and(|l| l.starts_with("+++ "));
    if !is_old || !is_new {
        return false;
    }
    match lines.get(i + 2) {
        Some(l) => l.starts_with("@@") || l.starts_with("diff --git ") || is_metadata_line(l),
        None => false,
    }
}

/// Git metadata that can appear between two file sections.
fn is_metadata_line(line: &str) -> bool {
    const PREFIXES: [&str; 10] = [
        "index ",
        "new file mode ",
        "deleted file mode ",
        "similarity index ",
        "rename from ",
        "rename to ",
        "old mode ",
        "new mode ",
        "Binary files ",
        "GIT binary patch",
    ];
    PREFIXES.iter().any(|p| line.starts_with(p))
}

/// Why the reading of a hunk body stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The body ended at a structural boundary — the next hunk header, a
    /// file header or git metadata.  The body is therefore complete and any
    /// difference to the counts in the header is a hand-edited header.
    Boundary,
    /// The body ended because the patch file ended.  A body that is shorter
    /// than the header may then really be truncated.
    Eof,
}

/// Outcome of reading a hunk body.
enum BodyRead {
    Read {
        lines: Vec<HunkLine>,
        /// Index of the first line after the body.
        end: usize,
        no_newline_old: bool,
        no_newline_new: bool,
    },
    /// The body holds more lines than the header declares.
    TooLong,
    /// The body ended before the declared number of lines was reached.
    TooShort {
        missing_old: usize,
        missing_new: usize,
        stop: Stop,
    },
    /// A line that cannot belong to a hunk body.
    Malformed(String),
}

/// Read the body of a hunk starting at `start` (the header line).
///
/// With `recount == false` the body must contain exactly `old_len` / `new_len`
/// lines as declared in the header.  With `recount == true` the body is read
/// until the next hunk or file header and the counts are derived from it.
fn read_body(
    lines: &[&str],
    start: usize,
    old_len: usize,
    new_len: usize,
    recount: bool,
) -> BodyRead {
    let mut body: Vec<HunkLine> = Vec::new();
    let mut remaining_old = old_len;
    let mut remaining_new = new_len;
    let mut no_newline_old = false;
    let mut no_newline_new = false;
    let mut stop = Stop::Eof;
    let mut i = start + 1;

    while i < lines.len() {
        let l = lines[i];

        // Boundaries of the hunk body.
        if l.starts_with("@@") || l.starts_with("diff --git ") {
            stop = Stop::Boundary;
            break;
        }
        if looks_like_file_header(lines, i) {
            stop = Stop::Boundary;
            break;
        }
        // Metadata that may follow the last hunk of a file.
        if recount && is_metadata_line(l) {
            stop = Stop::Boundary;
            break;
        }

        if l.starts_with('\\') {
            // "\ No newline at end of file"
            match body.last().map(|b| b.kind) {
                Some(HunkLineKind::Delete) => no_newline_old = true,
                Some(HunkLineKind::Add) => no_newline_new = true,
                _ => {}
            }
            i += 1;
            continue;
        }

        let (kind, text) = if let Some(t) = l.strip_prefix('+') {
            (HunkLineKind::Add, t)
        } else if let Some(t) = l.strip_prefix('-') {
            (HunkLineKind::Delete, t)
        } else if let Some(t) = l.strip_prefix(' ') {
            (HunkLineKind::Context, t)
        } else if l.is_empty() {
            // Some tools emit a truly empty line for an empty context line.
            (HunkLineKind::Context, "")
        } else {
            return BodyRead::Malformed(l.to_string());
        };

        if !recount {
            let over = match kind {
                HunkLineKind::Add => remaining_new == 0,
                HunkLineKind::Delete => remaining_old == 0,
                HunkLineKind::Context => remaining_old == 0 || remaining_new == 0,
            };
            if over {
                return BodyRead::TooLong;
            }
            match kind {
                HunkLineKind::Add => remaining_new -= 1,
                HunkLineKind::Delete => remaining_old -= 1,
                HunkLineKind::Context => {
                    remaining_old -= 1;
                    remaining_new -= 1;
                }
            }
        }

        body.push(HunkLine {
            kind,
            text: text.to_string(),
        });
        i += 1;

        if !recount && remaining_old == 0 && remaining_new == 0 {
            break;
        }
    }

    // A trailing "\ No newline at end of file" marker may sit right after the
    // body (only reachable in strict mode, where the marker is not consumed
    // inside the loop).
    if !recount && i < lines.len() && lines[i].starts_with('\\') {
        match body.last().map(|b| b.kind) {
            Some(HunkLineKind::Delete) => no_newline_old = true,
            Some(HunkLineKind::Add) => no_newline_new = true,
            _ => {}
        }
        i += 1;
    }

    if !recount {
        if remaining_old > 0 || remaining_new > 0 {
            return BodyRead::TooShort {
                missing_old: remaining_old,
                missing_new: remaining_new,
                stop,
            };
        }
        // The hunk body may not contain more lines than the header declares:
        // otherwise extra lines would be silently dropped and the patch
        // applied incorrectly.
        if let Some(l) = lines.get(i) {
            let is_extra_body = !looks_like_file_header(lines, i)
                && !l.starts_with("diff --git ")
                && !l.starts_with('\\')
                && (l.starts_with('+') || l.starts_with('-') || l.starts_with(' '));
            if is_extra_body {
                return BodyRead::TooLong;
            }
        }
    }

    BodyRead::Read {
        lines: body,
        end: i,
        no_newline_old,
        no_newline_new,
    }
}

fn parse_range(spec: &str) -> Result<(usize, usize), String> {
    let spec = spec.trim();
    let (start, len) = match spec.split_once(',') {
        Some((a, b)) => (a, b),
        None => (spec, "1"),
    };
    let start: usize = start
        .parse()
        .map_err(|_| format!("无法解析行号范围：{spec}"))?;
    let len: usize = len
        .parse()
        .map_err(|_| format!("无法解析行号范围：{spec}"))?;
    Ok((start, len))
}

/// Extract the file path from a `---`/`+++` header line, dropping timestamps.
fn parse_header_path(rest: &str) -> Option<String> {
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    // Git style: "a/path\t2024-01-01 00:00:00" or "path\tdate".
    let path_part = match rest.split_once('\t') {
        Some((p, _)) => p.trim(),
        None => rest,
    };
    let path = unquote(path_part);
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}

/// `diff --git a/x b/y` → old path `a/x`.
fn parse_git_header_paths(rest: &str) -> Option<String> {
    let rest = rest.trim();
    // Split into the two paths; git quotes paths containing spaces.
    if rest.starts_with('"') {
        let (a, _b) = split_quoted_pair(rest)?;
        return Some(a);
    }
    let mut parts = rest.splitn(2, ' ');
    let first = parts.next()?.trim();
    let _second = parts.next();
    Some(first.to_string())
}

fn split_quoted_pair(s: &str) -> Option<(String, String)> {
    let bytes: Vec<char> = s.chars().collect();
    let mut idx = 0usize;
    let mut parts = Vec::new();
    while idx < bytes.len() && parts.len() < 2 {
        while idx < bytes.len() && bytes[idx] == ' ' {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == '"' {
            idx += 1;
            let mut cur = String::new();
            while idx < bytes.len() && bytes[idx] != '"' {
                if bytes[idx] == '\\' && idx + 1 < bytes.len() {
                    idx += 1;
                }
                cur.push(bytes[idx]);
                idx += 1;
            }
            idx += 1;
            parts.push(cur);
        } else {
            let start = idx;
            while idx < bytes.len() && bytes[idx] != ' ' {
                idx += 1;
            }
            parts.push(bytes[start..idx].iter().collect());
        }
    }
    if parts.len() == 2 {
        Some((parts[0].clone(), parts[1].clone()))
    } else {
        None
    }
}

/// Remove git's `a/` and `b/` prefixes.
fn strip_dir_prefix(path: &str) -> &str {
    let p = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/"));
    match p {
        Some(p) if p.len() < path.len() => p,
        _ => path,
    }
}

/// Decode a C-style quoted path (git quotes paths with special characters).
fn unquote(s: &str) -> String {
    let s = s.trim();
    if !(s.starts_with('"') && s.ends_with('"') && s.len() >= 2) {
        return s.to_string();
    }
    let inner: Vec<char> = s[1..s.len() - 1].chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < inner.len() {
        if inner[i] == '\\' && i + 1 < inner.len() {
            let c = inner[i + 1];
            out.push(match c {
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                other => other,
            });
            i += 2;
        } else {
            out.push(inner[i]);
            i += 1;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Applying
// ---------------------------------------------------------------------------

/// Where a hunk's old block was found.
struct Match {
    position: usize,
    relaxed: bool,
    /// How many times the block occurs in the source (exact matches).
    occurrences: usize,
}

/// Why a hunk could not be located.
enum LocateError {
    /// The block does not occur in the source at all.
    NotFound,
    /// The block occurs several times and the line numbers do not single one out.
    Ambiguous { occurrences: usize },
}

/// All positions where `block` occurs verbatim in `src`.
fn exact_positions(src: &[Line], block: &[&str]) -> Vec<usize> {
    if block.is_empty() || block.len() > src.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for p in 0..=(src.len() - block.len()) {
        if src[p..p + block.len()]
            .iter()
            .zip(block.iter())
            .all(|(l, b)| l.text == *b)
        {
            out.push(p);
        }
    }
    out
}

/// Locate `block` inside `src`.
///
/// Exact matches are preferred and are resolved with the hunk's own line
/// numbers: when the block occurs more than once the occurrence closest to
/// `expected` wins, but only if it is the *unique* closest one — otherwise the
/// hunk is ambiguous and the whole patch is rejected.  A relaxed match
/// (ignoring trailing whitespace) is only accepted when it yields exactly one
/// candidate.
fn locate(src: &[Line], block: &[&str], expected: usize) -> Result<Match, LocateError> {
    if block.is_empty() {
        return Ok(Match {
            position: expected.min(src.len()),
            relaxed: false,
            occurrences: 0,
        });
    }

    // 1) exact match
    let exact = exact_positions(src, block);
    if !exact.is_empty() {
        if exact.len() == 1 {
            return Ok(Match {
                position: exact[0],
                relaxed: false,
                occurrences: 1,
            });
        }
        let min_dist = exact.iter().map(|p| p.abs_diff(expected)).min().unwrap();
        let nearest: Vec<usize> = exact
            .iter()
            .copied()
            .filter(|p| p.abs_diff(expected) == min_dist)
            .collect();
        if nearest.len() > 1 {
            return Err(LocateError::Ambiguous {
                occurrences: exact.len(),
            });
        }
        return Ok(Match {
            position: nearest[0],
            relaxed: false,
            occurrences: exact.len(),
        });
    }

    // 2) relaxed match (trailing whitespace ignored) — only if unambiguous
    let mut relaxed: Vec<usize> = Vec::new();
    if block.len() <= src.len() {
        for p in 0..=(src.len() - block.len()) {
            if src[p..p + block.len()]
                .iter()
                .zip(block.iter())
                .all(|(l, b)| l.text.trim_end() == b.trim_end())
            {
                relaxed.push(p);
            }
        }
    }
    if relaxed.len() == 1 {
        return Ok(Match {
            position: relaxed[0],
            relaxed: true,
            occurrences: 1,
        });
    }
    Err(LocateError::NotFound)
}

/// Length of the longest common subsequence of two line sequences.
fn lcs_len(a: &[&str], b: &[&str]) -> usize {
    let (n, m) = (a.len(), b.len());
    if n == 0 || m == 0 {
        return 0;
    }
    let mut dp = vec![0u32; (n + 1) * (m + 1)];
    for i in 0..n {
        for j in 0..m {
            let v = if a[i] == b[j] {
                dp[i * (m + 1) + j] + 1
            } else {
                dp[i * (m + 1) + j + 1].max(dp[(i + 1) * (m + 1) + j])
            };
            dp[(i + 1) * (m + 1) + j + 1] = v;
        }
    }
    dp[n * (m + 1) + m] as usize
}

/// How similar two line sequences are (0.0 – 1.0).
fn similarity(a: &[&str], b: &[&str]) -> f64 {
    let longer = a.len().max(b.len());
    if longer == 0 {
        return 1.0;
    }
    lcs_len(a, b) as f64 / longer as f64
}

/// The window of `src` that resembles `block` the most, with its similarity.
fn best_window(src: &[Line], block: &[&str]) -> Option<(usize, f64)> {
    if block.is_empty() || block.len() > src.len() {
        return None;
    }
    let mut best = (0usize, -1.0f64);
    for p in 0..=(src.len() - block.len()) {
        let window: Vec<&str> = src[p..p + block.len()].iter().map(|l| l.text.as_str()).collect();
        let s = similarity(block, &window);
        if s > best.1 {
            best = (p, s);
        }
    }
    Some(best)
}

/// Show what the source really contains where a hunk expected to find
/// something.
///
/// A line is marked with `>` when it differs from the expectation *and* does
/// not occur anywhere in the expected block — that is a real difference
/// rather than a line that merely moved because the file changed above it.
fn format_region_mismatch(src: &[Line], block: &[&str], expected: usize) -> String {
    let start = expected.min(src.len());
    let end = (start + block.len()).min(src.len());
    let known: Vec<&str> = block.to_vec();
    let mut out = String::new();
    for (i, line) in src[start..end.min(start + 16)].iter().enumerate() {
        let positional = block.get(i).copied() == Some(line.text.as_str());
        let mark = if positional || known.contains(&line.text.as_str()) {
            ' '
        } else {
            '>'
        };
        out.push_str(&format!("    {mark} {}\n", line.text));
    }
    if end > start + 16 {
        out.push_str(&format!("    …（此处还有 {} 行）\n", end - start - 16));
    }
    if start >= end {
        out.push_str("    （源文件在该位置已经没有内容）\n");
    }
    out
}

/// Build the error message for a hunk that could not be located.
///
/// The message shows the block the patch expects next to the content the
/// source really has at that position, so that a version mismatch (patch
/// based on an older revision of the file) becomes obvious at a glance.
fn locate_error_message(
    src: &[Line],
    block: &[&str],
    hunk_idx: usize,
    old_start: usize,
    expected: usize,
) -> String {
    let mut msg = format!(
        "hunk #{hunk_idx}（原文件第 {old_start} 行起）无法在源文件中定位。\n\n\
         补丁期望的内容：\n"
    );
    for b in block.iter().take(8) {
        msg.push_str(&format!("    {b}\n"));
    }
    if block.len() > 8 {
        msg.push_str(&format!("    …（共 {} 行）\n", block.len()));
    }
    msg.push_str(&format!(
        "\n源文件第 {} 行处实际的内容：\n",
        old_start.max(1)
    ));
    msg.push_str(&format_region_mismatch(src, block, expected));
    if let Some((pos, score)) = best_window(src, block) {
        if score >= 0.4 {
            msg.push_str(&format!(
                "\n最接近的内容出现在第 {} 行（相似度 {}%）。\n",
                pos + 1,
                (score * 100.0).round() as i64
            ));
        }
    }
    msg.push_str(
        "\n常见原因：补丁是基于该文件的另一个版本生成的（例如补丁基于 v1.06，源文件已经是 v1.07）；\
         补丁已经应用过；或源文件被手工改动过。\n\
         重新基于当前源文件生成补丁后再应用，即可解决。",
    );
    msg
}

/// Apply a unified diff to `src_text`.
///
/// * `src_name` – file name of the source, used to pick the matching section.
/// * `target` – explicit section index chosen by the user, if any.
pub fn apply_patch(
    src_text: &str,
    patch_text: &str,
    src_name: Option<&str>,
    target: Option<usize>,
) -> Result<(String, ApplyReport), String> {
    let sections = parse_patch(patch_text)?;
    let index = choose_section(&sections, src_name, target)?;
    let section = &sections[index];

    let mut report = ApplyReport {
        section: section.display_name(),
        hunks_applied: 0,
        hunks_total: section.hunks.len(),
        notes: Vec::new(),
        warnings: Vec::new(),
    };

    if section.mode == FileMode::Delete && section.new_path.is_none() {
        report.notes.push("该段落表示删除文件，结果为空。".into());
        return Ok((String::new(), report));
    }

    // Warn when the section clearly belongs to another file.
    if let Some(name) = src_name {
        let names = section.match_names();
        if !names.is_empty() && !names.iter().any(|n| n == name) {
            report.warnings.push(format!(
                "补丁段落指向 {}，与源文件 {name} 不同名，仍按内容匹配应用。",
                section.display_name()
            ));
        }
    }

    let src_lines = split_lines(src_text);
    let eol = dominant_eol(&src_lines);

    let mut out: Vec<Line> = Vec::new();
    let mut cursor = 0usize; // index into src_lines
    let mut previous_end = 0usize;
    let mut delta: isize = 0; // line count change caused by the hunks applied so far

    for (hunk_idx, hunk) in section.hunks.iter().enumerate() {
        let block = hunk.old_block();
        let expected = hunk.old_start.saturating_sub(1);

        if expected < previous_end {
            report.warnings.push(format!(
                "hunk #{} 的行号与上一个 hunk 重叠或倒序，已按内容定位。",
                hunk_idx + 1
            ));
        }

        // Locate the "before" block.  The "already applied" case is detected
        // afterwards, so a patch that merely repeats text elsewhere in the
        // file is never rejected by mistake.
        let new_block = hunk.new_block();
        let found = match locate(&src_lines, &block, expected) {
            Ok(f) => f,
            Err(LocateError::Ambiguous { occurrences }) => {
                return Err(format!(
                    "hunk #{} 的上下文在源文件中出现 {occurrences} 次，行号也无法唯一定位，拒绝猜测。\n\n请调整补丁，或确认源文件是否有重复段落。",
                    hunk_idx + 1
                ));
            }
            Err(LocateError::NotFound) => {
                if new_block != block && !exact_positions(&src_lines, &new_block).is_empty() {
                    return Err(format!(
                        "hunk #{} 看起来已经应用过了（源文件里已是补丁后的内容），拒绝重复应用。",
                        hunk_idx + 1
                    ));
                }
                return Err(locate_error_message(
                    &src_lines,
                    &block,
                    hunk_idx + 1,
                    hunk.old_start,
                    expected,
                ));
            }
        };

        if found.occurrences > 1 {
            report.warnings.push(format!(
                "hunk #{} 的上下文在源文件中出现 {} 次，已按补丁行号取最接近的一处（第 {} 行）。",
                hunk_idx + 1,
                found.occurrences,
                found.position + 1
            ));
        }

        if found.relaxed {
            report.warnings.push(format!(
                "hunk #{} 采用「忽略行尾空白」的宽松匹配（位置 {}）。",
                hunk_idx + 1,
                found.position + 1
            ));
        }

        if let Some((decl_old, decl_new)) = hunk.recounted {
            report.warnings.push(format!(
                "hunk #{} 的行数与头部声明不符（声明 {decl_old} 行旧内容 / {decl_new} 行新内容，正文实际 {} / {} 行，通常是手工编辑补丁头部时写错了），已按 `git apply --recount` 的方式重算后应用。",
                hunk_idx + 1,
                hunk.old_len,
                hunk.new_len
            ));
        }

        // Sanity checks against the numbers declared in the hunk header.
        if block.len() != hunk.old_len {
            return Err(format!(
                "hunk #{} 的旧内容行数（{}）与补丁声明（{}）不一致，补丁可能已损坏。",
                hunk_idx + 1,
                block.len(),
                hunk.old_len
            ));
        }
        // `new_start` is a line number in the *patched* file, while the hunk
        // was located in the *original* file; the difference is the number of
        // lines the previous hunks added or removed.
        let expected_new = hunk.new_start as isize - 1 - delta;
        if hunk.recounted.is_none() && expected_new >= 0 && found.position as isize != expected_new {
            report.warnings.push(format!(
                "hunk #{} 实际位于第 {} 行，与补丁声明的新文件行号（第 {} 行）不符，已按内容定位。",
                hunk_idx + 1,
                found.position + 1,
                hunk.new_start
            ));
        }
        // The line number the patch expects the hunk to start at in the
        // *original* file.  When it differs, the source file has a different
        // history than the one the patch was generated from.
        if hunk.old_start > 0 && found.position + 1 != hunk.old_start {
            report.warnings.push(format!(
                "hunk #{} 在源文件中实际位于第 {} 行，补丁原本声明第 {} 行（相差 {} 行），已按内容定位。",
                hunk_idx + 1,
                found.position + 1,
                hunk.old_start,
                found.position + 1 - hunk.old_start
            ));
        }
        if hunk.no_newline_old {
            let last = found.position + block.len().saturating_sub(1);
            if let Some(line) = src_lines.get(last) {
                if !line.eol.is_empty() {
                    report.warnings.push(format!(
                        "hunk #{} 声明旧文件末尾没有换行，但源文件第 {} 行有换行符。",
                        hunk_idx + 1,
                        last + 1
                    ));
                }
            }
        }
        if !hunk.heading.is_empty() {
            report
                .notes
                .push(format!("hunk #{} 的补丁上下文：{}", hunk_idx + 1, hunk.heading));
        }

        if found.position < cursor {
            return Err(format!(
                "hunk #{} 与前面的 hunk 内容重叠，无法安全应用。",
                hunk_idx + 1
            ));
        }

        // Copy unchanged source lines before the hunk.
        out.extend_from_slice(&src_lines[cursor..found.position]);

        // Emit the hunk result: context lines stay, removed lines vanish,
        // added lines are inserted.  Context lines keep the terminator they
        // had in the source file.
        let mut src_idx = found.position;
        let mut produced = 0usize;
        for line in &hunk.lines {
            match line.kind {
                HunkLineKind::Context => {
                    let used_eol = if src_idx < src_lines.len() {
                        src_lines[src_idx].eol.clone()
                    } else {
                        eol.to_string()
                    };
                    out.push(Line {
                        text: line.text.clone(),
                        eol: used_eol,
                    });
                    src_idx += 1;
                    produced += 1;
                }
                HunkLineKind::Delete => {
                    src_idx += 1;
                }
                HunkLineKind::Add => {
                    out.push(Line {
                        text: line.text.clone(),
                        eol: eol.to_string(),
                    });
                    produced += 1;
                }
            }
        }
        if produced != hunk.new_len {
            return Err(format!(
                "hunk #{} 应用后产生了 {} 行，与补丁声明的 {} 行不一致，补丁可能已损坏。",
                hunk_idx + 1,
                produced,
                hunk.new_len
            ));
        }
        cursor = found.position + block.len();
        previous_end = cursor;
        delta += hunk.new_len as isize - hunk.old_len as isize;
        report.hunks_applied += 1;
    }

    out.extend_from_slice(&src_lines[cursor..]);

    // "\ No newline at end of file" on the new side means the result must not
    // end with a line break.
    if let Some(last) = section.hunks.last() {
        if last.no_newline_new {
            if let Some(line) = out.last_mut() {
                line.eol.clear();
            }
        }
    }

    // Normalise terminators: only the very last line may lack one.
    let mut text = String::new();
    for (i, line) in out.iter().enumerate() {
        let mut used = line.eol.clone();
        if used.is_empty() && i + 1 < out.len() {
            used = eol.to_string();
        }
        text.push_str(&line.text);
        text.push_str(&used);
    }

    Ok((text, report))
}

/// Pick the file section a patch should be applied to.
pub fn choose_section(
    sections: &[FilePatch],
    src_name: Option<&str>,
    target: Option<usize>,
) -> Result<usize, String> {
    if let Some(t) = target {
        if t < sections.len() {
            return Ok(t);
        }
    }
    if sections.len() == 1 {
        return Ok(0);
    }
    if let Some(name) = src_name {
        let mut hits: Vec<usize> = Vec::new();
        for (i, s) in sections.iter().enumerate() {
            if s.match_names().iter().any(|n| n == name) {
                hits.push(i);
            }
        }
        if hits.len() == 1 {
            return Ok(hits[0]);
        }
    }
    Err(format!(
        "补丁包含 {} 个文件段落，请在上方选择要应用的文件段落。",
        sections.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(src: &str, patch: &str) -> Result<(String, ApplyReport), String> {
        apply_patch(src, patch, Some("sample.txt"), None)
    }

    #[test]
    fn applies_a_simple_hunk() {
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n+bravo2\n bravo\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo2\nbravo\ncharlie\n");
        assert_eq!(report.hunks_applied, 1);
        assert_eq!(report.hunks_total, 1);
    }

    #[test]
    fn rejects_ambiguous_context() {
        // "AAA" occurs at line 1 and line 3; the hunk claims line 2, so neither
        // occurrence is uniquely closest.
        let src = "AAA\nBBB\nAAA\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -2,1 +2,2 @@\n AAA\n+NEW\n";
        let err = apply(src, patch).unwrap_err();
        assert!(err.contains("无法唯一定位"), "unexpected error: {err}");
    }

    #[test]
    fn disambiguates_by_line_number_and_warns() {
        let src = "AAA\nBBB\nCCC\nAAA\nBBB\nDDD\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n AAA\n+NEW\n BBB\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "AAA\nNEW\nBBB\nCCC\nAAA\nBBB\nDDD\n");
        assert!(report.warnings.iter().any(|w| w.contains("出现 2 次")));
    }

    #[test]
    fn refuses_to_apply_the_same_patch_twice() {
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n+bravo2\n bravo\n";
        let (out, _) = apply(src, patch).unwrap();
        let err = apply(&out, patch).unwrap_err();
        assert!(err.contains("已经应用过"), "unexpected error: {err}");
    }

    #[test]
    fn a_failing_hunk_aborts_the_whole_patch() {
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,1 +1,2 @@\n alpha\n+one\n@@ -3,2 +4,2 @@\n charlie\n-does-not-exist\n+other\n";
        let err = apply(src, patch).unwrap_err();
        assert!(err.contains("无法在源文件中定位"), "unexpected error: {err}");
    }

    #[test]
    fn keeps_crlf_line_endings() {
        let src = "alpha\r\nbravo\r\ncharlie\r\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n+bravo2\n bravo\n";
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\r\nbravo2\r\nbravo\r\ncharlie\r\n");
    }

    #[test]
    fn keeps_missing_final_newline() {
        let src = "alpha\nbravo";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,2 @@\n alpha\n bravo\n\\ No newline at end of file\n";
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo");
    }

    #[test]
    fn picks_the_section_by_file_name() {
        let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1,1 +1,2 @@\n one\n+extra\n--- a/two.txt\n+++ b/two.txt\n@@ -1,1 +1,2 @@\n two\n+extra\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 2);
        let idx = choose_section(&sections, Some("two.txt"), None).unwrap();
        assert_eq!(idx, 1);
        let (out, _) = apply_patch("two\n", patch, Some("two.txt"), None).unwrap();
        assert_eq!(out, "two\nextra\n");
    }

    #[test]
    fn rejects_a_patch_that_does_not_match() {
        let src = "one\ntwo\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,1 +1,2 @@\n nope\n+extra\n";
        let err = apply(src, patch).unwrap_err();
        assert!(err.contains("无法在源文件中定位"), "unexpected error: {err}");
    }

    #[test]
    fn recounts_a_hunk_whose_declared_counts_are_wrong() {
        // The header claims 2 old / 3 new lines but the body holds 3 / 4.
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n+bravo2\n bravo\n charlie\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo2\nbravo\ncharlie\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn reports_the_declared_and_the_recounted_counts() {
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n+bravo2\n bravo\n charlie\n";
        let sections = parse_patch(patch).unwrap();
        let hunk = &sections[0].hunks[0];
        assert_eq!(hunk.old_len, 3);
        assert_eq!(hunk.new_len, 4);
        assert_eq!(hunk.recounted, Some((2, 3)));
    }

    #[test]
    fn refuses_to_recount_a_truncated_hunk() {
        // The body is shorter than the header claims — that means the patch was
        // cut off, which recounting cannot repair.
        let src = "alpha\nbravo\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,5 +1,5 @@\n alpha\n bravo\n";
        let err = apply(src, patch).unwrap_err();
        assert!(err.contains("截断"), "unexpected error: {err}");
    }

    #[test]
    fn recount_does_not_stop_at_body_lines_that_look_like_a_file_header() {
        // "-- x" (deleted) and "++ y" (added) render like a `--- / +++` pair.
        let src = "alpha\n-- x\n++ y\nbravo\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,1 +1,1 @@\n alpha\n--- x\n++ y\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\n+ y\n++ y\nbravo\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn recount_stops_at_the_next_file_header() {
        let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1,2 +1,3 @@\n one\n+extra\n two\n--- a/two.txt\n+++ b/two.txt\n@@ -1,1 +1,2 @@\n two\n+extra\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(sections[0].hunks.len(), 1);
        assert_eq!(sections[0].hunks[0].lines.len(), 3);
        assert_eq!(sections[1].hunks.len(), 1);
    }

    #[test]
    fn recount_does_not_drop_body_lines_that_look_like_a_git_path_pair() {
        // "-- a/x.txt" (deleted) and "++ b/x.txt" (added) look exactly like a
        // git file header — they must still be applied.
        let src = "alpha\n-- a/x.txt\n++ b/x.txt\nbravo\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,1 +1,1 @@\n alpha\n--- a/x.txt\n+++ b/x.txt\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\n++ b/x.txt\n++ b/x.txt\nbravo\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn recounts_a_hunk_whose_new_count_is_too_large() {
        // The header claims one more new line than the body holds; the body is
        // a pure context hunk, so the count is simply wrong.
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n alpha\n bravo\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo\ncharlie\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn recounts_a_hunk_whose_old_count_is_too_large() {
        // Same as above, but on the old side.
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,3 +1,2 @@\n alpha\n bravo\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo\ncharlie\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn recounts_a_hunk_that_ends_at_the_next_hunk_header() {
        // Both counts are too large, but the body is complete: the next hunk
        // header follows immediately, so no line could have been lost.
        let src = "alpha\nbravo\ncharlie\ndelta\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,3 +1,3 @@\n alpha\n bravo\n@@ -3,1 +4,1 @@\n charlie\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\nbravo\ncharlie\ndelta\n");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn accepts_a_patch_with_hand_edited_hunk_headers() {
        // The real-world case: a patch whose hunk headers were edited by hand
        // and whose counts no longer match the body.
        let src = "one\ntwo\nthree\nfour\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,3 @@\n one\n two\n@@ -3,2 +4,2 @@\n three\n-four\n+FOUR\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "one\ntwo\nthree\nFOUR\n");
        assert_eq!(report.hunks_applied, 2, "{report:?}");
        assert!(
            report.warnings.iter().any(|w| w.contains("recount")),
            "expected a recount warning, got: {report:?}"
        );
    }

    #[test]
    fn shows_the_actual_source_content_when_a_hunk_cannot_be_located() {
        let src = "alpha\nbravo\ncharlie\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,1 +1,2 @@\n nope\n+extra\n";
        let err = apply(src, patch).unwrap_err();
        assert!(
            err.contains("源文件第 1 行处实际的内容"),
            "unexpected error: {err}"
        );
        assert!(err.contains("alpha"), "unexpected error: {err}");
        assert!(
            err.contains("补丁是基于该文件的另一个版本生成的"),
            "unexpected error: {err}"
        );
    }
}
