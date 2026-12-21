---
title: Jujutsu Panel - Zed
description: Work with Jujutsu (jj) repositories in Zed. Browse the change graph, edit history, resolve conflicts, and manage bookmarks and remotes.
---

# Jujutsu Panel

The Jujutsu panel shows the change graph of a [Jujutsu](https://jj-vcs.github.io/jj/) (`jj`) repository and lets you edit history without leaving Zed.
Open it with {#action jj_panel::ToggleFocus} from the command palette, from {#action jj_panel::Toggle}, or from the View menu.

The panel runs the `jj` program on your `PATH` in the first folder of your project.
Because it uses your own `jj`, the panel follows your jj configuration, revset aliases, and immutable-commit rules, and it never changes Zed's Git integration.

> **Note:** The panel requires `jj` to be installed. It has been tested with jj 0.40.

## The Change Graph {#change-graph}

The graph shows the same changes and edges as `jj log`, one row per change.
The working-copy change has an accent-colored node and a **You are here** label, immutable changes such as trunk have dimmed nodes, and changes with unresolved conflicts have red nodes and a warning icon.
Nodes of changes that modify files are filled; empty changes have hollow nodes.

Each row shows the change's bookmarks and tags, the first line of its description, how long ago it was authored, and its short change ID (with the unique prefix highlighted).
Divergent changes are labeled in red.

To show a different set of changes, click the revset button in the toolbar and enter a [revset](https://jj-vcs.github.io/jj/latest/revsets/).
Leave the revset empty to return to jj's default log.

The graph refreshes when files in your project change and whenever any `jj` command records an operation, including commands you run in a terminal.
Changes to ignored files, such as build output, don't trigger a refresh, because jj doesn't track them.
After each refresh, the panel loads the file lists of the changes in the graph in the background, starting with the top rows, so selecting a change usually shows its files immediately.

## Working with Changes {#working-with-changes}

Click a change to select it, list the files it modifies beneath it, and open the diffs of all of those files in one scrollable tab. Click the chevron to collapse or expand the file list.
Click a file to open just its diff.
In the working-copy change, the right side of the diff is the file itself, so you can edit it there.

Hover over a change to show buttons for **Squash into Parent**, **New Change on Top**, **Edit Change**, and **Edit Description**.
Hover over a file to show buttons for **Move to Parent**, **Discard Changes…**, and, in the working-copy change, **Open File**.

- **Edit a change:** Double-click it, or press `Enter`, to make it the working-copy change (`jj edit`).
- **New change:** Use the `+` toolbar button or **New Change on Top** to start a new change on the selected one. The context menu can also insert a new change before or after it.
- **Describe:** Right-click a change and choose **Edit Description…**, or click **Describe** on a change without a description. Edit the description below the graph and click **Save**.
- **Rebase:** Drag a change onto another change to rebase it together with its descendants onto that change. Hold `Alt` while dropping to move only that change and insert it after the target.
- **Rebase onto trunk:** Right-click a change and choose **Rebase onto Trunk**.
- **Squash:** Right-click a change and choose **Squash into Parent**, or choose **Squash Working Copy into This** to fold the working-copy change into it. Both descriptions are kept.
- **Split:** Right-click a file and choose **Split into New Change** to move that file into its own change. To split by lines, right-click a change and choose **Split by Lines…**. Check the lines, hunks, or files to move into a new change before the selected one, enter its description, and click **Split**. Binary files, renames, and copies move as a whole. The split is a single jj operation, so **Undo** reverts it. Merge and conflicted changes can be split with **Split in Terminal…**, which opens jj's interactive split editor.
- **Move files between changes:** Drag a file from the file list onto another change, or right-click it and choose **Move to Parent** or **Move to Working Copy**.
- **Discard a file's changes:** Right-click a file and choose **Discard Changes…**.
- **Abandon, revert, and duplicate:** Use the context menu. Abandoning asks for confirmation. **Revert** inserts a change that undoes the selected one before the working copy.
- **Undo and redo:** Use the toolbar buttons, or {#action jj_panel::Undo} and {#action jj_panel::Redo}. Every panel action is one jj operation, so it can be undone. **Show Operation Log** opens `jj op log` in a terminal.

The panel never rewrites immutable changes.
jj rejects those operations, and the panel shows jj's message below the graph.

## Conflicts {#conflicts}

Conflicted changes are marked with `×` and a red `conflict` label, and the panel lists their conflicted files.
Conflicts are written to files with Git-style markers (`<<<<<<<`, `=======`, `>>>>>>>`).

- In the working-copy change, click a conflicted file to open it. Each conflict gets **Use …** buttons for either side and **Use Both**, as Git merge conflicts do, or you can edit the markers yourself. jj records the resolution the next time it takes a snapshot.
  The buttons need Git-style markers. The panel's own commands write them, so for conflicts created by `jj` commands run elsewhere, set `ui.conflict-marker-style = "git"` in your jj configuration.
- To resolve a conflict in an earlier change, choose **Resolve in New Change on Top**, resolve the files there, then squash the result into the conflicted change.
- Right-click a conflicted file and choose **Keep Our Side…** or **Keep Their Side…** to resolve it with one side, after confirmation.
- Choose **Resolve in Merge Tool…** on a conflicted change to run `jj resolve` in a terminal with your configured merge tool.

## Bookmarks and Remotes {#bookmarks-and-remotes}

Right-click a change to create a bookmark on it, move an existing bookmark to it, or delete, track, and untrack bookmarks.
Use the fetch toolbar button, or {#action jj_panel::Fetch}, to fetch from the default remote.

The panel only pushes when you ask it to:

- **Push "bookmark"…** pushes one bookmark.
- **Push as New Bookmark…** pushes a change under a bookmark that jj generates.
- **Ship to "main@origin"…** (named after the remote bookmark that `trunk()` resolves to) moves that bookmark forward to the selected change and pushes it, along with any of its ancestors that aren't in trunk yet. If the change isn't on top of trunk, the panel offers to rebase it onto trunk first, so shipping never discards commits from the remote. Shipping stops before pushing if any of the changes are conflicted, including conflicts caused by that rebase.

Before every push, the panel shows the output of `jj git push --dry-run` and waits for you to confirm.

## Repository Setup and Trust {#setup-and-trust}

If the project folder is not a jj repository, the panel offers to run `jj git init --colocate`, after confirmation.
An existing Git repository in that folder is kept, and jj uses it.

jj can run programs named in a repository's configuration, such as signing, diff, and merge tools.
In [Restricted Mode](./worktree-trust.md), the panel does not run `jj` until you trust the project.

## Limitations {#limitations}

- Only local projects are supported. The panel is not available in remote development or collaboration projects.
- The panel shows the first folder of a multi-folder project.
- Diffs of merge changes compare against the first parent.
- For a change touching more than 5,000 files, the file list shows the first 5,000. Click the change to open the diff of every file.
- Merge tools, and splitting merge or conflicted changes, run in a terminal rather than in the editor.
- The panel does not integrate with GitHub pull requests.

## Temporary Files {#temporary-files}

To show diffs of past changes, the panel writes the two versions of each file to `zed-jj-panel` in your system's temporary folder.
Folders that aren't open in a diff tab are deleted after 24 hours.
