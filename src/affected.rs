//! Find the packages in a uv workspace that are affected by a set of changed files.
//!
//! A package is affected when one of its files changed, or when it depends (directly or
//! transitively) on an affected workspace member.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

mod fastapi;
mod imports;
mod lock;
mod pytest;

pub use pytest::{AffectedTest, AffectedTests, TestSelector};

/// A uv workspace: the root `pyproject.toml` declaring `[tool.uv.workspace]` and its members.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
    members: Vec<WorkspaceMember>,
}

/// A package in a uv workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMember {
    /// The package name as written in `project.name`.
    pub name: String,
    /// The absolute path to the directory containing the member's `pyproject.toml`.
    pub path: PathBuf,
    /// Normalized names of all requirements of the package, including extras and groups.
    requirements: BTreeSet<String>,
}

/// A workspace member affected by a change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffectedPackage {
    pub name: String,
    pub path: PathBuf,
    /// Whether files inside the package itself changed.
    pub changed: bool,
    /// Affected workspace members this package depends on directly.
    pub affected_by: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AffectedPackages {
    /// Affected packages, sorted by name.
    pub packages: Vec<AffectedPackage>,
    /// Changed files that do not belong to any workspace member.
    pub unowned_files: Vec<PathBuf>,
    /// Changed top-level symbols as `module:name`, or `module` for other module-level code.
    /// Only computed when tracing imports.
    pub changed_symbols: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PyProject {
    project: Option<Project>,
    #[serde(default)]
    dependency_groups: BTreeMap<String, Vec<toml::Value>>,
    tool: Option<Tool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Project {
    name: String,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    optional_dependencies: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct Tool {
    uv: Option<ToolUv>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ToolUv {
    workspace: Option<ToolUvWorkspace>,
    #[serde(default)]
    dev_dependencies: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ToolUvWorkspace {
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
}

impl PyProject {
    fn read(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read `{}`", path.display()))?;
        toml::from_str(&contents).with_context(|| format!("Failed to parse `{}`", path.display()))
    }

    fn workspace(&self) -> Option<&ToolUvWorkspace> {
        self.tool.as_ref()?.uv.as_ref()?.workspace.as_ref()
    }

    fn requirements(&self) -> BTreeSet<String> {
        let mut requirements = Vec::new();
        if let Some(project) = &self.project {
            requirements.extend(project.dependencies.iter().map(String::as_str));
            requirements.extend(
                project
                    .optional_dependencies
                    .values()
                    .flatten()
                    .map(String::as_str),
            );
        }
        // Group entries may also be `{ include-group = "..." }` tables, which name no package.
        requirements.extend(
            self.dependency_groups
                .values()
                .flatten()
                .filter_map(toml::Value::as_str),
        );
        if let Some(uv) = self.tool.as_ref().and_then(|tool| tool.uv.as_ref()) {
            requirements.extend(uv.dev_dependencies.iter().map(String::as_str));
        }
        requirements
            .into_iter()
            .filter_map(requirement_name)
            .map(normalize_name)
            .collect()
    }
}

impl Workspace {
    /// Find the workspace containing `start` by walking up to the first `pyproject.toml` that
    /// declares `[tool.uv.workspace]`.
    pub fn discover(start: &Path) -> Result<Self> {
        let start = start
            .canonicalize()
            .with_context(|| format!("Failed to resolve `{}`", start.display()))?;
        match Self::find(&start)? {
            Some(workspace) => Ok(workspace),
            None => bail!(
                "No uv workspace found in `{}` or any parent directory",
                start.display()
            ),
        }
    }

    fn find(start: &Path) -> Result<Option<Self>> {
        for directory in start.ancestors() {
            let pyproject_path = directory.join("pyproject.toml");
            if !pyproject_path.is_file() {
                continue;
            }
            let pyproject = PyProject::read(&pyproject_path)?;
            if pyproject.workspace().is_some() {
                return Self::from_root(directory, &pyproject).map(Some);
            }
        }
        Ok(None)
    }

    /// Find the Python code `start` belongs to, treating everything as part of some package.
    ///
    /// This is the uv workspace containing `start` if there is one. Otherwise it is a single
    /// package: the first parent directory with a `pyproject.toml`, the git repository, or
    /// `start` itself. Code of a workspace outside all of its members, such as tests next to a
    /// virtual workspace root, belongs to an extra member at the workspace root.
    pub fn discover_project(start: &Path) -> Result<Self> {
        let start = start
            .canonicalize()
            .with_context(|| format!("Failed to resolve `{}`", start.display()))?;
        let mut workspace = match Self::find(&start)? {
            Some(workspace) => workspace,
            None => Self {
                root: start
                    .ancestors()
                    .find(|directory| directory.join("pyproject.toml").is_file())
                    .map(Path::to_path_buf)
                    .or_else(|| find_repository_root(&start))
                    .unwrap_or_else(|| start.clone()),
                members: Vec::new(),
            },
        };
        let root = &workspace.root;
        if !workspace.members.iter().any(|member| member.path == *root) {
            let name = root
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            workspace.members.push(WorkspaceMember {
                name,
                path: root.clone(),
                requirements: BTreeSet::new(),
            });
        }
        Ok(workspace)
    }

    fn from_root(root: &Path, pyproject: &PyProject) -> Result<Self> {
        let workspace = pyproject
            .workspace()
            .ok_or_else(|| anyhow!("`{}` is not a uv workspace root", root.display()))?;

        let excluded = expand_globs(root, &workspace.exclude)?;
        let mut member_paths: BTreeSet<PathBuf> = expand_globs(root, &workspace.members)?
            .into_iter()
            .filter(|path| !excluded.contains(path))
            .collect();
        if pyproject.project.is_some() {
            member_paths.insert(root.to_path_buf());
        }

        let mut members = Vec::new();
        for path in member_paths {
            let pyproject_path = path.join("pyproject.toml");
            if !pyproject_path.is_file() {
                continue;
            }
            let member_pyproject = if path == root {
                None
            } else {
                Some(PyProject::read(&pyproject_path)?)
            };
            let member_pyproject = member_pyproject.as_ref().unwrap_or(pyproject);
            let Some(project) = &member_pyproject.project else {
                bail!(
                    "Workspace member `{}` is missing a `[project]` table",
                    path.display()
                );
            };
            members.push(WorkspaceMember {
                name: project.name.clone(),
                requirements: member_pyproject.requirements(),
                path,
            });
        }

        Ok(Self {
            root: root.to_path_buf(),
            members,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn members(&self) -> &[WorkspaceMember] {
        &self.members
    }

    /// The member owning `path`: the member with the deepest directory containing it.
    fn owner(&self, path: &Path) -> Option<usize> {
        self.members
            .iter()
            .enumerate()
            .filter(|(_, member)| path.starts_with(&member.path))
            .max_by_key(|(_, member)| member.path.components().count())
            .map(|(index, _)| index)
    }

    /// Compute the packages affected by changes to `changed_files` (absolute paths).
    pub fn affected<P: AsRef<Path>>(
        &self,
        changed_files: impl IntoIterator<Item = P>,
    ) -> AffectedPackages {
        self.affected_in(changed_files, &[])
    }

    /// Like [`Workspace::affected`], only listing the packages with files in `paths`, which
    /// are absolute paths of files and directories: the packages inside a directory, and the
    /// package a file or directory belongs to. All packages are listed when `paths` is empty.
    pub fn affected_in<P: AsRef<Path>>(
        &self,
        changed_files: impl IntoIterator<Item = P>,
        paths: &[PathBuf],
    ) -> AffectedPackages {
        let mut affected = self.affected_packages(changed_files);
        if !paths.is_empty() {
            let owners: Vec<_> = paths.iter().map(|path| self.owner(path)).collect();
            affected.packages.retain(|package| {
                is_in_paths(&package.path, paths)
                    || owners
                        .iter()
                        .flatten()
                        .any(|&owner| self.members[owner].path == package.path)
            });
        }
        affected
    }

    fn affected_packages<P: AsRef<Path>>(
        &self,
        changed_files: impl IntoIterator<Item = P>,
    ) -> AffectedPackages {
        let index_by_name: BTreeMap<String, usize> = self
            .members
            .iter()
            .enumerate()
            .map(|(index, member)| (normalize_name(&member.name), index))
            .collect();
        // dependents[i] lists the members that require member i.
        let mut dependents = vec![Vec::new(); self.members.len()];
        for (index, member) in self.members.iter().enumerate() {
            for requirement in &member.requirements {
                if let Some(&dependency) = index_by_name.get(requirement)
                    && dependency != index
                {
                    dependents[dependency].push(index);
                }
            }
        }

        let mut changed = vec![false; self.members.len()];
        let mut unowned_files = BTreeSet::new();
        for file in changed_files {
            let file = file.as_ref();
            match self.owner(file) {
                Some(index) => changed[index] = true,
                None => {
                    unowned_files.insert(file.to_path_buf());
                }
            }
        }

        let mut affected = changed.clone();
        let mut affected_by = vec![BTreeSet::new(); self.members.len()];
        let mut queue: VecDeque<usize> = (0..self.members.len()).filter(|&i| changed[i]).collect();
        while let Some(index) = queue.pop_front() {
            for &dependent in &dependents[index] {
                affected_by[dependent].insert(self.members[index].name.clone());
                if !affected[dependent] {
                    affected[dependent] = true;
                    queue.push_back(dependent);
                }
            }
        }

        let mut packages: Vec<_> = (0..self.members.len())
            .filter(|&index| affected[index])
            .map(|index| AffectedPackage {
                name: self.members[index].name.clone(),
                path: self.members[index].path.clone(),
                changed: changed[index],
                affected_by: std::mem::take(&mut affected_by[index])
                    .into_iter()
                    .collect(),
            })
            .collect();
        packages.sort_by(|a, b| a.name.cmp(&b.name));

        AffectedPackages {
            packages,
            unowned_files: unowned_files.into_iter().collect(),
            changed_symbols: Vec::new(),
        }
    }
}

fn expand_globs(root: &Path, patterns: &[String]) -> Result<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    for pattern in patterns {
        let absolute = root.join(pattern);
        let absolute = absolute
            .to_str()
            .ok_or_else(|| anyhow!("Non-Unicode workspace glob `{pattern}`"))?;
        for entry in
            glob::glob(absolute).with_context(|| format!("Invalid workspace glob `{pattern}`"))?
        {
            let path = entry?;
            if path.is_dir() {
                paths.insert(path.canonicalize()?);
            }
        }
    }
    Ok(paths)
}

/// Whether `path` is one of `paths` or inside one of them, or `paths` is empty.
fn is_in_paths(path: &Path, paths: &[PathBuf]) -> bool {
    paths.is_empty() || paths.iter().any(|selected| path.starts_with(selected))
}

/// The distribution name at the start of a PEP 508 requirement, e.g. `foo` in `foo[bar]>=1`.
fn requirement_name(requirement: &str) -> Option<&str> {
    let requirement = requirement.trim_start();
    let end = requirement
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(requirement.len());
    (end > 0).then(|| &requirement[..end])
}

/// Normalize a package name as described in PEP 503.
pub fn normalize_name(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut last_was_separator = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !last_was_separator {
                normalized.push('-');
            }
            last_was_separator = true;
        } else {
            normalized.push(c.to_ascii_lowercase());
            last_was_separator = false;
        }
    }
    normalized
}

/// Find the root of the git repository containing `path`, if any.
pub fn find_repository_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|directory| directory.join(".git").exists())
        .map(Path::to_path_buf)
}

/// A file touched by a diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// The path as written in the diff; for `git diff` it is relative to the repository root.
    pub path: PathBuf,
    /// The lines that changed, or `None` when the whole file has to be considered changed: for
    /// plain lists of paths, and for the old path of deleted and renamed files.
    pub changes: Option<FileChanges>,
}

/// Line-level changes to a file, in terms of its new contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileChanges {
    /// 1-based lines of the new file that were added or modified.
    pub added_lines: Vec<u32>,
    /// Runs of consecutive removed lines.
    pub removals: Vec<Removal>,
}

/// A run of lines removed from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    /// The 1-based line of the new file that follows the removed lines.
    pub before_line: u32,
    /// The removed lines, including their trailing newlines.
    pub text: String,
}

/// The file currently being read from a unified diff.
#[derive(Default)]
struct DiffSection {
    /// Paths from the `diff --git` header, used when there are no `---`/`+++` lines.
    header_paths: Vec<PathBuf>,
    /// `Some(None)` when the old side is `/dev/null`.
    old_path: Option<Option<PathBuf>>,
    new_path: Option<Option<PathBuf>>,
    changes: FileChanges,
}

impl DiffSection {
    fn finish(self, files: &mut Vec<ChangedFile>) {
        let header_path = self.header_paths.first().cloned();
        let old_path = self.old_path.unwrap_or_else(|| header_path.clone());
        let new_path = self
            .new_path
            .unwrap_or_else(|| self.header_paths.last().cloned());
        if let Some(path) = &new_path {
            files.push(ChangedFile {
                path: path.clone(),
                changes: Some(self.changes),
            });
        }
        if let Some(path) = old_path
            && Some(&path) != new_path.as_ref()
        {
            files.push(ChangedFile {
                path,
                changes: None,
            });
        }
    }
}

/// Extract the files touched by a diff, along with the lines that changed in them.
///
/// Accepts unified diffs (as produced by `git diff` or `diff -u`) and plain lists of paths, one
/// per line (as produced by `git diff --name-only`). Paths keep the form used in the diff, so for
/// `git diff` they are relative to the repository root.
pub fn parse_diff(diff: &str) -> Vec<ChangedFile> {
    let lines: Vec<&str> = diff.lines().collect();
    let is_unified_diff = lines.iter().any(|line| {
        line.starts_with("diff --git ") || line.starts_with("@@ ") || line.starts_with("+++ ")
    });
    if !is_unified_diff {
        return lines
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty())
            .map(|line| PathBuf::from(unquote(line)))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|path| ChangedFile {
                path,
                changes: None,
            })
            .collect();
    }

    let mut files = Vec::new();
    let mut section: Option<DiffSection> = None;
    // Old and new lines left in the current hunk; header lines are only parsed outside hunks so
    // that removed content such as `-- foo` (shown as `--- foo`) is not mistaken for a header.
    let mut hunk_remaining = (0usize, 0usize);
    let mut new_line = 0u32;
    let mut in_removal = false;
    for line in lines {
        if hunk_remaining != (0, 0) {
            let changes = &mut section.get_or_insert_default().changes;
            match line.as_bytes().first() {
                Some(b'-') => {
                    hunk_remaining.0 = hunk_remaining.0.saturating_sub(1);
                    let text = &line[1..];
                    match changes.removals.last_mut() {
                        Some(removal) if in_removal && removal.before_line == new_line => {
                            removal.text.push_str(text);
                            removal.text.push('\n');
                        }
                        _ => changes.removals.push(Removal {
                            before_line: new_line,
                            text: format!("{text}\n"),
                        }),
                    }
                    in_removal = true;
                }
                Some(b'+') => {
                    hunk_remaining.1 = hunk_remaining.1.saturating_sub(1);
                    changes.added_lines.push(new_line);
                    new_line += 1;
                }
                Some(b'\\') => {}
                _ => {
                    hunk_remaining.0 = hunk_remaining.0.saturating_sub(1);
                    hunk_remaining.1 = hunk_remaining.1.saturating_sub(1);
                    new_line += 1;
                    in_removal = false;
                }
            }
            continue;
        }

        if let Some(header) = line.strip_prefix("@@ ") {
            let (old_count, new_start, new_count) = parse_hunk_header(header);
            hunk_remaining = (old_count, new_count);
            // An empty new range starts at the line *before* the hunk.
            new_line = if new_count == 0 {
                new_start + 1
            } else {
                new_start
            };
            in_removal = false;
            section.get_or_insert_default();
        } else if let Some(header) = line.strip_prefix("diff --git ") {
            if let Some(section) = section.take() {
                section.finish(&mut files);
            }
            section = Some(DiffSection {
                header_paths: parse_git_header(header),
                ..DiffSection::default()
            });
        } else if let Some(path) = line.strip_prefix("--- ") {
            // Without `diff --git` headers, each file starts with its `---` line.
            if section
                .as_ref()
                .is_some_and(|section| section.old_path.is_some())
                && let Some(section) = section.take()
            {
                section.finish(&mut files);
            }
            section.get_or_insert_default().old_path = Some(parse_file_header_path(path));
        } else if let Some(path) = line.strip_prefix("+++ ") {
            section.get_or_insert_default().new_path = Some(parse_file_header_path(path));
        } else if let Some(path) = ["rename from ", "copy from "]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        {
            section.get_or_insert_default().old_path = Some(Some(PathBuf::from(unquote(path))));
        } else if let Some(path) = ["rename to ", "copy to "]
            .iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        {
            section.get_or_insert_default().new_path = Some(Some(PathBuf::from(unquote(path))));
        }
    }
    if let Some(section) = section {
        section.finish(&mut files);
    }
    files
}

/// Extract the paths touched by a diff, see [`parse_diff`].
///
/// Both the old and new path of renamed files are returned.
pub fn changed_paths_from_diff(diff: &str) -> Vec<PathBuf> {
    parse_diff(diff)
        .into_iter()
        .map(|file| file.path)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Parse `-a,b +c,d @@` into the old line count and the new start line and line count.
fn parse_hunk_header(header: &str) -> (usize, u32, usize) {
    let mut ranges = header.split_whitespace();
    let range = |range: Option<&str>, sign: char| {
        range
            .and_then(|range| range.strip_prefix(sign))
            .map(|range| match range.split_once(',') {
                Some((start, count)) => (start.parse().unwrap_or(0), count.parse().unwrap_or(0)),
                None => (range.parse().unwrap_or(0), 1),
            })
            .unwrap_or((0, 0))
    };
    let (_, old_count) = range(ranges.next(), '-');
    let (new_start, new_count) = range(ranges.next(), '+');
    (old_count, new_start, new_count)
}

/// Parse the path from a `--- a/path` or `+++ b/path` line.
fn parse_file_header_path(path: &str) -> Option<PathBuf> {
    // `diff -u` appends a tab and a timestamp after the path.
    let path = if path.starts_with('"') {
        path
    } else {
        path.split('\t').next().unwrap_or(path)
    };
    if path == "/dev/null" {
        return None;
    }
    let path = unquote(path.trim_end());
    let path = path
        .strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(&path);
    Some(PathBuf::from(path))
}

/// Parse the paths from `a/old b/new` in a `diff --git` line.
///
/// Unquoted paths containing spaces are ambiguous, so this only handles the common case of both
/// paths being equal. Renames are picked up from the `rename from`/`rename to` lines instead.
fn parse_git_header(header: &str) -> Vec<PathBuf> {
    if header.starts_with('"') {
        let mut paths = Vec::new();
        let mut rest = header;
        while let Some((path, remaining)) = split_quoted(rest) {
            let path = path
                .strip_prefix("a/")
                .or_else(|| path.strip_prefix("b/"))
                .unwrap_or(&path);
            paths.push(PathBuf::from(path));
            rest = remaining.trim_start();
            if !rest.starts_with('"') {
                if let Some(path) = rest.strip_prefix("b/") {
                    paths.push(PathBuf::from(path));
                }
                break;
            }
        }
        return paths;
    }
    let Some(rest) = header.strip_prefix("a/") else {
        return Vec::new();
    };
    if rest.len() < 3 {
        return Vec::new();
    }
    // `rest` is `path b/path`, so the path is everything before the middle separator.
    let path_len = (rest.len() - 3) / 2;
    let (old, new) = rest.split_at(path_len);
    if new.strip_prefix(" b/") == Some(old) {
        vec![PathBuf::from(old)]
    } else {
        Vec::new()
    }
}

/// Split a leading C-style quoted string from `input`, returning the unquoted string and the rest.
fn split_quoted(input: &str) -> Option<(String, &str)> {
    let body = input.strip_prefix('"')?;
    let mut escaped = false;
    for (index, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some((unquote(&input[..index + 2]), &body[index + 1..])),
            _ => {}
        }
    }
    None
}

/// Undo git's C-style quoting of paths with special characters, e.g. `"caf\303\251.py"`.
fn unquote(path: &str) -> String {
    let Some(body) = path
        .strip_prefix('"')
        .and_then(|path| path.strip_suffix('"'))
    else {
        return path.to_string();
    };
    let mut bytes = Vec::with_capacity(body.len());
    let mut chars = body.bytes().peekable();
    while let Some(byte) = chars.next() {
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        match chars.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'r') => bytes.push(b'\r'),
            Some(b'a') => bytes.push(0x07),
            Some(b'b') => bytes.push(0x08),
            Some(b'f') => bytes.push(0x0c),
            Some(b'v') => bytes.push(0x0b),
            Some(digit @ b'0'..=b'7') => {
                let mut value = u32::from(digit - b'0');
                for _ in 0..2 {
                    if let Some(&next @ b'0'..=b'7') = chars.peek() {
                        value = value * 8 + u32::from(next - b'0');
                        chars.next();
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => bytes.push(b'\\'),
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        ChangedFile, FileChanges, Removal, changed_paths_from_diff, normalize_name, parse_diff,
        requirement_name,
    };

    fn paths(paths: &[&str]) -> Vec<PathBuf> {
        paths.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn normalizes_names() {
        assert_eq!(normalize_name("Foo__Bar.baz"), "foo-bar-baz");
    }

    #[test]
    fn extracts_requirement_names() {
        assert_eq!(requirement_name("lib-a[extra]>=1.0"), Some("lib-a"));
        assert_eq!(
            requirement_name("lib_b ; python_version > '3.8'"),
            Some("lib_b")
        );
        assert_eq!(requirement_name("lib-c @ file:///lib-c"), Some("lib-c"));
        assert_eq!(requirement_name(""), None);
    }

    #[test]
    fn parses_name_only_output() {
        assert_eq!(
            changed_paths_from_diff("packages/a/x.py\n\npackages/b/y.py\n\"caf\\303\\251.py\"\n"),
            paths(&["café.py", "packages/a/x.py", "packages/b/y.py"])
        );
    }

    #[test]
    fn parses_git_diff() {
        let diff = "\
diff --git a/packages/a/src/a.py b/packages/a/src/a.py
index 1111111..2222222 100644
--- a/packages/a/src/a.py
+++ b/packages/a/src/a.py
@@ -1,2 +1,2 @@
 def f():
--- not a header
+++ not a header either
diff --git a/old/name.py b/new/name.py
similarity index 100%
rename from old/name.py
rename to new/name.py
diff --git a/img.png b/img.png
new file mode 100644
index 0000000..3333333
Binary files /dev/null and b/img.png differ
diff --git a/gone.py b/gone.py
deleted file mode 100644
--- a/gone.py
+++ /dev/null
@@ -1 +0,0 @@
-x = 1
";
        assert_eq!(
            changed_paths_from_diff(diff),
            paths(&[
                "gone.py",
                "img.png",
                "new/name.py",
                "old/name.py",
                "packages/a/src/a.py",
            ])
        );
    }

    #[test]
    fn parses_quoted_git_header() {
        let diff = "diff --git \"a/with space/\\303\\251.bin\" \"b/with space/\\303\\251.bin\"\nBinary files differ\n";
        assert_eq!(changed_paths_from_diff(diff), paths(&["with space/é.bin"]));
    }

    #[test]
    fn parses_plain_unified_diff() {
        let diff = "\
--- lib/a.py\t2026-01-01 00:00:00
+++ lib/a.py\t2026-01-02 00:00:00
@@ -1 +1 @@
-a
+b
";
        assert_eq!(changed_paths_from_diff(diff), paths(&["lib/a.py"]));
    }

    #[test]
    fn records_changed_lines() {
        let diff = "\
diff --git a/m.py b/m.py
--- a/m.py
+++ b/m.py
@@ -2,5 +2,3 @@ def f():
 a = 1
-b = 2
+b = 3
 c = 4
-def gone():
-    pass
@@ -10,0 +11,2 @@
+x = 1
+y = 2
diff --git a/old.py b/new.py
similarity index 100%
rename from old.py
rename to new.py
";
        assert_eq!(
            parse_diff(diff),
            vec![
                ChangedFile {
                    path: PathBuf::from("m.py"),
                    changes: Some(FileChanges {
                        added_lines: vec![3, 11, 12],
                        removals: vec![
                            Removal {
                                before_line: 3,
                                text: "b = 2\n".into(),
                            },
                            Removal {
                                before_line: 5,
                                text: "def gone():\n    pass\n".into(),
                            },
                        ],
                    }),
                },
                ChangedFile {
                    path: PathBuf::from("new.py"),
                    changes: Some(FileChanges::default()),
                },
                ChangedFile {
                    path: PathBuf::from("old.py"),
                    changes: None,
                },
            ]
        );
    }

    #[test]
    fn deleted_files_are_wholly_changed() {
        let diff = "\
diff --git a/gone.py b/gone.py
deleted file mode 100644
--- a/gone.py
+++ /dev/null
@@ -1 +0,0 @@
-x = 1
";
        assert_eq!(
            parse_diff(diff),
            vec![ChangedFile {
                path: PathBuf::from("gone.py"),
                changes: None,
            }]
        );
    }
}
