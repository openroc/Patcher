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
    /// The `\ No newline at end of file` marker followed a *context* line.
    ///
    /// `git` writes the marker after a context line when the last line of the
    /// file is unchanged and has no trailing newline — then **both** sides lack
    /// the newline.  The flag distinguishes that case from a marker that
    /// followed a removed line (only the old side lacks the newline, and a
    /// source that *does* end with a newline does not match the patch at all).
    pub no_newline_context: bool,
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
    /// The old side of the section is `/dev/null`: the section *creates* a
    /// file.  This is different from a patch that has no `---` line at all
    /// (which is malformed and must not be mistaken for a new file).
    pub old_is_dev_null: bool,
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

    /// The paths of the section relative to the repository root, e.g.
    /// `sub/x.txt` for `a/sub/x.txt`.
    ///
    /// Two sections of the same patch can carry the same file name in
    /// different directories; these paths tell them apart.
    pub fn relative_paths(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in [self.new_path.as_deref(), self.old_path.as_deref()]
            .into_iter()
            .flatten()
        {
            let norm = p.replace('\\', "/");
            let trimmed = strip_dir_prefix(&norm);
            let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
            if !trimmed.is_empty() && !out.iter().any(|x| x.as_str() == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    /// The path of the section relative to the repository root, e.g.
    /// `sub/x.txt`.
    pub fn relative_path(&self) -> Option<String> {
        self.relative_paths().into_iter().next()
    }

    /// The label of the section: its path relative to the repository root.
    ///
    /// Unlike [`FilePatch::display_name`] this keeps the directories, so two
    /// sections with the same file name stay distinguishable in the GUI.
    pub fn display_path(&self) -> String {
        self.relative_path().unwrap_or_else(|| self.display_name())
    }
}

/// The file name of a path (its last component, whatever the separator).
pub fn file_name_of(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    normalized
        .rsplit('/')
        .next()
        .unwrap_or(normalized.as_str())
        .to_string()
}

/// The sections of a patch that belong to the source file.
///
/// The source file is matched by path: the deepest path suffix a section
/// shares with the source decides, so `a/sub/x.txt` and `b/other/x.txt` can
/// be told apart.  When several sections share the same file name and the
/// source path does not tell them apart, all of them are returned — the
/// caller then has to let the user choose.
pub fn matching_sections(sections: &[FilePatch], src_path: Option<&str>) -> Vec<usize> {
    let Some(path) = src_path else {
        return Vec::new();
    };
    let normalized = path.replace('\\', "/");
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    if parts.is_empty() {
        return Vec::new();
    }

    // Deepest suffix first: "sub/x.txt" before "x.txt".
    for take in (1..=parts.len()).rev() {
        let suffix = parts[parts.len() - take..].join("/");
        let hits: Vec<usize> = sections
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.relative_paths()
                    .iter()
                    .any(|p| p.as_str() == suffix.as_str())
            })
            .map(|(i, _)| i)
            .collect();
        if !hits.is_empty() {
            // One hit → unambiguous.  More than one → these sections really
            // share the same path, so the user has to choose.
            return hits;
        }
    }

    // No path matched: fall back to the file name alone.
    let name = parts[parts.len() - 1];
    sections
        .iter()
        .enumerate()
        .filter(|(_, s)| s.match_names().iter().any(|n| n == name))
        .map(|(i, _)| i)
        .collect()
}

#[derive(Debug, Clone)]
pub struct ApplyReport {
    pub section: String,
    /// The index of the section that was applied.
    pub section_index: usize,
    pub hunks_applied: usize,
    pub hunks_total: usize,
    pub notes: Vec<String>,
    pub warnings: Vec<String>,
    /// The patch creates a new file: the result is the content of that file
    /// and the source file was left untouched.
    pub creates_file: bool,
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
    let mut pending_old_is_dev_null = false;
    let mut pending_mode = FileMode::Modify;
    let mut i = 0usize;

    while i < raw_lines.len() {
        let line = raw_lines[i];

        if let Some(rest) = line.strip_prefix("diff --git ") {
            pending_old = None;
            pending_old_is_dev_null = false;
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
            pending_old_is_dev_null = path.as_deref() == Some("/dev/null");
            pending_old = path;
            i += 1;
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ") {
            let new_path = parse_header_path(rest);
            let old_is_dev_null = pending_old_is_dev_null;
            pending_old_is_dev_null = false;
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
                old_is_dev_null,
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
            no_newline_context,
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
                no_newline_context,
                recounted: None,
            };
            Ok((hunk, end))
        }
        BodyRead::TooLong => {
            let recounted = read_recounted(lines, start, header)?;
            let RecountedBody {
                lines: body,
                end,
                no_newline_old,
                no_newline_new,
                no_newline_context,
                actual_old,
                actual_new,
            } = recounted;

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
                no_newline_context,
                recounted: Some(declared),
            };
            Ok((hunk, end))
        }
        BodyRead::TooShort {
            missing_old,
            missing_new,
            stop,
        } => {
            let recounted = read_recounted(lines, start, header)?;
            let RecountedBody {
                lines: body,
                end,
                no_newline_old,
                no_newline_new,
                no_newline_context,
                actual_old,
                actual_new,
            } = recounted;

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
                no_newline_context,
                recounted: Some(declared),
            };
            Ok((hunk, end))
        }
        BodyRead::Malformed(l) => Err(format!(
            "无法解析补丁正文（hunk `{header}`）附近的行：{l:?}"
        )),
    }
}

/// A hunk body that was read in recount mode, with its real line counts.
struct RecountedBody {
    lines: Vec<HunkLine>,
    /// Index of the first line after the body.
    end: usize,
    no_newline_old: bool,
    no_newline_new: bool,
    no_newline_context: bool,
    /// The number of old-side lines the body really has.
    actual_old: usize,
    /// The number of new-side lines the body really has.
    actual_new: usize,
}

/// Read a hunk body in recount mode and report the real line counts.
fn read_recounted(
    lines: &[&str],
    start: usize,
    header: &str,
) -> Result<RecountedBody, String> {
    match read_body(lines, start, 0, 0, true) {
        BodyRead::Read {
            lines: body,
            end,
            no_newline_old,
            no_newline_new,
            no_newline_context,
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
            Ok(RecountedBody {
                lines: body,
                end,
                no_newline_old,
                no_newline_new,
                no_newline_context,
                actual_old,
                actual_new,
            })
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
///
/// This question is only asked at a structural boundary: after a hunk whose
/// line counts are already fulfilled, or while a recounted hunk is read (a
/// recount has no counts to follow).  Inside a hunk whose counts are not
/// fulfilled yet the pair belongs to the body — `git apply` counts the
/// declared lines first and only then looks for the next file section.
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
        no_newline_context: bool,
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
/// lines as declared in the header; the body ends the moment those counts are
/// fulfilled, so a `--- / +++` pair inside the body is applied like any other
/// deletion/addition — the same rule `git apply` uses.  With `recount == true`
/// the body is read until the next hunk or file header and the counts are
/// derived from it.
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
    let mut no_newline_context = false;
    let mut stop = Stop::Eof;
    let mut i = start + 1;

    while i < lines.len() {
        let l = lines[i];

        // Boundaries of the hunk body.
        if l.starts_with("@@") || l.starts_with("diff --git ") {
            stop = Stop::Boundary;
            break;
        }
        // A `--- / +++` pair only ends the body when the body has already
        // been read completely.  `git apply` counts the lines the hunk
        // header declares first: a path pair that belongs to the body is
        // applied like any other deletion/addition, and the next file
        // section is recognised only *after* the hunk is complete.  In
        // recount mode there is no count to follow, so the pair is treated
        // as a boundary there.
        //
        // This is a deliberate difference from `git apply --recount`: git
        // swallows the pair as body text there too and then refuses the
        // whole patch, while patcher keeps the boundary and applies the
        // first file of a multi-file `diff -u` patch.  The difference is
        // recorded in `vtest/crosscheck-fixes.py` as a known difference.
        if recount && looks_like_file_header(lines, i) {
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
            note_no_newline(&body, &mut no_newline_old, &mut no_newline_new, &mut no_newline_context);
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
        note_no_newline(&body, &mut no_newline_old, &mut no_newline_new, &mut no_newline_context);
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
        no_newline_context,
    }
}

/// Apply a `\ No newline at end of file` marker to the flags.
///
/// `git` decides which side of the file lacks the trailing newline by looking
/// at the line the marker follows:
///
///  * a removed line  → only the *old* side has no trailing newline,
///  * an added line    → only the *new* side has no trailing newline,
///  * a context line   → *both* sides have no trailing newline.
///
/// A marker that follows nothing (a malformed patch) changes nothing.
fn note_no_newline(
    body: &[HunkLine],
    no_newline_old: &mut bool,
    no_newline_new: &mut bool,
    no_newline_context: &mut bool,
) {
    match body.last().map(|b| b.kind) {
        Some(HunkLineKind::Delete) => *no_newline_old = true,
        Some(HunkLineKind::Add) => *no_newline_new = true,
        Some(HunkLineKind::Context) => {
            *no_newline_old = true;
            *no_newline_new = true;
            *no_newline_context = true;
        }
        None => {}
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
/// * `src_path` – path of the source file.  It is used to pick the matching
///   section: the file name decides, and the directory is used to tell
///   sections with the same file name apart.
/// * `target` – explicit section index chosen by the user, if any.
pub fn apply_patch(
    src_text: &str,
    patch_text: &str,
    src_path: Option<&str>,
    target: Option<usize>,
) -> Result<(String, ApplyReport), String> {
    let sections = parse_patch(patch_text)?;
    let index = choose_section(&sections, src_path, target)?;
    let section = &sections[index];

    let mut report = ApplyReport {
        section: section.display_name(),
        section_index: index,
        hunks_applied: 0,
        hunks_total: section.hunks.len(),
        notes: Vec::new(),
        warnings: Vec::new(),
        // A section creates a file when git said so (`new file mode`) or when
        // its old side is `/dev/null`.  A patch that has no `---` line at all
        // is malformed and is *not* treated as a new file.
        creates_file: section.mode == FileMode::New || section.old_is_dev_null,
    };

    // `+++ /dev/null` means the file is deleted — the result is empty.  The
    // same goes for a section git marked as "deleted file mode".
    if section.new_path.is_none() {
        report.notes.push("该段落表示删除文件，结果为空。".into());
        return Ok((String::new(), report));
    }

    // A new-file section has no old side (`--- /dev/null`).  Splicing it
    // into an existing file would insert the new file's content into that
    // file, so the patch is applied to an *empty* source instead: the result
    // is the content of the new file and the loaded source stays untouched.
    let creates_file = report.creates_file;

    if creates_file {
        report.notes.push(format!(
            "该补丁段落用于新建文件 {}：结果按新文件内容生成，源文件未被修改。",
            section.display_name()
        ));
    } else if let Some(path) = src_path {
        // Warn when the section clearly belongs to another file.
        let names = section.match_names();
        let src_name = file_name_of(path);
        if !names.is_empty() && !names.contains(&src_name) {
            report.warnings.push(format!(
                "补丁段落指向 {}，与源文件 {src_name} 不同名，仍按内容匹配应用。",
                section.display_path()
            ));
        }
    }

    let src_lines = if creates_file {
        Vec::new()
    } else {
        split_lines(src_text)
    };
    let eol = dominant_eol(&src_lines);

    let mut out: Vec<Line> = Vec::new();
    let mut cursor = 0usize; // index into src_lines
    let mut previous_end = 0usize;
    let mut delta: isize = 0; // line count change caused by the hunks applied so far

    for (hunk_idx, hunk) in section.hunks.iter().enumerate() {
        let block = hunk.old_block();
        // A pure insertion (`@@ -N,0`) adds its lines *after* line N, i.e. at
        // the 0-based index N.  Every other hunk starts *at* its line, i.e. at
        // the 0-based index N-1.
        let expected = if block.is_empty() {
            hunk.old_start
        } else {
            hunk.old_start.saturating_sub(1)
        };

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
        //
        // `i128`, not `isize`: the line numbers come straight from the patch
        // header and are not validated, so a hand-crafted header can carry a
        // value that does not even fit into an `isize` – `as isize` would
        // turn it into a negative number and the arithmetic would overflow.
        let expected_new = hunk.new_start as i128 - 1 - delta as i128;
        if hunk.recounted.is_none() && expected_new >= 0 && found.position as i128 != expected_new {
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
        if block.is_empty() {
            // A pure insertion has no line of its own: it belongs after line
            // `old_start`, so only the insertion point can be off.
            if found.position != hunk.old_start {
                report.warnings.push(format!(
                    "hunk #{} 是纯插入，补丁声明插在第 {} 行之后，实际插在第 {} 行之后。",
                    hunk_idx + 1,
                    hunk.old_start,
                    found.position
                ));
            }
        } else if hunk.old_start > 0 && found.position + 1 != hunk.old_start {
            // Signed: the patch may declare a *later* line than the content is
            // really on (the source file lost lines in the meantime).  A
            // `usize` subtraction would underflow in that case and panic.
            // `i128`, not `isize`: the declared line number is not validated,
            // so it can be bigger than an `isize` holds.
            let line_delta = found.position as i128 + 1 - hunk.old_start as i128;
            report.warnings.push(format!(
                "hunk #{} 在源文件中实际位于第 {} 行，补丁原本声明第 {} 行（相差 {} 行），已按内容定位。",
                hunk_idx + 1,
                found.position + 1,
                hunk.old_start,
                line_delta
            ));
        }
        // `\ No newline at end of file` after a *removed* line means that the
        // file the patch was made from ended without a newline.  A source that
        // does end with a newline is a different file, and `git apply` refuses
        // the patch in that case — so the patcher refuses it as well.
        //
        // The marker after a *context* line means something different: there
        // both sides simply have no trailing newline, and `git` applies the
        // patch even when the source ends with a newline (the newline is then
        // dropped from the result).
        if hunk.no_newline_old {
            let last = found.position + block.len().saturating_sub(1);
            let source_has_newline = src_lines
                .get(last)
                .is_some_and(|line| !line.eol.is_empty());
            let at_end_of_file = found.position + block.len() >= src_lines.len();
            if hunk.no_newline_context {
                if source_has_newline {
                    report.notes.push(
                        "补丁声明文件末尾没有换行（标记跟在 context 行后），结果已按此去掉末尾的换行符。"
                            .to_string(),
                    );
                }
            } else if source_has_newline && at_end_of_file {
                return Err(format!(
                    "hunk #{} 声明源文件末尾没有换行，但源文件第 {} 行有换行符，\
                     补丁与源文件不是同一份内容（`git apply` 也会拒绝该补丁）。",
                    hunk_idx + 1,
                    last + 1
                ));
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
        // "\ No newline at end of file" on the new side means the result must
        // not end with a line break.  The marker states that the file ends at
        // this hunk, so it is only honoured when the hunk really reaches the
        // end of the source file.
        if let Some(line) = out.last_mut()
            && hunk.no_newline_new
            && produced > 0
            && found.position + block.len() >= src_lines.len()
        {
            line.eol.clear();
        }        cursor = found.position + block.len();
        previous_end = cursor;
        delta += hunk.new_len as isize - hunk.old_len as isize;
        report.hunks_applied += 1;
    }

    out.extend_from_slice(&src_lines[cursor..]);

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
///
/// * `src_path` – path of the source file; its file name and its directory
///   are used to find the section that belongs to it.
/// * `target` – section index the user picked by hand, if any.
pub fn choose_section(
    sections: &[FilePatch],
    src_path: Option<&str>,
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
    let hits = matching_sections(sections, src_path);
    if hits.len() == 1 {
        return Ok(hits[0]);
    }
    if hits.len() > 1 {
        let names: Vec<String> = hits.iter().map(|i| sections[*i].display_path()).collect();
        return Err(format!(
            "补丁中有 {} 个段落与源文件同名（{}），请在上方选择要应用的文件段落。",
            hits.len(),
            names.join("、")
        ));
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

    // -- F1: pure insertion hunks -----------------------------------------

    /// A pure insertion hunk (`@@ -N,0`) adds its lines *after* line N.
    ///
    /// The expected position is the 0-based index N, not N-1: a hunk that
    /// says "insert after line 2" must not land between line 1 and 2.
    #[test]
    fn pure_insertion_lands_after_the_declared_line() {
        let src = "a\nb\nc\nd\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -2,0 +3 @@ b\n+X\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "a\nb\nX\nc\nd\n");
        assert_eq!(report.hunks_applied, 1);
        assert!(
            !report
                .warnings
                .iter()
                .any(|w| w.contains("纯插入")),
            "the insertion point matches the patch: {report:?}"
        );
    }

    #[test]
    fn pure_insertion_at_the_start_of_the_file() {
        let src = "a\nb\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -0,0 +1 @@\n+X\n";
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "X\na\nb\n");
    }

    #[test]
    fn pure_insertion_at_the_end_of_the_file() {
        let src = "a\nb\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -2,0 +3 @@\n+X\n";
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "a\nb\nX\n");
    }

    /// A pure insertion into an empty file lands at the only possible place.
    #[test]
    fn pure_insertion_into_an_empty_file() {
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -0,0 +1 @@\n+X\n";
        let (out, _) = apply("", patch).unwrap();
        assert_eq!(out, "X\n");
    }

    /// A patch without any `---` line is malformed and must not be treated as
    /// a new-file section.
    #[test]
    fn a_patch_without_an_old_side_is_not_a_new_file() {
        let patch = "+++ b/sample.txt\n@@ -1,1 +1,1 @@\n-alpha\n+ALPHA\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 1);
        assert!(!sections[0].old_is_dev_null);
        let (out, report) = apply("alpha\n", patch).unwrap();
        assert_eq!(out, "ALPHA\n");
        assert!(!report.creates_file);
    }

    // -- F2: a path pair inside a hunk body --------------------------------

    /// A `--- / +++` pair inside a hunk body is body content.
    ///
    /// `git apply` counts the lines the hunk header declares first and only
    /// then looks for the next file section, so the pair is applied like any
    /// other deletion/addition.  Treating it as a file header would empty the
    /// hunk and hang the following hunks on a file that does not exist.
    ///
    /// The expectation is the result of the real `git apply --unidiff-zero`:
    /// `alpha\n++ b/x.txt\nomega\nbeta\ngamma\nDELTA\n`.
    #[test]
    fn a_path_pair_inside_the_body_is_not_a_file_header() {
        let src = "alpha\n-- a/x.txt\nomega\nbeta\ngamma\ndelta\n";
        let patch = "diff --git a/sample.txt b/sample.txt\nindex 1111111..2222222 100644\n--- a/sample.txt\n+++ b/sample.txt\n@@ -2 +2 @@ alpha\n--- a/x.txt\n+++ b/x.txt\n@@ -6 +6 @@ gamma\n-delta\n+DELTA\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 1, "the path pair must not start a section");
        assert_eq!(sections[0].hunks.len(), 2, "both hunks belong to one file");

        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\n++ b/x.txt\nomega\nbeta\ngamma\nDELTA\n");
    }

    /// The same pair, but at the end of the body: it is still content.
    #[test]
    fn a_path_pair_at_the_end_of_the_body_is_not_a_file_header() {
        let src = "alpha\n-- a/x.txt\nbravo\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,2 @@\n alpha\n--- a/x.txt\n+++ b/x.txt\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 1);
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "alpha\n++ b/x.txt\nbravo\n");
    }

    // -- F3: a section that creates a file ---------------------------------

    /// A new-file section must not splice the new content into the source.
    ///
    /// `git apply` creates the file and leaves the existing one alone, so the
    /// result of the section is the content of the new file.
    #[test]
    fn a_new_file_section_does_not_pollute_the_source() {
        let src = "existing\n";
        let patch = "diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+hello\n+world\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "hello\nworld\n");
        assert!(report.creates_file);
        assert!(
            report.notes.iter().any(|n| n.contains("新建文件")),
            "expected a note about the new file: {report:?}"
        );
    }

    /// A new-file section of a multi-file patch behaves the same way.
    #[test]
    fn a_new_file_section_in_a_multi_file_patch_does_not_pollute_the_source() {
        let src = "existing\n";
        let patch = "--- a/one.txt\n+++ b/one.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 2);
        let (out, report) = apply_patch(src, patch, Some("one.txt"), Some(1)).unwrap();
        assert_eq!(out, "new\n");
        assert!(report.creates_file);
    }

    // -- F5: "\ No newline at end of file" ---------------------------------

    /// A marker after a *context* line means that **neither** side ends with
    /// a newline.
    ///
    /// `git apply` accepts such a patch even when the source file does end
    /// with a newline: the newline is simply dropped from the result.
    #[test]
    fn a_no_newline_marker_after_a_context_line_drops_the_trailing_newline() {
        let src = "x\ny\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,2 @@\n-x\n+X\n y\n\\ No newline at end of file\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "X\ny", "the result must not end with a newline");
        assert!(
            report.notes.iter().any(|n| n.contains("没有换行")),
            "expected a note about the missing newline: {report:?}"
        );
    }

    /// A marker after a *removed* line means that only the old side has no
    /// trailing newline.
    ///
    /// A source file whose last line *does* end with a newline is a different
    /// file, and `git apply` refuses the patch — so the patcher refuses it
    /// too instead of applying it silently.
    #[test]
    fn a_no_newline_marker_after_a_removed_line_rejects_a_source_with_a_newline() {
        let src = "x\ny\n";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,1 @@\n x\n-y\n\\ No newline at end of file\n";
        let err = apply(src, patch).unwrap_err();
        assert!(
            err.contains("git apply"),
            "the error must name git as well: {err}"
        );
    }

    /// The same patch applies when the source file really ends without a
    /// newline.
    #[test]
    fn a_no_newline_marker_after_a_removed_line_accepts_a_source_without_a_newline() {
        let src = "x\ny";
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -1,2 +1,1 @@\n x\n-y\n\\ No newline at end of file\n";
        let (out, _) = apply(src, patch).unwrap();
        assert_eq!(out, "x\n");
    }

    // -- F7: path aware section matching ----------------------------------

    /// Two sections with the same file name in different directories are told
    /// apart by the path of the source file: the deepest shared suffix wins.
    #[test]
    fn the_deepest_path_suffix_decides_the_section() {
        let patch = "--- a/sub/x.txt\n+++ b/sub/x.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/other/x.txt\n+++ b/other/x.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections.len(), 2);
        assert_eq!(
            matching_sections(&sections, Some("C:/work/sub/x.txt")),
            vec![0]
        );
        assert_eq!(
            matching_sections(&sections, Some("C:/work/other/x.txt")),
            vec![1]
        );
    }

    /// When the path of the source file does not tell the sections apart, all
    /// of them are reported — the user has to choose.
    #[test]
    fn same_named_sections_in_different_directories_stay_with_the_user() {
        let patch = "--- a/sub/x.txt\n+++ b/sub/x.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/other/x.txt\n+++ b/other/x.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";
        let sections = parse_patch(patch).unwrap();
        let hits = matching_sections(&sections, Some("D:/downloads/x.txt"));
        assert_eq!(hits.len(), 2, "both sections share the file name");
        let err = choose_section(&sections, Some("D:/downloads/x.txt"), None).unwrap_err();
        assert!(
            err.contains("sub/x.txt") && err.contains("other/x.txt"),
            "the error must name the candidate sections: {err}"
        );
    }

    /// A multi-file patch is applied to the section that belongs to the path
    /// of the source file.
    #[test]
    fn a_multi_file_patch_is_applied_to_the_section_of_the_source_path() {
        let src = "two\n";
        let patch = "--- a/sub/one.txt\n+++ b/sub/one.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/other/two.txt\n+++ b/other/two.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";
        let (out, report) = apply_patch(src, patch, Some("C:/work/other/two.txt"), None).unwrap();
        assert_eq!(out, "TWO\n");
        assert_eq!(report.section_index, 1);
    }

    /// The drop-down label keeps the directories, so two sections with the
    /// same file name stay distinguishable.
    #[test]
    fn the_section_label_keeps_the_directories() {
        let patch = "--- a/sub/x.txt\n+++ b/sub/x.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/other/x.txt\n+++ b/other/x.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";
        let sections = parse_patch(patch).unwrap();
        assert_eq!(sections[0].display_path(), "sub/x.txt");
        assert_eq!(sections[1].display_path(), "other/x.txt");
    }

    // -- F8: the line offset must not underflow ---------------------------

    /// A patch that declares a *later* line than the content is really on
    /// (the source file lost lines in the meantime) must not underflow.
    ///
    /// The offset used to be computed with `usize` arithmetic, so it panicked
    /// in the debug build and printed an absurd number in the release build.
    #[test]
    fn a_negative_line_offset_is_reported_as_a_signed_difference() {
        let src = "a\nb\nc\n";
        // The hunk claims line 10, but "b" is on line 2.
        let patch = "--- a/sample.txt\n+++ b/sample.txt\n@@ -10,1 +10,1 @@\n-b\n+B\n";
        let (out, report) = apply(src, patch).unwrap();
        assert_eq!(out, "a\nB\nc\n");
        let warning = report
            .warnings
            .iter()
            .find(|w| w.contains("相差"))
            .expect("the line offset must be reported");
        assert!(
            warning.contains("相差 -8 行"),
            "the difference must be signed and correct: {warning}"
        );
        assert!(
            !warning.contains("18446744073709551608"),
            "the difference must not be an underflowed number: {warning}"
        );
    }

    /// A line number in the patch header that does not even fit into an
    /// `isize` must not overflow the arithmetic either.
    ///
    /// The header of a hunk is not validated, so it can carry any number a
    /// hand-crafted patch puts there.
    #[test]
    fn a_line_number_beyond_the_range_of_an_isize_is_handled() {
        let src = "a\nb\nc\n";
        for (old_start, expected) in [
            (9_223_372_036_854_775_808u64, "-9223372036854775806"), // 2^63
            (u64::MAX, "-18446744073709551613"),
        ] {
            let patch = format!(
                "--- a/sample.txt\n+++ b/sample.txt\n@@ -{old_start},1 +{old_start},1 @@\n-b\n+B\n"
            );
            let (out, report) = apply(src, &patch).unwrap();
            assert_eq!(out, "a\nB\nc\n");
            let warning = report
                .warnings
                .iter()
                .find(|w| w.contains("相差"))
                .unwrap_or_else(|| panic!("the line offset must be reported for {old_start}"));
            assert!(
                warning.contains(&format!("相差 {expected} 行")),
                "the difference must be exact: {warning}"
            );
        }
    }
}
