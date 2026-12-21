//! Splitting a change by lines: a view for choosing which lines move into a new change before
//! it, and the `jj split` invocation that applies the choice.
//!
//! jj can only split by lines through a diff editor, so the split runs `jj split --tool` with a
//! tool that copies prepared file contents into jj's `$right` directory. That keeps the split a
//! single jj operation, and the tool's command line only contains temporary paths chosen here, so
//! no repository file name is ever interpreted by a shell.

use crate::jj::{self, FileChange, FileStatus};
use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    ClickEvent, Entity, EventEmitter, FocusHandle, Focusable, Render, Task, WeakEntity,
    uniform_list,
};
use std::{
    ops::Range,
    path::{Path, PathBuf},
};
use ui::{Checkbox, ToggleState, prelude::*};
use workspace::{
    Workspace,
    item::{Item, ItemEvent},
};

const CONTEXT_LINES: usize = 3;
const TOOL_NAME: &str = "zed-jj-split";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Removed,
    Added,
}

#[derive(Clone, Debug)]
pub struct Line {
    pub kind: LineKind,
    /// The line's text including its line ending, so selected lines reassemble byte for byte.
    pub text: String,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub enum Selection {
    Lines {
        lines: Vec<Line>,
        hunks: Vec<Range<usize>>,
    },
    /// Files that can't be split by lines (binary files, renames, copies and mode changes) move
    /// as a whole.
    WholeFile { selected: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    None,
    Partial,
    All,
}

impl Coverage {
    fn of(selected: usize, total: usize) -> Self {
        if selected == 0 {
            Coverage::None
        } else if selected == total {
            Coverage::All
        } else {
            Coverage::Partial
        }
    }

    fn toggle_state(self) -> ToggleState {
        match self {
            Coverage::None => ToggleState::Unselected,
            Coverage::Partial => ToggleState::Indeterminate,
            Coverage::All => ToggleState::Selected,
        }
    }
}

#[derive(Clone, Debug)]
pub struct SplitFile {
    pub change: FileChange,
    old: Vec<u8>,
    new: Vec<u8>,
    pub selection: Selection,
}

impl SplitFile {
    pub fn new(change: FileChange, old: Vec<u8>, new: Vec<u8>) -> Self {
        let selection = match (
            &change.status,
            std::str::from_utf8(&old),
            std::str::from_utf8(&new),
        ) {
            (FileStatus::Modified | FileStatus::Added | FileStatus::Removed, Ok(old), Ok(new))
                if old != new && !old.contains('\0') && !new.contains('\0') =>
            {
                let lines = diff_lines(old, new);
                let hunks = hunks(&lines);
                Selection::Lines { lines, hunks }
            }
            _ => Selection::WholeFile { selected: false },
        };
        Self {
            change,
            old,
            new,
            selection,
        }
    }

    pub fn coverage(&self) -> Coverage {
        match &self.selection {
            Selection::Lines { lines, .. } => {
                let changed = lines.iter().filter(|line| line.kind != LineKind::Context);
                let (total, selected) = changed.fold((0, 0), |(total, selected), line| {
                    (total + 1, selected + usize::from(line.selected))
                });
                Coverage::of(selected, total)
            }
            Selection::WholeFile { selected } => Coverage::of(usize::from(*selected), 1),
        }
    }

    pub fn hunk_coverage(&self, hunk_index: usize) -> Coverage {
        let Selection::Lines { lines, hunks } = &self.selection else {
            return Coverage::None;
        };
        let Some(hunk) = hunks.get(hunk_index) else {
            return Coverage::None;
        };
        let changed = lines[hunk.clone()]
            .iter()
            .filter(|line| line.kind != LineKind::Context);
        let (total, selected) = changed.fold((0, 0), |(total, selected), line| {
            (total + 1, selected + usize::from(line.selected))
        });
        Coverage::of(selected, total)
    }

    pub fn set_all(&mut self, selected: bool) {
        match &mut self.selection {
            Selection::Lines { lines, .. } => {
                for line in lines {
                    line.selected = selected && line.kind != LineKind::Context;
                }
            }
            Selection::WholeFile {
                selected: whole_file,
            } => *whole_file = selected,
        }
    }

    pub fn set_hunk(&mut self, hunk_index: usize, selected: bool) {
        if let Selection::Lines { lines, hunks } = &mut self.selection
            && let Some(hunk) = hunks.get(hunk_index)
        {
            for line in &mut lines[hunk.clone()] {
                line.selected = selected && line.kind != LineKind::Context;
            }
        }
    }

    pub fn toggle_line(&mut self, line_index: usize) {
        if let Selection::Lines { lines, .. } = &mut self.selection
            && let Some(line) = lines.get_mut(line_index)
            && line.kind != LineKind::Context
        {
            line.selected = !line.selected;
        }
    }

    /// The state of each path this file touches in the first (selected) part: `None` means the
    /// path doesn't exist there.
    fn first_part(&self) -> Vec<(String, Option<Vec<u8>>)> {
        let change = &self.change;
        match &self.selection {
            Selection::Lines { lines, .. } => {
                let line_ending: &[u8] = if self.new.windows(2).any(|pair| pair == b"\r\n") {
                    b"\r\n"
                } else {
                    b"\n"
                };
                let mut content = Vec::new();
                for line in lines {
                    let keep = match line.kind {
                        LineKind::Context => true,
                        LineKind::Removed => !line.selected,
                        LineKind::Added => line.selected,
                    };
                    if keep {
                        // A kept last line without a newline can be followed by selected added
                        // lines, which must not be joined onto it.
                        if !content.is_empty() && !content.ends_with(b"\n") {
                            content.extend_from_slice(line_ending);
                        }
                        content.extend_from_slice(line.text.as_bytes());
                    }
                }
                let exists = match change.status {
                    FileStatus::Added => self.coverage() != Coverage::None,
                    FileStatus::Removed => self.coverage() != Coverage::All,
                    _ => true,
                };
                vec![(change.path.clone(), exists.then_some(content))]
            }
            Selection::WholeFile { selected } => self.whole_file_state(*selected),
        }
    }

    /// The state of each path this file touches in the change being split, which is what jj puts
    /// in the diff editor's `$right` directory.
    fn second_part(&self) -> Vec<(String, Option<Vec<u8>>)> {
        self.whole_file_state(true)
    }

    fn whole_file_state(&self, after: bool) -> Vec<(String, Option<Vec<u8>>)> {
        let change = &self.change;
        let (old, new) = (Some(self.old.clone()), Some(self.new.clone()));
        match change.status {
            FileStatus::Modified => vec![(change.path.clone(), if after { new } else { old })],
            FileStatus::Added => vec![(change.path.clone(), after.then_some(self.new.clone()))],
            FileStatus::Removed => {
                vec![(change.path.clone(), (!after).then_some(self.old.clone()))]
            }
            FileStatus::Renamed => vec![
                (
                    change.source_path.clone(),
                    (!after).then_some(self.old.clone()),
                ),
                (change.path.clone(), after.then_some(self.new.clone())),
            ],
            FileStatus::Copied => vec![(change.path.clone(), after.then_some(self.new.clone()))],
        }
    }
}

fn diff_lines(old: &str, new: &str) -> Vec<Line> {
    let diff = similar::TextDiff::from_lines(old, new);
    diff.iter_all_changes()
        .map(|change| Line {
            kind: match change.tag() {
                similar::ChangeTag::Equal => LineKind::Context,
                similar::ChangeTag::Delete => LineKind::Removed,
                similar::ChangeTag::Insert => LineKind::Added,
            },
            text: change.value().to_string(),
            selected: false,
        })
        .collect()
}

/// Groups changed lines with up to [`CONTEXT_LINES`] of surrounding context, merging groups whose
/// context would overlap.
fn hunks(lines: &[Line]) -> Vec<Range<usize>> {
    let mut hunks: Vec<Range<usize>> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.kind == LineKind::Context {
            continue;
        }
        let start = index.saturating_sub(CONTEXT_LINES);
        let end = (index + 1 + CONTEXT_LINES).min(lines.len());
        match hunks.last_mut() {
            Some(last) if start <= last.end => last.end = end,
            _ => hunks.push(start..end),
        }
    }
    hunks
}

/// What the split tool must change in jj's `$right` directory, which starts out with every touched
/// path in its state in the change being split.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PreparedSplit {
    pub writes: Vec<(String, Vec<u8>)>,
    pub deletions: Vec<String>,
}

pub fn prepare(files: &[SplitFile]) -> PreparedSplit {
    let mut prepared = PreparedSplit::default();
    for file in files {
        let second_part = file.second_part();
        for (path, first) in file.first_part() {
            let second = second_part
                .iter()
                .find(|(second_path, _)| *second_path == path)
                .and_then(|(_, content)| content.as_ref());
            match (first, second) {
                (Some(first), Some(second)) if first == *second => {}
                (Some(first), _) => prepared.writes.push((path, first)),
                (None, Some(_)) => prepared.deletions.push(path),
                (None, None) => {}
            }
        }
    }
    prepared
}

pub fn overall_coverage(files: &[SplitFile]) -> Coverage {
    let coverages = files.iter().map(SplitFile::coverage).collect::<Vec<_>>();
    if coverages.iter().all(|coverage| *coverage == Coverage::None) {
        Coverage::None
    } else if coverages.iter().all(|coverage| *coverage == Coverage::All) {
        Coverage::All
    } else {
        Coverage::Partial
    }
}

/// Splits `commit_id` so that its first part has the prepared contents and the second keeps the
/// change's own tree, in a single jj operation.
pub async fn apply(
    root: PathBuf,
    commit_id: String,
    message: String,
    prepared: PreparedSplit,
) -> Result<()> {
    let directory = std::env::temp_dir().join(format!(
        "zed-jj-split-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default()
    ));
    let result = async {
        let (program, tool_args) = write_tool(&directory, &prepared)?;
        let mut args = vec![
            "--config".to_string(),
            format!("merge-tools.{TOOL_NAME}.program={}", toml_string(&program)),
            "--config".to_string(),
            format!(
                "merge-tools.{TOOL_NAME}.edit-args=[{}]",
                tool_args
                    .iter()
                    .map(|arg| toml_string(arg))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            "--config".to_string(),
            "ui.diff-instructions=false".to_string(),
        ];
        args.extend(
            [
                "split",
                "-r",
                &commit_id,
                "--tool",
                TOOL_NAME,
                &format!("--message={message}"),
            ]
            .map(str::to_string),
        );
        super::run_jj(root, args).await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(error) = std::fs::remove_dir_all(&directory) {
        log::warn!("failed to remove {}: {error}", directory.display());
    }
    result
}

/// Writes the prepared contents and the tool script, returning the program and arguments jj runs
/// with `$right` substituted.
fn write_tool(directory: &Path, prepared: &PreparedSplit) -> Result<(String, Vec<String>)> {
    let files = directory.join("files");
    std::fs::create_dir_all(&files)
        .with_context(|| format!("failed to create {}", files.display()))?;
    for (path, content) in &prepared.writes {
        let relative = jj::safe_relative_path(path).context("unsupported file path")?;
        let target = files.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        std::fs::write(&target, content)
            .with_context(|| format!("failed to write {}", target.display()))?;
    }
    let mut deletions = Vec::new();
    for path in &prepared.deletions {
        jj::safe_relative_path(path).context("unsupported file path")?;
        deletions.extend_from_slice(path.as_bytes());
        deletions.push(0);
    }
    let deletions_path = directory.join("deletions");
    std::fs::write(&deletions_path, deletions)
        .with_context(|| format!("failed to write {}", deletions_path.display()))?;

    let paths = [&files, &deletions_path].map(|path| path.to_string_lossy().into_owned());
    if cfg!(windows) {
        let script = directory.join("apply.ps1");
        std::fs::write(&script, WINDOWS_TOOL_SCRIPT)
            .with_context(|| format!("failed to write {}", script.display()))?;
        let mut args = [
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ]
        .map(str::to_string)
        .to_vec();
        args.push(script.to_string_lossy().into_owned());
        args.extend(paths);
        args.push("$right".to_string());
        Ok(("powershell.exe".to_string(), args))
    } else {
        let script = directory.join("apply.sh");
        std::fs::write(&script, UNIX_TOOL_SCRIPT)
            .with_context(|| format!("failed to write {}", script.display()))?;
        let mut args = vec![script.to_string_lossy().into_owned()];
        args.extend(paths);
        args.push("$right".to_string());
        Ok(("sh".to_string(), args))
    }
}

/// Deletes the NUL-separated paths in `$Deletions` from `$Right`, then copies the files under
/// `$Source` over it. Paths are only handled as data by .NET APIs, never as wildcards or code.
const WINDOWS_TOOL_SCRIPT: &str = r#"param([string]$Source, [string]$Deletions, [string]$Right)
$ErrorActionPreference = 'Stop'
foreach ($path in [IO.File]::ReadAllText($Deletions).Split([char]0, [StringSplitOptions]::RemoveEmptyEntries)) {
    $target = [IO.Path]::Combine($Right, $path)
    if ([IO.File]::Exists($target)) { [IO.File]::Delete($target) }
}
foreach ($file in [IO.Directory]::EnumerateFiles($Source, '*', [IO.SearchOption]::AllDirectories)) {
    $target = [IO.Path]::Combine($Right, $file.Substring($Source.Length).TrimStart('\', '/'))
    [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($target))
    [IO.File]::Copy($file, $target, $true)
}
"#;

/// The same as [`WINDOWS_TOOL_SCRIPT`]. `cp` overwrites existing files in place, which keeps their
/// permissions, such as the executable bit.
const UNIX_TOOL_SCRIPT: &str = r#"set -eu
source=$1
deletions=$2
right=$3
(cd "$right" && xargs -0 rm -f -- < "$deletions")
cp -R "$source"/. "$right"/
"#;

fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{:04X}", character as u32))
            }
            character => escaped.push(character),
        }
    }
    escaped.push('"');
    escaped
}

#[derive(Clone, Copy)]
enum Row {
    File(usize),
    Hunk(usize, usize),
    Line(usize, usize),
    WholeFile(usize),
}

pub enum SplitViewEvent {
    Close,
}

/// A tab for choosing the lines of a change that move into a new change before it.
pub struct SplitView {
    root: PathBuf,
    commit_id: String,
    title: SharedString,
    short_change_id: SharedString,
    files: Vec<SplitFile>,
    rows: Vec<Row>,
    description_editor: Entity<Editor>,
    focus_handle: FocusHandle,
    error: Option<SharedString>,
    apply_task: Option<Task<()>>,
}

impl SplitView {
    pub fn new(
        root: PathBuf,
        change: &jj::Change,
        description: &str,
        files: Vec<SplitFile>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let description_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(1, 6, window, cx);
            editor.set_text(description.trim_end(), window, cx);
            editor.set_placeholder_text("Description of the new change", window, cx);
            editor
        });
        let mut rows = Vec::new();
        for (file_index, file) in files.iter().enumerate() {
            rows.push(Row::File(file_index));
            match &file.selection {
                Selection::Lines { hunks, .. } => {
                    for (hunk_index, hunk) in hunks.iter().enumerate() {
                        rows.push(Row::Hunk(file_index, hunk_index));
                        rows.extend(hunk.clone().map(|line| Row::Line(file_index, line)));
                    }
                }
                Selection::WholeFile { .. } => rows.push(Row::WholeFile(file_index)),
            }
        }
        Self {
            root,
            commit_id: change.commit_id.clone(),
            title: change.title().into(),
            short_change_id: change.short_change_id().into(),
            files,
            rows,
            description_editor,
            focus_handle: cx.focus_handle(),
            error: None,
            apply_task: None,
        }
    }

    fn split(&mut self, cx: &mut Context<Self>) {
        if self.apply_task.is_some() || overall_coverage(&self.files) != Coverage::Partial {
            return;
        }
        let prepared = prepare(&self.files);
        let message = self.description_editor.read(cx).text(cx);
        let root = self.root.clone();
        let commit_id = self.commit_id.clone();
        self.error = None;
        self.apply_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(apply(root, commit_id, message, prepared))
                .await;
            this.update(cx, |this, cx| {
                this.apply_task = None;
                match result {
                    Ok(()) => cx.emit(SplitViewEvent::Close),
                    Err(error) => this.error = Some(format!("Split failed: {error:#}").into()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn render_row(&self, row: Row, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let (subheader_background, border_variant, deleted, added) = (
            colors.editor_subheader_background,
            colors.border_variant,
            colors.version_control_deleted,
            colors.version_control_added,
        );
        let checkbox = |id: String,
                        coverage: Coverage,
                        cx: &mut Context<Self>,
                        handler: Box<dyn Fn(&mut Self, bool)>| {
            Checkbox::new(SharedString::from(id), coverage.toggle_state())
                .on_click(cx.listener(move |this, state: &ToggleState, _, cx| {
                    handler(this, *state == ToggleState::Selected);
                    cx.notify();
                }))
                .into_any_element()
        };
        match row {
            Row::File(file_index) => {
                let file = &self.files[file_index];
                let status = match file.change.status {
                    FileStatus::Added => ("A", Color::Created),
                    FileStatus::Removed => ("D", Color::Deleted),
                    FileStatus::Renamed => ("R", Color::Modified),
                    FileStatus::Copied => ("C", Color::Modified),
                    FileStatus::Modified => ("M", Color::Modified),
                };
                let path = if file.change.source_path != file.change.path {
                    format!("{} → {}", file.change.source_path, file.change.path)
                } else {
                    file.change.path.clone()
                };
                h_flex()
                    .id(("jj-split-row", index))
                    .w_full()
                    .px_2()
                    .py_1()
                    .gap_2()
                    .bg(subheader_background)
                    .border_t_1()
                    .border_color(border_variant)
                    .child(checkbox(
                        format!("jj-split-file-{file_index}"),
                        file.coverage(),
                        cx,
                        Box::new(move |this, selected| this.files[file_index].set_all(selected)),
                    ))
                    .child(Label::new(status.0).color(status.1).size(LabelSize::Small))
                    .child(Label::new(path).size(LabelSize::Small))
                    .into_any_element()
            }
            Row::Hunk(file_index, hunk_index) => h_flex()
                .id(("jj-split-row", index))
                .w_full()
                .px_2()
                .gap_2()
                .child(checkbox(
                    format!("jj-split-hunk-{file_index}-{hunk_index}"),
                    self.files[file_index].hunk_coverage(hunk_index),
                    cx,
                    Box::new(move |this, selected| {
                        this.files[file_index].set_hunk(hunk_index, selected)
                    }),
                ))
                .child(
                    Label::new("Hunk")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
                .into_any_element(),
            Row::Line(file_index, line_index) => {
                let Selection::Lines { lines, .. } = &self.files[file_index].selection else {
                    return div().into_any_element();
                };
                let line = &lines[line_index];
                let (prefix, background, color) = match line.kind {
                    LineKind::Context => (" ", None, Color::Muted),
                    LineKind::Removed => ("-", Some(deleted.opacity(0.15)), Color::Deleted),
                    LineKind::Added => ("+", Some(added.opacity(0.15)), Color::Created),
                };
                let text = line
                    .text
                    .trim_end_matches(['\n', '\r'])
                    .replace('\t', "    ");
                let checkbox = if line.kind == LineKind::Context {
                    div().w(px(14.)).into_any_element()
                } else {
                    let state = if line.selected {
                        Coverage::All
                    } else {
                        Coverage::None
                    };
                    checkbox(
                        format!("jj-split-line-{file_index}-{line_index}"),
                        state,
                        cx,
                        Box::new(move |this, _| this.files[file_index].toggle_line(line_index)),
                    )
                };
                h_flex()
                    .id(("jj-split-row", index))
                    .w_full()
                    .px_2()
                    .gap_2()
                    .when_some(background, |row, background| row.bg(background))
                    .child(checkbox)
                    .child(
                        h_flex()
                            .font_buffer(cx)
                            .text_buffer(cx)
                            .gap_2()
                            .child(Label::new(prefix).color(color).buffer_font(cx))
                            .child(Label::new(text).buffer_font(cx).single_line()),
                    )
                    .into_any_element()
            }
            Row::WholeFile(file_index) => {
                let file = &self.files[file_index];
                let reason = match file.change.status {
                    FileStatus::Renamed | FileStatus::Copied => {
                        "Renames and copies move as a whole"
                    }
                    _ => "This file can't be split by lines, so it moves as a whole",
                };
                h_flex()
                    .id(("jj-split-row", index))
                    .w_full()
                    .px_2()
                    .pl(px(36.))
                    .child(
                        Label::new(reason)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .into_any_element()
            }
        }
    }
}

impl EventEmitter<SplitViewEvent> for SplitView {}

impl Focusable for SplitView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for SplitView {
    type Event = SplitViewEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Split).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        format!("Split {}", self.short_change_id).into()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        Some(format!("Split {} ({})", self.title, self.short_change_id).into())
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            SplitViewEvent::Close => f(ItemEvent::CloseItem),
        }
    }
}

impl Render for SplitView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let coverage = overall_coverage(&self.files);
        let applying = self.apply_task.is_some();
        let hint = match coverage {
            Coverage::None => "Select the lines to move into the new change.",
            Coverage::All => "Leave at least one line in the original change.",
            Coverage::Partial => "Selected lines move into a new change before this one.",
        };
        let colors = cx.theme().colors();
        v_flex()
            .key_context("JjSplitView")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.editor_background)
            .child(
                v_flex()
                    .flex_none()
                    .p_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(colors.border)
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Label::new(format!("Split {}", self.title)))
                            .child(
                                Label::new(self.short_change_id.clone())
                                    .color(Color::Muted)
                                    .size(LabelSize::Small),
                            ),
                    )
                    .child(
                        Label::new("Description of the new change")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .child(
                        div()
                            .p_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors.border_variant)
                            .child(self.description_editor.clone()),
                    ),
            )
            .child(
                div().flex_1().min_h_0().child(
                    uniform_list(
                        "jj-split-rows",
                        self.rows.len(),
                        cx.processor(|this, range: Range<usize>, _window, cx| {
                            range
                                .filter_map(|index| {
                                    let row = *this.rows.get(index)?;
                                    Some(this.render_row(row, index, cx))
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full(),
                ),
            )
            .child(
                h_flex()
                    .flex_none()
                    .p_2()
                    .gap_2()
                    .border_t_1()
                    .border_color(colors.border)
                    .child(match &self.error {
                        Some(error) => Label::new(error.clone())
                            .size(LabelSize::Small)
                            .color(Color::Error),
                        None => Label::new(hint).size(LabelSize::Small).color(Color::Muted),
                    })
                    .child(div().flex_1())
                    .child(Button::new("jj-split-cancel", "Cancel").on_click(
                        cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(SplitViewEvent::Close)),
                    ))
                    .child(
                        Button::new(
                            "jj-split-apply",
                            if applying { "Splitting…" } else { "Split" },
                        )
                        .style(ButtonStyle::Filled)
                        .disabled(applying || coverage != Coverage::Partial)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.split(cx))),
                    ),
            )
    }
}

/// Opens a split view for a change in the active pane.
pub fn open(
    workspace: WeakEntity<Workspace>,
    view: impl FnOnce(&mut Window, &mut Context<SplitView>) -> SplitView,
    window: &mut Window,
    cx: &mut App,
) -> Result<()> {
    let view = cx.new(|cx| view(window, cx));
    workspace.update(cx, |workspace, cx| {
        workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(status: FileStatus, path: &str) -> FileChange {
        FileChange {
            status,
            source_path: path.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn selected_lines_form_the_first_part() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "1\nTWO\n3\n4\n5\n6\n7\n8\n9\nTEN\n";
        let mut file = SplitFile::new(
            change(FileStatus::Modified, "a.txt"),
            old.into(),
            new.into(),
        );
        let Selection::Lines { lines, hunks } = &file.selection else {
            panic!("expected a line selection");
        };
        assert_eq!(hunks.len(), 2);
        let added_two = lines.iter().position(|line| line.text == "TWO\n").unwrap();
        let removed_two = lines.iter().position(|line| line.text == "2\n").unwrap();

        file.set_hunk(0, true);
        assert_eq!(file.coverage(), Coverage::Partial);
        assert_eq!(
            prepare(std::slice::from_ref(&file)),
            PreparedSplit {
                writes: vec![(
                    "a.txt".into(),
                    b"1\nTWO\n3\n4\n5\n6\n7\n8\n9\n10\n".to_vec()
                )],
                deletions: Vec::new(),
            }
        );

        // Keeping the removal but not the addition drops the line from the first part.
        file.toggle_line(added_two);
        assert_eq!(
            prepare(std::slice::from_ref(&file)).writes[0].1,
            b"1\n3\n4\n5\n6\n7\n8\n9\n10\n".to_vec()
        );
        file.toggle_line(removed_two);
        assert_eq!(file.coverage(), Coverage::None);

        file.set_all(true);
        assert_eq!(file.coverage(), Coverage::All);
        assert_eq!(
            prepare(std::slice::from_ref(&file)),
            PreparedSplit::default()
        );
    }

    #[test]
    fn line_endings_and_missing_final_newline_are_preserved() {
        let mut file = SplitFile::new(
            change(FileStatus::Modified, "a.txt"),
            b"x\r\ny".to_vec(),
            b"x\r\nY".to_vec(),
        );
        let Selection::Lines { lines, .. } = &file.selection else {
            panic!("expected a line selection");
        };
        let removed = lines.iter().position(|line| line.text == "y").unwrap();
        let added = lines.iter().position(|line| line.text == "Y").unwrap();
        let first_part = |file: &SplitFile| prepare(std::slice::from_ref(file)).writes[0].1.clone();

        file.toggle_line(removed);
        assert_eq!(first_part(&file), b"x\r\n".to_vec());
        file.toggle_line(removed);
        file.toggle_line(added);
        assert_eq!(first_part(&file), b"x\r\ny\r\nY".to_vec());
    }

    #[test]
    fn added_removed_and_whole_files() {
        let added = SplitFile::new(
            change(FileStatus::Added, "new.txt"),
            Vec::new(),
            b"n\n".to_vec(),
        );
        let removed = SplitFile::new(
            change(FileStatus::Removed, "gone.txt"),
            b"g\n".to_vec(),
            Vec::new(),
        );
        let mut binary = SplitFile::new(
            change(FileStatus::Modified, "bin.dat"),
            vec![0, 1],
            vec![0, 2],
        );
        let mut renamed = SplitFile::new(
            FileChange {
                status: FileStatus::Renamed,
                source_path: "old.txt".into(),
                path: "renamed.txt".into(),
            },
            b"same\n".to_vec(),
            b"same\n".to_vec(),
        );
        assert!(matches!(binary.selection, Selection::WholeFile { .. }));
        assert!(matches!(renamed.selection, Selection::WholeFile { .. }));

        // Nothing selected: the first part keeps every file as it was in the parent.
        let files = vec![
            added.clone(),
            removed.clone(),
            binary.clone(),
            renamed.clone(),
        ];
        assert_eq!(
            prepare(&files),
            PreparedSplit {
                writes: vec![
                    ("gone.txt".into(), b"g\n".to_vec()),
                    ("bin.dat".into(), vec![0, 1]),
                    ("old.txt".into(), b"same\n".to_vec()),
                ],
                deletions: vec!["new.txt".into(), "renamed.txt".into()],
            }
        );

        binary.set_all(true);
        renamed.set_all(true);
        assert_eq!(
            prepare(&[added, removed, binary, renamed]),
            PreparedSplit {
                writes: vec![("gone.txt".into(), b"g\n".to_vec())],
                deletions: vec!["new.txt".into()],
            }
        );
    }

    #[test]
    fn toml_strings_are_escaped() {
        assert_eq!(
            toml_string(r#"C:\Users\O"Brien"#),
            r#""C:\\Users\\O\"Brien""#
        );
    }

    /// Splits a change by lines with the installed `jj`. Skipped when `jj` is not installed.
    #[test]
    fn split_by_lines_round_trips_through_installed_jj() {
        futures::executor::block_on(async {
            let run = async |directory: &Path, args: &[&str]| {
                crate::run_jj(
                    directory.to_path_buf(),
                    args.iter().map(|arg| arg.to_string()).collect(),
                )
                .await
            };
            if run(&std::env::temp_dir(), &["--version"]).await.is_err() {
                eprintln!("jj is not installed; skipping");
                return;
            }
            let directory = std::env::temp_dir().join(format!(
                "zed-jj-split-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(directory.join("sub dir")).unwrap();
            let jj = async |args: &[&str]| {
                run(&directory, args)
                    .await
                    .unwrap_or_else(|error| panic!("jj {args:?} failed: {error:#}"))
                    .stdout_text()
            };
            jj(&["git", "init"]).await;
            jj(&["config", "set", "--repo", "user.name", "Test User"]).await;
            jj(&["config", "set", "--repo", "user.email", "test@example.com"]).await;
            let old_a = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
            std::fs::write(directory.join("sub dir/a [1].txt"), old_a).unwrap();
            std::fs::write(directory.join("gone.txt"), "bye\n").unwrap();
            jj(&["commit", "--message=base"]).await;
            let new_a = "1\nTWO\n3\n4\n5\n6\n7\n8\n9\nTEN\n";
            std::fs::write(directory.join("sub dir/a [1].txt"), new_a).unwrap();
            std::fs::write(directory.join("new & odd.txt"), "n\n").unwrap();
            std::fs::remove_file(directory.join("gone.txt")).unwrap();
            jj(&["describe", "--message=feature"]).await;
            jj(&["new", "--message=child"]).await;
            std::fs::write(directory.join("child.txt"), "c\n").unwrap();
            let commit_id = jj(&["log", "--no-graph", "-r", "@-", "-T", "commit_id"]).await;

            let file = |status, path: &str| FileChange {
                status,
                source_path: path.to_string(),
                path: path.to_string(),
            };
            let mut edited = SplitFile::new(
                file(FileStatus::Modified, "sub dir/a [1].txt"),
                old_a.into(),
                new_a.into(),
            );
            edited.set_hunk(0, true);
            let files = vec![
                edited,
                SplitFile::new(
                    file(FileStatus::Added, "new & odd.txt"),
                    Vec::new(),
                    b"n\n".into(),
                ),
                SplitFile::new(
                    file(FileStatus::Removed, "gone.txt"),
                    b"bye\n".into(),
                    Vec::new(),
                ),
            ];
            assert_eq!(overall_coverage(&files), Coverage::Partial);
            apply(
                directory.clone(),
                commit_id,
                "first part".to_string(),
                prepare(&files),
            )
            .await
            .unwrap();

            let show = async |revision: &str, path: &str| {
                run(
                    &directory,
                    &[
                        "file",
                        "show",
                        "-r",
                        revision,
                        "--",
                        &jj::file_pattern(path),
                    ],
                )
                .await
                .ok()
                .map(|output| output.stdout_text())
            };
            let first = r#"description(exact:"first part\n")"#;
            let second = r#"description(exact:"feature\n")"#;
            assert_eq!(
                show(first, "sub dir/a [1].txt").await.as_deref(),
                Some("1\nTWO\n3\n4\n5\n6\n7\n8\n9\n10\n")
            );
            assert_eq!(show(first, "new & odd.txt").await, None);
            assert_eq!(show(first, "gone.txt").await.as_deref(), Some("bye\n"));
            assert_eq!(
                show(second, "sub dir/a [1].txt").await.as_deref(),
                Some(new_a)
            );
            assert_eq!(show(second, "new & odd.txt").await.as_deref(), Some("n\n"));
            assert_eq!(show(second, "gone.txt").await, None);
            let parents = jj(&["log", "--no-graph", "-r", "@-", "-T", "description"]).await;
            assert_eq!(parents, "feature\n");
            let grandparent = jj(&["log", "--no-graph", "-r", "@--", "-T", "description"]).await;
            assert_eq!(grandparent, "first part\n");
            assert_eq!(show("@", "child.txt").await.as_deref(), Some("c\n"));

            std::fs::remove_dir_all(&directory).ok();
        });
    }
}
