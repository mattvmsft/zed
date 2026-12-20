//! A dock panel for working with Jujutsu (`jj`) repositories: a graph of changes with history
//! editing (new, edit, describe, rebase by drag and drop, squash, split, move files between
//! changes, abandon, revert, duplicate, undo/redo), conflict visibility and resolution, and
//! bookmark/remote workflows where every push is explicit and confirmed.
//!
//! All repository access goes through the user's own `jj` binary, so the panel always agrees with
//! the user's configuration, revset aliases and on-disk repository format.

mod jj;

use anyhow::{Context as _, Result};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use fs::Fs;
use futures::StreamExt as _;
use git_ui_core::file_diff_view::FileDiffView;
use gpui::{
    Action, AnyElement, ClickEvent, ClipboardItem, DismissEvent, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, HighlightStyle, Hsla, KeyContext, MouseButton, MouseDownEvent, Point,
    PromptLevel, Render, ScrollStrategy, StyledText, Subscription, Task, UniformListScrollHandle,
    WeakEntity, actions, anchored, deferred, uniform_list,
};
use jj::{ChangeDetails, FileChange, FileStatus, GraphRowKind, LogGraph, Trunk};
use project::{
    Project, WorktreeId,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde::{Deserialize, Serialize};
use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use task::{RevealStrategy, SpawnInTerminal, TaskId};
use ui::{ContextMenu, ContextMenuEntry, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, ToggleWorktreeSecurity, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

actions!(
    jj_panel,
    [
        /// Toggles focus on the Jujutsu panel.
        ToggleFocus,
        /// Toggles the Jujutsu panel.
        Toggle,
        /// Reloads the change graph from the jj repository.
        Refresh,
        /// Undoes the last jj operation.
        Undo,
        /// Redoes the most recently undone jj operation.
        Redo,
        /// Fetches from the default Git remote.
        Fetch,
        /// Creates a new change on top of the selected change.
        NewChange,
        /// Makes the selected change the working-copy change.
        EditChange,
    ]
);

const JJ_PANEL_KEY: &str = "JjPanel";
const JJ_BINARY: &str = "jj";
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);
const OP_HEADS_WATCH_LATENCY: Duration = Duration::from_millis(100);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<JjPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            if !workspace.toggle_panel_focus::<JjPanel>(window, cx) {
                workspace.close_panel::<JjPanel>(window, cx);
            }
        });
        workspace.register_action(|workspace, _: &Refresh, _, cx| {
            if let Some(panel) = workspace.panel::<JjPanel>(cx) {
                panel.update(cx, |panel, cx| panel.reload_repository(cx));
            }
        });
        workspace.register_action(|workspace, _: &Undo, _, cx| {
            if let Some(panel) = workspace.panel::<JjPanel>(cx) {
                panel.update(cx, |panel, cx| panel.undo(cx));
            }
        });
        workspace.register_action(|workspace, _: &Redo, _, cx| {
            if let Some(panel) = workspace.panel::<JjPanel>(cx) {
                panel.update(cx, |panel, cx| panel.redo(cx));
            }
        });
        workspace.register_action(|workspace, _: &Fetch, _, cx| {
            if let Some(panel) = workspace.panel::<JjPanel>(cx) {
                panel.update(cx, |panel, cx| panel.fetch(false, cx));
            }
        });
    })
    .detach();
}

#[derive(Serialize, Deserialize)]
struct SerializedJjPanel {
    active: Option<bool>,
    dock: Option<SerializedDock>,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum SerializedDock {
    Left,
    Right,
    Bottom,
}

impl From<DockPosition> for SerializedDock {
    fn from(position: DockPosition) -> Self {
        match position {
            DockPosition::Left => SerializedDock::Left,
            DockPosition::Right => SerializedDock::Right,
            DockPosition::Bottom => SerializedDock::Bottom,
        }
    }
}

impl From<SerializedDock> for DockPosition {
    fn from(dock: SerializedDock) -> Self {
        match dock {
            SerializedDock::Left => DockPosition::Left,
            SerializedDock::Right => DockPosition::Right,
            SerializedDock::Bottom => DockPosition::Bottom,
        }
    }
}

enum RepoState {
    NoWorktree,
    NotLocal,
    Untrusted,
    Loading,
    NotARepository { directory: PathBuf },
    Failed(SharedString),
    Ready { root: PathBuf },
}

#[derive(Clone, PartialEq, Eq)]
struct Selection {
    change_id: String,
    commit_id: String,
}

struct LoadedDetails {
    commit_id: String,
    details: ChangeDetails,
}

enum InputPurpose {
    CreateBookmark { commit_id: String },
    Revset,
}

struct Status {
    message: SharedString,
    is_error: bool,
}

#[derive(Clone)]
struct DraggedChange {
    commit_id: String,
    label: SharedString,
}

#[derive(Clone)]
struct DraggedFile {
    commit_id: String,
    path: String,
}

impl Render for DraggedChange {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        drag_preview(IconName::GitCommit, self.label.clone(), cx)
    }
}

impl Render for DraggedFile {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        drag_preview(IconName::File, self.path.clone().into(), cx)
    }
}

fn drag_preview(icon: IconName, label: SharedString, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_1()
        .px_2()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(cx.theme().colors().border)
        .bg(cx.theme().colors().elevated_surface_background)
        .child(Icon::new(icon).size(IconSize::Small).color(Color::Muted))
        .child(Label::new(label).size(LabelSize::Small))
}

pub struct JjPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    fs: Arc<dyn Fs>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    position: DockPosition,
    active: bool,
    repo: RepoState,
    worktree_id: Option<WorktreeId>,
    graph: LogGraph,
    trunk: Option<Trunk>,
    revset: Option<String>,
    selection: Option<Selection>,
    details: Option<LoadedDetails>,
    description_editor: Entity<Editor>,
    loaded_description: Option<(String, String)>,
    input_editor: Entity<Editor>,
    input: Option<InputPurpose>,
    status: Option<Status>,
    operation: Option<SharedString>,
    refresh_pending: bool,
    refresh_task: Task<()>,
    load_task: Task<()>,
    details_task: Task<()>,
    operation_task: Task<()>,
    watch_task: Task<()>,
    serialization_task: Task<()>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl JjPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: gpui::AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        let serialization_key = workspace
            .read_with(&cx, |workspace, _| Self::serialization_key(workspace))
            .ok()
            .flatten();
        let serialized = match serialization_key {
            Some(serialization_key) => {
                let kvp = cx.update(|_, cx| KeyValueStore::global(cx))?;
                cx.background_spawn(async move { kvp.read_kvp(&serialization_key) })
                    .await
                    .context("loading jj panel")
                    .log_err()
                    .flatten()
                    .map(|panel| serde_json::from_str::<SerializedJjPanel>(&panel))
                    .transpose()
                    .log_err()
                    .flatten()
            }
            None => None,
        };
        workspace.update_in(&mut cx, |workspace, window, cx| {
            Self::new(workspace, serialized, window, cx)
        })
    }

    fn new(
        workspace: &mut Workspace,
        serialized: Option<SerializedJjPanel>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        let project = workspace.project().clone();
        let fs = workspace.app_state().fs.clone();
        let workspace_handle = workspace.weak_handle();
        cx.new(|cx| {
            let description_editor = cx.new(|cx| {
                let mut editor = Editor::auto_height(2, 10, window, cx);
                editor.set_placeholder_text("Describe this change…", window, cx);
                editor
            });
            let input_editor = cx.new(|cx| Editor::single_line(window, cx));
            let mut subscriptions = vec![
                cx.subscribe(&project, Self::on_project_event),
                cx.subscribe(&description_editor, |_, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        cx.notify();
                    }
                }),
            ];
            if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
                subscriptions.push(cx.subscribe(
                    &trusted_worktrees,
                    |this, _, _: &TrustedWorktreesEvent, cx| this.reload_repository(cx),
                ));
            }
            let mut this = Self {
                workspace: workspace_handle,
                project,
                fs,
                focus_handle: cx.focus_handle(),
                scroll_handle: UniformListScrollHandle::new(),
                position: serialized
                    .as_ref()
                    .and_then(|serialized| serialized.dock)
                    .map_or(DockPosition::Left, DockPosition::from),
                active: serialized
                    .as_ref()
                    .and_then(|serialized| serialized.active)
                    .unwrap_or(false),
                repo: RepoState::Loading,
                worktree_id: None,
                graph: LogGraph::default(),
                trunk: None,
                revset: None,
                selection: None,
                details: None,
                description_editor,
                loaded_description: None,
                input_editor,
                input: None,
                status: None,
                operation: None,
                refresh_pending: false,
                refresh_task: Task::ready(()),
                load_task: Task::ready(()),
                details_task: Task::ready(()),
                operation_task: Task::ready(()),
                watch_task: Task::ready(()),
                serialization_task: Task::ready(()),
                context_menu: None,
                _subscriptions: subscriptions,
            };
            this.reload_repository(cx);
            this
        })
    }

    fn serialization_key(workspace: &Workspace) -> Option<String> {
        workspace
            .database_id()
            .map(|id| i64::from(id).to_string())
            .or(workspace.session_id())
            .map(|id| format!("{JJ_PANEL_KEY}-{id:?}"))
    }

    /// Deferred because the dock calls `set_active`/`set_position` while the workspace is being
    /// updated, and reading the workspace then would panic.
    fn serialize(&mut self, cx: &mut Context<Self>) {
        let serialized = SerializedJjPanel {
            active: self.active.then_some(true),
            dock: Some(self.position.into()),
        };
        let workspace = self.workspace.clone();
        let kvp = KeyValueStore::global(cx);
        self.serialization_task = cx.spawn(async move |_, cx| {
            let Some(serialization_key) = workspace
                .read_with(cx, |workspace, _| Self::serialization_key(workspace))
                .ok()
                .flatten()
            else {
                return;
            };
            async move {
                kvp.write_kvp(serialization_key, serde_json::to_string(&serialized)?)
                    .await?;
                anyhow::Ok(())
            }
            .await
            .log_err();
        });
    }

    fn on_project_event(
        &mut self,
        _: Entity<Project>,
        event: &project::Event,
        cx: &mut Context<Self>,
    ) {
        match event {
            project::Event::WorktreeAdded(_) | project::Event::WorktreeRemoved(_) => {
                self.reload_repository(cx)
            }
            project::Event::WorktreeUpdatedEntries(worktree_id, _)
                if Some(*worktree_id) == self.worktree_id =>
            {
                self.schedule_refresh(cx)
            }
            _ => {}
        }
    }

    fn root(&self) -> Option<PathBuf> {
        match &self.repo {
            RepoState::Ready { root } => Some(root.clone()),
            _ => None,
        }
    }

    /// Re-resolves which jj workspace the panel shows. The first visible worktree is used, and
    /// nothing runs until that worktree is trusted, because jj executes programs named in the
    /// repository's configuration (for example signing, merge and diff tools).
    fn reload_repository(&mut self, cx: &mut Context<Self>) {
        let (is_local, worktree, worktree_store) = {
            let project = self.project.read(cx);
            (
                project.is_local(),
                project
                    .visible_worktrees(cx)
                    .find(|worktree| !worktree.read(cx).is_single_file()),
                project.worktree_store(),
            )
        };
        if !is_local {
            self.set_repo_state(RepoState::NotLocal, None, cx);
            return;
        }
        let Some(worktree) = worktree else {
            self.set_repo_state(RepoState::NoWorktree, None, cx);
            return;
        };
        let worktree_id = worktree.read(cx).id();
        let directory = worktree.read(cx).abs_path().to_path_buf();
        let trusted = TrustedWorktrees::try_get_global(cx).is_none_or(|trusted_worktrees| {
            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.can_trust(&worktree_store, worktree_id, cx)
            })
        });
        if !trusted {
            self.set_repo_state(RepoState::Untrusted, Some(worktree_id), cx);
            return;
        }
        if !matches!(self.repo, RepoState::Ready { .. }) {
            self.set_repo_state(RepoState::Loading, Some(worktree_id), cx);
        }
        self.load_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn({
                    let directory = directory.clone();
                    async move { run_jj(directory, vec!["root".to_string()]).await }
                })
                .await;
            this.update(cx, |this, cx| {
                let state = match result {
                    Ok(output) => RepoState::Ready {
                        root: PathBuf::from(output.stdout_text().trim()),
                    },
                    Err(error) if is_not_a_repository_error(&error) => {
                        RepoState::NotARepository { directory }
                    }
                    Err(error) => RepoState::Failed(format!("{error:#}").into()),
                };
                let root = match &state {
                    RepoState::Ready { root } => Some(root.clone()),
                    _ => None,
                };
                let root_changed = this.root() != root;
                this.set_repo_state(state, Some(worktree_id), cx);
                if let Some(root) = root {
                    if root_changed {
                        this.watch_operations(root, cx);
                    }
                    this.refresh(cx);
                }
            })
            .ok();
        });
    }

    fn set_repo_state(
        &mut self,
        state: RepoState,
        worktree_id: Option<WorktreeId>,
        cx: &mut Context<Self>,
    ) {
        if !matches!(state, RepoState::Ready { .. }) {
            self.graph = LogGraph::default();
            self.details = None;
            self.selection = None;
            self.trunk = None;
            self.watch_task = Task::ready(());
        }
        self.repo = state;
        self.worktree_id = worktree_id;
        cx.notify();
    }

    /// Refreshes whenever any jj process (the panel, a terminal or another tool) records an
    /// operation. `.jj` is excluded from worktree scanning, so the op heads are watched directly.
    fn watch_operations(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        let fs = self.fs.clone();
        self.watch_task = cx.spawn(async move |this, cx| {
            let jj_directory = root.join(".jj");
            let repo_pointer = jj_directory.join("repo");
            let repo_directory = if fs.is_file(&repo_pointer).await {
                match fs.load(&repo_pointer).await {
                    Ok(contents) => jj_directory.join(contents.trim()),
                    Err(error) => {
                        log::error!("failed to read {}: {error:#}", repo_pointer.display());
                        return;
                    }
                }
            } else {
                repo_pointer
            };
            let op_heads = repo_directory.join("op_heads").join("heads");
            let (mut events, _watcher) = fs.watch(&op_heads, OP_HEADS_WATCH_LATENCY).await;
            while events.next().await.is_some() {
                if this
                    .update(cx, |this, cx| this.schedule_refresh(cx))
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    fn schedule_refresh(&mut self, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            self.refresh_pending = true;
            return;
        }
        self.refresh_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_DEBOUNCE).await;
            this.update(cx, |this, cx| this.refresh(cx)).ok();
        });
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root() else {
            return;
        };
        let mut log_args = strings(&[
            "log",
            "--config",
            "ui.graph.style=curved",
            "-T",
            jj::LOG_TEMPLATE,
        ]);
        if let Some(revset) = &self.revset {
            log_args.push("-r".to_string());
            log_args.push(revset.clone());
        }
        self.load_task = cx.spawn(async move |this, cx| {
            let (graph, trunk) = cx
                .background_spawn(async move {
                    let graph = run_jj(root.clone(), log_args)
                        .await
                        .and_then(|output| jj::parse_log(&output.stdout_text()));
                    let trunk = run_jj(
                        root,
                        strings(&[
                            "log",
                            "--no-graph",
                            "-r",
                            "trunk()",
                            "-T",
                            jj::TRUNK_TEMPLATE,
                        ]),
                    )
                    .await
                    .ok()
                    .and_then(|output| jj::parse_trunk(&output.stdout_text()));
                    (graph, trunk)
                })
                .await;
            this.update(cx, |this, cx| match graph {
                Ok(graph) => this.set_graph(graph, trunk, cx),
                Err(error) => {
                    this.set_status(format!("Failed to load changes: {error:#}"), true, cx)
                }
            })
            .ok();
        });
    }

    fn set_graph(&mut self, graph: LogGraph, trunk: Option<Trunk>, cx: &mut Context<Self>) {
        let index = self
            .selection
            .as_ref()
            .and_then(|selection| {
                graph
                    .index_of_commit(&selection.commit_id)
                    .or_else(|| graph.index_of_change(&selection.change_id))
            })
            .or_else(|| graph.working_copy_index())
            .or_else(|| (!graph.changes.is_empty()).then_some(0));
        self.selection = index
            .and_then(|index| graph.changes.get(index))
            .map(|change| Selection {
                change_id: change.change_id.clone(),
                commit_id: change.commit_id.clone(),
            });
        self.graph = graph;
        self.trunk = trunk;
        self.load_details(cx);
        cx.notify();
    }

    fn selected_change(&self) -> Option<&jj::Change> {
        let selection = self.selection.as_ref()?;
        self.graph
            .index_of_commit(&selection.commit_id)
            .and_then(|index| self.graph.changes.get(index))
    }

    fn change(&self, commit_id: &str) -> Option<&jj::Change> {
        self.graph
            .index_of_commit(commit_id)
            .and_then(|index| self.graph.changes.get(index))
    }

    fn select(&mut self, commit_id: &str, cx: &mut Context<Self>) {
        let Some(change) = self.change(commit_id) else {
            return;
        };
        let selection = Selection {
            change_id: change.change_id.clone(),
            commit_id: change.commit_id.clone(),
        };
        if self.selection.as_ref() != Some(&selection) {
            self.selection = Some(selection);
            self.load_details(cx);
        }
        cx.notify();
    }

    fn load_details(&mut self, cx: &mut Context<Self>) {
        let (Some(root), Some(change)) = (self.root(), self.selected_change()) else {
            self.details = None;
            self.details_task = Task::ready(());
            return;
        };
        let commit_id = change.commit_id.clone();
        let has_conflict = change.has_conflict;
        let is_immutable = change.is_immutable;
        self.details_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn({
                    let commit_id = commit_id.clone();
                    async move {
                        let output = run_jj(
                            root.clone(),
                            strings(&[
                                "log",
                                "--no-graph",
                                "-r",
                                &commit_id,
                                "-T",
                                jj::DETAILS_TEMPLATE,
                            ]),
                        )
                        .await?;
                        let mut details = jj::parse_details(&output.stdout_text())?;
                        if has_conflict {
                            let output = run_jj(
                                root,
                                strings(&[
                                    "file",
                                    "list",
                                    "-r",
                                    &commit_id,
                                    "-T",
                                    jj::CONFLICTED_FILES_TEMPLATE,
                                ]),
                            )
                            .await?;
                            details.conflicted_paths = jj::parse_path_list(&output.stdout_text());
                        }
                        anyhow::Ok(details)
                    }
                })
                .await;
            this.update(cx, |this, cx| match result {
                Ok(details) => {
                    this.show_description(&commit_id, &details.description, is_immutable, cx);
                    this.details = Some(LoadedDetails { commit_id, details });
                    cx.notify();
                }
                Err(error) => {
                    this.details = None;
                    this.set_status(format!("Failed to load change: {error:#}"), true, cx);
                }
            })
            .ok();
        });
    }

    /// Replaces the description editor's text unless the user has unsaved edits to the same
    /// change's description.
    fn show_description(
        &mut self,
        commit_id: &str,
        description: &str,
        is_immutable: bool,
        cx: &mut Context<Self>,
    ) {
        let current_text = self.description_editor.read(cx).text(cx);
        let has_unsaved_edits =
            self.loaded_description
                .as_ref()
                .is_some_and(|(loaded_change, loaded_text)| {
                    self.change(commit_id)
                        .is_some_and(|change| &change.change_id == loaded_change)
                        && current_text.trim_end() != loaded_text.trim_end()
                });
        if !has_unsaved_edits {
            if let Some(buffer) = self
                .description_editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
            {
                buffer.update(cx, |buffer, cx| {
                    buffer.set_text(description, cx);
                });
            }
        }
        if let Some(change) = self.change(commit_id) {
            self.loaded_description = Some((change.change_id.clone(), description.to_string()));
        }
        self.description_editor
            .update(cx, |editor, _| editor.set_read_only(is_immutable));
    }

    fn description_is_dirty(&self, cx: &App) -> bool {
        let Some((_, loaded)) = &self.loaded_description else {
            return false;
        };
        self.description_editor.read(cx).text(cx).trim_end() != loaded.trim_end()
    }

    fn set_status(
        &mut self,
        message: impl Into<SharedString>,
        is_error: bool,
        cx: &mut Context<Self>,
    ) {
        self.status = Some(Status {
            message: message.into(),
            is_error,
        });
        cx.notify();
    }

    /// Runs jj commands one after another in the repository, then refreshes the graph.
    fn run_operation(
        &mut self,
        label: impl Into<SharedString>,
        commands: Vec<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let cwd = match &self.repo {
            RepoState::Ready { root } => root.clone(),
            RepoState::NotARepository { directory } => directory.clone(),
            _ => return,
        };
        self.run_operation_in(label, cwd, commands, cx);
    }

    fn run_operation_in(
        &mut self,
        label: impl Into<SharedString>,
        cwd: PathBuf,
        commands: Vec<Vec<String>>,
        cx: &mut Context<Self>,
    ) {
        let label = label.into();
        if let Some(running) = &self.operation {
            self.set_status(format!("Wait for \"{running}\" to finish"), true, cx);
            return;
        }
        self.operation = Some(label.clone());
        self.status = None;
        cx.notify();
        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut messages = String::new();
                    for args in commands {
                        let output = run_jj(cwd.clone(), args).await?;
                        if !output.stderr.is_empty() {
                            messages = output.stderr;
                        }
                    }
                    anyhow::Ok(messages)
                })
                .await;
            this.update(cx, |this, cx| {
                this.operation = None;
                this.refresh_pending = false;
                match result {
                    Ok(messages) => this.set_status(summarize_output(&label, &messages), false, cx),
                    Err(error) => this.set_status(format!("{label} failed: {error:#}"), true, cx),
                }
                if this.root().is_some() {
                    this.refresh(cx);
                } else {
                    this.reload_repository(cx);
                }
            })
            .ok();
        });
    }

    fn confirm_operation(
        &mut self,
        message: String,
        detail: Option<String>,
        confirm_label: &'static str,
        label: &'static str,
        commands: Vec<Vec<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            detail.as_deref(),
            &[confirm_label, "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |this, cx| this.run_operation(label, commands, cx))
                    .ok();
            }
        })
        .detach();
    }

    /// Pushes only after showing exactly what `jj git push --dry-run` reports and getting
    /// explicit confirmation.
    fn push(
        &mut self,
        push_args: Vec<String>,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.root() else {
            return;
        };
        if let Some(running) = &self.operation {
            self.set_status(format!("Wait for \"{running}\" to finish"), true, cx);
            return;
        }
        let mut dry_run_args = strings(&["git", "push"]);
        dry_run_args.extend(push_args.iter().cloned());
        let push_command = dry_run_args.clone();
        dry_run_args.push("--dry-run".to_string());
        self.operation = Some("Checking push".into());
        cx.notify();
        self.operation_task = cx.spawn_in(window, async move |this, cx| {
            let dry_run = cx.background_spawn(run_jj(root, dry_run_args)).await;
            let Ok(answer) = this.update_in(cx, |this, window, cx| {
                this.operation = None;
                cx.notify();
                match dry_run {
                    Err(error) => {
                        this.set_status(format!("Push check failed: {error:#}"), true, cx);
                        None
                    }
                    Ok(output) if output.stderr.contains("Nothing changed") => {
                        this.set_status("Nothing to push", false, cx);
                        None
                    }
                    Ok(output) => Some(window.prompt(
                        PromptLevel::Warning,
                        &format!("Push {target}?"),
                        Some(&output.stderr),
                        &["Push", "Cancel"],
                        cx,
                    )),
                }
            }) else {
                return;
            };
            if let Some(answer) = answer
                && answer.await == Ok(0)
            {
                this.update(cx, |this, cx| {
                    this.run_operation("Push", vec![push_command], cx)
                })
                .ok();
            }
        });
    }

    /// Runs an interactive jj command (for example the line-level split editor or a merge tool)
    /// in a Zed terminal. Only commit ids and fixed flags are passed, never repository paths, so
    /// nothing from the repository is interpreted by the shell.
    fn run_in_terminal(
        &mut self,
        label: &str,
        args: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.root() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let command_label = format!("{JJ_BINARY} {}", args.join(" "));
        let spawn = SpawnInTerminal {
            id: TaskId(format!("jj-panel-{label}")),
            full_label: label.to_string(),
            label: label.to_string(),
            command: Some(JJ_BINARY.to_string()),
            args,
            command_label,
            cwd: Some(root),
            use_new_terminal: true,
            allow_concurrent_runs: false,
            reveal: RevealStrategy::Always,
            show_summary: true,
            show_command: true,
            ..SpawnInTerminal::default()
        };
        let task = workspace.update(cx, |workspace, cx| {
            workspace.spawn_in_terminal(spawn, window, cx)
        });
        cx.spawn(async move |this, cx| {
            task.await;
            this.update(cx, |this, cx| this.refresh(cx)).ok();
        })
        .detach();
    }

    fn undo(&mut self, cx: &mut Context<Self>) {
        self.run_operation("Undo", vec![strings(&["undo"])], cx);
    }

    fn redo(&mut self, cx: &mut Context<Self>) {
        self.run_operation("Redo", vec![strings(&["redo"])], cx);
    }

    fn fetch(&mut self, all_remotes: bool, cx: &mut Context<Self>) {
        let mut args = strings(&["git", "fetch"]);
        if all_remotes {
            args.push("--all-remotes".to_string());
        }
        self.run_operation("Fetch", vec![args], cx);
    }

    fn new_change(&mut self, commit_id: &str, placement: Option<&str>, cx: &mut Context<Self>) {
        let mut args = strings(&["new"]);
        if let Some(placement) = placement {
            args.push(placement.to_string());
        }
        args.push(commit_id.to_string());
        self.run_operation("New change", vec![args], cx);
    }

    fn edit_change(&mut self, commit_id: &str, cx: &mut Context<Self>) {
        let Some(change) = self.change(commit_id) else {
            return;
        };
        if change.is_working_copy {
            return;
        }
        if change.is_immutable {
            self.set_status(
                "Immutable changes can't be edited; create a new change on top instead",
                true,
                cx,
            );
            return;
        }
        self.run_operation("Edit", vec![strings(&["edit", commit_id])], cx);
    }

    fn describe_selected(&mut self, cx: &mut Context<Self>) {
        let Some(change) = self.selected_change() else {
            return;
        };
        let commit_id = change.commit_id.clone();
        let message = self.description_editor.read(cx).text(cx);
        self.loaded_description = None;
        self.run_operation(
            "Describe",
            vec![vec![
                "describe".to_string(),
                commit_id,
                format!("--message={message}"),
            ]],
            cx,
        );
    }

    fn rebase(
        &mut self,
        source: &str,
        destination: &str,
        insert_after: bool,
        cx: &mut Context<Self>,
    ) {
        if source == destination {
            return;
        }
        let args = if insert_after {
            strings(&["rebase", "-r", source, "--insert-after", destination])
        } else {
            strings(&["rebase", "-s", source, "--onto", destination])
        };
        self.run_operation("Rebase", vec![args], cx);
    }

    fn move_file(&mut self, file: &DraggedFile, destination: &str, cx: &mut Context<Self>) {
        if file.commit_id == destination {
            return;
        }
        self.run_operation(
            "Move file",
            vec![vec![
                "squash".to_string(),
                "--from".to_string(),
                file.commit_id.clone(),
                "--into".to_string(),
                destination.to_string(),
                "--keep-emptied".to_string(),
                "--".to_string(),
                jj::file_pattern(&file.path),
            ]],
            cx,
        );
    }

    /// Squashes all of `source` into `destination`. jj would open an editor to combine two
    /// non-empty descriptions, so the combined message is computed and passed explicitly.
    fn squash(&mut self, source: String, destination: String, cx: &mut Context<Self>) {
        let Some(root) = self.root() else {
            return;
        };
        if let Some(running) = &self.operation {
            self.set_status(format!("Wait for \"{running}\" to finish"), true, cx);
            return;
        }
        self.operation = Some("Squash".into());
        cx.notify();
        self.operation_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let description = async |commit_id: &str| {
                        run_jj(
                            root.clone(),
                            strings(&["log", "--no-graph", "-r", commit_id, "-T", "description"]),
                        )
                        .await
                        .map(|output| output.stdout_text())
                    };
                    let message = jj::combine_descriptions(
                        &description(&destination).await?,
                        &description(&source).await?,
                    );
                    let output = run_jj(
                        root.clone(),
                        vec![
                            "squash".to_string(),
                            "--from".to_string(),
                            source,
                            "--into".to_string(),
                            destination,
                            format!("--message={message}"),
                        ],
                    )
                    .await?;
                    anyhow::Ok(output.stderr)
                })
                .await;
            this.update(cx, |this, cx| {
                this.operation = None;
                match result {
                    Ok(messages) => {
                        this.set_status(summarize_output("Squash", &messages), false, cx)
                    }
                    Err(error) => this.set_status(format!("Squash failed: {error:#}"), true, cx),
                }
                this.refresh(cx);
            })
            .ok();
        });
    }

    fn single_parent(&self, commit_id: &str) -> Option<String> {
        let details = self
            .details
            .as_ref()
            .filter(|details| details.commit_id == commit_id)?;
        match details.details.parent_commit_ids.as_slice() {
            [parent] => Some(parent.clone()),
            _ => None,
        }
    }

    fn create_bookmark(&mut self, commit_id: String, name: String, cx: &mut Context<Self>) {
        if let Err(error) = jj::validate_bookmark_name(&name) {
            self.set_status(format!("{error:#}"), true, cx);
            return;
        }
        self.run_operation(
            "Create bookmark",
            vec![vec![
                "bookmark".to_string(),
                "create".to_string(),
                "-r".to_string(),
                commit_id,
                "--".to_string(),
                name,
            ]],
            cx,
        );
    }

    fn open_file(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(root), Some(relative)) = (self.root(), jj::safe_relative_path(path)) else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace
                .open_abs_path(
                    root.join(relative),
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..OpenOptions::default()
                    },
                    window,
                    cx,
                )
                .detach_and_log_err(cx);
        });
    }

    fn open_diff(&mut self, file: FileChange, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(root), Some(details), Some(change)) =
            (self.root(), self.details.as_ref(), self.selected_change())
        else {
            return;
        };
        let commit_id = details.commit_id.clone();
        let parent = details.details.parent_commit_ids.first().cloned();
        let is_working_copy = change.is_working_copy;
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let (old_path, new_path) = cx
                    .background_spawn(materialize_diff(
                        root,
                        commit_id,
                        parent,
                        file,
                        is_working_copy,
                    ))
                    .await?;
                cx.update(|window, cx| {
                    FileDiffView::open(old_path, new_path, None, workspace, window, cx)
                })?
                .await?;
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    this.set_status(format!("Failed to open diff: {error:#}"), true, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    fn select_relative(&mut self, offset: isize, cx: &mut Context<Self>) {
        if self.graph.changes.is_empty() {
            return;
        }
        let current = self
            .selected_change()
            .and_then(|change| self.graph.index_of_commit(&change.commit_id));
        let next = match current {
            Some(current) => current
                .saturating_add_signed(offset)
                .min(self.graph.changes.len() - 1),
            None => 0,
        };
        if let Some(change) = self.graph.changes.get(next) {
            let commit_id = change.commit_id.clone();
            self.select(&commit_id, cx);
            if let Some(row) = self
                .graph
                .rows
                .iter()
                .position(|row| row.kind == GraphRowKind::Header(next))
            {
                self.scroll_handle
                    .scroll_to_item(row, ScrollStrategy::Nearest);
            }
        }
    }

    fn on_select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        self.select_relative(1, cx);
    }

    fn on_select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_relative(-1, cx);
    }

    fn on_confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.is_some() && self.input_editor.focus_handle(cx).is_focused(window) {
            self.submit_input(window, cx);
        } else if let Some(change) = self.selected_change() {
            let commit_id = change.commit_id.clone();
            self.edit_change(&commit_id, cx);
        }
    }

    fn on_cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.input.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn on_new_change(&mut self, _: &NewChange, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(change) = self.selected_change() {
            let commit_id = change.commit_id.clone();
            self.new_change(&commit_id, None, cx);
        }
    }

    fn on_edit_change(&mut self, _: &EditChange, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(change) = self.selected_change() {
            let commit_id = change.commit_id.clone();
            self.edit_change(&commit_id, cx);
        }
    }

    fn start_input(&mut self, purpose: InputPurpose, window: &mut Window, cx: &mut Context<Self>) {
        let (placeholder, text) = match &purpose {
            InputPurpose::CreateBookmark { .. } => ("Bookmark name", String::new()),
            InputPurpose::Revset => (
                "Revset (empty shows jj's default log)",
                self.revset.clone().unwrap_or_default(),
            ),
        };
        self.input_editor.update(cx, |editor, cx| {
            editor.set_placeholder_text(placeholder, window, cx);
            editor.set_text(text, window, cx);
        });
        self.input = Some(purpose);
        window.focus(&self.input_editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(purpose) = self.input.take() else {
            return;
        };
        let text = self.input_editor.read(cx).text(cx).trim().to_string();
        window.focus(&self.focus_handle, cx);
        match purpose {
            InputPurpose::CreateBookmark { commit_id } => self.create_bookmark(commit_id, text, cx),
            InputPurpose::Revset => {
                self.revset = (!text.is_empty()).then_some(text);
                self.refresh(cx);
            }
        }
        cx.notify();
    }

    fn deploy_menu(
        &mut self,
        menu: Entity<ContextMenu>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&menu.focus_handle(cx), cx);
        let subscription = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.context_menu.take();
            cx.notify();
        });
        self.context_menu = Some((menu, position, subscription));
        cx.notify();
    }

    fn deploy_change_menu(
        &mut self,
        commit_id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select(&commit_id, cx);
        let Some(change) = self.change(&commit_id).cloned() else {
            return;
        };
        let panel = cx.entity().downgrade();
        let working_copy = self
            .graph
            .working_copy_index()
            .and_then(|index| self.graph.changes.get(index))
            .map(|change| change.commit_id.clone());
        let parent = self.single_parent(&commit_id);
        let trunk = self.trunk.clone();
        let other_bookmarks: Vec<String> = self
            .graph
            .changes
            .iter()
            .filter(|other| other.commit_id != commit_id)
            .flat_map(|other| {
                other
                    .local_bookmarks
                    .iter()
                    .map(|bookmark| bookmark.name.clone())
            })
            .collect();
        let mutable = !change.is_immutable;
        let is_working_copy = change.is_working_copy;

        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let id = commit_id.clone();
            let action =
                |label: &str,
                 enabled: bool,
                 handler: Box<dyn Fn(&mut JjPanel, &mut Window, &mut Context<JjPanel>)>|
                 -> ContextMenuEntry {
                    let panel = panel.clone();
                    ContextMenuEntry::new(label.to_string())
                        .disabled(!enabled)
                        .handler(move |window, cx| {
                            panel
                                .update(cx, |panel, cx| handler(panel, window, cx))
                                .ok();
                        })
                };

            menu = menu
                .item(action("Edit Change", mutable && !is_working_copy, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| panel.edit_change(&id, cx))
                }))
                .item(action("New Change on Top", true, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| panel.new_change(&id, None, cx))
                }))
                .item(action("Insert New Change After", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| panel.new_change(&id, Some("--insert-after"), cx))
                }))
                .item(action("Insert New Change Before", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| {
                        panel.new_change(&id, Some("--insert-before"), cx)
                    })
                }))
                .separator()
                .item(action("Squash into Parent", mutable && parent.is_some(), {
                    let id = id.clone();
                    let parent = parent.clone();
                    Box::new(move |panel, _, cx| {
                        if let Some(parent) = parent.clone() {
                            panel.squash(id.clone(), parent, cx);
                        }
                    })
                }))
                .item(action(
                    "Squash Working Copy into This",
                    mutable && !is_working_copy && working_copy.is_some(),
                    {
                        let id = id.clone();
                        let working_copy = working_copy.clone();
                        Box::new(move |panel, _, cx| {
                            if let Some(working_copy) = working_copy.clone() {
                                panel.squash(working_copy, id.clone(), cx);
                            }
                        })
                    },
                ))
                .item(action("Split…", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| {
                        panel.run_in_terminal("jj split", strings(&["split", "-r", &id]), window, cx)
                    })
                }))
                .item(action("Split into Parallel Changes…", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| {
                        panel.run_in_terminal(
                            "jj split --parallel",
                            strings(&["split", "--parallel", "-r", &id]),
                            window,
                            cx,
                        )
                    })
                }))
                .separator()
                .item(action("Rebase onto Trunk", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| {
                        panel.run_operation(
                            "Rebase onto trunk",
                            vec![strings(&["rebase", "-s", &id, "--onto", "trunk()"])],
                            cx,
                        )
                    })
                }))
                .item(action("Duplicate", true, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| {
                        panel.run_operation("Duplicate", vec![strings(&["duplicate", &id])], cx)
                    })
                }))
                .item(action("Revert", !is_working_copy && !change.is_root, {
                    let id = id.clone();
                    Box::new(move |panel, _, cx| {
                        panel.run_operation(
                            "Revert",
                            vec![strings(&["revert", "-r", &id, "--insert-before", "@"])],
                            cx,
                        )
                    })
                }))
                .item(action("Abandon…", mutable, {
                    let id = id.clone();
                    let title = change.title();
                    Box::new(move |panel, window, cx| {
                        panel.confirm_operation(
                            format!("Abandon {title}?"),
                            Some(
                                "Its descendants are rebased onto its parents. Use Undo to restore it."
                                    .to_string(),
                            ),
                            "Abandon",
                            "Abandon",
                            vec![strings(&["abandon", &id])],
                            window,
                            cx,
                        )
                    })
                }))
                .item(action("Abandon with Descendants…", mutable, {
                    let id = id.clone();
                    let title = change.title();
                    Box::new(move |panel, window, cx| {
                        panel.confirm_operation(
                            format!("Abandon {title} and all of its descendants?"),
                            Some("Use Undo to restore them.".to_string()),
                            "Abandon All",
                            "Abandon",
                            vec![strings(&["abandon", &format!("{id}::")])],
                            window,
                            cx,
                        )
                    })
                }));

            if change.has_conflict {
                menu = menu
                    .separator()
                    .header("Conflicts")
                    .item(action("Resolve in Merge Tool…", mutable, {
                        let id = id.clone();
                        Box::new(move |panel, window, cx| {
                            panel.run_in_terminal(
                                "jj resolve",
                                strings(&["resolve", "-r", &id]),
                                window,
                                cx,
                            )
                        })
                    }))
                    .item(action("Resolve in New Change on Top", true, {
                        let id = id.clone();
                        Box::new(move |panel, _, cx| panel.new_change(&id, None, cx))
                    }));
            }

            menu = menu
                .separator()
                .header("Bookmarks")
                .item(action("Create Bookmark…", true, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| {
                        panel.start_input(
                            InputPurpose::CreateBookmark {
                                commit_id: id.clone(),
                            },
                            window,
                            cx,
                        )
                    })
                }));
            for name in other_bookmarks.iter() {
                let id = id.clone();
                let name = name.clone();
                menu = menu.item(action(&format!("Move \"{name}\" Here"), true, {
                    Box::new(move |panel, _, cx| {
                        panel.run_operation(
                            "Move bookmark",
                            vec![vec![
                                "bookmark".to_string(),
                                "set".to_string(),
                                "-r".to_string(),
                                id.clone(),
                                "--".to_string(),
                                name.clone(),
                            ]],
                            cx,
                        )
                    })
                }));
            }
            for bookmark in change.local_bookmarks.iter() {
                let name = bookmark.name.clone();
                menu = menu
                    .item(action(&format!("Push \"{name}\"…"), !bookmark.conflicted, {
                        let name = name.clone();
                        Box::new(move |panel, window, cx| {
                            panel.push(
                                vec!["--bookmark".to_string(), jj::exact_pattern(&name)],
                                format!("bookmark \"{name}\""),
                                window,
                                cx,
                            )
                        })
                    }))
                    .item(action(&format!("Delete \"{name}\"…"), true, {
                        Box::new(move |panel, window, cx| {
                            panel.confirm_operation(
                                format!("Delete bookmark \"{name}\"?"),
                                Some(
                                    "The deletion is pushed to remotes only by a later explicit push."
                                        .to_string(),
                                ),
                                "Delete",
                                "Delete bookmark",
                                vec![vec![
                                    "bookmark".to_string(),
                                    "delete".to_string(),
                                    "--".to_string(),
                                    jj::exact_pattern(&name),
                                ]],
                                window,
                                cx,
                            )
                        })
                    }));
            }
            for bookmark in change.remote_bookmarks.iter() {
                let (label, verb) = if bookmark.tracked {
                    (
                        format!("Untrack \"{}@{}\"", bookmark.name, bookmark.remote),
                        "untrack",
                    )
                } else {
                    (
                        format!("Track \"{}@{}\"", bookmark.name, bookmark.remote),
                        "track",
                    )
                };
                let args = vec![
                    "bookmark".to_string(),
                    verb.to_string(),
                    jj::exact_pattern(&bookmark.name),
                    format!("--remote={}", jj::exact_pattern(&bookmark.remote)),
                ];
                menu = menu.item(action(&label, true, {
                    Box::new(move |panel, _, cx| {
                        panel.run_operation("Track bookmark", vec![args.clone()], cx)
                    })
                }));
            }
            menu = menu.item(action("Push as New Bookmark…", mutable, {
                let id = id.clone();
                let short = change.short_change_id();
                Box::new(move |panel, window, cx| {
                    panel.push(
                        vec!["--change".to_string(), id.clone()],
                        format!("change {short} as a new bookmark"),
                        window,
                        cx,
                    )
                })
            }));
            if let Some(trunk) = trunk.clone() {
                let label = format!("Ship to \"{}@{}\"…", trunk.bookmark, trunk.remote);
                menu = menu.item(action(&label, mutable, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| panel.ship(&id, &trunk, window, cx))
                }));
            }

            menu.separator()
                .item(action("Copy Change ID", true, {
                    let change_id = change.change_id.clone();
                    Box::new(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(change_id.clone()))
                    })
                }))
                .item(action("Copy Commit ID", true, {
                    Box::new(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(id.clone()))
                    })
                }))
        });
        self.deploy_menu(menu, position, window, cx);
    }

    /// Moves the trunk bookmark forward to a change, then pushes it after confirmation. The
    /// bookmark move refuses to go backwards or sideways, so remote history is never discarded.
    fn ship(
        &mut self,
        commit_id: &str,
        trunk: &Trunk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.root() else {
            return;
        };
        let title = self
            .change(commit_id)
            .map(|change| change.title())
            .unwrap_or_default();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!(
                "Move \"{}\" to {title} and push it to {}?",
                trunk.bookmark, trunk.remote
            ),
            Some("The push is shown for confirmation before anything is sent."),
            &["Move Bookmark", "Cancel"],
            cx,
        );
        let commit_id = commit_id.to_string();
        let trunk = trunk.clone();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let moved = cx
                .background_spawn(run_jj(
                    root,
                    vec![
                        "bookmark".to_string(),
                        "set".to_string(),
                        "-r".to_string(),
                        commit_id,
                        "--".to_string(),
                        trunk.bookmark.clone(),
                    ],
                ))
                .await;
            this.update_in(cx, |this, window, cx| match moved {
                Ok(_) => this.push(
                    vec![
                        "--bookmark".to_string(),
                        jj::exact_pattern(&trunk.bookmark),
                        format!("--remote={}", trunk.remote),
                    ],
                    format!("\"{}\" to {}", trunk.bookmark, trunk.remote),
                    window,
                    cx,
                ),
                Err(error) => {
                    this.set_status(format!("Ship failed: {error:#}"), true, cx);
                    this.refresh(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn deploy_file_menu(
        &mut self,
        file: FileChange,
        conflicted: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(change) = self.selected_change().cloned() else {
            return;
        };
        let Some(details) = self.details.as_ref() else {
            return;
        };
        let description = details.details.description.clone();
        let panel = cx.entity().downgrade();
        let parent = self.single_parent(&change.commit_id);
        let working_copy = self
            .graph
            .working_copy_index()
            .and_then(|index| self.graph.changes.get(index))
            .map(|change| change.commit_id.clone());
        let mutable = !change.is_immutable;
        let id = change.commit_id.clone();
        let fileset = jj::file_pattern(&file.path);
        let can_open_file = change.is_working_copy && file.status != FileStatus::Removed;

        let menu = ContextMenu::build(window, cx, move |mut menu, _, _| {
            let action =
                |label: &str,
                 enabled: bool,
                 handler: Box<dyn Fn(&mut JjPanel, &mut Window, &mut Context<JjPanel>)>|
                 -> ContextMenuEntry {
                    let panel = panel.clone();
                    ContextMenuEntry::new(label.to_string())
                        .disabled(!enabled)
                        .handler(move |window, cx| {
                            panel
                                .update(cx, |panel, cx| handler(panel, window, cx))
                                .ok();
                        })
                };
            menu = menu
                .item(action("Open Diff", !conflicted, {
                    let file = file.clone();
                    Box::new(move |panel, window, cx| panel.open_diff(file.clone(), window, cx))
                }))
                .item(action("Open File", can_open_file, {
                    let path = file.path.clone();
                    Box::new(move |panel, window, cx| panel.open_file(&path, window, cx))
                }));
            if conflicted {
                for (label, tool) in [("Keep Our Side…", ":ours"), ("Keep Their Side…", ":theirs")]
                {
                    let id = id.clone();
                    let fileset = fileset.clone();
                    let path = file.path.clone();
                    menu = menu.item(action(label, mutable, {
                        Box::new(move |panel, window, cx| {
                            panel.confirm_operation(
                                format!("Resolve \"{path}\" with {tool}?"),
                                Some("The other side of the conflict is discarded.".to_string()),
                                "Resolve",
                                "Resolve conflict",
                                vec![vec![
                                    "resolve".to_string(),
                                    "-r".to_string(),
                                    id.clone(),
                                    format!("--tool={tool}"),
                                    "--".to_string(),
                                    fileset.clone(),
                                ]],
                                window,
                                cx,
                            )
                        })
                    }));
                }
                return menu;
            }
            menu = menu
                .separator()
                .item(action("Split into New Change", mutable, {
                    let id = id.clone();
                    let fileset = fileset.clone();
                    let description = description.clone();
                    Box::new(move |panel, _, cx| {
                        panel.run_operation(
                            "Split",
                            vec![vec![
                                "split".to_string(),
                                "-r".to_string(),
                                id.clone(),
                                format!("--message={description}"),
                                "--".to_string(),
                                fileset.clone(),
                            ]],
                            cx,
                        )
                    })
                }))
                .item(action("Move to Parent", mutable && parent.is_some(), {
                    let file = DraggedFile {
                        commit_id: id.clone(),
                        path: file.path.clone(),
                    };
                    let parent = parent.clone();
                    Box::new(move |panel, _, cx| {
                        if let Some(parent) = &parent {
                            panel.move_file(&file, parent, cx);
                        }
                    })
                }))
                .item(action(
                    "Move to Working Copy",
                    mutable && working_copy.as_ref().is_some_and(|working_copy| working_copy != &id),
                    {
                        let file = DraggedFile {
                            commit_id: id.clone(),
                            path: file.path.clone(),
                        };
                        let working_copy = working_copy.clone();
                        Box::new(move |panel, _, cx| {
                            if let Some(working_copy) = &working_copy {
                                panel.move_file(&file, working_copy, cx);
                            }
                        })
                    },
                ))
                .item(action("Discard Changes…", mutable, {
                    let id = id.clone();
                    let fileset = fileset.clone();
                    let path = file.path.clone();
                    Box::new(move |panel, window, cx| {
                        panel.confirm_operation(
                            format!("Discard the changes to \"{path}\" in this change?"),
                            Some("The file is restored from the change's parent. Use Undo to bring the changes back.".to_string()),
                            "Discard",
                            "Discard changes",
                            vec![vec![
                                "restore".to_string(),
                                "--changes-in".to_string(),
                                id.clone(),
                                "--".to_string(),
                                fileset.clone(),
                            ]],
                            window,
                            cx,
                        )
                    })
                }));
            menu
        });
        self.deploy_menu(menu, position, window, cx);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.root().is_some();
        let idle = self.operation.is_none();
        let title: SharedString = self
            .root()
            .and_then(|root| {
                root.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "Jujutsu".to_string())
            .into();
        let button =
            |id: &'static str,
             icon: IconName,
             tooltip: &'static str,
             enabled: bool,
             handler: fn(&mut JjPanel, &mut Window, &mut Context<JjPanel>)| {
                IconButton::new(id, icon)
                    .icon_size(IconSize::Small)
                    .disabled(!enabled)
                    .tooltip(Tooltip::text(tooltip))
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        handler(this, window, cx)
                    }))
            };
        h_flex()
            .h(px(32.))
            .px_2()
            .gap_1()
            .flex_none()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .child(
                Label::new(title)
                    .size(LabelSize::Small)
                    .color(Color::Muted)
                    .truncate(),
            )
            .when_some(self.revset.clone(), |this, revset| {
                this.child(
                    Label::new(format!("-r {revset}"))
                        .size(LabelSize::XSmall)
                        .color(Color::Accent)
                        .truncate(),
                )
            })
            .child(div().flex_1())
            .when_some(self.operation.clone(), |this, operation| {
                this.child(
                    Label::new(format!("{operation}…"))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .child(button(
                "jj-new",
                IconName::Plus,
                "New Change on Selected",
                ready && idle,
                |this, _, cx| {
                    if let Some(change) = this.selected_change() {
                        let commit_id = change.commit_id.clone();
                        this.new_change(&commit_id, None, cx);
                    }
                },
            ))
            .child(button(
                "jj-undo",
                IconName::Undo,
                "Undo Last Operation",
                ready && idle,
                |this, _, cx| this.undo(cx),
            ))
            .child(button(
                "jj-redo",
                IconName::RotateCw,
                "Redo",
                ready && idle,
                |this, _, cx| this.redo(cx),
            ))
            .child(button(
                "jj-fetch",
                IconName::Download,
                "Fetch from Remote",
                ready && idle,
                |this, _, cx| this.fetch(false, cx),
            ))
            .child(button(
                "jj-revset",
                IconName::ListTree,
                "Filter with a Revset",
                ready,
                |this, window, cx| this.start_input(InputPurpose::Revset, window, cx),
            ))
            .child(button(
                "jj-op-log",
                IconName::HistoryRerun,
                "Show Operation Log",
                ready,
                |this, window, cx| {
                    this.run_in_terminal(
                        "jj op log",
                        strings(&["--no-pager", "op", "log"]),
                        window,
                        cx,
                    )
                },
            ))
            .child(button(
                "jj-refresh",
                IconName::ArrowCircle,
                "Refresh",
                true,
                |this, _, cx| this.reload_repository(cx),
            ))
    }

    fn render_input(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let purpose = self.input.as_ref()?;
        let label = match purpose {
            InputPurpose::CreateBookmark { .. } => "New bookmark",
            InputPurpose::Revset => "Revset",
        };
        Some(
            h_flex()
                .px_2()
                .py_1()
                .gap_2()
                .flex_none()
                .border_b_1()
                .border_color(cx.theme().colors().border)
                .child(Label::new(label).size(LabelSize::Small).color(Color::Muted))
                .child(div().flex_1().child(self.input_editor.clone()))
                .child(
                    IconButton::new("jj-input-confirm", IconName::Check)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Confirm"))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.submit_input(window, cx)
                        })),
                )
                .child(
                    IconButton::new("jj-input-cancel", IconName::Close)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Cancel"))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.input = None;
                            window.focus(&this.focus_handle, cx);
                            cx.notify();
                        })),
                ),
        )
    }

    fn render_message(&self, cx: &mut Context<Self>) -> AnyElement {
        let (message, button): (SharedString, Option<(&'static str, Box<dyn Fn(&mut JjPanel, &mut Window, &mut Context<JjPanel>)>)>) =
            match &self.repo {
                RepoState::NoWorktree => ("Open a folder to use the Jujutsu panel.".into(), None),
                RepoState::NotLocal => (
                    "The Jujutsu panel only supports local projects; remote and collaboration projects are not supported yet."
                        .into(),
                    None,
                ),
                RepoState::Untrusted => (
                    "This project is in Restricted Mode. jj can run programs named in repository configuration, so the panel waits until you trust the project."
                        .into(),
                    Some((
                        "Manage Project Trust",
                        Box::new(|_, window, cx| {
                            window.dispatch_action(ToggleWorktreeSecurity.boxed_clone(), cx)
                        }),
                    )),
                ),
                RepoState::Loading => ("Loading…".into(), None),
                RepoState::NotARepository { directory } => (
                    format!("No Jujutsu repository found in {}.", directory.display()).into(),
                    Some((
                        "Initialize Colocated jj Repository…",
                        Box::new(|this, window, cx| this.confirm_init(window, cx)),
                    )),
                ),
                RepoState::Failed(error) => (
                    error.clone(),
                    Some((
                        "Retry",
                        Box::new(|this, _, cx| this.reload_repository(cx)),
                    )),
                ),
                RepoState::Ready { .. } => (SharedString::default(), None),
            };
        v_flex()
            .size_full()
            .p_4()
            .gap_2()
            .items_center()
            .justify_center()
            .child(
                Label::new(message)
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
            .when_some(button, |this, (label, handler)| {
                this.child(
                    Button::new("jj-state-action", label)
                        .style(ButtonStyle::Filled)
                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                            handler(this, window, cx)
                        })),
                )
            })
            .into_any_element()
    }

    fn confirm_init(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let RepoState::NotARepository { directory } = &self.repo else {
            return;
        };
        let directory = directory.clone();
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("Initialize a jj repository in {}?", directory.display()),
            Some("This runs `jj git init --colocate`. An existing Git repository is kept and used by jj."),
            &["Initialize", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                this.update(cx, |this, cx| {
                    this.run_operation_in(
                        "Initialize repository",
                        directory,
                        vec![strings(&["git", "init", "--colocate"])],
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    fn render_graph(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let row_count = self.graph.rows.len();
        uniform_list(
            "jj-graph",
            row_count,
            cx.processor(|this, range: Range<usize>, _window, cx| {
                range
                    .filter_map(|index| this.render_row(index, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }

    fn render_row(&self, index: usize, cx: &mut Context<Self>) -> Option<AnyElement> {
        let row = self.graph.rows.get(index)?;
        let colors = GraphColors::new(cx);
        let (text, highlights) = self.row_text(row, &colors);
        let line = div()
            .w_full()
            .px_2()
            .whitespace_nowrap()
            .overflow_hidden()
            .font_buffer(cx)
            .text_ui_sm(cx)
            .child(StyledText::new(text).with_highlights(highlights));
        let Some(change) = row
            .kind
            .change_index()
            .and_then(|change_index| self.graph.changes.get(change_index))
        else {
            return Some(div().id(("jj-row", index)).child(line).into_any_element());
        };
        let commit_id = change.commit_id.clone();
        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.commit_id == commit_id);
        let theme_colors = cx.theme().colors();
        let drop_background = theme_colors.drop_target_background;
        let selected_background = theme_colors.ghost_element_selected;
        let hover_background = theme_colors.ghost_element_hover;
        let mut element = div()
            .id(("jj-row", index))
            .w_full()
            .cursor_pointer()
            .when(is_selected, |this| this.bg(selected_background))
            .hover(|style| style.bg(hover_background))
            .child(line)
            .on_click(cx.listener({
                let commit_id = commit_id.clone();
                move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() >= 2 {
                        this.edit_change(&commit_id, cx);
                    } else {
                        this.select(&commit_id, cx);
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let commit_id = commit_id.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_change_menu(commit_id.clone(), event.position, window, cx)
                    }
                }),
            )
            .drag_over::<DraggedChange>(move |style, _, _, _| style.bg(drop_background))
            .drag_over::<DraggedFile>(move |style, _, _, _| style.bg(drop_background))
            .on_drop(cx.listener({
                let commit_id = commit_id.clone();
                move |this, dragged: &DraggedChange, window, cx| {
                    let insert_after = window.modifiers().alt;
                    this.rebase(&dragged.commit_id, &commit_id, insert_after, cx);
                }
            }))
            .on_drop(cx.listener({
                let commit_id = commit_id.clone();
                move |this, dragged: &DraggedFile, _, cx| this.move_file(dragged, &commit_id, cx)
            }));
        if !change.is_immutable {
            let dragged = DraggedChange {
                commit_id,
                label: change.title().into(),
            };
            element = element.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()));
        }
        Some(element.into_any_element())
    }

    /// Builds one graph line, coloured like jj's default terminal theme: magenta change ids with
    /// the unique prefix in bold, blue commit ids, yellow authors, cyan timestamps, green for the
    /// working copy and empty changes, and red for conflicts.
    fn row_text(
        &self,
        row: &jj::GraphRow,
        colors: &GraphColors,
    ) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
        let mut line = StyledLine::default();
        let change = row
            .kind
            .change_index()
            .and_then(|change_index| self.graph.changes.get(change_index));
        let Some(change) = change else {
            line.push(&row.gutter, colors.muted, false);
            return line.finish();
        };
        let emphasis = change.is_working_copy;
        match row.kind {
            GraphRowKind::Header(_) => {
                let node_color = if change.has_conflict {
                    colors.red
                } else if change.is_working_copy {
                    colors.green
                } else if change.is_immutable {
                    colors.cyan
                } else {
                    colors.text
                };
                for character in row.gutter.chars() {
                    let color = if is_graph_node(character) {
                        node_color
                    } else {
                        colors.muted
                    };
                    line.push(
                        character.encode_utf8(&mut [0; 4]),
                        color,
                        is_graph_node(character),
                    );
                }
                line.push(&change.change_id_prefix, colors.magenta, true);
                line.push(&change.change_id_rest, colors.muted, emphasis);
                if change.is_root {
                    line.push(" root()", colors.green, emphasis);
                } else {
                    let author = if change.author_email.is_empty() {
                        &change.author_name
                    } else {
                        &change.author_email
                    };
                    if !author.is_empty() {
                        line.push(" ", colors.text, false);
                        line.push(author, colors.yellow, emphasis);
                    }
                    line.push(" ", colors.text, false);
                    line.push(&change.timestamp, colors.cyan, emphasis);
                }
                for bookmark in &change.local_bookmarks {
                    line.push(" ", colors.text, false);
                    line.push(&bookmark.name, colors.magenta, true);
                    if bookmark.conflicted {
                        line.push("??", colors.red, true);
                    } else if bookmark.unsynced {
                        line.push("*", colors.magenta, true);
                    }
                }
                for bookmark in change.remote_bookmarks.iter().filter(|remote| {
                    !change
                        .local_bookmarks
                        .iter()
                        .any(|local| local.name == remote.name)
                }) {
                    line.push(" ", colors.text, false);
                    line.push(
                        &format!("{}@{}", bookmark.name, bookmark.remote),
                        colors.magenta,
                        false,
                    );
                }
                for tag in &change.tags {
                    line.push(" ", colors.text, false);
                    line.push(tag, colors.magenta, true);
                }
                if !change.working_copies.is_empty() && !change.is_working_copy {
                    line.push(" ", colors.text, false);
                    line.push(&change.working_copies, colors.green, true);
                }
                line.push(" ", colors.text, false);
                line.push(&change.commit_id_prefix, colors.blue, true);
                line.push(&change.commit_id_rest, colors.muted, emphasis);
                if change.is_divergent {
                    line.push(" divergent", colors.red, true);
                }
                if change.has_conflict {
                    line.push(" conflict", colors.red, true);
                }
            }
            GraphRowKind::Description(_) => {
                line.push(&row.gutter, colors.muted, false);
                if change.is_root {
                    return line.finish();
                }
                if change.is_empty {
                    line.push("(empty) ", colors.green, emphasis);
                }
                if change.description_first_line.is_empty() {
                    line.push("(no description set)", colors.yellow, emphasis);
                } else {
                    line.push(&change.description_first_line, colors.text, emphasis);
                }
            }
            GraphRowKind::Edge => line.push(&row.gutter, colors.muted, false),
        }
        line.finish()
    }

    fn render_details(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let change = self.selected_change()?;
        let details = self
            .details
            .as_ref()
            .filter(|details| details.commit_id == change.commit_id)?;
        let colors = GraphColors::new(cx);
        let mutable = !change.is_immutable;
        let can_describe = mutable && self.description_is_dirty(cx) && self.operation.is_none();
        let commit_id = change.commit_id.clone();

        let mut badges = Vec::new();
        if change.is_working_copy {
            badges.push(("working copy", colors.green));
        }
        if change.is_immutable {
            badges.push(("immutable", colors.cyan));
        }
        if change.has_conflict {
            badges.push(("conflict", colors.red));
        }
        if change.is_divergent {
            badges.push(("divergent", colors.red));
        }

        let header = h_flex()
            .gap_2()
            .child(
                div().font_buffer(cx).text_ui_sm(cx).child(
                    StyledText::new(format!(
                        "{}{} {}{}",
                        change.change_id_prefix,
                        change.change_id_rest,
                        change.commit_id_prefix,
                        change.commit_id_rest
                    ))
                    .with_highlights([
                        (
                            0..change.change_id_prefix.len(),
                            highlight(colors.magenta, true),
                        ),
                        (
                            change.change_id_prefix.len()
                                ..change.change_id_prefix.len() + change.change_id_rest.len(),
                            highlight(colors.muted, false),
                        ),
                        (
                            change.change_id_prefix.len() + change.change_id_rest.len() + 1
                                ..change.change_id_prefix.len()
                                    + change.change_id_rest.len()
                                    + 1
                                    + change.commit_id_prefix.len(),
                            highlight(colors.blue, true),
                        ),
                    ]),
                ),
            )
            .children(badges.into_iter().map(|(label, color)| {
                div()
                    .px_1()
                    .rounded_sm()
                    .border_1()
                    .border_color(color)
                    .text_color(color)
                    .text_ui_xs(cx)
                    .child(label)
            }));

        let describe = h_flex()
            .gap_1()
            .child(
                Button::new("jj-describe", "Describe")
                    .style(ButtonStyle::Filled)
                    .disabled(!can_describe)
                    .on_click(
                        cx.listener(|this, _: &ClickEvent, _, cx| this.describe_selected(cx)),
                    ),
            )
            .when(mutable && !change.is_working_copy, |this| {
                this.child(
                    Button::new("jj-edit", "Edit")
                        .disabled(self.operation.is_some())
                        .on_click(cx.listener({
                            let commit_id = commit_id.clone();
                            move |this, _: &ClickEvent, _, cx| this.edit_change(&commit_id, cx)
                        })),
                )
            })
            .child(
                Button::new("jj-new-on", "New on Top")
                    .disabled(self.operation.is_some())
                    .on_click(cx.listener({
                        let commit_id = commit_id.clone();
                        move |this, _: &ClickEvent, _, cx| this.new_change(&commit_id, None, cx)
                    })),
            );

        let hover_background = cx.theme().colors().ghost_element_hover;
        let conflicted: Vec<String> = details.details.conflicted_paths.clone();
        let conflict_rows = conflicted.iter().enumerate().map(|(index, path)| {
            let file = FileChange {
                status: FileStatus::Modified,
                source_path: path.clone(),
                path: path.clone(),
            };
            let can_open = change.is_working_copy;
            h_flex()
                .id(("jj-conflict", index))
                .px_1()
                .gap_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(hover_background))
                .child(Icon::new(IconName::Warning).size(IconSize::XSmall).color(Color::Error))
                .child(Label::new(path.clone()).size(LabelSize::Small).truncate())
                .on_click(cx.listener({
                    let path = path.clone();
                    move |this, _: &ClickEvent, window, cx| {
                        if can_open {
                            this.open_file(&path, window, cx);
                        } else {
                            this.set_status(
                                "Create a new change on top of the conflicted change (or edit it) to resolve this file",
                                false,
                                cx,
                            );
                        }
                    }
                }))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_file_menu(file.clone(), true, event.position, window, cx)
                    }),
                )
        })
        .collect::<Vec<_>>();

        let file_rows = details
            .details
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let status_color = match file.status {
                    FileStatus::Added => colors.green,
                    FileStatus::Removed => colors.red,
                    FileStatus::Renamed | FileStatus::Copied => colors.cyan,
                    FileStatus::Modified => colors.blue,
                };
                let label = if file.source_path != file.path {
                    format!("{} → {}", file.source_path, file.path)
                } else {
                    file.path.clone()
                };
                let dragged = DraggedFile {
                    commit_id: commit_id.clone(),
                    path: file.path.clone(),
                };
                h_flex()
                    .id(("jj-file", index))
                    .px_1()
                    .gap_2()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(hover_background))
                    .child(
                        div()
                            .font_buffer(cx)
                            .text_ui_sm(cx)
                            .text_color(status_color)
                            .child(file.status.letter()),
                    )
                    .child(Label::new(label).size(LabelSize::Small).truncate())
                    .when(mutable, |this| {
                        this.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()))
                    })
                    .on_click(cx.listener({
                        let file = file.clone();
                        move |this, _: &ClickEvent, window, cx| {
                            this.open_diff(file.clone(), window, cx)
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener({
                            let file = file.clone();
                            move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.deploy_file_menu(
                                    file.clone(),
                                    false,
                                    event.position,
                                    window,
                                    cx,
                                )
                            }
                        }),
                    )
            })
            .collect::<Vec<_>>();

        Some(
            v_flex()
                .id("jj-details")
                .flex_none()
                .max_h(px(420.))
                .overflow_y_scroll()
                .p_2()
                .gap_2()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(header)
                .child(
                    div()
                        .p_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(self.description_editor.clone()),
                )
                .child(describe)
                .when(!conflicted.is_empty(), |this| {
                    this.child(
                        Label::new(format!("Conflicts ({})", conflicted.len()))
                            .size(LabelSize::Small)
                            .color(Color::Error),
                    )
                    .children(conflict_rows)
                })
                .child(
                    Label::new(if details.details.files.is_empty() {
                        "No file changes".to_string()
                    } else {
                        format!("Files ({})", details.details.files.len())
                    })
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .children(file_rows),
        )
    }

    fn render_status(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let status = self.status.as_ref()?;
        Some(
            h_flex()
                .px_2()
                .py_1()
                .gap_1()
                .flex_none()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(
                    Label::new(status.message.clone())
                        .size(LabelSize::XSmall)
                        .color(if status.is_error {
                            Color::Error
                        } else {
                            Color::Muted
                        }),
                )
                .child(div().flex_1())
                .child(
                    IconButton::new("jj-dismiss-status", IconName::Close)
                        .icon_size(IconSize::XSmall)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.status = None;
                            cx.notify();
                        })),
                ),
        )
    }
}

fn is_graph_node(character: char) -> bool {
    matches!(
        character,
        '@' | '○' | '◆' | '×' | '◉' | '●' | '◌' | '◇' | '~'
    )
}

fn highlight(color: Hsla, bold: bool) -> HighlightStyle {
    HighlightStyle {
        color: Some(color),
        font_weight: bold.then_some(FontWeight::BOLD),
        ..HighlightStyle::default()
    }
}

#[derive(Default)]
struct StyledLine {
    text: String,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
}

impl StyledLine {
    fn push(&mut self, text: &str, color: Hsla, bold: bool) {
        if text.is_empty() {
            return;
        }
        let start = self.text.len();
        self.text.push_str(text);
        self.highlights
            .push((start..self.text.len(), highlight(color, bold)));
    }

    fn finish(self) -> (String, Vec<(Range<usize>, HighlightStyle)>) {
        (self.text, self.highlights)
    }
}

struct GraphColors {
    text: Hsla,
    muted: Hsla,
    magenta: Hsla,
    blue: Hsla,
    yellow: Hsla,
    cyan: Hsla,
    green: Hsla,
    red: Hsla,
}

impl GraphColors {
    fn new(cx: &App) -> Self {
        let colors = cx.theme().colors();
        Self {
            text: colors.text,
            muted: colors.text_muted,
            magenta: colors.terminal_ansi_magenta,
            blue: colors.terminal_ansi_blue,
            yellow: colors.terminal_ansi_yellow,
            cyan: colors.terminal_ansi_cyan,
            green: colors.terminal_ansi_green,
            red: colors.terminal_ansi_red,
        }
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

async fn run_jj(cwd: PathBuf, args: Vec<String>) -> Result<jj::JjOutput> {
    jj::run(Path::new(JJ_BINARY), &cwd, &args).await
}

fn is_not_a_repository_error(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("no jj repo")
}

fn summarize_output(label: &str, output: &str) -> String {
    output
        .lines()
        .map(str::trim)
        .find(|line| {
            !line.is_empty() && !line.starts_with("Hint:") && !line.starts_with("Warning:")
        })
        .map(str::to_string)
        .unwrap_or_else(|| format!("{label} done"))
}

/// Writes both sides of a file change to a temporary directory so they can be shown in a diff
/// view. The working-copy side uses the real file so that it stays editable.
async fn materialize_diff(
    root: PathBuf,
    commit_id: String,
    parent: Option<String>,
    file: FileChange,
    is_working_copy: bool,
) -> Result<(PathBuf, PathBuf)> {
    let relative = jj::safe_relative_path(&file.path).context("unsupported file path")?;
    let source_relative =
        jj::safe_relative_path(&file.source_path).context("unsupported file path")?;
    let directory = std::env::temp_dir()
        .join("zed-jj-panel")
        .join(commit_id.get(..12).unwrap_or(&commit_id));

    let old_content = match (&parent, file.status) {
        (Some(parent), status) if status != FileStatus::Added => {
            file_content(&root, parent, &file.source_path).await?
        }
        _ => Vec::new(),
    };
    let old_path = directory.join("before").join(source_relative);
    write_file(&old_path, &old_content)?;

    let new_path = if is_working_copy && file.status != FileStatus::Removed {
        root.join(relative)
    } else {
        let new_content = if file.status == FileStatus::Removed {
            Vec::new()
        } else {
            file_content(&root, &commit_id, &file.path).await?
        };
        let new_path = directory.join("after").join(relative);
        write_file(&new_path, &new_content)?;
        new_path
    };
    Ok((old_path, new_path))
}

async fn file_content(root: &Path, commit_id: &str, path: &str) -> Result<Vec<u8>> {
    let output = run_jj(
        root.to_path_buf(),
        vec![
            "file".to_string(),
            "show".to_string(),
            "-r".to_string(),
            commit_id.to_string(),
            "--".to_string(),
            jj::file_pattern(path),
        ],
    )
    .await?;
    Ok(output.stdout)
}

fn write_file(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    std::fs::write(path, content).with_context(|| format!("failed to write {}", path.display()))
}

impl Render for JjPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut dispatch_context = KeyContext::new_with_defaults(cx.platform_info().os);
        dispatch_context.add("JjPanel");
        dispatch_context.add("menu");
        let body = if self.root().is_some() {
            v_flex()
                .size_full()
                .child(div().flex_1().min_h_0().child(self.render_graph(cx)))
                .children(self.render_details(cx))
                .into_any_element()
        } else {
            self.render_message(cx)
        };
        v_flex()
            .id("jj-panel")
            .key_context(dispatch_context)
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().colors().panel_background)
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_previous))
            .on_action(cx.listener(Self::on_confirm))
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(Self::on_new_change))
            .on_action(cx.listener(Self::on_edit_change))
            .child(self.render_toolbar(cx))
            .children(self.render_input(cx))
            .child(div().flex_1().min_h_0().child(body))
            .children(self.render_status(cx))
            .children(self.context_menu.as_ref().map(|(menu, position, _)| {
                deferred(
                    anchored()
                        .position(*position)
                        .anchor(gpui::Anchor::TopLeft)
                        .child(menu.clone()),
                )
                .with_priority(1)
            }))
    }
}

impl Focusable for JjPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for JjPanel {}

impl Panel for JjPanel {
    fn persistent_name() -> &'static str {
        "Jujutsu Panel"
    }

    fn panel_key() -> &'static str {
        JJ_PANEL_KEY
    }

    fn position(&self, _: &Window, _: &App) -> DockPosition {
        self.position
    }

    fn position_is_valid(&self, _: DockPosition) -> bool {
        true
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        self.position = position;
        self.serialize(cx);
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(380.)
    }

    fn icon(&self, _: &Window, _: &App) -> Option<IconName> {
        Some(IconName::GitGraph)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some("Jujutsu Panel")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn starts_open(&self, _: &Window, _: &App) -> bool {
        self.active
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            self.serialize(cx);
        }
        if active {
            self.reload_repository(cx);
        }
    }

    fn activation_priority(&self) -> u32 {
        8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarizes_the_first_meaningful_line() {
        assert_eq!(
            summarize_output(
                "Rebase",
                "Warning: x\nRebased 2 commits to destination\nWorking copy now at: y\n"
            ),
            "Rebased 2 commits to destination"
        );
        assert_eq!(summarize_output("Undo", "\n  \n"), "Undo done");
    }

    #[test]
    fn detects_missing_repository_errors() {
        assert!(is_not_a_repository_error(&anyhow::anyhow!(
            "Error: There is no jj repo in \".\""
        )));
        assert!(!is_not_a_repository_error(&anyhow::anyhow!(
            "failed to run jj"
        )));
    }
}
