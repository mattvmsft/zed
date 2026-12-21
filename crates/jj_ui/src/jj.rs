//! Invocation of the `jj` CLI and parsing of its structured template output.
//!
//! Every query uses a custom template whose fields are delimited by ASCII control characters, so
//! descriptions, author names and paths never need to be re-parsed from human-oriented output.

use anyhow::{Context as _, Result, bail};
use std::path::Path;
use util::command::Stdio;

const FIELD_SEPARATOR: char = '\u{1f}';
const LIST_SEPARATOR: char = '\u{1c}';
const FLAG_SEPARATOR: char = '\u{1a}';
const HEADER_MARKER: char = '\u{1e}';
const ENTRY_SEPARATOR: char = '\u{1e}';
const SECTION_SEPARATOR: char = '\u{1d}';

/// An editor command that cannot exist, so a command that unexpectedly wants to open an editor
/// fails immediately instead of blocking forever on a hidden process.
const NO_EDITOR: &str = "ui.editor=zed-jj-panel-no-editor";

pub const LOG_TEMPLATE: &str = concat!(
    r#""\x1e" ++ change_id"#,
    r#" ++ "\x1f" ++ change_id.shortest(8).prefix()"#,
    r#" ++ "\x1f" ++ change_id.shortest(8).rest()"#,
    r#" ++ "\x1f" ++ commit_id"#,
    r#" ++ "\x1f" ++ commit_id.shortest(8).prefix()"#,
    r#" ++ "\x1f" ++ commit_id.shortest(8).rest()"#,
    r#" ++ "\x1f" ++ if(current_working_copy, "1", "0") ++ if(immutable, "1", "0")"#,
    r#" ++ if(conflict, "1", "0") ++ if(empty, "1", "0") ++ if(divergent, "1", "0")"#,
    r#" ++ if(root, "1", "0")"#,
    r#" ++ "\x1f" ++ author.name()"#,
    r#" ++ "\x1f" ++ author.email()"#,
    r#" ++ "\x1f" ++ author.timestamp().ago()"#,
    r#" ++ "\x1f" ++ local_bookmarks.map(|b| if(b.conflict(), "c") ++ if(!b.synced(), "u")"#,
    r#" ++ "\x1a" ++ b.name()).join("\x1c")"#,
    r#" ++ "\x1f" ++ remote_bookmarks.filter(|b| b.remote() != "git")"#,
    r#".map(|b| if(b.tracked(), "t") ++ "\x1a" ++ b.name() ++ "\x1a" ++ b.remote()).join("\x1c")"#,
    r#" ++ "\x1f" ++ tags.map(|t| t.name()).join("\x1c")"#,
    r#" ++ "\x1f" ++ working_copies"#,
    r#" ++ "\x1f" ++ parents.map(|p| p.commit_id()).join(",")"#,
    r#" ++ "\x1f" ++ description.first_line() ++ "\n""#,
);

macro_rules! details_template {
    () => {
        concat!(
            r#"description ++ "\x1d" ++ parents.map(|p| p.commit_id()).join(",") ++ "\x1d""#,
            r#" ++ self.diff().files().map(|e| e.status() ++ "\x1f" ++ e.source().path()"#,
            r#" ++ "\x1f" ++ e.path()).join("\x1e")"#,
        )
    };
}

pub const DETAILS_TEMPLATE: &str = details_template!();

/// Details for many changes from one `jj log --no-graph` invocation; each record starts with
/// [`RECORD_START`] and the commit id, so it can be parsed with [`parse_batch_details`].
pub const BATCH_DETAILS_TEMPLATE: &str =
    concat!(r#""\x02" ++ commit_id ++ "\x1d" ++ "#, details_template!());

const RECORD_START: char = '\u{2}';

pub const CONFLICTED_FILES_TEMPLATE: &str = r#"if(conflict, path ++ "\x1e")"#;

pub const TRUNK_TEMPLATE: &str = concat!(
    r#"commit_id ++ "\x1f" ++ remote_bookmarks.filter(|b| b.remote() != "git")"#,
    r#".map(|b| b.name() ++ "\x1a" ++ b.remote()).join("\x1c")"#,
);

/// The remote bookmark that `trunk()` resolves to, which "ship" moves forward and pushes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trunk {
    pub commit_id: String,
    pub bookmark: String,
    pub remote: String,
}

pub fn parse_trunk(output: &str) -> Option<Trunk> {
    let (commit_id, bookmarks) = output.trim_end().split_once(FIELD_SEPARATOR)?;
    if !is_commit_id(commit_id) {
        return None;
    }
    let (bookmark, remote) = split_list(bookmarks)
        .filter_map(|entry| entry.split_once(FLAG_SEPARATOR))
        .next()?;
    Some(Trunk {
        commit_id: commit_id.to_string(),
        bookmark: bookmark.to_string(),
        remote: remote.to_string(),
    })
}

/// Converts a `/`-separated repository path into a relative path that cannot escape the
/// directory it is joined onto.
pub fn safe_relative_path(repo_path: &str) -> Option<std::path::PathBuf> {
    let mut relative = std::path::PathBuf::new();
    for component in repo_path.split('/') {
        match component {
            "" | "." => {}
            ".." => return None,
            component if component.contains(['\\', ':']) => return None,
            component => relative.push(component),
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalBookmark {
    pub name: String,
    pub conflicted: bool,
    pub unsynced: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteBookmark {
    pub name: String,
    pub remote: String,
    pub tracked: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Change {
    pub change_id: String,
    pub change_id_prefix: String,
    pub change_id_rest: String,
    pub commit_id: String,
    pub commit_id_prefix: String,
    pub commit_id_rest: String,
    pub is_working_copy: bool,
    pub is_immutable: bool,
    pub has_conflict: bool,
    pub is_empty: bool,
    pub is_divergent: bool,
    pub is_root: bool,
    pub author_name: String,
    pub author_email: String,
    pub timestamp: String,
    pub local_bookmarks: Vec<LocalBookmark>,
    pub remote_bookmarks: Vec<RemoteBookmark>,
    pub tags: Vec<String>,
    pub working_copies: String,
    pub parent_commit_ids: Vec<String>,
    pub description_first_line: String,
}

impl Change {
    pub fn short_change_id(&self) -> String {
        format!("{}{}", self.change_id_prefix, self.change_id_rest)
    }

    pub fn title(&self) -> String {
        if self.description_first_line.is_empty() {
            format!("{} (no description set)", self.short_change_id())
        } else {
            format!("{} {}", self.short_change_id(), self.description_first_line)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphRowKind {
    Header(usize),
    Edge,
}

impl GraphRowKind {
    pub fn change_index(self) -> Option<usize> {
        match self {
            GraphRowKind::Header(index) => Some(index),
            GraphRowKind::Edge => None,
        }
    }
}

/// One rendered line of `jj log`, keeping jj's own graph gutter so that node glyphs and edges
/// are drawn exactly as jj draws them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRow {
    pub gutter: String,
    pub kind: GraphRowKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LogGraph {
    pub changes: Vec<Change>,
    pub rows: Vec<GraphRow>,
}

impl LogGraph {
    pub fn index_of_change(&self, change_id: &str) -> Option<usize> {
        self.changes
            .iter()
            .position(|change| change.change_id == change_id)
    }

    pub fn index_of_commit(&self, commit_id: &str) -> Option<usize> {
        self.changes
            .iter()
            .position(|change| change.commit_id == commit_id)
    }

    pub fn working_copy_index(&self) -> Option<usize> {
        self.changes
            .iter()
            .position(|change| change.is_working_copy)
    }
}

pub fn parse_log(output: &str) -> Result<LogGraph> {
    let mut graph = LogGraph::default();
    for line in output.lines() {
        if let Some(position) = line.find(HEADER_MARKER) {
            let change = parse_change_header(&line[position + HEADER_MARKER.len_utf8()..])
                .with_context(|| format!("unexpected jj log line: {line:?}"))?;
            graph.rows.push(GraphRow {
                gutter: line[..position].to_string(),
                kind: GraphRowKind::Header(graph.changes.len()),
            });
            graph.changes.push(change);
        } else {
            graph.rows.push(GraphRow {
                gutter: line.trim_end().to_string(),
                kind: GraphRowKind::Edge,
            });
        }
    }
    Ok(graph)
}

fn parse_change_header(fields: &str) -> Result<Change> {
    // The description comes last so that any separator characters in it stay part of it.
    let fields: Vec<&str> = fields.splitn(16, FIELD_SEPARATOR).collect();
    let [
        change_id,
        change_id_prefix,
        change_id_rest,
        commit_id,
        commit_id_prefix,
        commit_id_rest,
        flags,
        author_name,
        author_email,
        timestamp,
        local_bookmarks,
        remote_bookmarks,
        tags,
        working_copies,
        parents,
        description,
    ] = fields.as_slice()
    else {
        bail!("expected 16 fields, found {}", fields.len());
    };
    if !is_commit_id(commit_id) {
        bail!("invalid commit id {commit_id:?}");
    }
    let flags: Vec<bool> = flags.chars().map(|flag| flag == '1').collect();
    let [
        is_working_copy,
        is_immutable,
        has_conflict,
        is_empty,
        is_divergent,
        is_root,
    ] = flags.as_slice()
    else {
        bail!("expected 6 flags, found {}", flags.len());
    };
    Ok(Change {
        change_id: change_id.to_string(),
        change_id_prefix: change_id_prefix.to_string(),
        change_id_rest: change_id_rest.to_string(),
        commit_id: commit_id.to_string(),
        commit_id_prefix: commit_id_prefix.to_string(),
        commit_id_rest: commit_id_rest.to_string(),
        is_working_copy: *is_working_copy,
        is_immutable: *is_immutable,
        has_conflict: *has_conflict,
        is_empty: *is_empty,
        is_divergent: *is_divergent,
        is_root: *is_root,
        author_name: author_name.to_string(),
        author_email: author_email.to_string(),
        timestamp: timestamp.to_string(),
        local_bookmarks: split_list(local_bookmarks)
            .map(|entry| {
                let (flags, name) = entry.split_once(FLAG_SEPARATOR).unwrap_or(("", entry));
                LocalBookmark {
                    name: name.to_string(),
                    conflicted: flags.contains('c'),
                    unsynced: flags.contains('u'),
                }
            })
            .collect(),
        remote_bookmarks: split_list(remote_bookmarks)
            .filter_map(|entry| {
                let mut parts = entry.split(FLAG_SEPARATOR);
                let flags = parts.next()?;
                let name = parts.next()?;
                let remote = parts.next()?;
                Some(RemoteBookmark {
                    name: name.to_string(),
                    remote: remote.to_string(),
                    tracked: flags.contains('t'),
                })
            })
            .collect(),
        tags: split_list(tags).map(str::to_string).collect(),
        working_copies: working_copies.to_string(),
        parent_commit_ids: parents
            .split(',')
            .filter(|id| is_commit_id(id))
            .map(str::to_string)
            .collect(),
        description_first_line: description.trim_end().to_string(),
    })
}

fn split_list(list: &str) -> impl Iterator<Item = &str> {
    list.split(LIST_SEPARATOR).filter(|entry| !entry.is_empty())
}

/// Shortens jj's relative timestamps ("8 hours ago", "1 month ago") to "8h" and "1mo".
pub fn compact_age(timestamp: &str) -> String {
    let mut words = timestamp.split_whitespace();
    let (Some(count), Some(unit)) = (words.next(), words.next()) else {
        return timestamp.to_string();
    };
    if count.parse::<u64>().is_err() {
        return if timestamp.contains("second") || timestamp.contains("now") {
            "now".to_string()
        } else {
            timestamp.to_string()
        };
    }
    let suffix = match unit.trim_end_matches('s') {
        "millisecond" | "second" => return "now".to_string(),
        "minute" => "m",
        "hour" => "h",
        "day" => "d",
        "week" => "w",
        "month" => "mo",
        "year" => "y",
        _ => return timestamp.to_string(),
    };
    format!("{count}{suffix}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Removed,
    Renamed,
    Copied,
}

impl FileStatus {
    fn parse(status: &str) -> Self {
        match status {
            "added" => FileStatus::Added,
            "removed" => FileStatus::Removed,
            "renamed" => FileStatus::Renamed,
            "copied" => FileStatus::Copied,
            _ => FileStatus::Modified,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub status: FileStatus,
    pub source_path: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChangeDetails {
    pub description: String,
    pub parent_commit_ids: Vec<String>,
    pub files: Vec<FileChange>,
    /// How many files were dropped from `files` by [`ChangeDetails::cap_files`].
    pub omitted_files: usize,
    pub conflicted_paths: Vec<String>,
}

impl ChangeDetails {
    /// Keeps at most `max_files` files so a change touching a huge number of files doesn't stay
    /// in memory in full; callers that need every file must fetch them again.
    pub fn cap_files(&mut self, max_files: usize) {
        if self.files.len() > max_files {
            self.omitted_files += self.files.len() - max_files;
            self.files.truncate(max_files);
            self.files.shrink_to_fit();
        }
    }
}

pub fn parse_details(output: &str) -> Result<ChangeDetails> {
    let mut sections = output.rsplitn(3, SECTION_SEPARATOR);
    let (Some(files), Some(parents), Some(description)) =
        (sections.next(), sections.next(), sections.next())
    else {
        bail!("unexpected jj change details output");
    };
    Ok(ChangeDetails {
        description: description.trim_end().to_string(),
        parent_commit_ids: parents
            .split(',')
            .filter(|id| is_commit_id(id))
            .map(str::to_string)
            .collect(),
        files: files
            .split(ENTRY_SEPARATOR)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| {
                let mut parts = entry.split(FIELD_SEPARATOR);
                let status = FileStatus::parse(parts.next()?);
                let source_path = normalize_path(parts.next()?);
                let path = normalize_path(parts.next()?);
                Some(FileChange {
                    status,
                    source_path,
                    path,
                })
            })
            .collect(),
        omitted_files: 0,
        conflicted_paths: Vec::new(),
    })
}

pub fn parse_batch_details(output: &str) -> Result<Vec<(String, ChangeDetails)>> {
    output
        .split(RECORD_START)
        .filter(|record| !record.trim().is_empty())
        .map(|record| {
            let (commit_id, details) = record
                .split_once(SECTION_SEPARATOR)
                .context("unexpected jj change details output")?;
            if !is_commit_id(commit_id) {
                bail!("unexpected commit id in jj change details output");
            }
            Ok((commit_id.to_string(), parse_details(details)?))
        })
        .collect()
}

pub fn parse_path_list(output: &str) -> Vec<String> {
    output
        .split(ENTRY_SEPARATOR)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(normalize_path)
        .collect()
}

/// jj prints paths relative to the current directory using the platform separator; the panel
/// always runs jj from the workspace root and works with `/`-separated repository paths.
fn normalize_path(path: &str) -> String {
    path.replace('\\', "/")
}

/// Quotes a string as a jj template/revset/fileset string literal.
pub fn quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for character in value.chars() {
        match character {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\t' => quoted.push_str("\\t"),
            '\r' => quoted.push_str("\\r"),
            character if character.is_ascii_control() => {
                quoted.push_str(&format!("\\x{:02x}", character as u32))
            }
            character => quoted.push(character),
        }
    }
    quoted.push('"');
    quoted
}

/// A fileset that matches exactly one repository-relative path, regardless of any glob or
/// fileset operator characters in the file name.
pub fn file_pattern(repo_path: &str) -> String {
    format!("root-file:{}", quote(repo_path))
}

/// A string pattern that matches exactly one bookmark or remote name.
pub fn exact_pattern(name: &str) -> String {
    format!("exact:{}", quote(name))
}

/// The panel addresses commits by commit id rather than change id so divergent changes are never
/// ambiguous, and passes them to terminal commands, so they must be plain hex.
fn is_commit_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn validate_bookmark_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("bookmark name is empty");
    }
    if name.starts_with('-') || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("{name:?} is not a valid bookmark name");
    }
    Ok(())
}

pub fn combine_descriptions(destination: &str, source: &str) -> String {
    match (destination.trim().is_empty(), source.trim().is_empty()) {
        (true, _) => source.trim_end().to_string(),
        (false, true) => destination.trim_end().to_string(),
        (false, false) => format!("{}\n\n{}", destination.trim_end(), source.trim_end()),
    }
}

/// Context large enough that every hunk of `jj diff --git` covers its whole file.
pub const FULL_CONTEXT_LINES: &str = "100000000";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileSides {
    pub old: Vec<u8>,
    pub new: Vec<u8>,
}

/// The `diff --git` header that `jj diff --git` prints for a file.
pub fn git_diff_header(file: &FileChange) -> String {
    format!("diff --git a/{} b/{}", file.source_path, file.path)
}

/// Rebuilds both sides of every file in `jj diff --git` output generated with
/// [`FULL_CONTEXT_LINES`], keyed by each file's [`git_diff_header`]. Files whose contents can't be
/// recovered from the diff (binary files, and renames or mode changes without content changes)
/// are omitted, so callers must fall back to reading them directly.
pub fn parse_full_git_diff(output: &[u8]) -> std::collections::HashMap<String, FileSides> {
    let mut parser = FullGitDiffParser::default();
    let mut files = std::collections::HashMap::default();
    for line in output.split_inclusive(|&byte| byte == b'\n') {
        if let Some((header, sides)) = parser.push_line(line) {
            files.insert(header, sides);
        }
    }
    if let Some((header, sides)) = parser.finish() {
        files.insert(header, sides);
    }
    files
}

/// Incremental form of [`parse_full_git_diff`], so a large diff can be consumed file by file
/// while jj is still producing it instead of holding the whole change in memory.
#[derive(Default)]
pub struct FullGitDiffParser {
    section: Option<DiffSection>,
}

#[derive(Default)]
struct DiffSection {
    header: String,
    sides: FileSides,
    is_creation_or_deletion: bool,
    hunk_count: usize,
    remaining_old: usize,
    remaining_new: usize,
    last_line_sides: (bool, bool),
    is_recoverable: bool,
}

impl DiffSection {
    fn finish(self) -> Option<(String, FileSides)> {
        let has_content =
            self.hunk_count == 1 || (self.hunk_count == 0 && self.is_creation_or_deletion);
        (self.is_recoverable && has_content && self.remaining_old == 0 && self.remaining_new == 0)
            .then_some((self.header, self.sides))
    }
}

impl FullGitDiffParser {
    /// Consumes one line, including its trailing newline, and returns the previous file once a
    /// new file's header shows it is complete.
    pub fn push_line(&mut self, line: &[u8]) -> Option<(String, FileSides)> {
        if line.starts_with(b"diff --git ") {
            let finished = self.section.take().and_then(DiffSection::finish);
            let header = line.strip_suffix(b"\n").unwrap_or(line);
            self.section = Some(DiffSection {
                header: String::from_utf8_lossy(header).into_owned(),
                is_recoverable: true,
                ..DiffSection::default()
            });
            return finished;
        }
        let section = self.section.as_mut()?;
        if !section.is_recoverable {
            return None;
        }
        let in_hunk = section.hunk_count > 0;
        match line.first() {
            Some(b' ') | Some(b'-') | Some(b'+') if in_hunk => {
                let content = &line[1..];
                let (old, new) = match line[0] {
                    b' ' => (true, true),
                    b'-' => (true, false),
                    _ => (false, true),
                };
                if (old && section.remaining_old == 0) || (new && section.remaining_new == 0) {
                    section.is_recoverable = false;
                    section.sides = FileSides::default();
                    return None;
                }
                if old {
                    section.sides.old.extend_from_slice(content);
                    section.remaining_old -= 1;
                }
                if new {
                    section.sides.new.extend_from_slice(content);
                    section.remaining_new -= 1;
                }
                section.last_line_sides = (old, new);
            }
            Some(b'\\') if in_hunk => {
                let (old, new) = section.last_line_sides;
                if old && section.sides.old.pop() != Some(b'\n') {
                    section.is_recoverable = false;
                }
                if new && section.sides.new.pop() != Some(b'\n') {
                    section.is_recoverable = false;
                }
            }
            _ if line.starts_with(b"@@ ") => {
                match parse_hunk_header(&String::from_utf8_lossy(line)) {
                    Some((old_count, new_count)) if section.hunk_count == 0 => {
                        section.hunk_count = 1;
                        section.remaining_old = old_count;
                        section.remaining_new = new_count;
                    }
                    _ => section.is_recoverable = false,
                }
            }
            _ if in_hunk => section.is_recoverable = false,
            _ if line.starts_with(b"new file mode ") || line.starts_with(b"deleted file mode ") => {
                section.is_creation_or_deletion = true;
            }
            _ if line.starts_with(b"Binary files ") => section.is_recoverable = false,
            _ => {}
        }
        if !section.is_recoverable {
            section.sides = FileSides::default();
        }
        None
    }

    pub fn finish(self) -> Option<(String, FileSides)> {
        self.section.and_then(DiffSection::finish)
    }
}

fn parse_range(range: &str) -> Option<(usize, usize)> {
    let (start, count) = range.split_once(',').unwrap_or((range, "1"));
    Some((start.parse().ok()?, count.parse().ok()?))
}

/// Parses `@@ -1,3 +1,4 @@`, requiring the hunk to start at the beginning of both files.
fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let ranges = line.strip_prefix("@@ -")?.split(" @@").next()?;
    let (old, new) = ranges.split_once(" +")?;
    let (old_start, old_count) = parse_range(old)?;
    let (new_start, new_count) = parse_range(new)?;
    let starts_at_beginning = |start: usize, count: usize| start == 1 || (start == 0 && count == 0);
    (starts_at_beginning(old_start, old_count) && starts_at_beginning(new_start, new_count))
        .then_some((old_count, new_count))
}

pub struct JjOutput {
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl JjOutput {
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// Git-style markers are what Zed's editor highlights, and jj parses every marker style when it
/// snapshots the working copy, so this does not affect users' own `jj` invocations.
const CONFLICT_MARKER_STYLE: &str = "ui.conflict-marker-style=git";

pub fn base_args() -> [&'static str; 7] {
    [
        "--no-pager",
        "--color",
        "never",
        "--config",
        NO_EDITOR,
        "--config",
        CONFLICT_MARKER_STYLE,
    ]
}

pub async fn run(binary: &Path, cwd: &Path, args: &[String]) -> Result<JjOutput> {
    let mut command = util::command::new_command(binary);
    command
        .current_dir(cwd)
        .args(base_args())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = command.output().await.with_context(|| {
        format!(
            "failed to run {}. Make sure Jujutsu is installed and on your PATH",
            binary.display()
        )
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        if stderr.is_empty() {
            bail!("jj {} failed with {}", args.join(" "), output.status);
        }
        bail!("{stderr}");
    }
    Ok(JjOutput {
        stdout: output.stdout,
        stderr,
    })
}

/// Like [`run`], but hands stdout to `on_line` one line at a time (including the trailing
/// newline) as jj produces it, so large output is never held in memory at once.
pub async fn run_streaming(
    binary: &Path,
    cwd: &Path,
    args: &[String],
    mut on_line: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    use futures::{AsyncBufReadExt as _, AsyncReadExt as _};
    use util::ResultExt as _;

    let mut command = util::command::new_command(binary);
    command
        .current_dir(cwd)
        .args(base_args())
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().with_context(|| {
        format!(
            "failed to run {}. Make sure Jujutsu is installed and on your PATH",
            binary.display()
        )
    })?;
    let stdout = child.stdout.take().context("jj stdout was not captured")?;
    let stderr = child.stderr.take().context("jj stderr was not captured")?;
    let read_stdout = async {
        let mut reader = futures::io::BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line).await? == 0 {
                return anyhow::Ok(());
            }
            on_line(&line)?;
        }
    };
    // Stderr is drained concurrently so a chatty jj can't block on a full pipe.
    let read_stderr = async {
        let mut stderr_bytes = Vec::new();
        futures::io::BufReader::new(stderr)
            .read_to_end(&mut stderr_bytes)
            .await?;
        anyhow::Ok(stderr_bytes)
    };
    let (stdout_result, stderr_result) = futures::join!(read_stdout, read_stderr);
    if let Err(error) = stdout_result {
        child.kill().log_err();
        return Err(error);
    }
    let status = child.status().await?;
    let stderr = String::from_utf8_lossy(&stderr_result?).trim().to_string();
    if !status.success() {
        if stderr.is_empty() {
            bail!("jj {} failed with {}", args.join(" "), status);
        }
        bail!("{stderr}");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn header(fields: &[&str]) -> String {
        format!("\u{1e}{}", fields.join("\u{1f}"))
    }

    #[test]
    fn parses_graph_with_jj_gutter() {
        let working_copy = header(&[
            "yqykwxtnwvyprtvwkwulnmqqtrzvykww",
            "y",
            "qykwxtn",
            "665db2382461c0bdaa5307c90c884272add7eb8a",
            "6",
            "65db238",
            "100000",
            "Tester",
            "t@example.com",
            "2 minutes ago",
            "\u{1a}main\u{1c}cu\u{1a}feature/x",
            "t\u{1a}main\u{1a}origin\u{1c}\u{1a}old\u{1a}upstream",
            "v1.0",
            "",
            "c540bc121333c811a1a38e3e97e5e5bae838c02d",
            "second change",
        ]);
        let conflicted = header(&[
            "omnurszkzwsknwmvntxvuxzkmrwrottr",
            "o",
            "mnurszk",
            "c540bc121333c811a1a38e3e97e5e5bae838c02d",
            "c5",
            "40bc12",
            "001100",
            "",
            "",
            "1 hour ago",
            "",
            "",
            "",
            "",
            "aaa,bbb",
            "",
        ]);
        let output = format!("@  {working_copy}\n│ ×  {conflicted}\n├─╯\n~  (elided revisions)\n");
        let graph = parse_log(&output).unwrap();

        assert_eq!(
            graph.rows,
            vec![
                GraphRow {
                    gutter: "@  ".into(),
                    kind: GraphRowKind::Header(0)
                },
                GraphRow {
                    gutter: "│ ×  ".into(),
                    kind: GraphRowKind::Header(1)
                },
                GraphRow {
                    gutter: "├─╯".into(),
                    kind: GraphRowKind::Edge
                },
                GraphRow {
                    gutter: "~  (elided revisions)".into(),
                    kind: GraphRowKind::Edge
                },
            ]
        );

        let first = &graph.changes[0];
        assert!(first.is_working_copy && !first.is_immutable && !first.has_conflict);
        assert_eq!(first.short_change_id(), "yqykwxtn");
        assert_eq!(
            format!("{}{}", first.commit_id_prefix, first.commit_id_rest),
            "665db238"
        );
        assert_eq!(first.description_first_line, "second change");
        assert_eq!(
            first.parent_commit_ids,
            vec!["c540bc121333c811a1a38e3e97e5e5bae838c02d"]
        );
        assert_eq!(
            first.local_bookmarks,
            vec![
                LocalBookmark {
                    name: "main".into(),
                    conflicted: false,
                    unsynced: false
                },
                LocalBookmark {
                    name: "feature/x".into(),
                    conflicted: true,
                    unsynced: true
                },
            ]
        );
        assert_eq!(
            first.remote_bookmarks,
            vec![
                RemoteBookmark {
                    name: "main".into(),
                    remote: "origin".into(),
                    tracked: true
                },
                RemoteBookmark {
                    name: "old".into(),
                    remote: "upstream".into(),
                    tracked: false
                },
            ]
        );
        assert_eq!(first.tags, vec!["v1.0".to_string()]);

        let second = &graph.changes[1];
        assert!(second.has_conflict && second.is_empty && !second.is_working_copy);
        assert_eq!(second.description_first_line, "");
        assert_eq!(second.parent_commit_ids, vec!["aaa", "bbb"]);
        assert_eq!(second.title(), "omnurszk (no description set)");
        assert_eq!(graph.working_copy_index(), Some(0));
        assert_eq!(
            graph.index_of_commit("c540bc121333c811a1a38e3e97e5e5bae838c02d"),
            Some(1)
        );
    }

    #[test]
    fn caps_file_lists_of_huge_changes() {
        let file = |index: usize| FileChange {
            status: FileStatus::Modified,
            source_path: format!("f{index}"),
            path: format!("f{index}"),
        };
        let mut details = ChangeDetails {
            files: (0..5).map(file).collect(),
            ..ChangeDetails::default()
        };
        details.cap_files(5);
        assert_eq!((details.files.len(), details.omitted_files), (5, 0));
        details.cap_files(2);
        assert_eq!(details.files, vec![file(0), file(1)]);
        assert_eq!(details.omitted_files, 3);
    }

    #[test]
    fn rejects_malformed_headers() {
        assert!(parse_log("@  \u{1e}too\u{1f}few\n").is_err());
    }

    #[test]
    fn compacts_relative_ages() {
        assert_eq!(compact_age("8 hours ago"), "8h");
        assert_eq!(compact_age("1 month ago"), "1mo");
        assert_eq!(compact_age("3 minutes ago"), "3m");
        assert_eq!(compact_age("2 years ago"), "2y");
        assert_eq!(compact_age("less than a second ago"), "now");
        assert_eq!(compact_age("5 seconds ago"), "now");
        assert_eq!(compact_age("in the future"), "in the future");
    }

    #[test]
    fn parses_details_with_multiline_description_and_renames() {
        let output = "Title\n\nBody with \u{1d}-free text\n\u{1d}aaa,bbb\u{1d}modified\u{1f}src/a.rs\u{1f}src/a.rs\u{1e}renamed\u{1f}old name.txt\u{1f}dir\\new name.txt\u{1e}added\u{1f}b\u{1f}b";
        let details = parse_details(output).unwrap();
        assert_eq!(details.description, "Title\n\nBody with \u{1d}-free text");
        assert_eq!(details.parent_commit_ids, vec!["aaa", "bbb"]);
        assert_eq!(
            details.files,
            vec![
                FileChange {
                    status: FileStatus::Modified,
                    source_path: "src/a.rs".into(),
                    path: "src/a.rs".into()
                },
                FileChange {
                    status: FileStatus::Renamed,
                    source_path: "old name.txt".into(),
                    path: "dir/new name.txt".into()
                },
                FileChange {
                    status: FileStatus::Added,
                    source_path: "b".into(),
                    path: "b".into()
                },
            ]
        );

        let empty = parse_details("\u{1d}\u{1d}").unwrap();
        assert_eq!(empty, ChangeDetails::default());
    }

    #[test]
    fn quotes_untrusted_names_for_jj_languages() {
        assert_eq!(
            file_pattern(r#"we"ird\ (1)*.txt"#),
            r#"root-file:"we\"ird\\ (1)*.txt""#
        );
        assert_eq!(exact_pattern("feat\nx"), r#"exact:"feat\nx""#);
        assert_eq!(quote("a\u{1}b"), r#""a\x01b""#);
        assert_eq!(
            parse_path_list("a b.txt\u{1e}dir\\c\u{1e}"),
            vec!["a b.txt", "dir/c"]
        );
    }

    #[test]
    fn validates_ids_and_names() {
        let header_with_commit_id = |commit_id: &str| {
            format!(
                "@  \u{1e}yq\u{1f}yq\u{1f}\u{1f}{commit_id}\u{1f}{commit_id}\u{1f}\u{1f}100000\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\u{1f}\n"
            )
        };
        assert!(parse_log(&header_with_commit_id("665db2382461c0bd")).is_ok());
        assert!(parse_log(&header_with_commit_id("abc | all()")).is_err());
        assert!(parse_log(&header_with_commit_id("")).is_err());
        assert_eq!(
            parse_details("\u{1d}aaa,@-\u{1d}")
                .unwrap()
                .parent_commit_ids,
            vec!["aaa"]
        );
        assert!(validate_bookmark_name("feature/x").is_ok());
        assert!(validate_bookmark_name("--allow-backwards").is_err());
        assert!(validate_bookmark_name("two words").is_err());
        assert!(validate_bookmark_name("").is_err());
    }

    #[test]
    fn parses_trunk_remote_bookmark() {
        assert_eq!(
            parse_trunk("abc123\u{1f}main\u{1a}origin\u{1c}main\u{1a}upstream\n"),
            Some(Trunk {
                commit_id: "abc123".into(),
                bookmark: "main".into(),
                remote: "origin".into(),
            })
        );
        assert_eq!(parse_trunk("0000000000\u{1f}"), None);
        assert_eq!(parse_trunk(""), None);
    }

    #[test]
    fn rejects_paths_escaping_the_target_directory() {
        assert_eq!(
            safe_relative_path("src/a b.rs"),
            Some(std::path::PathBuf::from("src").join("a b.rs"))
        );
        assert_eq!(safe_relative_path("../outside"), None);
        assert_eq!(safe_relative_path("a/../../b"), None);
        assert_eq!(safe_relative_path("C:/x"), None);
        assert_eq!(safe_relative_path(""), None);
    }

    #[test]
    fn combines_squashed_descriptions() {
        assert_eq!(combine_descriptions("", "source\n"), "source");
        assert_eq!(combine_descriptions("dest\n", "  "), "dest");
        assert_eq!(combine_descriptions("dest\n", "source\n"), "dest\n\nsource");
    }

    /// Runs the panel's templates and command shapes against the installed `jj` in a throwaway
    /// repository. Skipped when `jj` is not installed.
    #[test]
    fn templates_and_commands_round_trip_through_installed_jj() {
        futures::executor::block_on(async {
            let binary = Path::new("jj");
            let directory = std::env::temp_dir().join(format!(
                "zed-jj-panel-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_nanos())
                    .unwrap_or_default()
            ));
            if run(binary, &std::env::temp_dir(), &["--version".to_string()])
                .await
                .is_err()
            {
                eprintln!("jj is not installed; skipping");
                return;
            }
            std::fs::create_dir_all(&directory).unwrap();
            let jj = async |args: &[&str]| {
                let mut all_args = vec![
                    "--config".to_string(),
                    "user.name=Test User".to_string(),
                    "--config".to_string(),
                    "user.email=test@example.com".to_string(),
                ];
                all_args.extend(args.iter().map(|arg| arg.to_string()));
                run(binary, &directory, &all_args)
                    .await
                    .unwrap_or_else(|error| panic!("jj {args:?} failed: {error:#}"))
            };
            let log = async || {
                let output = jj(&[
                    "log",
                    "--config",
                    "ui.graph.style=curved",
                    "-T",
                    LOG_TEMPLATE,
                ])
                .await;
                parse_log(&output.stdout_text()).unwrap()
            };
            let files = async |commit_id: &str| {
                let output =
                    jj(&["log", "--no-graph", "-r", commit_id, "-T", DETAILS_TEMPLATE]).await;
                let mut paths: Vec<String> = parse_details(&output.stdout_text())
                    .unwrap()
                    .files
                    .into_iter()
                    .map(|file| file.path)
                    .collect();
                paths.sort();
                paths
            };

            jj(&["git", "init", "--colocate"]).await;
            std::fs::write(directory.join("a.txt"), "one\n").unwrap();
            jj(&["describe", "--message=first change\n\nbody"]).await;
            jj(&["new"]).await;
            std::fs::write(directory.join("b c(1).txt"), "two\n").unwrap();
            std::fs::write(directory.join("d.txt"), "three\n").unwrap();
            jj(&["describe", "--message=second"]).await;

            let commit_ids = log()
                .await
                .changes
                .into_iter()
                .filter(|change| !change.is_root)
                .map(|change| change.commit_id)
                .collect::<Vec<_>>();
            let output = jj(&[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                &commit_ids.join("|"),
                "-T",
                BATCH_DETAILS_TEMPLATE,
            ])
            .await;
            let batch = parse_batch_details(&output.stdout_text()).unwrap();
            assert_eq!(batch.len(), commit_ids.len());
            for (commit_id, details) in batch {
                let output = jj(&[
                    "log",
                    "--no-graph",
                    "-r",
                    &commit_id,
                    "-T",
                    DETAILS_TEMPLATE,
                ])
                .await;
                assert_eq!(details, parse_details(&output.stdout_text()).unwrap());
            }

            let graph = log().await;
            assert_eq!(graph.changes.len(), 3);
            let working_copy = &graph.changes[0];
            assert!(working_copy.is_working_copy && !working_copy.is_immutable);
            assert_eq!(working_copy.description_first_line, "second");
            assert_eq!(graph.changes[1].description_first_line, "first change");
            assert!(graph.changes[2].is_root && graph.changes[2].is_immutable);
            assert!(graph.rows[0].gutter.starts_with('@'));
            assert_eq!(graph.rows[1].kind, GraphRowKind::Header(1));
            assert_eq!(
                graph.changes[0].parent_commit_ids,
                vec![graph.changes[1].commit_id.clone()]
            );
            let working_copy_id = working_copy.commit_id.clone();
            assert_eq!(files(&working_copy_id).await, vec!["b c(1).txt", "d.txt"]);

            // Split one file out of the change, as the panel's "Split into New Change" does.
            jj(&[
                "split",
                "-r",
                &working_copy_id,
                "--message=second",
                "--",
                &file_pattern("b c(1).txt"),
            ])
            .await;
            let graph = log().await;
            assert_eq!(graph.changes.len(), 4);
            let (working_copy_id, parent_id) = (
                graph.changes[0].commit_id.clone(),
                graph.changes[1].commit_id.clone(),
            );
            assert_eq!(files(&working_copy_id).await, vec!["d.txt"]);
            assert_eq!(files(&parent_id).await, vec!["b c(1).txt"]);

            // Move the file back, as dropping a file onto a change does.
            jj(&[
                "squash",
                "--from",
                &parent_id,
                "--into",
                &working_copy_id,
                "--keep-emptied",
                "--",
                &file_pattern("b c(1).txt"),
            ])
            .await;
            let graph = log().await;
            assert_eq!(
                files(&graph.changes[0].commit_id).await,
                vec!["b c(1).txt", "d.txt"]
            );
            assert!(graph.changes[1].is_empty);

            // Create a conflict by rebasing one side onto the other.
            jj(&["new", "root()", "--message=left"]).await;
            std::fs::write(directory.join("m.txt"), "left\n").unwrap();
            let left = log().await.changes[0].commit_id.clone();
            jj(&["new", "root()", "--message=right"]).await;
            std::fs::write(directory.join("m.txt"), "right\n").unwrap();
            jj(&["rebase", "-r", "@", "--onto", &left]).await;
            let graph = log().await;
            let conflicted = graph
                .changes
                .iter()
                .find(|change| change.is_working_copy)
                .unwrap();
            assert!(conflicted.has_conflict);
            let output = jj(&[
                "file",
                "list",
                "-r",
                &conflicted.commit_id,
                "-T",
                CONFLICTED_FILES_TEMPLATE,
            ])
            .await;
            assert_eq!(parse_path_list(&output.stdout_text()), vec!["m.txt"]);
            let conflict_text = std::fs::read_to_string(directory.join("m.txt")).unwrap();
            assert!(conflict_text.starts_with("<<<<<<<"), "{conflict_text}");

            // Every file the diff view can rebuild from one full-context diff must match what
            // `jj file show` reports for each side.
            let assert_diff_sides_match = async |commit_id: &str, parent_id: &str| -> usize {
                let output =
                    jj(&["log", "--no-graph", "-r", commit_id, "-T", DETAILS_TEMPLATE]).await;
                let details = parse_details(&output.stdout_text()).unwrap();
                let diff_args = [
                    "diff",
                    "--git",
                    "--context",
                    FULL_CONTEXT_LINES,
                    "--from",
                    parent_id,
                    "--to",
                    commit_id,
                ];
                let output = jj(&diff_args).await;
                let mut sides = parse_full_git_diff(&output.stdout);

                let mut parser = FullGitDiffParser::default();
                let mut streamed = std::collections::HashMap::default();
                run_streaming(binary, &directory, &diff_args.map(str::to_string), |line| {
                    if let Some((header, file_sides)) = parser.push_line(line) {
                        streamed.insert(header, file_sides);
                    }
                    Ok(())
                })
                .await
                .unwrap();
                if let Some((header, file_sides)) = parser.finish() {
                    streamed.insert(header, file_sides);
                }
                assert_eq!(streamed, sides, "streamed and buffered diffs differ");

                let mut rebuilt = 0;
                for file in &details.files {
                    let Some(sides) = sides.remove(&git_diff_header(file)) else {
                        continue;
                    };
                    let show = async |revision: &str, path: &str| {
                        jj(&["file", "show", "-r", revision, "--", &file_pattern(path)])
                            .await
                            .stdout
                    };
                    let expected_old = match file.status {
                        FileStatus::Added => Vec::new(),
                        _ => show(parent_id, &file.source_path).await,
                    };
                    let expected_new = match file.status {
                        FileStatus::Removed => Vec::new(),
                        _ => show(commit_id, &file.path).await,
                    };
                    assert_eq!(sides.old, expected_old, "old side of {}", file.path);
                    assert_eq!(sides.new, expected_new, "new side of {}", file.path);
                    rebuilt += 1;
                }
                rebuilt
            };
            assert_eq!(
                assert_diff_sides_match(&conflicted.commit_id, &left).await,
                1
            );

            jj(&["new", "root()", "--message=diff base"]).await;
            std::fs::create_dir_all(directory.join("sub dir")).unwrap();
            std::fs::write(directory.join("sub dir/a b.txt"), "one\ntwo\nthree\n").unwrap();
            std::fs::write(directory.join("crlf.txt"), "x\r\ny\r\n").unwrap();
            std::fs::write(directory.join("no newline.txt"), "a\nb").unwrap();
            std::fs::write(directory.join("binary.dat"), [0u8, 1, 2, 3]).unwrap();
            std::fs::write(directory.join("gone.txt"), "bye\n").unwrap();
            std::fs::write(directory.join("moved.txt"), "same\nlines\nhere\n").unwrap();
            let diff_base = log().await.changes[0].commit_id.clone();
            jj(&["new", "--message=diff edit"]).await;
            std::fs::write(directory.join("sub dir/a b.txt"), "one\n2\nthree\n").unwrap();
            std::fs::write(directory.join("crlf.txt"), "x\r\nz\r\n").unwrap();
            std::fs::write(directory.join("no newline.txt"), "a\nc").unwrap();
            std::fs::write(directory.join("binary.dat"), [0u8, 1, 2, 4]).unwrap();
            std::fs::remove_file(directory.join("gone.txt")).unwrap();
            std::fs::rename(directory.join("moved.txt"), directory.join("renamed.txt")).unwrap();
            std::fs::write(directory.join("new.txt"), "n\n").unwrap();
            std::fs::write(directory.join("empty.txt"), "").unwrap();
            let diff_edit = log().await.changes[0].commit_id.clone();
            // Everything except the binary file and the content-less rename is rebuilt.
            assert_eq!(assert_diff_sides_match(&diff_edit, &diff_base).await, 6);

            let output = jj(&["log", "--no-graph", "-r", "trunk()", "-T", TRUNK_TEMPLATE]).await;
            assert_eq!(parse_trunk(&output.stdout_text()), None);

            std::fs::remove_dir_all(&directory).ok();
        });
    }
}
