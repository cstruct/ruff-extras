//! Follow changes to `uv.lock` to the code importing the packages that changed.
//!
//! The lock lists every package installed for the workspace with the packages it depends on. A
//! change to a package may change how every package depending on it behaves, so those are
//! affected too. Code is affected when it imports a module of an affected package, which the
//! metadata of the packages installed in the virtual environment tells.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{FileChanges, normalize_name};

/// A package in `uv.lock`.
#[derive(Debug)]
pub(super) struct LockedPackage {
    /// The normalized name.
    pub(super) name: String,
    /// The first and last line of the package in the lock.
    lines: (u32, u32),
    /// The packages it depends on, including those of extras and dependency groups.
    dependencies: Vec<String>,
    /// For a member of the workspace: its directory, relative to the workspace root.
    pub(super) member: Option<PathBuf>,
}

/// The packages of a `uv.lock`.
#[derive(Debug, Default)]
pub(super) struct Lock {
    pub(super) packages: Vec<LockedPackage>,
}

impl Lock {
    /// Read the packages of a lock, or `None` when it is not one that can be read.
    pub(super) fn parse(text: &str) -> Option<Self> {
        let lock: toml::Table = toml::from_str(text).ok()?;
        let tables = match lock.get("package") {
            Some(packages) => packages.as_array()?.as_slice(),
            None => &[],
        };
        // The packages are tables of an array, which are in the order they are written in.
        let starts: Vec<u32> = (1u32..)
            .zip(text.lines())
            .filter(|(_, line)| line.trim_end() == "[[package]]")
            .map(|(number, _)| number)
            .collect();
        if starts.len() != tables.len() {
            return None;
        }
        let last = u32::try_from(text.lines().count()).ok()?;
        let ends = starts.iter().skip(1).map(|start| start - 1).chain([last]);

        let names = |value: Option<&toml::Value>| -> Vec<String> {
            let dependencies = value.and_then(toml::Value::as_array);
            let names = dependencies
                .into_iter()
                .flatten()
                .filter_map(|dependency| Some(normalize_name(dependency.get("name")?.as_str()?)));
            names.collect()
        };
        let mut packages = Vec::new();
        for ((table, &start), end) in tables.iter().zip(&starts).zip(ends) {
            let mut dependencies = names(table.get("dependencies"));
            for groups in ["optional-dependencies", "dev-dependencies"] {
                let groups = table.get(groups).and_then(toml::Value::as_table);
                for group in groups.into_iter().flat_map(toml::Table::values) {
                    dependencies.extend(names(Some(group)));
                }
            }
            let source = table.get("source");
            let member = ["editable", "virtual"]
                .iter()
                .find_map(|kind| source?.get(kind)?.as_str())
                .map(PathBuf::from);
            packages.push(LockedPackage {
                name: normalize_name(table.get("name")?.as_str()?),
                lines: (start, end),
                dependencies,
                member,
            });
        }
        Some(Self { packages })
    }

    /// The names of the packages changed by `changes` to the lock, or `None` when any of them
    /// may have: something outside of the packages changed, or it is not known which lines
    /// did.
    pub(super) fn changed(&self, changes: Option<&FileChanges>) -> Option<BTreeSet<String>> {
        let changes = changes?;
        let package_at = |line: u32| {
            self.packages
                .iter()
                .find(|package| package.lines.0 <= line && line <= package.lines.1)
        };
        let mut changed = BTreeSet::new();
        for &line in &changes.added_lines {
            changed.insert(package_at(line)?.name.clone());
        }
        for removal in &changes.removals {
            // A package that is removed as a whole is no longer depended on. The packages that
            // did depend on it have lost the dependency, which is a change to them.
            let is_whole = removal.text.trim_start().starts_with("[[package]]");
            if is_whole
                && package_at(removal.before_line)
                    .is_none_or(|package| package.lines.0 == removal.before_line)
            {
                continue;
            }
            // Lines removed at the end of a package are before the line after it.
            let line = removal.before_line;
            let package = package_at(line)
                .filter(|package| package.lines.0 < line)
                .or_else(|| package_at(line.saturating_sub(1)))?;
            changed.insert(package.name.clone());
        }
        Some(changed)
    }

    /// The packages depending on any of `changed`, directly or through other packages,
    /// together with `changed`, each with the changed or affected package it depends on.
    /// Those of `changed` depend on no such package.
    pub(super) fn dependents(
        &self,
        changed: &BTreeSet<String>,
    ) -> BTreeMap<String, Option<String>> {
        let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
        for package in &self.packages {
            for dependency in &package.dependencies {
                dependents
                    .entry(dependency.as_str())
                    .or_default()
                    .push(&package.name);
            }
        }
        let mut affected: BTreeMap<String, Option<String>> =
            changed.iter().map(|name| (name.clone(), None)).collect();
        let mut queue: Vec<String> = changed.iter().cloned().collect();
        while let Some(name) = queue.pop() {
            for &dependent in dependents.get(name.as_str()).into_iter().flatten() {
                if !affected.contains_key(dependent) {
                    affected.insert(dependent.to_string(), Some(name.clone()));
                    queue.push(dependent.to_string());
                }
            }
        }
        affected
    }
}

/// What the packages installed in a virtual environment provide.
#[derive(Debug, Default)]
pub(super) struct Installed {
    /// Per package, by its normalized name, the modules it holds: the top-level modules and
    /// packages, or for a namespace package like `google.cloud.storage`, the packages inside
    /// the namespace.
    modules: HashMap<String, Vec<String>>,
    /// The packages registering a pytest plugin.
    plugins: HashSet<String>,
}

impl Installed {
    /// Read the metadata of the packages installed in the virtual environment at `venv`.
    pub(super) fn read(venv: &Path) -> Option<Self> {
        let site_packages = site_packages(venv)?;
        let mut installed = Self::default();
        for entry in std::fs::read_dir(site_packages).ok()?.flatten() {
            let path = entry.path();
            let file_name = entry.file_name();
            let Some(stem) = file_name
                .to_string_lossy()
                .strip_suffix(".dist-info")
                .map(str::to_string)
            else {
                continue;
            };
            // `name-version.dist-info`, where the name has no `-`.
            let Some((name, _)) = stem.rsplit_once('-') else {
                continue;
            };
            let name = normalize_name(name);
            if let Ok(record) = std::fs::read_to_string(path.join("RECORD")) {
                installed
                    .modules
                    .insert(name.clone(), record_modules(&record));
            }
            let entry_points = std::fs::read_to_string(path.join("entry_points.txt"));
            if entry_points.is_ok_and(|entry_points| {
                entry_points.lines().any(|line| line.trim() == "[pytest11]")
            }) {
                installed.plugins.insert(name);
            }
        }
        Some(installed)
    }

    /// The modules `package` holds, or `None` when it is not installed.
    pub(super) fn modules(&self, package: &str) -> Option<&[String]> {
        self.modules.get(package).map(Vec::as_slice)
    }

    /// Whether `package` is pytest or a plugin of it, which take part in running every test.
    pub(super) fn is_test_runner(&self, package: &str) -> bool {
        package == "pytest" || self.plugins.contains(package)
    }
}

/// Whether a package is pytest or one of its plugins going by its name, for when the packages
/// are not installed.
pub(super) fn is_test_runner_name(package: &str) -> bool {
    package == "pytest" || package.starts_with("pytest-")
}

/// The modules a package may hold going by its name, for when it is not installed: `yaml` for
/// `yaml`, and `dateutil` for `python-dateutil`.
pub(super) fn modules_by_name(package: &str) -> Vec<String> {
    let module = package.replace('-', "_");
    let mut modules = vec![module.clone()];
    modules.extend(module.strip_prefix("python_").map(str::to_string));
    modules.extend(module.strip_suffix("_python").map(str::to_string));
    modules
}

/// The directory packages are installed in, in a virtual environment.
fn site_packages(venv: &Path) -> Option<PathBuf> {
    let windows = venv.join("Lib").join("site-packages");
    if windows.is_dir() {
        return Some(windows);
    }
    let mut versions: Vec<_> = std::fs::read_dir(venv.join("lib"))
        .ok()?
        .flatten()
        .map(|entry| entry.path().join("site-packages"))
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    versions.pop()
}

/// The modules among the files listed in the `RECORD` of an installed package.
fn record_modules(record: &str) -> Vec<String> {
    // The files of the package, as the directories leading to each and its name.
    let files: Vec<Vec<&str>> = record
        .lines()
        .filter_map(|line| line.split(',').next())
        .map(|path| path.split('/').collect::<Vec<_>>())
        .filter(|path| {
            let first = path.first().copied().unwrap_or_default();
            !(first == ".."
                || first.is_empty()
                || first.ends_with(".dist-info")
                || first.ends_with(".data")
                || path.contains(&"__pycache__"))
        })
        .collect();
    // The packages: directories with an `__init__.py`.
    let packages: BTreeSet<&[&str]> = files
        .iter()
        .filter_map(|path| path.split_last())
        .filter(|(file, _)| file.starts_with("__init__."))
        .map(|(_, directories)| directories)
        .collect();

    let mut modules = BTreeSet::new();
    for path in &files {
        let Some((file, directories)) = path.split_last() else {
            continue;
        };
        // The outermost package the file is in.
        let package = (1..=directories.len())
            .map(|length| &directories[..length])
            .find(|directories| packages.contains(directories));
        match package {
            Some(package) => {
                modules.insert(package.join("."));
            }
            // A module outside of every package: at the top level, or in a namespace.
            None => {
                let name = file.split('.').next().unwrap_or(file);
                let is_module = [".py", ".so", ".pyd"]
                    .iter()
                    .any(|extension| file.ends_with(extension));
                if is_module && !name.is_empty() {
                    let mut module = directories.to_vec();
                    module.push(name);
                    modules.insert(module.join("."));
                }
            }
        }
    }
    modules.into_iter().collect()
}

/// Whether importing `imported` may import one of `modules`: it is one of them, is inside one
/// of them, or is a namespace one of them is inside.
pub(super) fn imports_any(imported: &str, modules: &[String]) -> bool {
    let is_inside = |inner: &str, outer: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    };
    modules
        .iter()
        .any(|module| is_inside(imported, module) || is_inside(module, imported))
}

#[cfg(test)]
mod tests {
    use super::{Lock, imports_any, modules_by_name, record_modules};
    use crate::affected::{FileChanges, Removal};

    const LOCK: &str = "\
version = 1

[[package]]
name = \"anyio\"
version = \"4.0.0\"
dependencies = [
    { name = \"idna\" },
]

[[package]]
name = \"httpx\"
version = \"0.28.1\"
dependencies = [
    { name = \"anyio\" },
    { name = \"certifi\" },
]

[package.optional-dependencies]
http2 = [
    { name = \"h2\" },
]

[[package]]
name = \"idna\"
version = \"3.0\"

[[package]]
name = \"shop\"
version = \"0.1.0\"
source = { editable = \"packages/shop\" }
dependencies = [
    { name = \"httpx\" },
]

[package.dev-dependencies]
dev = [
    { name = \"Pytest_Asyncio\" },
]
";

    fn changed(added_lines: &[u32], removals: &[(u32, &str)]) -> Option<Vec<String>> {
        let changes = FileChanges {
            added_lines: added_lines.to_vec(),
            removals: removals
                .iter()
                .map(|(before_line, text)| Removal {
                    before_line: *before_line,
                    text: (*text).to_string(),
                })
                .collect(),
        };
        let lock = Lock::parse(LOCK).unwrap();
        Some(lock.changed(Some(&changes))?.into_iter().collect())
    }

    #[test]
    fn reads_packages_and_their_dependencies() {
        let lock = Lock::parse(LOCK).unwrap();
        let names: Vec<_> = lock
            .packages
            .iter()
            .map(|package| package.name.as_str())
            .collect();
        assert_eq!(names, ["anyio", "httpx", "idna", "shop"]);
        assert_eq!(lock.packages[1].lines, (10, 22));
        assert_eq!(lock.packages[1].dependencies, ["anyio", "certifi", "h2"]);
        assert_eq!(lock.packages[3].dependencies, ["httpx", "pytest-asyncio"]);
        assert_eq!(
            lock.packages[3].member.as_deref(),
            Some(std::path::Path::new("packages/shop"))
        );
        assert_eq!(lock.packages[0].member, None);
    }

    #[test]
    fn finds_the_packages_of_changed_lines() {
        // The version of `idna`, and a dependency removed from `httpx`.
        assert_eq!(changed(&[25], &[]).unwrap(), ["idna"]);
        assert_eq!(
            changed(&[], &[(15, "    { name = \"brotli\" },\n")]).unwrap(),
            ["httpx"]
        );
        // Lines removed from the end of a package.
        assert_eq!(
            changed(&[], &[(23, "\n[package.metadata]\nfoo = 1\n")]).unwrap(),
            ["httpx"]
        );
        // A whole package removed between two others changes neither of them.
        let removed = "[[package]]\nname = \"h11\"\nversion = \"0.14\"\n\n";
        assert_eq!(
            changed(&[], &[(10, removed)]).unwrap(),
            Vec::<String>::new()
        );
        // The lines before the packages are about all of them.
        assert_eq!(changed(&[1], &[]), None);
        assert_eq!(Lock::parse(LOCK).unwrap().changed(None), None);
    }

    #[test]
    fn follows_packages_to_those_depending_on_them() {
        let lock = Lock::parse(LOCK).unwrap();
        let affected = lock.dependents(&["idna".to_string()].into());
        let names: Vec<_> = affected.keys().map(String::as_str).collect();
        assert_eq!(names, ["anyio", "httpx", "idna", "shop"]);
        assert_eq!(affected["idna"], None);
        assert_eq!(affected["anyio"].as_deref(), Some("idna"));
        assert_eq!(affected["httpx"].as_deref(), Some("anyio"));
        let affected = lock.dependents(&["httpx".to_string()].into());
        let names: Vec<_> = affected.keys().map(String::as_str).collect();
        assert_eq!(names, ["httpx", "shop"]);
    }

    #[test]
    fn reads_the_modules_of_installed_packages() {
        let record = "\
../../../bin/httpx,sha256=abc,324
httpx-0.28.1.dist-info/METADATA,sha256=abc,7052
httpx/__init__.py,sha256=abc,2171
httpx/_transports/__init__.py,sha256=abc,275
httpx/_transports/asgi.py,sha256=abc,5501
httpx/__pycache__/__init__.cpython-313.pyc,,
";
        assert_eq!(record_modules(record), ["httpx"]);
        // A module and an extension module at the top level.
        let record = "six.py,sha256=abc,1\n_cffi_backend.cpython-313-darwin.so,sha256=abc,1\n";
        assert_eq!(record_modules(record), ["_cffi_backend", "six"]);
        // Packages in a namespace, which other packages add to.
        let record = "\
google/cloud/storage/__init__.py,sha256=abc,1
google/cloud/storage/blob.py,sha256=abc,1
google/cloud/version.py,sha256=abc,1
";
        assert_eq!(
            record_modules(record),
            ["google.cloud.storage", "google.cloud.version"]
        );
    }

    #[test]
    fn matches_imports_with_modules() {
        let modules = ["google.cloud.storage".to_string(), "six".to_string()];
        assert!(imports_any("six", &modules));
        assert!(imports_any("six.moves", &modules));
        assert!(imports_any("google.cloud.storage.blob", &modules));
        // Importing the namespace may be followed by using what is in it.
        assert!(imports_any("google.cloud", &modules));
        assert!(!imports_any("google.cloud.pubsub", &modules));
        assert!(!imports_any("sixteen", &modules));
    }

    #[test]
    fn guesses_modules_from_names() {
        assert_eq!(modules_by_name("typing-extensions"), ["typing_extensions"]);
        assert_eq!(
            modules_by_name("python-dateutil"),
            ["python_dateutil", "dateutil"]
        );
    }
}
