//! A dock panel for working with Jujutsu (`jj`) repositories: a graph of changes with history
//! editing (new, edit, describe, rebase by drag and drop, squash, split, move files between
//! changes, abandon, revert, duplicate, undo/redo), conflict visibility and resolution, and
//! bookmark/remote workflows where every push is explicit and confirmed.
//!
//! All repository access goes through the user's own `jj` binary, so the panel always agrees with
//! the user's configuration, revset aliases and on-disk repository format.

mod jj;
mod split;

use anyhow::{Context as _, Result};
use db::kvp::KeyValueStore;
use editor::{Editor, EditorEvent};
use fs::Fs;
use futures::{StreamExt as _, TryStreamExt as _};
use git_ui::multi_diff_view::MultiDiffView;
use git_ui_core::file_diff_view::FileDiffView;
use gpui::{
    Action, AnyElement, AnyWeakEntity, Bounds, ClickEvent, ClipboardItem, DismissEvent, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, HighlightStyle, Hsla, KeyContext,
    MouseButton, MouseDownEvent, PathBuilder, Pixels, Point, PromptLevel, Render, ScrollStrategy,
    StyledText, Subscription, Task, UniformListScrollHandle, WeakEntity, actions, anchored, canvas,
    deferred, point, uniform_list,
};
use jj::{ChangeDetails, FileChange, FileStatus, GraphRowKind, LogGraph, Trunk};
use project::{
    Project, UpdatedEntriesSet, Worktree, WorktreeId,
    trusted_worktrees::{TrustedWorktrees, TrustedWorktreesEvent},
};
use serde::{Deserialize, Serialize};
use settings::SettingsStore;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use task::{RevealStrategy, SpawnInTerminal, TaskId};
use ui::{ContextMenu, ContextMenuEntry, Tooltip, prelude::*};
use util::{ResultExt as _, rel_path::RelPath};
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
/// Each jj invocation costs ~100ms of startup, so prefetching batches many changes per process.
const PREFETCH_BATCH_SIZE: usize = 50;
const PREFETCH_LIMIT: usize = 1000;
const DIFF_LOAD_CONCURRENCY: usize = 8;
/// Changes touching more files than this keep only a prefix of their file list in memory.
const MAX_CACHED_FILES: usize = 5000;
/// Diff snapshots not shown in an open tab are deleted once they are this old.
const SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const SNAPSHOT_PRUNE_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// Rewritten whenever a snapshot directory is opened, since nested writes don't update the
/// directory's own modification time.
const SNAPSHOT_MARKER: &str = ".last-used";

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
    files_collapsed: bool,
    editing_description: bool,
    details: Option<LoadedDetails>,
    /// Details of changes in the graph, keyed by commit id. A rewritten change gets a new commit
    /// id, so entries never go stale; they are only pruned when they leave the graph.
    details_cache: HashMap<String, ChangeDetails>,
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
    prefetch_task: Task<()>,
    conflict_sync_task: Task<()>,
    operation_task: Task<()>,
    watch_task: Task<()>,
    serialization_task: Task<()>,
    context_menu: Option<(Entity<ContextMenu>, Point<Pixels>, Subscription)>,
    change_diff: Option<(String, WeakEntity<MultiDiffView>)>,
    /// Diff tabs opened by the panel and the snapshot directory each one shows, so snapshot
    /// cleanup never deletes files out from under an open tab.
    snapshot_views: Vec<(PathBuf, AnyWeakEntity)>,
    last_snapshot_prune: Option<Instant>,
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
                files_collapsed: false,
                editing_description: false,
                details: None,
                details_cache: HashMap::default(),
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
                prefetch_task: Task::ready(()),
                conflict_sync_task: Task::ready(()),
                operation_task: Task::ready(()),
                watch_task: Task::ready(()),
                serialization_task: Task::ready(()),
                context_menu: None,
                change_diff: None,
                snapshot_views: Vec::new(),
                last_snapshot_prune: None,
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
            project::Event::WorktreeUpdatedEntries(worktree_id, changes)
                if Some(*worktree_id) == self.worktree_id =>
            {
                if self.affects_working_copy(*worktree_id, changes, cx) {
                    self.schedule_refresh(cx)
                }
            }
            _ => {}
        }
    }

    fn affects_working_copy(
        &self,
        worktree_id: WorktreeId,
        changes: &UpdatedEntriesSet,
        cx: &App,
    ) -> bool {
        let Some(worktree) = self.project.read(cx).worktree_for_id(worktree_id, cx) else {
            return true;
        };
        changes_affect_working_copy(
            worktree.read(cx),
            changes.iter().map(|(path, _, _)| path.as_ref()),
        )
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
            self.details_cache.clear();
            self.prefetch_task = Task::ready(());
            self.set_external_conflicts(HashSet::default(), cx);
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
                    // trunk() names a remote bookmark, which a working-copy snapshot can't move,
                    // so it skips the snapshot and runs alongside the log instead of after it.
                    let (graph, trunk) = futures::join!(
                        run_jj(root.clone(), log_args),
                        run_jj(
                            root,
                            strings(&[
                                "--ignore-working-copy",
                                "log",
                                "--no-graph",
                                "-r",
                                "trunk()",
                                "-T",
                                jj::TRUNK_TEMPLATE,
                            ]),
                        )
                    );
                    let graph = graph.and_then(|output| jj::parse_log(&output.stdout_text()));
                    let trunk = trunk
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
        let graph_commits = self
            .graph
            .changes
            .iter()
            .map(|change| change.commit_id.as_str())
            .collect::<HashSet<_>>();
        self.details_cache
            .retain(|commit_id, _| graph_commits.contains(commit_id.as_str()));
        self.load_details(cx);
        self.prefetch_details(cx);
        self.sync_external_conflicts(cx);
        self.prune_snapshots(cx);
        cx.notify();
    }

    fn prune_snapshots(&mut self, cx: &mut Context<Self>) {
        if self
            .last_snapshot_prune
            .is_some_and(|last_prune| last_prune.elapsed() < SNAPSHOT_PRUNE_INTERVAL)
        {
            return;
        }
        self.last_snapshot_prune = Some(Instant::now());
        self.snapshot_views
            .retain(|(_, view)| view.upgrade().is_some());
        let in_use = self
            .snapshot_views
            .iter()
            .map(|(directory, _)| directory.clone())
            .collect::<HashSet<_>>();
        cx.background_spawn(async move {
            prune_snapshot_directories(
                &snapshot_root(),
                &in_use,
                SNAPSHOT_MAX_AGE,
                SystemTime::now(),
            )
            .log_err();
        })
        .detach();
    }

    fn track_snapshot_view(&mut self, directory: PathBuf, view: AnyWeakEntity) {
        self.snapshot_views
            .retain(|(_, view)| view.upgrade().is_some());
        self.snapshot_views.push((directory, view));
    }

    /// Reports the working copy's conflicted files to the project, so the editor offers its
    /// inline conflict resolution for them as it does for Git's unmerged files.
    fn sync_external_conflicts(&mut self, cx: &mut Context<Self>) {
        let working_copy = self
            .graph
            .working_copy_index()
            .and_then(|index| self.graph.changes.get(index));
        let (Some(root), Some(working_copy)) = (self.root(), working_copy) else {
            self.set_external_conflicts(HashSet::default(), cx);
            return;
        };
        if !working_copy.has_conflict {
            self.conflict_sync_task = Task::ready(());
            self.set_external_conflicts(HashSet::default(), cx);
            return;
        }
        let commit_id = working_copy.commit_id.clone();
        self.conflict_sync_task = cx.spawn(async move |this, cx| {
            let paths = cx
                .background_spawn({
                    let root = root.clone();
                    async move { conflicted_paths(&root, &commit_id).await }
                })
                .await;
            let paths = match paths {
                Ok(paths) => paths
                    .iter()
                    .filter_map(|path| jj::safe_relative_path(path))
                    .map(|relative| root.join(relative))
                    .collect(),
                Err(error) => {
                    log::error!("failed to list conflicted files: {error:#}");
                    return;
                }
            };
            this.update(cx, |this, cx| this.set_external_conflicts(paths, cx))
                .ok();
        });
    }

    fn set_external_conflicts(&self, paths: HashSet<PathBuf>, cx: &mut Context<Self>) {
        let git_store = self.project.read(cx).git_store().clone();
        git_store.update(cx, |git_store, cx| {
            git_store.set_external_conflicts(paths, cx)
        });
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
            self.files_collapsed = false;
            self.load_details(cx);
        }
        cx.notify();
    }

    fn toggle_files(&mut self, commit_id: &str, cx: &mut Context<Self>) {
        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.commit_id == commit_id);
        if is_selected {
            self.files_collapsed = !self.files_collapsed;
            cx.notify();
        } else {
            self.select(commit_id, cx);
        }
    }

    fn edit_description(&mut self, commit_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(change) = self.change(commit_id) else {
            return;
        };
        if change.is_immutable {
            self.set_status("Immutable changes can't be described", true, cx);
            return;
        }
        let commit_id = commit_id.to_string();
        self.select(&commit_id, cx);
        self.editing_description = true;
        window.focus(&self.description_editor.focus_handle(cx), cx);
        cx.notify();
    }

    fn close_description_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_description = false;
        if let Some((_, description)) = self.loaded_description.clone()
            && let Some(buffer) = self
                .description_editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
        {
            buffer.update(cx, |buffer, cx| buffer.set_text(description, cx));
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn discard_file(
        &mut self,
        commit_id: String,
        path: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.confirm_operation(
            format!("Discard the changes to \"{path}\" in this change?"),
            Some(
                "The file is restored from the change's parent. Use Undo to bring the changes back."
                    .to_string(),
            ),
            "Discard",
            "Discard changes",
            vec![vec![
                "restore".to_string(),
                "--changes-in".to_string(),
                commit_id,
                "--".to_string(),
                jj::file_pattern(&path),
            ]],
            window,
            cx,
        )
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
        if let Some(details) = self.details_cache.get(&commit_id).cloned() {
            self.details_task = Task::ready(());
            self.show_description(&commit_id, &details.description, is_immutable, cx);
            self.details = Some(LoadedDetails { commit_id, details });
            cx.notify();
            return;
        }
        if self
            .details
            .as_ref()
            .is_none_or(|details| details.commit_id != commit_id)
        {
            self.description_editor
                .update(cx, |editor, _| editor.set_read_only(true));
        }
        self.details_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(fetch_details(root, commit_id.clone(), has_conflict))
                .await;
            this.update(cx, |this, cx| match result {
                Ok(mut details) => {
                    details.cap_files(MAX_CACHED_FILES);
                    this.show_description(&commit_id, &details.description, is_immutable, cx);
                    this.details_cache
                        .insert(commit_id.clone(), details.clone());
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

    /// Loads the file lists of the changes in the graph in the background, top rows first and in
    /// batches of one jj invocation each, so expanding a change or opening its diff rarely waits.
    fn prefetch_details(&mut self, cx: &mut Context<Self>) {
        let Some(root) = self.root() else {
            self.prefetch_task = Task::ready(());
            return;
        };
        let pending = self
            .graph
            .changes
            .iter()
            .filter(|change| !change.is_root && !self.details_cache.contains_key(&change.commit_id))
            .take(PREFETCH_LIMIT)
            .map(|change| (change.commit_id.clone(), change.has_conflict))
            .collect::<Vec<_>>();
        self.prefetch_task = cx.spawn(async move |this, cx| {
            for batch in pending.chunks(PREFETCH_BATCH_SIZE) {
                let batch = batch.to_vec();
                let result = cx
                    .background_spawn(fetch_batch_details(root.clone(), batch))
                    .await;
                match result {
                    Ok(fetched) => {
                        if this
                            .update(cx, |this, cx| this.insert_details(fetched, cx))
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        log::warn!("failed to prefetch jj change details: {error:#}");
                        return;
                    }
                }
            }
        });
    }

    fn insert_details(&mut self, fetched: Vec<(String, ChangeDetails)>, cx: &mut Context<Self>) {
        let selected_commit = self
            .selection
            .as_ref()
            .map(|selection| selection.commit_id.clone());
        let mut selected_fetched = false;
        for (commit_id, mut details) in fetched {
            if self.change(&commit_id).is_none() {
                continue;
            }
            details.cap_files(MAX_CACHED_FILES);
            selected_fetched |= selected_commit.as_ref() == Some(&commit_id);
            self.details_cache.insert(commit_id, details);
        }
        let selected_shown = self
            .details
            .as_ref()
            .is_some_and(|details| Some(&details.commit_id) == selected_commit.as_ref());
        if selected_fetched && !selected_shown {
            self.load_details(cx);
        }
        cx.notify();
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
        self.editing_description = false;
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
        match self.change(commit_id)?.parent_commit_ids.as_slice() {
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
        let directory = snapshot_directory(&commit_id);
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let (old_path, new_path) = cx
                    .background_spawn({
                        let directory = directory.clone();
                        async move {
                            touch_snapshot_directory(&directory)?;
                            let sides = fetch_diff_sides(
                                &root,
                                parent.as_deref(),
                                &commit_id,
                                std::slice::from_ref(&file),
                            )
                            .await
                            .remove(&jj::git_diff_header(&file));
                            materialize_diff(root, commit_id, parent, file, sides, is_working_copy)
                                .await
                        }
                    })
                    .await?;
                let view = cx
                    .update(|window, cx| {
                        FileDiffView::open(old_path, new_path, None, workspace, window, cx)
                    })?
                    .await?;
                this.update(cx, |this, _| {
                    this.track_snapshot_view(directory, view.downgrade().into())
                })?;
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

    /// Opens a tab for choosing the lines of a change that move into a new change before it.
    fn open_split(&mut self, commit_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(root), Some(change)) = (self.root(), self.change(commit_id)) else {
            return;
        };
        let unsupported = if change.parent_commit_ids.len() != 1 {
            Some("merge changes")
        } else if change.has_conflict {
            Some("conflicted changes")
        } else if change.is_empty {
            Some("empty changes")
        } else {
            None
        };
        if let Some(unsupported) = unsupported {
            self.set_status(
                format!("Splitting by lines isn't available for {unsupported}. Use Split in Terminal instead."),
                true,
                cx,
            );
            return;
        }
        let change = change.clone();
        let parent = change.parent_commit_ids.first().cloned();
        let cached = self
            .details_cache
            .get(commit_id)
            .filter(|details| details.omitted_files == 0)
            .cloned();
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_spawn({
                    let root = root.clone();
                    let commit_id = change.commit_id.clone();
                    let has_conflict = change.has_conflict;
                    async move {
                        let details = match cached {
                            Some(details) => details,
                            None => {
                                fetch_details(root.clone(), commit_id.clone(), has_conflict).await?
                            }
                        };
                        let mut sides =
                            fetch_diff_sides(&root, parent.as_deref(), &commit_id, &details.files)
                                .await;
                        let mut files = Vec::with_capacity(details.files.len());
                        for file in details.files {
                            let (old, new) = match sides.remove(&jj::git_diff_header(&file)) {
                                Some(sides) => (sides.old, sides.new),
                                None => {
                                    let old = match (&parent, file.status) {
                                        (Some(parent), status) if status != FileStatus::Added => {
                                            file_content(&root, parent, &file.source_path).await?
                                        }
                                        _ => Vec::new(),
                                    };
                                    let new = if file.status == FileStatus::Removed {
                                        Vec::new()
                                    } else {
                                        file_content(&root, &commit_id, &file.path).await?
                                    };
                                    (old, new)
                                }
                            };
                            files.push(split::SplitFile::new(file, old, new));
                        }
                        anyhow::Ok((details.description, files))
                    }
                })
                .await;
            let result = loaded.and_then(|(description, files)| {
                cx.update(|window, cx| {
                    split::open(
                        workspace,
                        |window, cx| {
                            split::SplitView::new(root, &change, &description, files, window, cx)
                        },
                        window,
                        cx,
                    )
                })?
            });
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    this.set_status(format!("Failed to open split: {error:#}"), true, cx)
                })
                .ok();
            }
        })
        .detach();
    }

    /// Opens every file changed by a change in one scrollable diff, reusing the tab when the same
    /// change is clicked again.
    fn open_change_diff(&mut self, commit_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(root), Some(change)) = (self.root(), self.change(commit_id)) else {
            return;
        };
        if change.is_empty {
            return;
        }
        if let Some((open_commit, view)) = &self.change_diff
            && open_commit == commit_id
            && let Some(view) = view.upgrade()
        {
            self.workspace
                .update(cx, |workspace, cx| {
                    workspace.activate_item(&view, true, true, window, cx);
                })
                .ok();
            return;
        }
        let commit_id = change.commit_id.clone();
        let label = diff_label(change);
        let parent = change.parent_commit_ids.first().cloned();
        let is_working_copy = change.is_working_copy;
        let has_conflict = change.has_conflict;
        let cached_files = self
            .details_cache
            .get(&commit_id)
            .filter(|details| details.omitted_files == 0)
            .map(|details| details.files.clone());
        let workspace = self.workspace.clone();
        let directory = snapshot_directory(&commit_id);
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let pairs = cx
                    .background_spawn({
                        let commit_id = commit_id.clone();
                        let directory = directory.clone();
                        async move {
                            let files = match cached_files {
                                Some(files) => files,
                                None => {
                                    fetch_details(root.clone(), commit_id.clone(), has_conflict)
                                        .await?
                                        .files
                                }
                            };
                            touch_snapshot_directory(&directory)?;
                            // Each file is written out as soon as jj prints it, so memory use is
                            // bounded by the largest file rather than by the whole change.
                            let indices = files
                                .iter()
                                .enumerate()
                                .map(|(index, file)| (jj::git_diff_header(file), index))
                                .collect::<HashMap<_, _>>();
                            let mut written = vec![None; files.len()];
                            let streamed = stream_diff_sides(
                                &root,
                                parent.as_deref(),
                                &commit_id,
                                &files,
                                |header, sides| {
                                    if let Some(&index) = indices.get(&header)
                                        && let Some(file) = files.get(index)
                                    {
                                        written[index] = Some(write_diff_sides(
                                            &root,
                                            &directory,
                                            file,
                                            sides,
                                            is_working_copy,
                                        )?);
                                    }
                                    Ok(())
                                },
                            )
                            .await;
                            if let Err(error) = streamed {
                                log::warn!("falling back to reading files one by one: {error:#}");
                            }
                            futures::stream::iter(files.into_iter().zip(written))
                                .map(|(file, written)| {
                                    let root = root.clone();
                                    let commit_id = commit_id.clone();
                                    let parent = parent.clone();
                                    async move {
                                        match written {
                                            Some(pair) => Ok(pair),
                                            None => {
                                                materialize_diff(
                                                    root,
                                                    commit_id,
                                                    parent,
                                                    file,
                                                    None,
                                                    is_working_copy,
                                                )
                                                .await
                                            }
                                        }
                                    }
                                })
                                .buffered(DIFF_LOAD_CONCURRENCY)
                                .try_collect::<Vec<_>>()
                                .await
                        }
                    })
                    .await?;
                if let [(old_path, new_path)] = pairs.as_slice() {
                    let (old_path, new_path) = (old_path.clone(), new_path.clone());
                    let view = cx
                        .update(|window, cx| {
                            FileDiffView::open(old_path, new_path, None, workspace, window, cx)
                        })?
                        .await?;
                    this.update(cx, |this, _| {
                        this.track_snapshot_view(directory, view.downgrade().into())
                    })?;
                    return anyhow::Ok(());
                }
                let pairs = pairs
                    .into_iter()
                    .map(|(old_path, new_path)| {
                        [
                            old_path.to_string_lossy().into_owned(),
                            new_path.to_string_lossy().into_owned(),
                        ]
                    })
                    .collect::<Vec<_>>();
                let (task, left_dock_was_open) =
                    workspace.update_in(cx, |workspace, window, cx| {
                        let left_dock_was_open = workspace.left_dock().read(cx).is_open();
                        let task = MultiDiffView::open(pairs, workspace, window, cx);
                        (task, left_dock_was_open)
                    })?;
                let view = task.await?;
                view.update(cx, |view, cx| view.set_label(label, cx));
                // MultiDiffView hides the left dock, which may be the dock holding this panel.
                workspace.update_in(cx, |workspace, window, cx| {
                    if left_dock_was_open {
                        workspace
                            .left_dock()
                            .update(cx, |dock, cx| dock.set_open(true, window, cx));
                    }
                })?;
                this.update(cx, |this, _| {
                    this.track_snapshot_view(directory, view.downgrade().into());
                    this.change_diff = Some((commit_id, view.downgrade()));
                })?;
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
            if let Some(row) = self.visible_rows().iter().position(|row| {
                matches!(row.kind, VisibleRowKind::Graph(index)
                    if self.graph.rows.get(index).map(|row| row.kind) == Some(GraphRowKind::Header(next)))
            }) {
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
                .item(action("Edit Description…", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| panel.edit_description(&id, window, cx))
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
                .item(action("Split by Lines…", mutable, {
                    let id = id.clone();
                    Box::new(move |panel, window, cx| panel.open_split(&id, window, cx))
                }))
                .item(action("Split in Terminal…", mutable, {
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

    /// Ships a change by moving the trunk bookmark to it and pushing after confirmation. A change
    /// that isn't on top of trunk is rebased onto it first, so the push is always a fast-forward
    /// of the remote bookmark and never discards remote history. Shipping stops before anything
    /// is pushed if the changes are conflicted.
    fn ship(
        &mut self,
        commit_id: &str,
        trunk: &Trunk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(root), Some(change)) = (self.root(), self.change(commit_id)) else {
            return;
        };
        if let Some(running) = &self.operation {
            self.set_status(format!("Wait for \"{running}\" to finish"), true, cx);
            return;
        }
        let title = change.title();
        let change_id = change.change_id.clone();
        let commit_id = commit_id.to_string();
        let trunk = trunk.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = async {
                let plan = cx
                    .background_spawn(ship_plan(root.clone(), commit_id.clone()))
                    .await?;
                if plan.change_count == 0 {
                    anyhow::bail!(
                        "{title} is already part of {}@{}",
                        trunk.bookmark,
                        trunk.remote
                    );
                }
                if plan.has_conflicts {
                    anyhow::bail!("resolve the conflicts in the changes being shipped first");
                }
                let changes = if plan.change_count == 1 {
                    "1 change".to_string()
                } else {
                    format!("{} changes", plan.change_count)
                };
                let (message, detail, confirm) = if plan.is_on_trunk {
                    (
                        format!(
                            "Ship {changes} by moving \"{}\" to {title}?",
                            trunk.bookmark
                        ),
                        format!(
                            "The push to {} is shown for confirmation before anything is sent.",
                            trunk.remote
                        ),
                        "Move Bookmark",
                    )
                } else {
                    (
                        format!(
                            "{title} isn't on top of {}@{}. Rebase {changes} onto it and ship?",
                            trunk.bookmark, trunk.remote
                        ),
                        "Shipping stops before pushing if the rebase causes conflicts, and Undo \
                         restores the original changes. The push is shown for confirmation \
                         before anything is sent."
                            .to_string(),
                        "Rebase and Ship",
                    )
                };
                let answer = this.update_in(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        &message,
                        Some(&detail),
                        &[confirm, "Cancel"],
                        cx,
                    )
                })?;
                if answer.await != Ok(0) {
                    return anyhow::Ok(());
                }
                let ship_commit = if plan.is_on_trunk {
                    commit_id
                } else {
                    let rebased = cx
                        .background_spawn(rebase_onto_trunk(root.clone(), commit_id, change_id))
                        .await;
                    this.update(cx, |this, cx| this.refresh(cx))?;
                    rebased?
                };
                cx.background_spawn(run_jj(
                    root,
                    vec![
                        "bookmark".to_string(),
                        "set".to_string(),
                        "-r".to_string(),
                        ship_commit,
                        "--".to_string(),
                        trunk.bookmark.clone(),
                    ],
                ))
                .await?;
                this.update_in(cx, |this, window, cx| {
                    this.push(
                        vec![
                            "--bookmark".to_string(),
                            jj::exact_pattern(&trunk.bookmark),
                            format!("--remote={}", trunk.remote),
                        ],
                        format!("\"{}\" to {}", trunk.bookmark, trunk.remote),
                        window,
                        cx,
                    )
                })?;
                anyhow::Ok(())
            }
            .await;
            if let Err(error) = result {
                this.update(cx, |this, cx| {
                    this.set_status(format!("Ship failed: {error:#}"), true, cx);
                    this.refresh(cx);
                })
                .ok();
            }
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
                    mutable
                        && working_copy
                            .as_ref()
                            .is_some_and(|working_copy| working_copy != &id),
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
                    let path = file.path.clone();
                    Box::new(move |panel, window, cx| {
                        panel.discard_file(id.clone(), path.clone(), window, cx)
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
        let row_count = self.visible_rows().len();
        uniform_list(
            "jj-graph",
            row_count,
            cx.processor(|this, range: Range<usize>, _window, cx| {
                let rows = this.visible_rows();
                let style = GraphStyle::new(cx);
                range
                    .filter_map(|index| this.render_visible_row(&rows, index, &style, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll_handle)
    }

    /// The graph rows, with the selected change's conflicts and files listed under it.
    fn visible_rows(&self) -> Vec<VisibleRow> {
        let expanded_commit = (!self.files_collapsed)
            .then(|| self.selected_change())
            .flatten()
            .map(|change| change.commit_id.as_str());
        let mut rows = Vec::with_capacity(self.graph.rows.len());
        for (index, row) in self.graph.rows.iter().enumerate() {
            let (gutter, text) = split_gutter(&row.gutter);
            let expanded = row
                .kind
                .change_index()
                .and_then(|change_index| self.graph.changes.get(change_index))
                .filter(|change| Some(change.commit_id.as_str()) == expanded_commit);
            let continuation = expanded
                .map(|change| continuation_gutter(&gutter, !change.parent_commit_ids.is_empty()));
            rows.push(VisibleRow {
                kind: VisibleRowKind::Graph(index),
                gutter,
                text,
            });
            let (Some(change), Some(continuation)) = (expanded, continuation) else {
                continue;
            };
            let child = |kind: VisibleRowKind| VisibleRow {
                kind,
                gutter: continuation.clone(),
                text: String::new(),
            };
            match self
                .details
                .as_ref()
                .filter(|details| details.commit_id == change.commit_id)
            {
                Some(details) => {
                    let details = &details.details;
                    rows.extend(
                        (0..details.conflicted_paths.len())
                            .map(|index| child(VisibleRowKind::Conflict(index))),
                    );
                    rows.extend(
                        (0..details.files.len()).map(|index| child(VisibleRowKind::File(index))),
                    );
                    if details.omitted_files > 0 {
                        rows.push(child(VisibleRowKind::OmittedFiles(details.omitted_files)));
                    }
                    if details.conflicted_paths.is_empty() && details.files.is_empty() {
                        rows.push(child(VisibleRowKind::Placeholder("No changes")));
                    }
                }
                None => rows.push(child(VisibleRowKind::Placeholder("Loading…"))),
            }
        }
        rows
    }

    fn render_visible_row(
        &self,
        rows: &[VisibleRow],
        index: usize,
        style: &GraphStyle,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let row = rows.get(index)?;
        let context = RowContext {
            index,
            gutter: &row.gutter,
            previous: index
                .checked_sub(1)
                .and_then(|previous| rows.get(previous))
                .map(|row| row.gutter.as_slice()),
            next: rows.get(index + 1).map(|row| row.gutter.as_slice()),
            style,
        };
        let plain_row = |label: Option<Label>| {
            h_flex()
                .id(("jj-row", index))
                .w_full()
                .h(px(ROW_HEIGHT))
                .pl_1()
                .gap_1()
                .overflow_hidden()
                .child(render_gutter(&context, None))
                .children(label)
                .into_any_element()
        };
        match row.kind {
            VisibleRowKind::Graph(graph_index) => {
                let change = self
                    .graph
                    .rows
                    .get(graph_index)?
                    .kind
                    .change_index()
                    .and_then(|change_index| self.graph.changes.get(change_index));
                Some(match change {
                    Some(change) => self.render_change_row(&context, change, cx),
                    None => plain_row((!row.text.is_empty()).then(|| {
                        Label::new(row.text.clone())
                            .size(LabelSize::XSmall)
                            .color(Color::Muted)
                            .italic()
                    })),
                })
            }
            VisibleRowKind::File(file_index) => {
                let change = self.selected_change()?;
                let file = self.details.as_ref()?.details.files.get(file_index)?;
                Some(self.render_file_row(&context, change, file, cx))
            }
            VisibleRowKind::Conflict(conflict_index) => {
                let change = self.selected_change()?;
                let path = self
                    .details
                    .as_ref()?
                    .details
                    .conflicted_paths
                    .get(conflict_index)?;
                Some(self.render_conflict_row(&context, change, path, cx))
            }
            VisibleRowKind::Placeholder(text) => Some(plain_row(Some(
                Label::new(text).size(LabelSize::XSmall).color(Color::Muted),
            ))),
            VisibleRowKind::OmittedFiles(count) => Some(plain_row(Some(
                Label::new(format!(
                    "…and {count} more files (click the change to see every diff)"
                ))
                .size(LabelSize::XSmall)
                .color(Color::Muted),
            ))),
        }
    }

    fn render_change_row(
        &self,
        context: &RowContext,
        change: &jj::Change,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = context.index;
        let style = context.style;
        let commit_id = change.commit_id.clone();
        let is_selected = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.commit_id == commit_id);
        let is_expanded = is_selected && !self.files_collapsed;
        let mutable = !change.is_immutable;
        let group: SharedString = format!("jj-change-{index}").into();
        let row_background = if is_selected {
            style.panel.blend(style.selected)
        } else {
            style.panel
        };

        let title = h_flex().flex_1().min_w_0().overflow_hidden();
        let title = if change.is_root {
            title.child(
                Label::new("root()")
                    .size(LabelSize::Small)
                    .color(Color::Muted),
            )
        } else if change.description_first_line.is_empty() {
            if mutable {
                title.child(
                    h_flex()
                        .id(("jj-describe", index))
                        .flex_none()
                        .gap_1()
                        .px_1p5()
                        .rounded_sm()
                        .bg(style.chip)
                        .hover(|this| this.bg(style.hover))
                        .child(
                            Icon::new(IconName::Pencil)
                                .size(IconSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(
                            Label::new("Describe")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .on_click(cx.listener({
                            let commit_id = commit_id.clone();
                            move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.edit_description(&commit_id, window, cx);
                            }
                        })),
                )
            } else {
                title.child(
                    Label::new("(no description)")
                        .size(LabelSize::Small)
                        .color(Color::Muted)
                        .italic(),
                )
            }
        } else {
            title.child(
                Label::new(change.description_first_line.clone())
                    .size(LabelSize::Small)
                    .truncate()
                    .when(change.is_immutable, |label| label.color(Color::Muted)),
            )
        };

        let mut actions = Vec::new();
        if mutable
            && let Some(parent) = self.single_parent(&commit_id)
            && self
                .change(&parent)
                .is_none_or(|parent| !parent.is_immutable)
        {
            let commit_id = commit_id.clone();
            actions.push(hover_button(
                ("jj-squash", index),
                IconName::ArrowDown,
                "Squash into Parent",
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.squash(commit_id.clone(), parent.clone(), cx);
                }),
            ));
        }
        actions.push(hover_button(
            ("jj-new-on", index),
            IconName::Plus,
            "New Change on Top",
            cx.listener({
                let commit_id = commit_id.clone();
                move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.new_change(&commit_id, None, cx);
                }
            }),
        ));
        if mutable && !change.is_working_copy {
            actions.push(hover_button(
                ("jj-edit", index),
                IconName::LocationEdit,
                "Edit Change (Move Working Copy Here)",
                cx.listener({
                    let commit_id = commit_id.clone();
                    move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.edit_change(&commit_id, cx);
                    }
                }),
            ));
        }
        if mutable {
            actions.push(hover_button(
                ("jj-edit-description", index),
                IconName::Pencil,
                "Edit Description",
                cx.listener({
                    let commit_id = commit_id.clone();
                    move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.edit_description(&commit_id, window, cx);
                    }
                }),
            ));
        }

        let mut element = h_flex()
            .id(("jj-row", index))
            .group(group.clone())
            .relative()
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl_1()
            .pr_1()
            .gap_1()
            .overflow_hidden()
            .cursor_pointer()
            .when(is_selected, |this| this.bg(style.selected))
            .hover(|this| this.bg(style.hover))
            .child(render_gutter(context, Some(node_style(change, style))))
            .child(
                div()
                    .id(("jj-disclosure", index))
                    .flex_none()
                    .child(
                        Icon::new(if is_expanded {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .size(IconSize::XSmall)
                        .color(Color::Muted),
                    )
                    .on_click(cx.listener({
                        let commit_id = commit_id.clone();
                        move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.toggle_files(&commit_id, cx);
                        }
                    })),
            )
            .when(change.is_working_copy, |this| {
                this.child(pill(None, "You are here".into(), style.accent))
            })
            .when(change.has_conflict, |this| {
                this.child(
                    Icon::new(IconName::Warning)
                        .size(IconSize::XSmall)
                        .color(Color::Error),
                )
            })
            .children(change.local_bookmarks.iter().map(|bookmark| {
                let suffix = if bookmark.conflicted {
                    "??"
                } else if bookmark.unsynced {
                    "*"
                } else {
                    ""
                };
                pill(
                    Some(IconName::Bookmark),
                    format!("{}{suffix}", bookmark.name).into(),
                    if bookmark.conflicted {
                        style.error
                    } else {
                        style.change_id
                    },
                )
            }))
            .children(
                change
                    .remote_bookmarks
                    .iter()
                    .filter(|remote| {
                        !change
                            .local_bookmarks
                            .iter()
                            .any(|local| local.name == remote.name)
                    })
                    .map(|bookmark| {
                        pill(
                            Some(IconName::Bookmark),
                            format!("{}@{}", bookmark.name, bookmark.remote).into(),
                            style.muted,
                        )
                    }),
            )
            .children(
                change
                    .tags
                    .iter()
                    .map(|tag| pill(None, tag.clone().into(), style.change_id)),
            )
            .children({
                let workspaces: Vec<&str> = change.working_copies.split_whitespace().collect();
                // The current workspace is already marked "You are here".
                let show = !change.is_working_copy || workspaces.len() > 1;
                let players = cx.theme().players();
                let mut all_workspaces: Vec<&str> = self
                    .graph
                    .changes
                    .iter()
                    .flat_map(|change| change.working_copies.split_whitespace())
                    .map(|workspace| workspace.trim_end_matches('@'))
                    .collect();
                all_workspaces.sort_unstable();
                all_workspaces.dedup();
                workspaces
                    .into_iter()
                    .filter(|_| show)
                    .map(|workspace| {
                        let name = workspace.trim_end_matches('@');
                        pill(
                            Some(IconName::GitWorktree),
                            format!("workspace: {name}").into(),
                            players
                                .color_for_participant(workspace_color_index(&all_workspaces, name))
                                .cursor,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .child(title)
            .when(change.is_divergent, |this| {
                this.child(
                    Label::new("divergent")
                        .size(LabelSize::XSmall)
                        .color(Color::Error),
                )
            })
            .when(!change.is_root, |this| {
                this.child(
                    Label::new(jj::compact_age(&change.timestamp))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .child(change_id_chip(change, style, cx))
            .child(
                h_flex()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_full()
                    .pl_2()
                    .pr_1()
                    .gap_0p5()
                    .bg(row_background.blend(style.hover))
                    .visible_on_hover(group)
                    .children(actions),
            )
            .on_click(cx.listener({
                let commit_id = commit_id.clone();
                move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() >= 2 {
                        this.edit_change(&commit_id, cx);
                    } else {
                        this.select(&commit_id, cx);
                        this.open_change_diff(&commit_id, window, cx);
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
            .drag_over::<DraggedChange>({
                let drop = style.drop;
                move |this, _, _, _| this.bg(drop)
            })
            .drag_over::<DraggedFile>({
                let drop = style.drop;
                move |this, _, _, _| this.bg(drop)
            })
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
        if mutable {
            let dragged = DraggedChange {
                commit_id,
                label: change.title().into(),
            };
            element = element.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()));
        }
        element.into_any_element()
    }

    fn render_file_row(
        &self,
        context: &RowContext,
        change: &jj::Change,
        file: &FileChange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = context.index;
        let style = context.style;
        let group: SharedString = format!("jj-file-{index}").into();
        let mutable = !change.is_immutable;
        let commit_id = change.commit_id.clone();
        let (icon, color) = match file.status {
            FileStatus::Added => (IconName::SquarePlus, Color::Created),
            FileStatus::Removed => (IconName::SquareMinus, Color::Deleted),
            FileStatus::Renamed | FileStatus::Copied => (IconName::SquareR, Color::Modified),
            FileStatus::Modified => (IconName::SquareDot, Color::Modified),
        };
        let (directory, name) = match file.path.rsplit_once('/') {
            Some((directory, name)) => (Some(directory.to_string()), name.to_string()),
            None => (None, file.path.clone()),
        };
        let detail = if file.source_path != file.path {
            Some(format!("from {}", file.source_path))
        } else {
            directory
        };

        let mut actions = Vec::new();
        if mutable
            && let Some(parent) = self.single_parent(&commit_id)
            && self
                .change(&parent)
                .is_none_or(|parent| !parent.is_immutable)
        {
            let dragged = DraggedFile {
                commit_id: commit_id.clone(),
                path: file.path.clone(),
            };
            actions.push(hover_button(
                ("jj-file-to-parent", index),
                IconName::ArrowUp,
                "Move to Parent",
                cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.move_file(&dragged, &parent, cx);
                }),
            ));
        }
        if mutable {
            let commit_id = commit_id.clone();
            let path = file.path.clone();
            actions.push(hover_button(
                ("jj-file-discard", index),
                IconName::Close,
                "Discard Changes…",
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.discard_file(commit_id.clone(), path.clone(), window, cx);
                }),
            ));
        }
        if change.is_working_copy && file.status != FileStatus::Removed {
            let path = file.path.clone();
            actions.push(hover_button(
                ("jj-file-open", index),
                IconName::FileTextOutlined,
                "Open File",
                cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_file(&path, window, cx);
                }),
            ));
        }

        let mut element = h_flex()
            .id(("jj-row", index))
            .group(group.clone())
            .relative()
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl_1()
            .pr_1()
            .gap_1()
            .overflow_hidden()
            .cursor_pointer()
            .hover(|this| this.bg(style.hover))
            .child(render_gutter(context, None))
            .child(div().flex_none().w(px(DISCLOSURE_WIDTH)))
            .child(Icon::new(icon).size(IconSize::Small).color(color))
            .child(
                Label::new(name)
                    .size(LabelSize::Small)
                    .color(color)
                    .single_line(),
            )
            .children(detail.map(|detail| {
                div().min_w_0().overflow_hidden().child(
                    Label::new(detail)
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .truncate(),
                )
            }))
            .child(div().flex_1())
            .when(!actions.is_empty(), |this| {
                this.child(
                    h_flex()
                        .absolute()
                        .top_0()
                        .right_0()
                        .h_full()
                        .pl_2()
                        .pr_1()
                        .gap_0p5()
                        .bg(style.panel.blend(style.hover))
                        .visible_on_hover(group)
                        .children(actions),
                )
            })
            .on_click(cx.listener({
                let file = file.clone();
                move |this, _: &ClickEvent, window, cx| this.open_diff(file.clone(), window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener({
                    let file = file.clone();
                    move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.deploy_file_menu(file.clone(), false, event.position, window, cx)
                    }
                }),
            );
        if mutable {
            let dragged = DraggedFile {
                commit_id,
                path: file.path.clone(),
            };
            element = element.on_drag(dragged, |dragged, _, _, cx| cx.new(|_| dragged.clone()));
        }
        element.into_any_element()
    }

    fn render_conflict_row(
        &self,
        context: &RowContext,
        change: &jj::Change,
        path: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = context.index;
        let can_open = change.is_working_copy;
        let file = FileChange {
            status: FileStatus::Modified,
            source_path: path.to_string(),
            path: path.to_string(),
        };
        h_flex()
            .id(("jj-row", index))
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl_1()
            .pr_1()
            .gap_1()
            .overflow_hidden()
            .cursor_pointer()
            .hover(|this| this.bg(context.style.hover))
            .child(render_gutter(context, None))
            .child(div().flex_none().w(px(DISCLOSURE_WIDTH)))
            .child(
                Icon::new(IconName::Warning)
                    .size(IconSize::Small)
                    .color(Color::Error),
            )
            .child(
                Label::new(path.to_string())
                    .size(LabelSize::Small)
                    .color(Color::Error)
                    .truncate(),
            )
            .on_click(cx.listener({
                let path = path.to_string();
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
            .into_any_element()
    }

    fn render_description_pane(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.editing_description {
            return None;
        }
        let change = self.selected_change()?;
        let can_save = self.description_is_dirty(cx) && self.operation.is_none();
        Some(
            v_flex()
                .flex_none()
                .p_2()
                .gap_1()
                .border_t_1()
                .border_color(cx.theme().colors().border)
                .child(
                    h_flex()
                        .gap_1()
                        .child(Label::new("Description").size(LabelSize::Small))
                        .child(
                            Label::new(change.short_change_id())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("jj-description-cancel", "Cancel")
                                .label_size(LabelSize::Small)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.close_description_editor(window, cx)
                                })),
                        )
                        .child(
                            Button::new("jj-description-save", "Save")
                                .label_size(LabelSize::Small)
                                .style(ButtonStyle::Filled)
                                .disabled(!can_save)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.describe_selected(cx);
                                    window.focus(&this.focus_handle, cx);
                                })),
                        ),
                )
                .child(
                    div()
                        .p_1()
                        .rounded_sm()
                        .border_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(self.description_editor.clone()),
                ),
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

const ROW_HEIGHT: f32 = 26.;
const LANE_CELL_WIDTH: f32 = 7.;
const GRAPH_LINE_WIDTH: f32 = 3.;
const NODE_SIZE: f32 = 14.;
const DISCLOSURE_WIDTH: f32 = 12.;

#[derive(Clone, Copy)]
enum VisibleRowKind {
    Graph(usize),
    Conflict(usize),
    File(usize),
    Placeholder(&'static str),
    OmittedFiles(usize),
}

struct VisibleRow {
    kind: VisibleRowKind,
    gutter: Vec<char>,
    /// Text jj prints after the graph on edge rows, such as "(elided revisions)".
    text: String,
}

struct RowContext<'a> {
    index: usize,
    gutter: &'a [char],
    previous: Option<&'a [char]>,
    next: Option<&'a [char]>,
    style: &'a GraphStyle,
}

struct GraphStyle {
    line: Hsla,
    accent: Hsla,
    error: Hsla,
    muted: Hsla,
    change_id: Hsla,
    panel: Hsla,
    hover: Hsla,
    selected: Hsla,
    drop: Hsla,
    chip: Hsla,
}

impl GraphStyle {
    fn new(cx: &App) -> Self {
        let colors = cx.theme().colors();
        Self {
            line: colors.text_muted,
            accent: colors.text_accent,
            error: cx.theme().status().error,
            muted: colors.text_muted,
            change_id: colors.terminal_ansi_magenta,
            panel: colors.panel_background,
            hover: colors.ghost_element_hover,
            selected: colors.ghost_element_selected,
            drop: colors.drop_target_background,
            chip: colors.element_background,
        }
    }
}

struct NodeStyle {
    fill: Hsla,
    border: Hsla,
}

/// The border shows the change's state and the fill shows whether it has any file changes:
/// empty changes are hollow.
fn node_style(change: &jj::Change, style: &GraphStyle) -> NodeStyle {
    let border = if change.has_conflict {
        style.error
    } else if change.is_working_copy {
        style.accent
    } else if change.is_immutable {
        style.muted.opacity(0.6)
    } else {
        style.line
    };
    NodeStyle {
        fill: if change.is_empty { style.panel } else { border },
        border,
    }
}

fn is_graph_node(character: char) -> bool {
    matches!(character, '@' | '○' | '◆' | '×' | '◉' | '●' | '◌' | '◇')
}

/// Which sides of a cell a jj graph character connects to: up, down, left and right.
fn segments(character: char) -> [bool; 4] {
    match character {
        '│' => [true, true, false, false],
        '─' => [false, false, true, true],
        '╮' | '┐' => [false, true, true, false],
        '╭' | '┌' => [false, true, false, true],
        '╯' | '┘' => [true, false, true, false],
        '╰' | '└' => [true, false, false, true],
        '├' => [true, true, false, true],
        '┤' => [true, true, true, false],
        '┬' => [false, true, true, true],
        '┴' => [true, false, true, true],
        '┼' => [true, true, true, true],
        '~' => [true, false, false, false],
        _ => [false; 4],
    }
}

fn is_graph_character(character: char) -> bool {
    is_graph_node(character) || segments(character).contains(&true)
}

/// Splits a jj graph line into its gutter cells and any text jj printed after the graph.
fn split_gutter(line: &str) -> (Vec<char>, String) {
    let mut gutter = Vec::new();
    let mut text_start = line.len();
    for (offset, character) in line.char_indices() {
        if character == ' ' || is_graph_character(character) {
            gutter.push(character);
        } else {
            text_start = offset;
            break;
        }
    }
    while gutter.last() == Some(&' ') {
        gutter.pop();
    }
    (gutter, line[text_start..].trim().to_string())
}

/// The gutter for rows listed beneath a change: every edge that continues downward from the
/// change's row, including the change's own edge to its parents.
fn continuation_gutter(gutter: &[char], has_parents: bool) -> Vec<char> {
    gutter
        .iter()
        .map(|&character| {
            let continues = if is_graph_node(character) {
                has_parents
            } else {
                segments(character)[1]
            };
            if continues { '│' } else { ' ' }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinePosition {
    Top,
    Middle,
    Bottom,
}

/// One edge within a graph row, between a lane at the row's top, middle (a node) or bottom.
/// Edges that change lanes are drawn as S-curves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraphSegment {
    from: (usize, LinePosition),
    to: (usize, LinePosition),
}

/// Converts one row of jj's box-drawing graph into lane-to-lane edges. Characters joined by
/// horizontal strokes (for example `├─╮` or `╭─┤`) form one junction: every lane entering it
/// from above connects to every lane leaving it below, so jj's square corners become curves.
fn gutter_segments(
    cells: &[char],
    previous: Option<&[char]>,
    next: Option<&[char]>,
) -> Vec<GraphSegment> {
    use LinePosition::{Bottom, Middle, Top};
    let neighbor_connects = |neighbor: Option<&[char]>, column: usize, side: usize| {
        neighbor
            .and_then(|cells| cells.get(column))
            .is_some_and(|&character| is_graph_node(character) || segments(character)[side])
    };
    let joined = |left: char, right: char| {
        (segments(left)[3] && (segments(right)[2] || is_graph_node(right)))
            || (is_graph_node(left) && segments(right)[2])
    };
    let segment = |from, to| GraphSegment { from, to };

    let mut result = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        let mut end = start + 1;
        while end < cells.len() && joined(cells[end - 1], cells[end]) {
            end += 1;
        }
        let group = start..end;
        start = end;

        // Lanes entering from above only, leaving below only, or passing through the junction.
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        let mut through = Vec::new();
        let mut nodes = Vec::new();
        for column in group.clone() {
            let character = cells[column];
            let from_above = neighbor_connects(previous, column, 1);
            let to_below = neighbor_connects(next, column, 0);
            if is_graph_node(character) {
                nodes.push(column);
                if from_above {
                    result.push(segment((column, Top), (column, Middle)));
                }
                if to_below {
                    result.push(segment((column, Middle), (column, Bottom)));
                }
                continue;
            }
            let [up, down, _, _] = segments(character);
            // jj draws a lane crossing a junction as `─` or `┼`; it continues straight and takes
            // no part in the junction.
            if character == '┼' || (character == '─' && from_above && to_below) {
                result.push(segment((column, Top), (column, Bottom)));
                continue;
            }
            // `┬` and `╭` also hide a lane that continues from above, as `┴` and `╰` do below.
            match (
                up || (from_above && character != '─'),
                down || (to_below && character != '─'),
            ) {
                (true, true) => {
                    through.push(column);
                    result.push(segment((column, Top), (column, Bottom)));
                }
                (true, false) => incoming.push(column),
                (false, true) => outgoing.push(column),
                (false, false) => {}
            }
        }

        if !nodes.is_empty() {
            for &node in &nodes {
                result.extend(
                    incoming
                        .iter()
                        .chain(&through)
                        .filter(|&&top| top != node)
                        .map(|&top| segment((top, Top), (node, Middle))),
                );
                result.extend(
                    outgoing
                        .iter()
                        .chain(&through)
                        .filter(|&&bottom| bottom != node)
                        .map(|&bottom| segment((node, Middle), (bottom, Bottom))),
                );
            }
            continue;
        }
        let has_bottoms = !outgoing.is_empty() || !through.is_empty();
        let has_tops = !incoming.is_empty() || !through.is_empty();
        if has_tops && has_bottoms {
            // Merges: lanes ending here curve into every lane that continues below.
            for &top in &incoming {
                for &bottom in outgoing.iter().chain(&through) {
                    result.push(segment((top, Top), (bottom, Bottom)));
                }
            }
            // Forks: lanes starting here branch off the lanes that pass through.
            for &bottom in &outgoing {
                for &top in &through {
                    result.push(segment((top, Top), (bottom, Bottom)));
                }
            }
        } else {
            // Lanes that only end (or only start) here, such as `~` or a lone `╰─╯`.
            for &top in &incoming {
                result.push(segment((top, Top), (top, Middle)));
            }
            for &bottom in &outgoing {
                result.push(segment((bottom, Middle), (bottom, Bottom)));
            }
            if group.len() > 1 {
                result.push(segment((group.start, Middle), (group.end - 1, Middle)));
            }
        }
    }
    result
}

fn paint_segments(
    bounds: Bounds<Pixels>,
    graph_segments: &[GraphSegment],
    color: Hsla,
    window: &mut Window,
) {
    if graph_segments.is_empty() {
        return;
    }
    let position = |(column, line_position): (usize, LinePosition)| {
        point(
            bounds.origin.x + px((column as f32 + 0.5) * LANE_CELL_WIDTH),
            bounds.origin.y
                + match line_position {
                    LinePosition::Top => px(0.),
                    LinePosition::Middle => bounds.size.height / 2.,
                    LinePosition::Bottom => bounds.size.height,
                },
        )
    };
    let mut builder = PathBuilder::stroke(px(GRAPH_LINE_WIDTH));
    for graph_segment in graph_segments {
        let from = position(graph_segment.from);
        let to = position(graph_segment.to);
        builder.move_to(from);
        if from.x == to.x || from.y == to.y {
            builder.line_to(to);
        } else {
            let middle = (from.y + to.y) / 2.;
            builder.cubic_bezier_to(to, point(from.x, middle), point(to.x, middle));
        }
    }
    match builder.build() {
        Ok(path) => window.paint_path(path, color),
        Err(error) => log::error!("failed to build jj graph path: {error:?}"),
    }
}

/// Draws a row of jj's graph as smooth lines, with circles for change nodes.
fn render_gutter(context: &RowContext, node: Option<NodeStyle>) -> Div {
    let graph_segments = gutter_segments(context.gutter, context.previous, context.next);
    let color = context.style.line;
    let mut gutter = div()
        .relative()
        .flex_none()
        .w(px(context.gutter.len() as f32 * LANE_CELL_WIDTH))
        .h_full()
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| paint_segments(bounds, &graph_segments, color, window),
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        );
    if let Some(node) = node {
        for (column, _) in context
            .gutter
            .iter()
            .enumerate()
            .filter(|(_, character)| is_graph_node(**character))
        {
            gutter = gutter.child(
                div()
                    .absolute()
                    .left(px((column as f32 + 0.5) * LANE_CELL_WIDTH - NODE_SIZE / 2.))
                    .top(px((ROW_HEIGHT - NODE_SIZE) / 2.))
                    .size(px(NODE_SIZE))
                    .rounded_full()
                    .border_2()
                    .border_color(node.border)
                    .bg(node.fill),
            );
        }
    }
    gutter
}

/// Colors workspaces by their position among all workspace names in the graph, so up to the
/// theme's number of player colors every workspace gets a distinct color.
fn workspace_color_index(all_workspaces: &[&str], name: &str) -> u32 {
    all_workspaces
        .binary_search(&name)
        .unwrap_or_else(|index| index) as u32
}

fn pill(icon: Option<IconName>, label: SharedString, color: Hsla) -> impl IntoElement {
    h_flex()
        .flex_none()
        .gap_0p5()
        .px_1p5()
        .rounded_full()
        .bg(color.opacity(0.2))
        .children(icon.map(|icon| {
            Icon::new(icon)
                .size(IconSize::XSmall)
                .color(Color::Custom(color))
        }))
        .child(
            Label::new(label)
                .size(LabelSize::XSmall)
                .color(Color::Custom(color)),
        )
}

/// The change id shortened like jj's own short ids, with the unique prefix highlighted.
fn change_id_chip(change: &jj::Change, style: &GraphStyle, cx: &App) -> impl IntoElement {
    let prefix = &change.change_id_prefix;
    let rest_length = 3usize
        .saturating_sub(prefix.len())
        .min(change.change_id_rest.len());
    let rest = change.change_id_rest.get(..rest_length).unwrap_or_default();
    div()
        .flex_none()
        .px_1()
        .rounded_sm()
        .bg(style.chip)
        .font_buffer(cx)
        .text_ui_xs(cx)
        .child(StyledText::new(format!("{prefix}{rest}")).with_highlights([
            (0..prefix.len(), highlight(style.change_id, true)),
            (
                prefix.len()..prefix.len() + rest.len(),
                highlight(style.muted, false),
            ),
        ]))
}

fn hover_button(
    id: impl Into<ElementId>,
    icon: IconName,
    tooltip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> IconButton {
    IconButton::new(id, icon)
        .icon_size(IconSize::Small)
        .style(ButtonStyle::Filled)
        .tooltip(Tooltip::text(tooltip))
        .on_click(on_click)
}

fn highlight(color: Hsla, bold: bool) -> HighlightStyle {
    HighlightStyle {
        color: Some(color),
        font_weight: bold.then_some(FontWeight::BOLD),
        ..HighlightStyle::default()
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
    sides: Option<jj::FileSides>,
    is_working_copy: bool,
) -> Result<(PathBuf, PathBuf)> {
    let sides = match sides {
        Some(sides) => sides,
        None => {
            let old = match (&parent, file.status) {
                (Some(parent), status) if status != FileStatus::Added => {
                    file_content(&root, parent, &file.source_path).await?
                }
                _ => Vec::new(),
            };
            let new = if file.status == FileStatus::Removed || is_working_copy {
                Vec::new()
            } else {
                file_content(&root, &commit_id, &file.path).await?
            };
            jj::FileSides { old, new }
        }
    };
    write_diff_sides(
        &root,
        &snapshot_directory(&commit_id),
        &file,
        sides,
        is_working_copy,
    )
}

fn write_diff_sides(
    root: &Path,
    directory: &Path,
    file: &FileChange,
    sides: jj::FileSides,
    is_working_copy: bool,
) -> Result<(PathBuf, PathBuf)> {
    let relative = jj::safe_relative_path(&file.path).context("unsupported file path")?;
    let source_relative =
        jj::safe_relative_path(&file.source_path).context("unsupported file path")?;
    let old_path = directory.join("before").join(source_relative);
    write_snapshot(&old_path, &sides.old)?;
    let new_path = if is_working_copy && file.status != FileStatus::Removed {
        root.join(relative)
    } else {
        let new_path = directory.join("after").join(relative);
        write_snapshot(&new_path, &sides.new)?;
        new_path
    };
    Ok((old_path, new_path))
}

fn snapshot_root() -> PathBuf {
    std::env::temp_dir().join("zed-jj-panel")
}

fn snapshot_directory(commit_id: &str) -> PathBuf {
    snapshot_root().join(commit_id.get(..12).unwrap_or(commit_id))
}

fn touch_snapshot_directory(directory: &Path) -> Result<()> {
    std::fs::create_dir_all(directory)
        .with_context(|| format!("failed to create {}", directory.display()))?;
    let marker = directory.join(SNAPSHOT_MARKER);
    std::fs::write(&marker, []).with_context(|| format!("failed to write {}", marker.display()))
}

/// Deletes snapshot directories under `root` that aren't `in_use` and haven't been opened within
/// `max_age`. Every rewrite of a change gets a new commit id and so a new directory, so without
/// this the snapshots would accumulate forever.
fn prune_snapshot_directories(
    root: &Path,
    in_use: &HashSet<PathBuf>,
    max_age: Duration,
    now: SystemTime,
) -> Result<usize> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", root.display()));
        }
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if in_use.contains(&path) || !entry.file_type()?.is_dir() {
            continue;
        }
        let last_used = std::fs::metadata(path.join(SNAPSHOT_MARKER))
            .or_else(|_| entry.metadata())
            .and_then(|metadata| metadata.modified());
        let is_stale = match last_used {
            Ok(last_used) => now.duration_since(last_used).is_ok_and(|age| age > max_age),
            Err(error) => {
                log::warn!("failed to read age of {}: {error}", path.display());
                false
            }
        };
        if is_stale {
            match std::fs::remove_dir_all(&path) {
                Ok(()) => removed += 1,
                Err(error) => log::warn!("failed to remove {}: {error}", path.display()),
            }
        }
    }
    Ok(removed)
}

/// Snapshots are always refreshed from jj because a diff view lets the user edit and save them,
/// but an unchanged file is left alone so open buffers don't reload needlessly.
fn write_snapshot(path: &Path, content: &[u8]) -> Result<()> {
    if std::fs::read(path).is_ok_and(|existing| existing == content) {
        return Ok(());
    }
    write_file(path, content)
}

/// jj only snapshots files that aren't ignored, so changes confined to ignored paths (such as build
/// output) or to jj's and Git's own storage can't change the graph. jj operations are picked up
/// separately by [`JjPanel::watch_operations`].
fn changes_affect_working_copy<'a>(
    worktree: &Worktree,
    mut paths: impl Iterator<Item = &'a RelPath>,
) -> bool {
    paths.any(|path| {
        let in_vcs_storage = path
            .components()
            .next()
            .is_some_and(|component| component == ".jj" || component == ".git");
        !in_vcs_storage && !worktree.is_path_ignored(path)
    })
}

struct ShipPlan {
    /// Changes that become part of trunk: the change and its ancestors that aren't in trunk yet.
    change_count: usize,
    has_conflicts: bool,
    is_on_trunk: bool,
}

async fn ship_plan(root: PathBuf, commit_id: String) -> Result<ShipPlan> {
    let to_ship = format!("trunk()..{commit_id}");
    let off_trunk = format!("{commit_id} ~ trunk()::");
    let (to_ship, off_trunk) = futures::join!(
        run_jj(
            root.clone(),
            strings(&[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                &to_ship,
                "-T",
                r#"if(conflict, "c", "n") ++ "\n""#,
            ]),
        ),
        run_jj(
            root,
            strings(&[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                &off_trunk,
                "-T",
                r#""x""#,
            ]),
        )
    );
    let to_ship = to_ship?.stdout_text();
    Ok(ShipPlan {
        change_count: to_ship.lines().count(),
        has_conflicts: to_ship.lines().any(|line| line == "c"),
        is_on_trunk: off_trunk?.stdout_text().is_empty(),
    })
}

/// Rebases a change's branch onto trunk and returns the change's new commit, failing if the
/// rebase left any of the changes to ship conflicted.
async fn rebase_onto_trunk(root: PathBuf, commit_id: String, change_id: String) -> Result<String> {
    anyhow::ensure!(
        !change_id.is_empty() && change_id.bytes().all(|byte| byte.is_ascii_lowercase()),
        "unexpected change id {change_id:?}"
    );
    run_jj(
        root.clone(),
        strings(&["rebase", "-b", &commit_id, "--onto", "trunk()"]),
    )
    .await?;
    let output = run_jj(
        root.clone(),
        strings(&[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            &format!("change_id({change_id})"),
            "-T",
            r#"commit_id ++ "\n""#,
        ]),
    )
    .await?;
    let commits = output.stdout_text();
    let [new_commit] = commits.lines().collect::<Vec<_>>()[..] else {
        anyhow::bail!("the rebased change is divergent; ship one of its commits explicitly");
    };
    let plan = ship_plan(root, new_commit.to_string()).await?;
    if plan.has_conflicts || !plan.is_on_trunk {
        anyhow::bail!(
            "the rebase caused conflicts, so nothing was pushed; resolve them and ship again"
        );
    }
    Ok(new_commit.to_string())
}

/// Tab label for a change's diff: the start of its description followed by its change id.
fn diff_label(change: &jj::Change) -> String {
    const MAX_DESCRIPTION_CHARS: usize = 30;
    let description = change.description_first_line.trim();
    let description = if description.is_empty() {
        "(no description set)".to_string()
    } else if description.chars().count() > MAX_DESCRIPTION_CHARS {
        let truncated: String = description.chars().take(MAX_DESCRIPTION_CHARS).collect();
        format!("{}…", truncated.trim_end())
    } else {
        description.to_string()
    };
    format!("{description} ({})", change.short_change_id())
}

/// Reads both sides of several files with a single jj process instead of one `jj file show` per
/// side, since process startup dominates. Diffing against the first parent (rather than jj's
/// merged parents) matches how a change's files are shown. Files that can't be rebuilt from the
/// diff are left out, and an error yields an empty map, so callers fall back to [`file_content`].
async fn fetch_diff_sides(
    root: &Path,
    parent: Option<&str>,
    commit_id: &str,
    files: &[FileChange],
) -> HashMap<String, jj::FileSides> {
    let mut sides = HashMap::default();
    let result = stream_diff_sides(root, parent, commit_id, files, |header, file_sides| {
        sides.insert(header, file_sides);
        Ok(())
    })
    .await;
    if let Err(error) = result {
        log::warn!("falling back to reading files one by one: {error:#}");
        sides.clear();
    }
    sides
}

/// Like [`fetch_diff_sides`], but hands each file's sides (keyed by [`jj::git_diff_header`]) to
/// `on_file` as soon as jj has printed it, so only one file is held in memory at a time.
async fn stream_diff_sides(
    root: &Path,
    parent: Option<&str>,
    commit_id: &str,
    files: &[FileChange],
    mut on_file: impl FnMut(String, jj::FileSides) -> Result<()>,
) -> Result<()> {
    let mut args = strings(&[
        "--ignore-working-copy",
        "diff",
        "--git",
        "--context",
        jj::FULL_CONTEXT_LINES,
        "--from",
        parent.unwrap_or("root()"),
        "--to",
        commit_id,
    ]);
    // Limiting the diff to the listed files keeps merges from diffing everything they brought in
    // from other parents, but very long lists would exceed the command-line length limit.
    const MAX_FILESET_ARGUMENT_BYTES: usize = 16 * 1024;
    let mut patterns = Vec::new();
    for file in files {
        patterns.push(jj::file_pattern(&file.path));
        if file.source_path != file.path {
            patterns.push(jj::file_pattern(&file.source_path));
        }
    }
    if patterns
        .iter()
        .map(|pattern| pattern.len() + 1)
        .sum::<usize>()
        <= MAX_FILESET_ARGUMENT_BYTES
    {
        args.push("--".to_string());
        args.extend(patterns);
    }
    let mut parser = jj::FullGitDiffParser::default();
    jj::run_streaming(Path::new(JJ_BINARY), root, &args, |line| {
        match parser.push_line(line) {
            Some((header, sides)) => on_file(header, sides),
            None => Ok(()),
        }
    })
    .await?;
    match parser.finish() {
        Some((header, sides)) => on_file(header, sides),
        None => Ok(()),
    }
}
async fn file_content(root: &Path, commit_id: &str, path: &str) -> Result<Vec<u8>> {
    let output = run_jj(
        root.to_path_buf(),
        vec![
            // The commit is already fixed, and skipping the snapshot lets parallel reads avoid
            // contending for the working-copy lock.
            "--ignore-working-copy".to_string(),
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
    let mut partial = path.as_os_str().to_owned();
    static NEXT_PARTIAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let unique = NEXT_PARTIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    partial.push(format!(".{}-{unique}.partial", std::process::id()));
    let partial = PathBuf::from(partial);
    std::fs::write(&partial, content)
        .with_context(|| format!("failed to write {}", partial.display()))?;
    std::fs::rename(&partial, path).with_context(|| format!("failed to write {}", path.display()))
}

async fn fetch_details(
    root: PathBuf,
    commit_id: String,
    has_conflict: bool,
) -> Result<ChangeDetails> {
    let output = run_jj(
        root.clone(),
        strings(&[
            "--ignore-working-copy",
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
        details.conflicted_paths = conflicted_paths(&root, &commit_id).await?;
    }
    Ok(details)
}

/// Fetches the details of `(commit id, has conflict)` changes with one `jj log` for the batch,
/// plus one `jj file list` per conflicted change.
async fn fetch_batch_details(
    root: PathBuf,
    batch: Vec<(String, bool)>,
) -> Result<Vec<(String, ChangeDetails)>> {
    let revset = batch
        .iter()
        .map(|(commit_id, _)| commit_id.as_str())
        .collect::<Vec<_>>()
        .join("|");
    let output = run_jj(
        root.clone(),
        strings(&[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            &revset,
            "-T",
            jj::BATCH_DETAILS_TEMPLATE,
        ]),
    )
    .await?;
    let mut fetched = jj::parse_batch_details(&output.stdout_text())?;
    for (commit_id, details) in &mut fetched {
        let has_conflict = batch
            .iter()
            .any(|(batch_commit, has_conflict)| batch_commit == commit_id && *has_conflict);
        if has_conflict {
            details.conflicted_paths = conflicted_paths(&root, commit_id).await?;
        }
    }
    Ok(fetched)
}

async fn conflicted_paths(root: &Path, commit_id: &str) -> Result<Vec<String>> {
    let output = run_jj(
        root.to_path_buf(),
        strings(&[
            "--ignore-working-copy",
            "file",
            "list",
            "-r",
            commit_id,
            "-T",
            jj::CONFLICTED_FILES_TEMPLATE,
        ]),
    )
    .await?;
    Ok(jj::parse_path_list(&output.stdout_text()))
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
                .children(self.render_description_pane(cx))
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
        // Docks move a panel when the settings store changes and the panel reports a new
        // position. This panel keeps its position in its own serialized state rather than in
        // settings, so it signals the store directly.
        cx.update_global::<SettingsStore, _>(|_, _| {});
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

    fn row_segments(row: &str, previous: &str, next: &str) -> Vec<GraphSegment> {
        let chars = |text: &str| text.chars().collect::<Vec<_>>();
        let (previous, next) = (chars(previous), chars(next));
        gutter_segments(&chars(row), Some(&previous), Some(&next))
    }

    #[gpui::test]
    async fn ignored_and_vcs_paths_do_not_affect_the_working_copy(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/repo"),
            serde_json::json!({
                ".git": {},
                ".gitignore": "target/\n",
                "src": { "main.rs": "" },
                "target": { "debug": { "app.exe": "" } },
            }),
        )
        .await;
        let project = Project::test(fs, [util::path!("/repo").as_ref()], cx).await;
        cx.run_until_parked();
        let worktree = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().expect("worktree")
        });
        let affects = |paths: &[&str]| {
            worktree.read_with(cx, |worktree, _| {
                let paths = paths
                    .iter()
                    .map(|path| RelPath::from_unix_str(path).expect("relative path"))
                    .collect::<Vec<_>>();
                changes_affect_working_copy(worktree, paths.into_iter())
            })
        };
        assert!(affects(&["src/main.rs"]));
        assert!(affects(&["target/debug/app.exe", "src/new.rs"]));
        assert!(!affects(&[
            "target/debug/app.exe",
            "target/debug/deps/x.rlib"
        ]));
        assert!(!affects(&[".jj/working_copy/checkout", ".git/index"]));
    }

    /// Exercises the shipping checks against the installed `jj`. Skipped when `jj` is not
    /// installed.
    #[test]
    fn shipping_rebases_onto_trunk_and_stops_on_conflicts() {
        futures::executor::block_on(async {
            if run_jj(std::env::temp_dir(), strings(&["--version"]))
                .await
                .is_err()
            {
                eprintln!("jj is not installed; skipping");
                return;
            }
            let directory = std::env::temp_dir().join(format!(
                "zed-jj-ship-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&directory).unwrap();
            let jj = async |args: &[&str]| {
                run_jj(directory.clone(), strings(args))
                    .await
                    .unwrap_or_else(|error| panic!("jj {args:?} failed: {error:#}"))
                    .stdout_text()
            };
            let commit_of = async |revision: &str| {
                jj(&["log", "--no-graph", "-r", revision, "-T", "commit_id"]).await
            };
            jj(&["git", "init"]).await;
            for config in [
                "user.name=Test User",
                "user.email=test@example.com",
                r#"revset-aliases."trunk()"=main"#,
            ] {
                let (key, value) = config.split_once('=').unwrap();
                jj(&["config", "set", "--repo", key, value.trim_matches('"')]).await;
            }
            std::fs::write(directory.join("a.txt"), "base\n").unwrap();
            jj(&["commit", "--message=base"]).await;
            let base = commit_of("@-").await;
            jj(&["new", &base, "--message=on trunk"]).await;
            std::fs::write(directory.join("a.txt"), "trunk\n").unwrap();
            jj(&["bookmark", "create", "main", "-r", "@"]).await;

            jj(&["new", &base, "--message=feature"]).await;
            std::fs::write(directory.join("b.txt"), "feature\n").unwrap();
            let feature = commit_of("@").await;
            let plan = ship_plan(directory.clone(), feature.clone()).await.unwrap();
            assert_eq!(
                (plan.change_count, plan.has_conflicts, plan.is_on_trunk),
                (1, false, false)
            );
            let feature_change = jj(&["log", "--no-graph", "-r", "@", "-T", "change_id"]).await;
            let rebased = rebase_onto_trunk(directory.clone(), feature, feature_change)
                .await
                .unwrap();
            let plan = ship_plan(directory.clone(), rebased).await.unwrap();
            assert_eq!(
                (plan.change_count, plan.has_conflicts, plan.is_on_trunk),
                (1, false, true)
            );

            jj(&["new", &base, "--message=conflicting"]).await;
            std::fs::write(directory.join("a.txt"), "conflicting\n").unwrap();
            let conflicting = commit_of("@").await;
            let conflicting_change = jj(&["log", "--no-graph", "-r", "@", "-T", "change_id"]).await;
            let error = rebase_onto_trunk(directory.clone(), conflicting, conflicting_change)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("conflicts"), "{error:#}");

            std::fs::remove_dir_all(&directory).ok();
        });
    }

    #[gpui::test]
    async fn moving_the_panel_changes_its_dock(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(util::path!("/repo"), serde_json::json!({ "a.txt": "" }))
            .await;
        let project = Project::test(fs, [util::path!("/repo").as_ref()], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        let panel = workspace.update_in(cx, |workspace, window, cx| {
            let panel = JjPanel::new(workspace, None, window, cx);
            workspace.add_panel(panel.clone(), window, cx);
            panel
        });
        let dock_of_panel = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                [
                    workspace.left_dock(),
                    workspace.bottom_dock(),
                    workspace.right_dock(),
                ]
                .into_iter()
                .find(|dock| dock.read(cx).panel_index_for_type::<JjPanel>().is_some())
                .map(|dock| dock.read(cx).position())
            })
        };
        let initial = dock_of_panel(cx);
        assert!(initial.is_some());

        for position in [
            DockPosition::Right,
            DockPosition::Bottom,
            DockPosition::Left,
        ] {
            panel.update_in(cx, |panel, window, cx| {
                panel.set_position(position, window, cx)
            });
            cx.run_until_parked();
            assert_eq!(dock_of_panel(cx), Some(position));
        }
    }

    #[test]
    fn prunes_only_stale_unused_snapshot_directories() {
        let root = std::env::temp_dir().join(format!(
            "zed-jj-prune-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        let now = SystemTime::now();
        let day = Duration::from_secs(24 * 60 * 60);
        let snapshot = |name: &str, last_used: SystemTime| {
            let directory = root.join(name);
            std::fs::create_dir_all(directory.join("before")).unwrap();
            std::fs::write(directory.join("before/file.txt"), "old").unwrap();
            touch_snapshot_directory(&directory).unwrap();
            std::fs::File::options()
                .write(true)
                .open(directory.join(SNAPSHOT_MARKER))
                .unwrap()
                .set_modified(last_used)
                .unwrap();
            directory
        };
        let stale = snapshot("stale", now - 2 * day);
        let recent = snapshot("recent", now - Duration::from_secs(60));
        let open_in_tab = snapshot("open", now - 2 * day);
        std::fs::write(root.join("stray-file"), "").unwrap();

        let in_use = HashSet::from_iter([open_in_tab.clone()]);
        let removed = prune_snapshot_directories(&root, &in_use, day, now).unwrap();

        assert_eq!(removed, 1);
        assert!(!stale.exists());
        assert!(recent.exists());
        assert!(open_in_tab.exists());
        assert!(root.join("stray-file").exists());
        assert_eq!(
            prune_snapshot_directories(&root.join("missing"), &in_use, day, now).unwrap(),
            0
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn diff_label_truncates_description_and_appends_change_id() {
        let change = |description: &str| jj::Change {
            change_id_prefix: "ww".into(),
            change_id_rest: "rpoxpp".into(),
            description_first_line: description.into(),
            ..Default::default()
        };
        assert_eq!(diff_label(&change("Fix typo")), "Fix typo (wwrpoxpp)");
        assert_eq!(
            diff_label(&change("M12: share original hospital journal entries")),
            "M12: share original hospital j… (wwrpoxpp)"
        );
        assert_eq!(diff_label(&change("  ")), "(no description set) (wwrpoxpp)");
    }

    #[test]
    fn turns_jj_junctions_into_lane_to_lane_curves() {
        use LinePosition::{Bottom, Middle, Top};
        let segment = |from, to| GraphSegment { from, to };

        // A branch: lane 0 continues and also forks into lane 2 below.
        assert_eq!(
            row_segments("├─╮", "○", "│ │"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((0, Top), (2, Bottom)),
            ]
        );
        // A merge: lane 2 curves back into lane 0.
        assert_eq!(
            row_segments("├─╯", "│ ○", "○"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((2, Top), (0, Bottom)),
            ]
        );
        // A node only connects to the lanes above and below that actually reach it.
        assert_eq!(
            row_segments("│ ○", "│ │", "├─╯"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((2, Top), (2, Middle)),
                segment((2, Middle), (2, Bottom)),
            ]
        );
        assert_eq!(row_segments("○", "", ""), Vec::<GraphSegment>::new());
        assert_eq!(
            row_segments("~", "│", ""),
            vec![segment((0, Top), (0, Middle))]
        );
        // Lanes crossing a wide fork pass straight through instead of joining it.
        assert_eq!(
            row_segments("├─────╮", "○ │ │", "│ │ │ │"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((2, Top), (2, Bottom)),
                segment((4, Top), (4, Bottom)),
                segment((0, Top), (6, Bottom)),
            ]
        );
        assert_eq!(
            row_segments("├─┼─╯", "○ │ │", "│ │"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((2, Top), (2, Bottom)),
                segment((4, Top), (0, Bottom)),
            ]
        );
        // From a real jj 0.40 log: a merge whose parents are lanes 2 and 6, crossing lane 4.
        // Lanes 2 and 6 continue from above even though jj draws `╭` and `┬` there.
        assert_eq!(
            row_segments("│ ╭───┬─╯", "│ │ │ │ ○", "│ │ │ ○"),
            vec![
                segment((0, Top), (0, Bottom)),
                segment((2, Top), (2, Bottom)),
                segment((4, Top), (4, Bottom)),
                segment((6, Top), (6, Bottom)),
                segment((8, Top), (2, Bottom)),
                segment((8, Top), (6, Bottom)),
            ]
        );
    }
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
