//! GUI: three boxes (source / patch / result) with drag & drop and clipboard input.

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::clipboard;
use crate::history;
use crate::patch::{self, FilePatch};

const PANE_SRC: usize = 0;
const PANE_PATCH: usize = 1;
const PANE_RESULT: usize = 2;

/// 历史窗口最多列出多少条（库里最多保留 `history::MAX_ROWS` 条，两者一致，
/// 避免出现「库里有、但列表里看不到」的记录）。
const HISTORY_LIST_LIMIT: usize = history::MAX_ROWS as usize;

/// 历史列表里显示的文件名（只取最后一段路径）。
fn file_label(path: Option<&str>) -> String {
    match path {
        Some(p) => match std::path::Path::new(p).file_name() {
            Some(n) => n.to_string_lossy().to_string(),
            None => p.to_string(),
        },
        None => "（文本）".to_string(),
    }
}

fn src_edit_id() -> egui::Id {
    egui::Id::unique(("patcher", "src_text"))
}

fn patch_edit_id() -> egui::Id {
    egui::Id::unique(("patcher", "patch_text"))
}

fn src_scroll_id() -> egui::Id {
    egui::Id::unique(("patcher", "src_scroll"))
}

fn patch_scroll_id() -> egui::Id {
    egui::Id::unique(("patcher", "patch_scroll"))
}

fn result_scroll_id() -> egui::Id {
    egui::Id::unique(("patcher", "result_scroll"))
}

/// Geometry of a scrollable text area (for tests and diagnostics).
///
/// The geometry fields are only read by the regression tests; the GUI itself
/// only needs [`TextAreaState::changed`].
#[allow(dead_code)]
pub struct TextAreaState {
    /// Did the user edit the text?
    pub changed: bool,
    /// Size of the text inside the scroll area.
    pub content_size: egui::Vec2,
    /// Visible part of the text area.
    pub viewport: egui::Rect,
    /// How far the content is scrolled (0,0 = top left).
    pub scroll_offset: egui::Vec2,
}

/// A scrollable code/text area.
///
/// `egui::TextEdit` does not scroll by itself: it lays the text out at its full
/// height and clips whatever does not fit (egui 0.38 `text_edit/builder.rs`).
/// Dropped straight into a pane it therefore *grows* the pane to the full text
/// height, which pushes the rest of the UI off screen and makes the overflow
/// unreachable.
///
/// Putting it inside a `ScrollArea` fixes both: the scroll area keeps the
/// viewport at the size of the pane, while the text edit is sized by its own
/// content and the scroll area scrolls it. Long lines wrap to the pane width.
fn scrollable_text_area(
    ui: &mut egui::Ui,
    scroll_id: egui::Id,
    edit_id: egui::Id,
    buf: &mut dyn egui::TextBuffer,
    rows: usize,
) -> TextAreaState {
    let mut changed = false;
    let out = egui::ScrollArea::vertical()
        .id_salt(scroll_id)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let edit = egui::TextEdit::multiline(buf)
                .id(edit_id)
                .code_editor()
                .lock_focus(false)
                .desired_width(f32::INFINITY)
                .desired_rows(rows);
            changed = ui.add(edit).changed();
        });
    TextAreaState {
        changed,
        content_size: out.content_size,
        viewport: out.inner_rect,
        scroll_offset: out.state.clamped_offset(),
    }
}

#[derive(Default)]
struct Pane {
    path: Option<PathBuf>,
    text: String,
}

pub struct PatcherApp {
    src: Pane,
    patch: Pane,
    /// The file the source text was loaded from.
    ///
    /// It is kept even when the text is edited afterwards: the path is what
    /// tells two patch sections with the same file name apart, and the engine
    /// needs it to warn about a section that belongs to a different file.
    /// `src.path` alone would lose that information as soon as the user
    /// types a single character.
    src_origin: Option<PathBuf>,
    result: String,
    result_path: Option<PathBuf>,

    sections: Vec<FilePatch>,
    section_error: Option<String>,
    target: usize,
    /// The user picked the file section by hand in the drop-down: that choice
    /// wins over the name-based one until the source file changes.
    target_pinned: bool,

    status: String,
    status_error: bool,
    report: Vec<(String, bool)>,

    /// 历史库（懒打开：第一次写历史或打开历史窗口时才创建数据库文件）。
    history: Option<history::HistoryStore>,
    history_open: bool,
    history_rows: Vec<history::HistoryEntry>,
    history_error: Option<String>,

    pane_rects: [Option<egui::Rect>; 3],
    focused_pane: usize,
    pointer_pos: egui::Pos2,
}

impl PatcherApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_cjk_font(&cc.egui_ctx);
        Self::new_state()
    }

    /// The initial state of the application, without any window.
    ///
    /// Kept apart from [`PatcherApp::new`] so that the tests can build an
    /// application without an `eframe` creation context.
    fn new_state() -> Self {
        Self {
            src: Pane::default(),
            patch: Pane::default(),
            src_origin: None,
            result: String::new(),
            result_path: None,
            sections: Vec::new(),
            section_error: None,
            target: 0,
            target_pinned: false,
            status: "把源文件拖进「源文件」框，把 diff 补丁拖进「补丁」框，然后点「应用补丁」。".into(),
            status_error: false,
            report: Vec::new(),
            history: None,
            history_open: false,
            history_rows: Vec::new(),
            history_error: None,
            pane_rects: [None, None, None],
            focused_pane: PANE_SRC,
            pointer_pos: egui::Pos2::ZERO,
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, error: bool) {
        self.status = msg.into();
        self.status_error = error;
    }

    // -- input ------------------------------------------------------------

    fn load_file_into(&mut self, pane: usize, path: &Path) {
        let display = path.display().to_string();
        match std::fs::read(path) {
            Ok(bytes) => {
                let (text, lossy) = match String::from_utf8(bytes) {
                    Ok(t) => (t, false),
                    Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
                };
                match pane {
                    PANE_SRC => {
                        self.src.text = text;
                        self.src.path = Some(path.to_path_buf());
                        self.src_origin = Some(path.to_path_buf());
                        self.focused_pane = PANE_SRC;
                        // The source file decides which section of the patch
                        // applies — no matter whether the source or the patch
                        // was loaded first.
                        self.target_pinned = false;
                        self.sync_target();
                        self.set_status(
                            format!(
                                "已载入源文件 {display}{}",
                                if lossy { "（含非 UTF-8 字节，已做替换）" } else { "" }
                            ),
                            false,
                        );
                    }
                    PANE_PATCH => {
                        self.patch.text = text;
                        self.patch.path = Some(path.to_path_buf());
                        self.focused_pane = PANE_PATCH;
                        self.reparse_patch();
                        self.set_status(
                            format!(
                                "已载入补丁文件 {display}{}",
                                if lossy { "（含非 UTF-8 字节，已做替换）" } else { "" }
                            ),
                            false,
                        );
                    }
                    _ => {}
                }
            }
            Err(e) => self.set_status(format!("读取 {display} 失败：{e}"), true),
        }
    }

    fn reparse_patch(&mut self) {
        self.sections.clear();
        self.section_error = None;
        // The patch changed, so the section list is new: a section the user
        // had picked by hand does not necessarily mean the same thing any
        // more.
        self.target_pinned = false;
        if self.patch.text.trim().is_empty() {
            self.target = 0;
            return;
        }
        match patch::parse_patch(&self.patch.text) {
            Ok(sections) => {
                self.sections = sections;
                self.target = self.name_matched_section().unwrap_or(0);
            }
            Err(e) => {
                self.section_error = Some(e);
                self.target = 0;
            }
        }
    }

    /// The full path of the source, if it was loaded from a file.
    ///
    /// The path is what tells two patch sections with the same file name
    /// apart, so it is preferred over the plain file name whenever the
    /// source came from disk.  It survives an edit of the text: the source is
    /// still the file it was loaded from, only its content has changed.
    fn src_path_str(&self) -> Option<String> {
        self.src_origin
            .as_ref()
            .map(|p| p.display().to_string())
    }

    /// The section of the patch that belongs to the source file.
    ///
    /// Only a unique match counts: when several sections carry the same name
    /// the choice stays with the user.  The match itself is path aware, so a
    /// section for `sub/x.txt` wins over a plain `x.txt` when the source
    /// lives in `sub`.
    fn name_matched_section(&self) -> Option<usize> {
        let hits = patch::matching_sections(&self.sections, self.src_path_str().as_deref());
        if hits.len() == 1 {
            Some(hits[0])
        } else {
            None
        }
    }

    /// The user picked a file section in the drop-down by hand.
    ///
    /// Such a choice wins over the name-based one until the source file
    /// changes or the patch is parsed again.
    fn on_section_picked(&mut self) {
        self.target_pinned = true;
    }

    /// The drop-down wrote a new section index into `target`.
    ///
    /// `before` is the index the drop-down showed before the click.  When it
    /// changed, the user picked the section by hand.
    fn on_combo_changed(&mut self, before: usize) {
        if self.target != before {
            self.on_section_picked();
        }
    }

    /// Make the selected section follow the source file.
    ///
    /// Which section of a multi-file patch belongs to the loaded source file
    /// must not depend on whether the source or the patch was loaded first, so
    /// the selection is recomputed whenever the source file changes.  A
    /// section the user picked by hand in the drop-down wins until then.
    fn sync_target(&mut self) {
        if self.sections.is_empty() {
            self.target = 0;
            self.target_pinned = false;
            return;
        }
        if self.target >= self.sections.len() {
            self.target = 0;
            self.target_pinned = false;
        }
        if self.target_pinned {
            return;
        }
        if let Some(i) = self.name_matched_section() {
            self.target = i;
        }
    }

    /// Load the first clipboard file (Explorer copy) or the clipboard text.
    fn paste_into(&mut self, pane: usize) {
        let payload = clipboard::read_payload();
        if let Some(file) = payload.files.first() {
            self.load_file_into(pane, file);
            return;
        }
        match payload.text {
            Some(text) => self.set_text_into(pane, text),
            None => self.set_status("剪贴板里既没有文件也没有文本。", true),
        }
    }

    /// Which box a pasted/dropped payload belongs to.
    ///
    /// A patch file (`.patch` / `.diff`) or anything that looks like a unified
    /// diff goes to the patch box; everything else is treated as source file.
    fn pane_for_payload(&self, text: &str, ext: &str) -> Option<usize> {
        if ext == "patch" || ext == "diff" || looks_like_diff(text) {
            Some(PANE_PATCH)
        } else {
            None
        }
    }

    fn set_text_into(&mut self, pane: usize, text: String) {
        match pane {
            PANE_SRC => {
                self.src.text = text;
                self.src.path = None;
                // A pasted text has no file behind it any more, so there is
                // no path left to match a patch section against.
                self.src_origin = None;
                self.focused_pane = PANE_SRC;
                // The source is no longer a known file, so the section chosen
                // by hand stays in charge – a paste must not release it,
                // otherwise the choice the user made in the drop-down would
                // be ignored.  (A section that was only chosen by name is
                // lost with the name, and the engine then asks the user to
                // pick one.)
                self.sync_target();
                self.set_status("已粘贴文本到源文件框。", false);
            }
            PANE_PATCH => {
                self.patch.text = text;
                self.patch.path = None;
                self.focused_pane = PANE_PATCH;
                self.reparse_patch();
                self.set_status("已粘贴补丁文本。", false);
            }
            _ => {}
        }
    }

    fn apply(&mut self) {
        self.report.clear();
        if self.src.text.is_empty() && self.src.path.is_none() {
            self.set_status("源文件是空的。", true);
            return;
        }
        if self.patch.text.trim().is_empty() {
            self.set_status("补丁是空的。", true);
            return;
        }
        let src_path = self.src_path_str();
        // A section the user picked by hand wins.  Otherwise the section is
        // looked up by path, so that a patch with several same-named
        // sections cannot be applied to the wrong file by accident.
        let target = if self.target_pinned {
            Some(self.target)
        } else {
            None
        };
        match patch::apply_patch(
            &self.src.text,
            &self.patch.text,
            src_path.as_deref(),
            target,
        ) {
            Ok((text, report)) => {
                self.result = text;
                self.result_path = None;
                // The lookup may have picked another section: keep the
                // drop-down in sync with what was actually applied.
                if !self.target_pinned {
                    self.target = report.section_index;
                }
                for note in &report.notes {
                    self.report.push((note.clone(), false));
                }
                for warning in &report.warnings {
                    self.report.push((warning.clone(), true));
                }
                // 每次成功应用都留下一条历史（src / patch / 结果）。
                let mut history_note = String::new();
                let mut history_failed = false;
                let entry = history::NewEntry {
                    // A patch that creates a file does not use the loaded
                    // source at all, so the record must not point at it.
                    src_path: if report.creates_file {
                        None
                    } else {
                        self.src.path.as_ref().map(|p| p.display().to_string())
                    },
                    patch_path: self.patch.path.as_ref().map(|p| p.display().to_string()),
                    section: report.section.clone(),
                    hunks_applied: report.hunks_applied,
                    hunks_total: report.hunks_total,
                    src_text: if report.creates_file {
                        String::new()
                    } else {
                        self.src.text.clone()
                    },
                    patch_text: self.patch.text.clone(),
                    result_text: self.result.clone(),
                };
                if let Err(e) = self.save_history(&entry) {
                    self.history_error = Some(e.clone());
                    history_note = format!("（历史记录保存失败：{e}）");
                    history_failed = true;
                } else if self.history_open {
                    self.refresh_history();
                }
                let warn_note = if report.warnings.is_empty() {
                    String::new()
                } else {
                    format!(" · ⚠ {} 条警告（见结果框上方）", report.warnings.len())
                };
                self.set_status(
                    format!(
                        "已应用 {} / {} 个 hunk → 结果框（{}）{}{}",
                        report.hunks_applied,
                        report.hunks_total,
                        report.section,
                        warn_note,
                        history_note
                    ),
                    !report.warnings.is_empty() || history_failed,
                );
            }
            Err(e) => {
                self.set_status(format!("应用失败：{e}"), true);
            }
        }
    }

    // -- history ------------------------------------------------------------

    /// 懒打开历史库：只有真的要写历史或显示历史时才创建数据库文件。
    fn ensure_history(&mut self) -> Result<(), String> {
        if self.history.is_none() {
            self.history = Some(history::HistoryStore::open_default()?);
        }
        Ok(())
    }

    fn save_history(&mut self, entry: &history::NewEntry) -> Result<(), String> {
        self.ensure_history()?;
        let store = self.history.as_mut().expect("history store");
        store.insert(entry)?;
        Ok(())
    }

    /// 重新读取历史列表。
    fn refresh_history(&mut self) {
        if let Err(e) = self.ensure_history() {
            self.history_error = Some(e);
            self.history_rows.clear();
            return;
        }
        let store = self.history.as_ref().expect("history store");
        match store.list(HISTORY_LIST_LIMIT) {
            Ok(rows) => {
                self.history_rows = rows;
                self.history_error = None;
            }
            Err(e) => {
                self.history_error = Some(e);
                self.history_rows.clear();
            }
        }
    }

    /// 把一条历史回填到「源文件」与「补丁」框。
    fn restore_history(&mut self, id: i64) {
        let loaded = match self.history.as_ref() {
            Some(store) => store.load(id),
            None => Err("历史库还没打开。".to_string()),
        };
        match loaded {
            Ok(Some(item)) => {
                self.src.text = item.src_text;
                self.src.path = item.entry.src_path.as_ref().map(PathBuf::from);
                self.src_origin = self.src.path.clone();
                self.patch.text = item.patch_text;
                self.patch.path = item.entry.patch_path.as_ref().map(PathBuf::from);
                self.focused_pane = PANE_SRC;
                self.reparse_patch();
                self.set_status(
                    format!(
                        "已回填历史（{}）的源文件与补丁，可以直接再点「应用补丁」。",
                        history::format_local_time(item.entry.created_at)
                    ),
                    false,
                );
            }
            Ok(None) => self.set_status("这条历史已经不在库里了。", true),
            Err(e) => self.set_status(format!("读取历史失败：{e}"), true),
        }
    }

    fn delete_history(&mut self, id: i64) {
        let res = match self.history.as_ref() {
            Some(store) => store.delete(id),
            None => Err("历史库还没打开。".to_string()),
        };
        match res {
            Ok(()) => {
                self.refresh_history();
                self.set_status("已删除该条历史。", false);
            }
            Err(e) => self.set_status(format!("删除历史失败：{e}"), true),
        }
    }

    fn clear_history(&mut self) {
        let res = match self.history.as_ref() {
            Some(store) => store.clear(),
            None => Err("历史库还没打开。".to_string()),
        };
        match res {
            Ok(()) => {
                self.refresh_history();
                self.set_status("已清空全部历史。", false);
            }
            Err(e) => self.set_status(format!("清空历史失败：{e}"), true),
        }
    }

    fn save_result(&mut self) {
        if self.result.is_empty() {
            self.set_status("结果为空，先应用补丁。", true);
            return;
        }
        let default_name = self
            .src
            .path
            .as_ref()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .map(|n| match n.rsplit_once('.') {
                Some((stem, ext)) => format!("{stem}.patched.{ext}"),
                None => format!("{n}.patched"),
            })
            .unwrap_or_else(|| "result.txt".to_string());

        let picked = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .set_title("保存补丁后的文件")
            .save_file();
        if let Some(path) = picked {
            match std::fs::write(&path, self.result.as_bytes()) {
                Ok(()) => {
                    self.result_path = Some(path.clone());
                    self.set_status(format!("已保存到 {}", path.display()), false);
                }
                Err(e) => self.set_status(format!("保存失败：{e}"), true),
            }
        }
    }

    // -- rendering --------------------------------------------------------

    fn pane_header(&mut self, ui: &mut egui::Ui, pane: usize, title: &str, open_label: &str) -> bool {
        let mut open_clicked = false;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(title).strong());
            if ui.button(open_label).clicked() {
                open_clicked = true;
            }
            if ui.button("粘贴").clicked() {
                self.paste_into(pane);
            }
            if ui.button("清空").clicked() {
                match pane {
                    PANE_SRC => {
                        self.src.text.clear();
                        self.src.path = None;
                        self.src_origin = None;
                        self.target_pinned = false;
                        self.sync_target();
                    }
                    PANE_PATCH => {
                        self.patch.text.clear();
                        self.patch.path = None;
                        self.sections.clear();
                        self.section_error = None;
                        self.target = 0;
                        self.target_pinned = false;
                    }
                    _ => {}
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let hint = match pane {
                    PANE_SRC => self
                        .src
                        .path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "拖拽文件到这里".into()),
                    PANE_PATCH => self
                        .patch
                        .path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "拖拽 .patch/.diff 到这里".into()),
                    _ => self
                        .result_path
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "应用补丁后生成".into()),
                };
                let hint = match pane {
                    PANE_SRC => format!("{hint} · {} 行", self.src.text.lines().count()),
                    PANE_PATCH => format!("{hint} · {} 行", self.patch.text.lines().count()),
                    _ => hint,
                };
                ui.label(egui::RichText::new(hint).small().color(egui::Color32::GRAY));
            });
        });
        open_clicked
    }

    fn draw_src_pane(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let hover = ui.ctx().rect_contains_pointer(ui.layer_id(), rect);
        let frame = pane_frame(hover && self.drag_target() == PANE_SRC);
        frame.show(ui, |ui| {
            let open = self.pane_header(ui, PANE_SRC, "① 源文件 (src)", "打开文件…");
            if open {
                self.open_file_dialog(PANE_SRC);
            }
            ui.add_space(2.0);
            let state = {
                let text = &mut self.src.text;
                scrollable_text_area(ui, src_scroll_id(), src_edit_id(), text, 10)
            };
            if state.changed {
                // The text no longer is the file's content, but the source is
                // still that file – so `src_origin` (the path the section
                // lookup works with) has to survive the edit.
                self.src.path = None;
                self.focused_pane = PANE_SRC;
            }
        });
    }

    fn draw_patch_pane(&mut self, ui: &mut egui::Ui, rect: egui::Rect) {
        let hover = ui.ctx().rect_contains_pointer(ui.layer_id(), rect);
        let frame = pane_frame(hover && self.drag_target() == PANE_PATCH);
        frame.show(ui, |ui| {
            let open = self.pane_header(ui, PANE_PATCH, "② 补丁 (patch)", "打开补丁…");
            if open {
                self.open_file_dialog(PANE_PATCH);
            }
            ui.horizontal(|ui| {
                if self.sections.len() > 1 {
                    ui.label("补丁内文件：");
                    let idx = self.target.min(self.sections.len() - 1);
                    let before = self.target;
                    let mut picked = false;
                    egui::ComboBox::from_id_salt("target_file")
                        .selected_text(self.sections[idx].display_path())
                        .show_ui(ui, |ui| {
                            for (i, section) in self.sections.iter().enumerate() {
                                let response =
                                    ui.selectable_value(&mut self.target, i, section.display_path());
                                if response.clicked() {
                                    picked = true;
                                }
                            }
                        });
                    // A click on an entry is an explicit choice – also when it
                    // is the entry that was already selected: the index does
                    // not change then, but the user did pick that section.
                    if picked {
                        self.on_section_picked();
                    } else {
                        // The drop-down writes the new index straight into
                        // `target`; a change means the user picked the section
                        // by hand.
                        self.on_combo_changed(before);
                    }
                } else if let Some(err) = &self.section_error {
                    ui.label(
                        egui::RichText::new(format!("补丁解析失败：{err}"))
                            .color(egui::Color32::LIGHT_RED),
                    );
                } else if !self.sections.is_empty() {
                    ui.label("补丁含 1 个文件段落");
                }
            });
            ui.add_space(2.0);
            let state = {
                let text = &mut self.patch.text;
                scrollable_text_area(ui, patch_scroll_id(), patch_edit_id(), text, 8)
            };
            if state.changed {
                self.patch.path = None;
                self.focused_pane = PANE_PATCH;
                self.reparse_patch();
            }
        });
    }

    fn draw_result_pane(&mut self, ui: &mut egui::Ui) {
        let frame = pane_frame(false);
        frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("③ 结果 (result)").strong());
                if ui.button("保存为…").clicked() {
                    self.save_result();
                }
                if ui.button("复制结果").clicked() {
                    ui.ctx().copy_text(self.result.clone());
                    self.set_status("结果已复制到剪贴板。", false);
                }
                if ui.button("清空结果").clicked() {
                    self.result.clear();
                    self.result_path = None;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let lines = self.result.lines().count();
                    ui.label(
                        egui::RichText::new(format!("{lines} 行"))
                            .small()
                            .color(egui::Color32::GRAY),
                    );
                });
            });
            ui.add_space(2.0);
            // The notes and warnings of the engine have to be visible: a
            // patch section that belongs to another file, or a hunk that had
            // to be placed by content instead of by line number, changes the
            // result – silently.
            for (text, is_warning) in &self.report {
                let color = if *is_warning {
                    egui::Color32::from_rgb(255, 170, 90)
                } else {
                    egui::Color32::GRAY
                };
                let marker = if *is_warning { "⚠" } else { "·" };
                ui.label(egui::RichText::new(format!("{marker} {text}")).small().color(color));
            }
            if !self.report.is_empty() {
                ui.separator();
            }
            let mut buffer = ReadOnlyBuffer(self.result.clone());
            scrollable_text_area(
                ui,
                result_scroll_id(),
                egui::Id::unique(("patcher", "result_text")),
                &mut buffer,
                10,
            );
        });
    }

    /// The history window: every successful application, newest first.
    fn draw_history_window(&mut self, ctx: &egui::Context) {
        let mut open = self.history_open;
        egui::Window::new("历史记录")
            .open(&mut open)
            .default_width(760.0)
            .default_height(480.0)
            .resizable(true)
            .show(ctx, |ui| {
                if let Some(err) = &self.history_error {
                    ui.colored_label(
                        egui::Color32::from_rgb(255, 120, 120),
                        format!("历史库出错：{err}"),
                    );
                }

                ui.horizontal(|ui| {
                    let count = self
                        .history
                        .as_ref()
                        .and_then(|s| s.count().ok())
                        .unwrap_or(self.history_rows.len());
                    let db_path = self
                        .history
                        .as_ref()
                        .map(|s| s.path().display().to_string())
                        .unwrap_or_else(|| "（未打开）".to_string());
                    ui.label(egui::RichText::new(format!("共 {count} 条")).small());
                    ui.label(
                        egui::RichText::new(format!("数据库：{db_path}"))
                            .small()
                            .color(egui::Color32::GRAY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("清空全部").clicked() {
                            self.clear_history();
                        }
                        if ui.button("刷新").clicked() {
                            self.refresh_history();
                        }
                    });
                });
                ui.separator();

                if self.history_rows.is_empty() {
                    ui.label(
                        egui::RichText::new("还没有历史记录。每次成功应用补丁都会自动记一条。")
                            .color(egui::Color32::GRAY),
                    );
                }

                let rows = self.history_rows.clone();
                egui::ScrollArea::vertical()
                    .id_salt("history_list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for entry in rows {
                            let frame = egui::Frame::group(ui.style());
                            let mut restore = false;
                            let mut remove = false;
                            frame.show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(history::format_local_time(entry.created_at))
                                            .strong(),
                                    );
                                    ui.label(format!("{} ⇄ {}", file_label(entry.src_path.as_deref()), file_label(entry.patch_path.as_deref())));
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "hunk {}/{}",
                                            entry.hunks_applied, entry.hunks_total
                                        ))
                                        .small()
                                        .color(egui::Color32::GRAY),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui.button("删除").clicked() {
                                                remove = true;
                                            }
                                            if ui.button("回填").clicked() {
                                                restore = true;
                                            }
                                        },
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(format!(
                                        "目标：{} · 源 {} B · 结果 {} B",
                                        entry.section, entry.src_bytes, entry.result_bytes
                                    ))
                                    .small()
                                    .color(egui::Color32::GRAY),
                                );
                            });
                            if restore {
                                self.restore_history(entry.id);
                            }
                            if remove {
                                self.delete_history(entry.id);
                            }
                        }
                    });
            });
        self.history_open = open;
    }

    fn open_file_dialog(&mut self, pane: usize) {
        let mut dialog = rfd::FileDialog::new().set_title(if pane == PANE_SRC {
            "选择源文件"
        } else {
            "选择补丁文件"
        });
        if pane == PANE_PATCH {
            dialog = dialog.add_filter("补丁文件", &["patch", "diff", "txt"]);
        }
        if let Some(path) = dialog.pick_file() {
            self.load_file_into(pane, &path);
        }
    }

    /// Which pane a file drop should go to, based on the pointer position.
    fn drag_target(&self) -> usize {
        let pos = self.pointer_pos;
        for (i, rect) in self.pane_rects.iter().enumerate() {
            if let Some(rect) = rect {
                if rect.contains(pos) {
                    return i;
                }
            }
        }
        PANE_SRC
    }

    fn load_example(&mut self) {
        self.src.text = "fn main() {\n    println!(\"hello\");\n}\n".to_string();
        self.src.path = None;
        self.src_origin = None;
        self.patch.text = "--- a/demo.rs\n+++ b/demo.rs\n@@ -1,3 +1,4 @@\n fn main() {\n+    let name = \"world\";\n     println!(\"hello\");\n }\n".to_string();
        self.patch.path = None;
        self.reparse_patch();
        self.set_status("已载入示例，可直接点「应用补丁」。", false);
    }
}

/// Heuristic: does this text look like a unified diff?
fn looks_like_diff(text: &str) -> bool {
    let mut has_header = false;
    let mut has_hunk = false;
    for line in text.lines().take(200) {
        let line = line.trim_end();
        if line.starts_with("diff --git ") || line.starts_with("Index: ") {
            has_header = true;
        }
        if line.starts_with("@@ ") || line.starts_with("@@@") {
            has_hunk = true;
        }
        if line.starts_with("--- ") && text.contains("\n+++ ") {
            has_header = true;
        }
    }
    has_header && has_hunk
}

fn pane_frame(highlight: bool) -> egui::Frame {    let stroke = if highlight {
        egui::Stroke::new(2.0, egui::Color32::from_rgb(80, 160, 255))
    } else {
        egui::Stroke::new(1.0, egui::Color32::from_gray(60))
    };
    egui::Frame::new()
        .fill(egui::Color32::from_gray(28))
        .stroke(stroke)
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(8))
}

fn install_cjk_font(ctx: &egui::Context) {
    let candidates = [
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    ];
    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data = egui::FontData::from_owned(bytes);
        let mut fonts = egui::FontDefinitions::default();
        let name = "cjk".to_string();
        fonts.font_data.insert(name.clone(), std::sync::Arc::new(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push(name.clone());
        }
        ctx.set_fonts(fonts);
        return;
    }
}

/// A text buffer that refuses edits — used for the result box.
struct ReadOnlyBuffer(String);

impl egui::TextBuffer for ReadOnlyBuffer {
    fn is_mutable(&self) -> bool {
        false
    }
    fn as_str(&self) -> &str {
        &self.0
    }
    fn insert_text(&mut self, _text: &str, _char_index: epaint::text::CharIndex) -> usize {
        0
    }
    fn delete_char_range(&mut self, _char_range: std::ops::Range<epaint::text::CharIndex>) {}
    fn type_id(&self) -> core::any::TypeId {
        core::any::TypeId::of::<Self>()
    }
}

impl eframe::App for PatcherApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pointer_pos = ctx
            .input(|i| i.pointer.latest_pos())
            .unwrap_or(egui::Pos2::ZERO);

        // 1) drag & drop
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            let target = self.drag_target();
            let file = dropped[0].clone();
            let ext = file
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let pane = {
                let head = std::fs::read(&file)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b[..b.len().min(4096)]).to_string())
                    .unwrap_or_default();
                self.pane_for_payload(&head, &ext)
                    .unwrap_or(if target == PANE_PATCH { PANE_PATCH } else { PANE_SRC })
            };
            if target == PANE_RESULT && pane == PANE_SRC {
                self.set_status(
                    "结果框是只读的：请把文件拖到「源文件」框或「补丁」框。",
                    true,
                );
            } else {
                self.load_file_into(pane, &file);
            }
            if dropped.len() > 1 {
                self.set_status(
                    format!("只处理了第一个文件（其余 {} 个已忽略）。", dropped.len() - 1),
                    false,
                );
            }
        }

        // 2) keyboard: Ctrl+V pastes a file (clipboard file) or text into the
        //    focused box.  egui only raises `Event::Paste` for *text*, so the
        //    clipboard-file case has to be handled here.
        let (ctrl_v, ctrl_enter, ctrl_shift_l, ctrl_shift_c) = ctx.input(|i| {
            (
                i.modifiers.ctrl && !i.modifiers.shift && i.key_pressed(egui::Key::V),
                i.modifiers.ctrl && i.key_pressed(egui::Key::Enter),
                i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::L),
                i.modifiers.ctrl && i.modifiers.shift && i.key_pressed(egui::Key::C),
            )
        });

        let src_focused = ctx.memory(|m| m.has_focus(src_edit_id()));
        let patch_focused = ctx.memory(|m| m.has_focus(patch_edit_id()));
        let text_edit_focused = src_focused || patch_focused;
        if src_focused {
            self.focused_pane = PANE_SRC;
        } else if patch_focused {
            self.focused_pane = PANE_PATCH;
        }

        if ctrl_v {
            // A file on the clipboard wins over plain text.
            let payload = clipboard::read_payload();
            if let Some(file) = payload.files.first().cloned() {
                let ext = file
                    .extension()
                    .map(|e| e.to_string_lossy().to_lowercase())
                    .unwrap_or_default();
                let head = std::fs::read(&file)
                    .ok()
                    .map(|b| String::from_utf8_lossy(&b).to_string())
                    .unwrap_or_default();
                let pane = self.pane_for_payload(&head, &ext).unwrap_or({
                    if patch_focused {
                        PANE_PATCH
                    } else {
                        PANE_SRC
                    }
                });
                self.load_file_into(pane, &file);
            } else if !text_edit_focused {
                // No text box has the focus, so egui would not paste anything:
                // put the clipboard text into the box the user worked in last.
                if let Some(text) = payload.text {
                    let ext = "";
                    let pane = self.pane_for_payload(&text, ext).unwrap_or(self.focused_pane);
                    self.set_text_into(pane, text);
                } else {
                    self.set_status("剪贴板是空的。", true);
                }
            }
        }

        if ctrl_enter {
            self.apply();
        }

        if ctrl_shift_l {
            self.load_example();
        }

        if ctrl_shift_c {
            if self.result.is_empty() {
                self.set_status("结果为空，先应用补丁。", true);
            } else {
                ctx.copy_text(self.result.clone());
                self.set_status("结果已复制到剪贴板。", false);
            }
        }

        egui::CentralPanel::default().show(ui, |ui| {
            let area = ui.available_size();
            let toolbar_h = 34.0;
            let status_h = 26.0;

            ui.horizontal(|ui| {
                if ui
                    .add_sized(
                        [120.0, 30.0],
                        egui::Button::new(egui::RichText::new("▶ 应用补丁").strong()),
                    )
                    .clicked()
                {
                    self.apply();
                }
                if ui.button("清空全部").clicked() {
                    self.src.text.clear();
                    self.src.path = None;
                    self.src_origin = None;
                    self.patch.text.clear();
                    self.patch.path = None;
                    self.result.clear();
                    self.result_path = None;
                    self.sections.clear();
                    self.section_error = None;
                    self.target = 0;
                    self.target_pinned = false;
                    self.report.clear();
                    self.set_status("已清空。", false);
                }
                if ui.button("载入示例").clicked() {
                    self.load_example();
                }
                if ui.button("历史记录").clicked() {
                    self.history_open = true;
                    self.refresh_history();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new("Ctrl+Enter 应用 · Ctrl+V 粘贴 · Ctrl+Shift+C 复制结果")
                            .small()
                            .color(egui::Color32::GRAY),
                    );
                });
            });
            ui.add_space(4.0);

            let body = (area.y - toolbar_h - status_h - 12.0).max(120.0);
            let src_h = body * 0.30;
            let patch_h = body * 0.34;
            let res_h = body - src_h - patch_h - 16.0;

            let (rect_src, _) =
                ui.allocate_exact_size(egui::vec2(area.x, src_h), egui::Sense::hover());
            self.pane_rects[0] = Some(rect_src);
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(rect_src),
                |ui| self.draw_src_pane(ui, rect_src),
            );

            let (rect_patch, _) =
                ui.allocate_exact_size(egui::vec2(area.x, patch_h), egui::Sense::hover());
            self.pane_rects[1] = Some(rect_patch);
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(rect_patch),
                |ui| self.draw_patch_pane(ui, rect_patch),
            );

            let (rect_res, _) = ui
                .allocate_exact_size(egui::vec2(area.x, res_h.max(60.0)), egui::Sense::hover());
            self.pane_rects[2] = Some(rect_res);
            ui.scope_builder(
                egui::UiBuilder::new().max_rect(rect_res),
                |ui| self.draw_result_pane(ui),
            );

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let color = if self.status_error {
                    egui::Color32::from_rgb(255, 120, 120)
                } else {
                    egui::Color32::LIGHT_GRAY
                };
                ui.label(egui::RichText::new(&self.status).color(color).small());
            });
        });

        // 历史记录是一个独立窗口，浮在主界面之上。
        self.draw_history_window(&ctx);
    }
}

#[cfg(test)]
mod section_tests {
    use super::*;

    const TWO_FILE_PATCH: &str = "--- a/one.txt\n+++ b/one.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/two.txt\n+++ b/two.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";

    /// A source file in a temp directory.  The *file name* is what the patch
    /// is matched against, so it has to be the name of the section.
    fn temp_source(dir: &str, name: &str, content: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    /// The file section must follow the source file — no matter whether the
    /// patch or the source file was loaded first.
    #[test]
    fn the_section_follows_the_source_file_whatever_the_load_order() {
        // 1) the patch first, the source file second
        let mut app = PatcherApp::new_state();
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();
        assert_eq!(app.sections.len(), 2);
        assert_eq!(app.target, 0, "without a source file the first section is used");

        let path = temp_source("patcher_select_order", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(app.target, 1, "the section of the source file must win");
        let src_path = app.src_path_str();
        let (out, _) = patch::apply_patch(
            &app.src.text,
            &app.patch.text,
            src_path.as_deref(),
            Some(app.target),
        )
        .unwrap();
        assert_eq!(out, "TWO\n");
        let _ = std::fs::remove_file(&path);

        // 2) the source file first, the patch second
        let mut app = PatcherApp::new_state();
        let path = temp_source("patcher_select_order", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();
        assert_eq!(app.target, 1);
        let src_path = app.src_path_str();
        let (out, _) = patch::apply_patch(
            &app.src.text,
            &app.patch.text,
            src_path.as_deref(),
            Some(app.target),
        )
        .unwrap();
        assert_eq!(out, "TWO\n");
        let _ = std::fs::remove_file(&path);
    }

    /// A section the user picked by hand must not be overridden by the
    /// name-based choice.
    #[test]
    fn a_hand_picked_section_wins_over_the_name() {
        let mut app = PatcherApp::new_state();
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();
        let path = temp_source("patcher_select_hand", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(app.target, 1);

        // The user picks the first section in the drop-down.
        app.target = 0;
        app.target_pinned = true;
        app.sync_target();
        assert_eq!(app.target, 0, "a hand-picked section must not be overridden");
        let _ = std::fs::remove_file(&path);
    }

    /// The drop-down itself must mark the choice as "made by hand".
    ///
    /// The widget writes the new index into `target` and then reports the
    /// previous index; that report is what pins the choice.
    #[test]
    fn a_section_picked_in_the_drop_down_is_pinned() {
        let mut app = PatcherApp::new_state();
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();
        let path = temp_source("patcher_select_dropdown", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(app.target, 1, "the section of the source file must win");
        assert!(!app.target_pinned);

        // The user opens the drop-down and picks the first section.
        let before = app.target;
        app.target = 0;
        app.on_combo_changed(before);

        assert!(app.target_pinned, "the pick must be remembered");
        app.sync_target();
        assert_eq!(app.target, 0, "the hand-picked section must survive the sync");
        let _ = std::fs::remove_file(&path);
    }

    /// A new source file releases the pin: the section follows the file again.
    #[test]
    fn a_new_source_file_releases_the_pin() {
        let mut app = PatcherApp::new_state();
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();

        let one = temp_source("patcher_select_release", "one.txt", "one\n");
        app.load_file_into(PANE_SRC, &one);
        assert_eq!(app.target, 0);

        // The user picks the other section by hand.
        let before = app.target;
        app.target = 1;
        app.on_combo_changed(before);
        assert!(app.target_pinned);

        // Another source file arrives: the pin is released and the section
        // follows the new file again.
        let two = temp_source("patcher_select_release", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &two);
        assert!(!app.target_pinned, "a new source file releases the pin");
        assert_eq!(app.target, 1, "the section must follow the new source file");

        let _ = std::fs::remove_file(&one);
        let _ = std::fs::remove_file(&two);
    }

    /// A patch with two sections that carry the same file name in different
    /// directories.
    const SAME_NAME_PATCH: &str = "--- a/sub/one.txt\n+++ b/sub/one.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n--- a/other/one.txt\n+++ b/other/one.txt\n@@ -1,1 +1,1 @@\n-two\n+TWO\n";

    /// The directory of the source file decides between the two sections.
    #[test]
    fn the_directory_of_the_source_file_decides_the_section() {
        let mut app = PatcherApp::new_state();
        app.patch.text = SAME_NAME_PATCH.to_string();
        app.reparse_patch();
        assert_eq!(app.sections.len(), 2);

        // The source file sits in "other", so the second section belongs to
        // it — even though both sections are called "one.txt".
        let path = temp_source("patcher_select_path/other", "one.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(
            app.name_matched_section(),
            Some(1),
            "the path of the source file must decide"
        );
        assert_eq!(app.target, 1);
        let _ = std::fs::remove_file(&path);
    }

    /// When the path does not tell the sections apart, the choice stays with
    /// the user: no section is picked automatically.
    #[test]
    fn same_named_sections_stay_with_the_user() {
        let mut app = PatcherApp::new_state();
        app.patch.text = SAME_NAME_PATCH.to_string();
        app.reparse_patch();

        let path = temp_source("patcher_select_same_name", "one.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(
            app.name_matched_section(),
            None,
            "an ambiguous patch must not pick a section on its own"
        );
        let _ = std::fs::remove_file(&path);
    }

    // -- F9: the engine report must reach the user ------------------------

    /// A warning of the engine must not vanish into a hidden field.
    ///
    /// The report was collected but never drawn, so a patch that was applied
    /// with warnings looked exactly like a clean run.
    #[test]
    fn the_engine_warnings_reach_the_report_and_the_status() {
        let dir = std::env::temp_dir().join("patcher_report_warnings");
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = PatcherApp::new_state();
        // The test must not write into the real history database.
        app.history = Some(
            history::HistoryStore::open_at(&dir.join("history.db")).expect("history store"),
        );
        // A single section that points at a file with another name.
        app.patch.text = "--- a/one.txt\n+++ b/one.txt\n@@ -1,1 +1,1 @@\n-one\n+ONE\n".to_string();
        app.reparse_patch();
        let path = temp_source("patcher_report_warnings", "different.txt", "one\n");
        app.load_file_into(PANE_SRC, &path);

        app.apply();

        assert_eq!(app.result, "ONE\n", "the patch must have been applied");
        let warnings: Vec<&String> = app
            .report
            .iter()
            .filter(|(_, is_warning)| *is_warning)
            .map(|(text, _)| text)
            .collect();
        assert!(
            warnings.iter().any(|w| w.contains("不同名")),
            "the engine warning must be visible in the report: {warnings:?}"
        );
        assert!(
            app.status.contains("警告"),
            "the status line must point at the warnings: {}",
            app.status
        );
        let _ = std::fs::remove_file(&path);
    }

    // -- F10: the section shown must be the section applied ---------------

    /// The section the drop-down shows must be the section that is applied.
    ///
    /// Editing the source text used to drop the path of the source file, so
    /// the name-based lookup failed and the patcher refused to apply a
    /// multi-file patch at all.
    #[test]
    fn an_edited_source_still_applies_the_shown_section() {
        let dir = std::env::temp_dir().join("patcher_edited_source");
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = PatcherApp::new_state();
        app.history = Some(
            history::HistoryStore::open_at(&dir.join("history.db")).expect("history store"),
        );
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();
        let path = temp_source("patcher_edited_source", "two.txt", "two\n");
        app.load_file_into(PANE_SRC, &path);
        assert_eq!(app.target, 1, "the section of the source file must win");

        // The user types into the source box: the path of the *file* is
        // dropped (the text no longer matches the file), but the source is
        // still that file.
        app.src.text.push_str("more\n");
        app.src.path = None;
        assert!(
            app.src_origin.is_some(),
            "the origin of the source must survive the edit"
        );

        app.apply();

        assert!(
            !app.status.contains("文件段落"),
            "the patch must not be refused: {}",
            app.status
        );
        assert_eq!(app.result, "TWO\nmore\n", "the shown section must be applied");
        let _ = std::fs::remove_file(&path);
    }

    /// A paste must not release a section the user picked by hand.
    ///
    /// A pasted text has no file behind it, so the name-based lookup cannot
    /// decide any more.  Releasing the hand-picked section there would leave
    /// the drop-down showing a choice that is then ignored.
    #[test]
    fn a_hand_picked_section_survives_a_paste() {
        let dir = std::env::temp_dir().join("patcher_pasted_source");
        std::fs::create_dir_all(&dir).unwrap();
        let mut app = PatcherApp::new_state();
        app.history = Some(
            history::HistoryStore::open_at(&dir.join("history.db")).expect("history store"),
        );
        app.patch.text = TWO_FILE_PATCH.to_string();
        app.reparse_patch();

        // The user picks the first section in the drop-down.
        app.target = 0;
        app.on_section_picked();
        assert!(app.target_pinned);

        // Then pastes the source text.
        app.set_text_into(PANE_SRC, "one\n".to_string());

        assert!(
            app.target_pinned,
            "a paste must not release the hand-picked section"
        );
        assert_eq!(app.target, 0, "the drop-down must keep showing the choice");

        app.apply();

        assert_eq!(app.result, "ONE\n", "the picked section must be applied");
    }
}

#[cfg(test)]
mod layout_tests {
    use super::*;

    /// Regression test for "big content blows up the text box".
    ///
    /// A multiline `TextEdit` is as tall as its content and does not scroll by
    /// itself, so it must live inside a `ScrollArea`.  With that in place the
    /// pane keeps its height and the text becomes scrollable instead of
    /// unreachable.
    #[test]
    fn big_text_keeps_the_pane_height_and_stays_scrollable() {
        let mut text = "let x = 1;\n".repeat(500);
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 400.0),
        ));

        let mut scope_rect = egui::Rect::ZERO;
        let mut state = TextAreaState {
            changed: false,
            content_size: egui::Vec2::ZERO,
            viewport: egui::Rect::ZERO,
            scroll_offset: egui::Vec2::ZERO,
        };
        let out = ctx.run_ui(input, |ui| {
            let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 120.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(pane), |ui| {
                state = scrollable_text_area(
                    ui,
                    egui::Id::unique(("patcher", "test_scroll")),
                    egui::Id::unique(("patcher", "test_text")),
                    &mut text,
                    10,
                );
                scope_rect = ui.min_rect();
            });
        });
        out.drop_without_applying_deltas();
        let viewport = state.viewport;
        let content_size = state.content_size;

        // The pane must not grow to the height of the text …
        assert!(
            scope_rect.height() <= 120.0,
            "pane grew with the content: {scope_rect:?}"
        );
        assert!(
            viewport.height() <= 120.0,
            "scroll viewport grew with the content: {viewport:?}"
        );
        // … while the content is taller than the viewport, i.e. scrollable.
        assert!(
            content_size.y > 1000.0 && content_size.y.is_finite(),
            "content should be scrollable, got {content_size:?}"
        );
    }

    fn scroll_id() -> egui::Id {
        egui::Id::unique(("patcher", "layout_scroll"))
    }
    fn edit_id() -> egui::Id {
        egui::Id::unique(("patcher", "layout_text"))
    }

    /// Render one frame of a 120 px high pane holding `text`, feeding `events`.
    fn frame(
        ctx: &egui::Context,
        text: &mut String,
        events: Vec<egui::Event>,
    ) -> (TextAreaState, egui::Rect) {
        let mut input = egui::RawInput::default();
        input.screen_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(900.0, 400.0),
        ));
        input.events = events;

        let mut state = TextAreaState {
            changed: false,
            content_size: egui::Vec2::ZERO,
            viewport: egui::Rect::ZERO,
            scroll_offset: egui::Vec2::ZERO,
        };
        let mut scope_rect = egui::Rect::ZERO;
        let out = ctx.run_ui(input, |ui| {
            let pane = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(900.0, 120.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(pane), |ui| {
                state = scrollable_text_area(ui, scroll_id(), edit_id(), text, 10);
                scope_rect = ui.min_rect();
            });
        });
        out.drop_without_applying_deltas();
        (state, scope_rect)
    }

    /// The wheel must scroll the content, not blow up the pane.
    ///
    /// Note the sign convention of egui: a *negative* wheel delta scrolls the
    /// content down (the same way winit reports a downward wheel turn on
    /// Windows), i.e. it increases the scroll offset.
    #[test]
    fn big_text_scrolls_with_the_mouse_wheel() {
        let mut text = "let x = 1;\n".repeat(500);
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());

        // Frame 1: lay the text out.
        let (state, _) = frame(&ctx, &mut text, vec![]);
        assert!(
            state.scroll_offset.y == 0.0,
            "fresh pane should not be scrolled: {:?}",
            state.scroll_offset
        );

        // Frame 2: hover the pane and turn the wheel.
        let (state, scope_rect) = frame(
            &ctx,
            &mut text,
            vec![
                egui::Event::PointerMoved(egui::pos2(50.0, 60.0)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0.0, -400.0),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );

        assert!(
            state.scroll_offset.y > 0.0,
            "wheel did not scroll the content: {:?}",
            state.scroll_offset
        );
        assert!(
            scope_rect.height() <= 120.0,
            "pane grew while scrolling: {scope_rect:?}"
        );
        assert!(
            state.viewport.height() <= 120.0,
            "viewport grew while scrolling: {:?}",
            state.viewport
        );
    }

    /// A pane holding a huge amount of text must still take keyboard input.
    #[test]
    fn big_text_still_accepts_keyboard_input() {
        let mut text = "let x = 1;\n".repeat(500);
        let ctx = egui::Context::default();
        ctx.set_fonts(egui::FontDefinitions::default());

        let click = egui::pos2(60.0, 30.0);
        // Move the pointer first, then press, then release: egui only hands a
        // press to a widget that was already hovered when the press happened.
        frame(&ctx, &mut text, vec![egui::Event::PointerMoved(click)]);
        let (state, _) = frame(
            &ctx,
            &mut text,
            vec![egui::Event::PointerButton {
                pos: click,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(!state.changed, "a click alone must not change the text");
        frame(
            &ctx,
            &mut text,
            vec![egui::Event::PointerButton {
                pos: click,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );

        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(edit_id()),
            "clicking the text area did not focus it"
        );

        let (state, _) = frame(
            &ctx,
            &mut text,
            vec![
                egui::Event::Key {
                    key: egui::Key::X,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("X".to_owned()),
            ],
        );

        assert!(
            state.changed,
            "typing into a large text area did not register"
        );
        assert!(
            text.contains('X'),
            "the typed character never reached the buffer"
        );
    }
}