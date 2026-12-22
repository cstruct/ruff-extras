use anyhow::{Context, Result, anyhow};
use clap::Parser;
use colored::Colorize;
use indicatif::{ProgressBar, ProgressStyle};
use rayon::ThreadPoolBuilder;
use ruff_db::{
    diagnostic::{Diagnostic, DisplayDiagnosticConfig},
    max_parallelism,
    system::{OsSystem, SystemPath, SystemPathBuf},
};
use ruff_extras::affected::{ChangedFile, Workspace, find_repository_root, parse_diff};
use ruff_extras::{
    AnalysisEvent, AnalysisGap, AnalysisOptions, analyze_project_with_options,
    resolve_absolute_module_path,
};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::{fmt::Write, process::ExitCode};
use ty_project::{Db, ProjectDatabase, ProjectMetadata, metadata::Options};

use crate::{
    args::{
        AffectedCommand, AffectedOutputFormat, AffectedTestsCommand, AffectedTestsOutputFormat,
        AffectedTrace, AnalysisGapOutput, CheckCommand, Cli, Command, TerminalColor,
    },
    config::load_project_config,
    logging::setup_tracing,
    printer::Printer,
};
use ruff_extras::Exception;

mod args;
mod config;
mod logging;
mod printer;

fn main() -> Result<ExitCode> {
    setup_rayon();
    let args = Cli::parse();
    // The base path to which all CLI arguments are relative to.
    let cwd = {
        let cwd = std::env::current_dir().context("Failed to get the current working directory")?;
        SystemPathBuf::from_path_buf(cwd)
            .map_err(|path| {
                anyhow!(
                    "The current working directory `{}` contains non-Unicode characters. ruff-extras only supports Unicode paths.",
                    path.display()
                )
            })?
    };

    match args.command {
        Command::Check(check_cmd) => check(check_cmd, cwd),
        Command::Affected(affected_cmd) => affected(affected_cmd, cwd.into_std_path_buf()),
        Command::AffectedTests(affected_cmd) => {
            affected_tests(affected_cmd, cwd.into_std_path_buf())
        }
    }
}

fn affected_tests(affected: AffectedTestsCommand, cwd: PathBuf) -> Result<ExitCode> {
    // Workspace paths are canonical, and test paths are printed relative to this directory.
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let project_path = affected
        .project
        .map_or_else(|| cwd.clone(), |project| cwd.join(project));
    let workspace = Workspace::discover_project(&project_path)?;
    let repository_root = find_repository_root(workspace.root());

    let changed_files = match &affected.diff {
        Some(path) => {
            // Paths in git diffs are relative to the repository root.
            let base_path = repository_root.as_deref().unwrap_or(&cwd);
            changed_files_from_diff(&read_diff(path)?, base_path)
        }
        None => {
            let repository_root = repository_root.ok_or_else(|| {
                anyhow!(
                    "`{}` is not in a git repository. Pass the changes with `--diff`.",
                    workspace.root().display()
                )
            })?;
            git_changed_files(
                &repository_root,
                affected.base.as_deref(),
                affected.revision.as_deref(),
            )?
        }
    };
    let result = workspace.affected_tests(&changed_files);

    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    match affected.output_format {
        AffectedTestsOutputFormat::Text => {
            for selector in &result.selectors {
                writeln!(stdout, "{}", selector.node_id(&cwd))?;
            }
        }
        AffectedTestsOutputFormat::Json => {
            let node_ids: Vec<_> = result
                .selectors
                .iter()
                .map(|selector| selector.node_id(&cwd))
                .collect();
            let tests: Vec<_> = result
                .tests
                .iter()
                .map(|test| {
                    serde_json::json!({
                        "id": test.node_id(&cwd),
                        "file": test.file,
                        "name": test.name,
                        "changed": test.changed,
                        "trace": test.trace,
                    })
                })
                .collect();
            let output = serde_json::json!({
                "workspace_root": workspace.root(),
                "node_ids": node_ids,
                "tests": tests,
                "changed_symbols": result.changed_symbols,
            });
            writeln!(stdout, "{}", serde_json::to_string_pretty(&output)?)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The files changed in a git repository, with absolute paths.
///
/// With `base`, the working tree is compared with the merge base of that ref. Otherwise
/// `revision` is a revision to compare the working tree with, defaulting to `HEAD`, or a range
/// of two commits to compare.
fn git_changed_files(
    repository_root: &Path,
    base: Option<&str>,
    revision: Option<&str>,
) -> Result<Vec<ChangedFile>> {
    let (arguments, range_end) = match (base, revision) {
        (Some(base), _) => (vec!["--merge-base", base], None),
        (None, None) => (vec!["HEAD"], None),
        (None, Some(revision)) => (vec![revision], range_end(revision)),
    };
    let mut files =
        changed_files_from_diff(&git_diff(repository_root, &arguments)?, repository_root);

    match range_end {
        // The working tree is part of the comparison, and git does not diff untracked files.
        None => {
            let untracked = git(
                repository_root,
                &["ls-files", "--others", "--exclude-standard", "-z"],
            )?;
            files.extend(nul_separated_paths(&untracked).map(|path| ChangedFile {
                path: repository_root.join(path),
                changes: None,
            }));
        }
        // The diff describes the files at the end of the range. The lines it names can only
        // be found in files on disk that are still the same as there.
        Some(end) => {
            let differing = git(
                repository_root,
                &["diff", "--name-only", "--no-renames", "-z", end, "--"],
            )?;
            let differing: std::collections::HashSet<_> = nul_separated_paths(&differing)
                .map(|path| repository_root.join(path))
                .collect();
            for file in &mut files {
                if differing.contains(&file.path) {
                    file.changes = None;
                }
            }
        }
    }
    Ok(files)
}

/// The end of a revision range such as `main..HEAD` or `main...`, or `None` for a single
/// revision.
fn range_end(revision: &str) -> Option<&str> {
    let (_, end) = revision
        .split_once("...")
        .or_else(|| revision.split_once(".."))?;
    Some(if end.is_empty() { "HEAD" } else { end })
}

fn nul_separated_paths(output: &str) -> impl Iterator<Item = &str> {
    output.split('\0').filter(|path| !path.is_empty())
}

/// Parse a diff into changed files with absolute paths.
fn changed_files_from_diff(diff: &str, base_path: &Path) -> Vec<ChangedFile> {
    parse_diff(diff)
        .into_iter()
        .map(|file| ChangedFile {
            path: base_path.join(file.path),
            changes: file.changes,
        })
        .collect()
}

/// Read a diff from a file, or from stdin for `-`.
fn read_diff(path: &Path) -> Result<String> {
    let diff = if path.as_os_str() == "-" {
        let mut diff = Vec::new();
        std::io::stdin()
            .read_to_end(&mut diff)
            .context("Failed to read diff from stdin")?;
        diff
    } else {
        std::fs::read(path)
            .with_context(|| format!("Failed to read diff from `{}`", path.display()))?
    };
    Ok(String::from_utf8_lossy(&diff).into_owned())
}

fn affected(affected: AffectedCommand, cwd: PathBuf) -> Result<ExitCode> {
    let project_path = affected
        .project
        .map_or_else(|| cwd.clone(), |project| cwd.join(project));
    let workspace = Workspace::discover(&project_path)?;
    let repository_root = find_repository_root(workspace.root());

    let diff = match (&affected.base, &affected.diff) {
        (Some(base), _) => git_diff(
            repository_root.as_deref().unwrap_or(workspace.root()),
            &["--merge-base", base],
        )?,
        (None, Some(path)) => read_diff(path)?,
        (None, None) => {
            if std::io::stdin().is_terminal() {
                return Err(anyhow!(
                    "No diff provided. Pipe a diff to stdin, or pass `--diff` or `--base`."
                ));
            }
            read_diff(Path::new("-"))?
        }
    };

    // Paths in git diffs are relative to the repository root.
    let base_path = repository_root.as_deref().unwrap_or(&cwd);
    let changed_files = changed_files_from_diff(&diff, base_path);
    // Workspace paths are canonical.
    let paths = affected
        .paths
        .iter()
        .map(|path| {
            cwd.join(path)
                .canonicalize()
                .with_context(|| format!("Failed to resolve `{}`", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let result = match affected.trace {
        AffectedTrace::Dependencies => {
            workspace.affected_in(changed_files.iter().map(|file| &file.path), &paths)
        }
        AffectedTrace::Imports => workspace.affected_by_imports_in(&changed_files, &paths),
    };

    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    match affected.output_format {
        AffectedOutputFormat::Text => {
            for package in &result.packages {
                writeln!(stdout, "{}", package.name)?;
            }
        }
        AffectedOutputFormat::Json => {
            let packages: Vec<_> = result
                .packages
                .iter()
                .map(|package| {
                    serde_json::json!({
                        "name": package.name,
                        "path": package.path,
                        "changed": package.changed,
                        "affected_by": package.affected_by,
                    })
                })
                .collect();
            let mut output = serde_json::json!({
                "workspace_root": workspace.root(),
                "packages": packages,
                "unowned_files": result.unowned_files,
            });
            if affected.trace == AffectedTrace::Imports {
                output["changed_symbols"] = serde_json::json!(result.changed_symbols);
            }
            writeln!(stdout, "{}", serde_json::to_string_pretty(&output)?)?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Diff the given revisions, e.g. `["HEAD"]` for the working tree against `HEAD`, or
/// `["--merge-base", base]` for the working tree against its merge base with `base`.
fn git_diff(repository_root: &Path, revisions: &[&str]) -> Result<String> {
    // Anything else starting with a dash would be read as an option by git.
    if let Some(revision) = revisions
        .iter()
        .find(|revision| revision.starts_with('-') && **revision != "--merge-base")
    {
        return Err(anyhow!("Invalid git revision `{revision}`"));
    }
    let mut arguments = vec![
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--find-renames",
        "--unified=0",
    ];
    arguments.extend(revisions);
    arguments.push("--");
    git(repository_root, &arguments)
}

/// Run git in `repository_root`, returning what it prints.
fn git(repository_root: &Path, arguments: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .args(arguments)
        .current_dir(repository_root)
        .output()
        .with_context(|| format!("Failed to run `git {}`", arguments[0]))?;
    if !output.status.success() {
        return Err(anyhow!(
            "`git {}` failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn check(check: CheckCommand, cwd: SystemPathBuf) -> Result<ExitCode> {
    let project_path = match check.project {
        Some(ref path) if path.is_absolute() => path.clone(),
        Some(ref path) => cwd.join(path),
        None => cwd,
    };
    let project_path2 = project_path.clone();
    let check_paths: Vec<_> = check
        .paths
        .iter()
        .map(|path| SystemPath::absolute(path, &project_path2))
        .collect();

    let system = OsSystem::new(&project_path);
    let mut project_metadata =
        ProjectMetadata::discover(SystemPath::new(project_path.as_str()), &system)?;
    let loaded_config = load_project_config(&system, project_metadata.root())?;
    let project_config = &loaded_config.config;
    let color = check.color.or(project_config.color);
    let analysis_gaps = check.analysis_gaps.or(project_config.show_analysis_gaps);
    let target_exception_names = if check.target_exceptions.is_empty() {
        project_config.target_exceptions.clone().unwrap_or_default()
    } else {
        check.target_exceptions.clone()
    };
    let extensions = if check.extensions.is_empty() {
        project_config.extensions.clone().unwrap_or_default()
    } else {
        check.extensions.clone()
    };
    let entrypoints = if check.entrypoints.is_empty() {
        project_config.entrypoints.clone().unwrap_or_default()
    } else {
        check.entrypoints.clone()
    };

    set_colored_override(color);
    let verbosity = check.verbosity.level();
    let _guard = setup_tracing(verbosity, color.unwrap_or_default())?;
    let printer = Printer::default().with_verbosity(verbosity);

    project_metadata.apply_configuration_files(&system)?;
    let options = merge_cli_options(
        project_config.as_ty_options(&loaded_config.path)?,
        check.options(),
    );
    project_metadata.set_override_options(options);
    let mut db = ProjectDatabase::fallible(project_metadata, system.clone())?;

    if !check_paths.is_empty() {
        db.project().set_included_paths(&mut db, check_paths);
    }

    let analysis_options = AnalysisOptions::default()
        .with_extensions(extensions)
        .with_entrypoints(entrypoints)
        .with_context_manager_effects(
            project_config
                .context_manager_effects
                .clone()
                .unwrap_or_default(),
        );
    analysis_options.validate()?;

    static PB: LazyLock<ProgressBar> = LazyLock::new(|| ProgressBar::new(100));
    PB.set_style(ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] [{wide_bar:.cyan/blue}] {pos}/{len} \n({msg})",
    )?);

    // Convert string exceptions to Exception structs
    let target_exceptions: Vec<Exception> = target_exception_names
        .into_iter()
        .map(|path| resolve_absolute_module_path(&db, &path))
        .collect();

    let events =
        analyze_project_with_options(db.clone(), target_exceptions, Some(&PB), analysis_options)?;
    let mut diagnostics = Vec::new();
    let mut gaps = Vec::new();
    for event in events {
        match event {
            AnalysisEvent::Diagnostic(diagnostic) => diagnostics.push(diagnostic),
            AnalysisEvent::Gap(gap) => gaps.push(gap),
        }
    }
    PB.finish_and_clear();

    let mut seen_gaps = std::collections::HashSet::new();
    gaps.retain(|gap| seen_gaps.insert(gap.clone()));
    gaps.sort_unstable_by_key(|gap| {
        (
            gap.file().path(&db).as_str().to_string(),
            gap.range().start(),
            gap.kind().code(),
        )
    });

    diagnostics.sort_unstable_by_key(|diagnostic| {
        (
            diagnostic.expect_primary_span().expect_ty_file(),
            diagnostic
                .primary_span()
                .and_then(|span| span.range())
                .unwrap_or_default()
                .start(),
        )
    });

    let terminal_settings = db.project().settings(&db).terminal();
    let output_format = terminal_settings.output_format;
    let display_config = DisplayDiagnosticConfig::new("ruff-extras")
        .color(colored::control::SHOULD_COLORIZE.should_colorize());

    let diagnostics_count = diagnostics.len();
    let mut stdout = printer.stream_for_details().lock();
    // Formats for other programs to read are written even when there is nothing to report.
    let is_written = !diagnostics.is_empty() || !output_format.is_human_readable();
    if is_written && stdout.is_enabled() {
        let displayed = output_format.display(&db, &display_config, &diagnostics);
        write!(stdout, "{displayed}")?;
    }
    if matches!(analysis_gaps, Some(AnalysisGapOutput::Full))
        && !gaps.is_empty()
        && stdout.is_enabled()
    {
        let gaps: Vec<_> = gaps.iter().map(Diagnostic::from).collect();
        let displayed = output_format.display(&db, &display_config, &gaps);
        write!(stdout, "{displayed}")?;
    }
    drop(stdout);

    if analysis_gaps.is_some() {
        print_analysis_gap_summary(printer, &gaps)?;
    }

    if diagnostics_count == 0 {
        writeln!(
            printer.stream_for_success_summary(),
            "{}",
            "All checks passed!".green().bold()
        )?;

        Ok(ExitCode::SUCCESS)
    } else {
        writeln!(
            printer.stream_for_failure_summary(),
            "Found {} diagnostic{}",
            diagnostics_count,
            if diagnostics_count > 1 { "s" } else { "" }
        )?;

        Ok(if diagnostics_count > 0 {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        })
    }
}

fn merge_cli_options(mut options: Options, cli: Options) -> Options {
    if let Some(cli_environment) = cli.environment {
        let environment = options.environment.get_or_insert_default();
        if cli_environment.python.is_some() {
            environment.python = cli_environment.python;
        }
        if cli_environment.typeshed.is_some() {
            environment.typeshed = cli_environment.typeshed;
        }
        if cli_environment.extra_paths.is_some() {
            environment.extra_paths = cli_environment.extra_paths;
        }
    }
    if let Some(cli_terminal) = cli.terminal
        && cli_terminal.output_format.is_some()
    {
        options.terminal.get_or_insert_default().output_format = cli_terminal.output_format;
    }
    if let Some(cli_src) = cli.src {
        let src = options.src.get_or_insert_default();
        if cli_src.respect_ignore_files.is_some() {
            src.respect_ignore_files = cli_src.respect_ignore_files;
        }
        if cli_src.exclude.is_some() {
            src.exclude = cli_src.exclude;
        }
    }
    options
}

fn print_analysis_gap_summary(printer: Printer, gaps: &[AnalysisGap]) -> Result<()> {
    if gaps.is_empty() {
        writeln!(
            printer.stream_for_requested_summary(),
            "No analysis gaps found."
        )?;
        return Ok(());
    }
    let mut counts = std::collections::BTreeMap::new();
    for gap in gaps {
        *counts.entry(gap.kind().description()).or_insert(0usize) += 1;
    }
    let mut stdout = printer.stream_for_requested_summary();
    writeln!(
        stdout,
        "Analysis incomplete at {} site{}:",
        gaps.len(),
        if gaps.len() == 1 { "" } else { "s" }
    )?;
    for (description, count) in counts {
        writeln!(stdout, "  {count} {description}")?;
    }
    Ok(())
}

fn set_colored_override(color: Option<TerminalColor>) {
    let Some(color) = color else {
        return;
    };

    match color {
        TerminalColor::Auto => {
            colored::control::unset_override();
        }
        TerminalColor::Always => {
            colored::control::set_override(true);
        }
        TerminalColor::Never => {
            colored::control::set_override(false);
        }
    }
}

/// Initializes the global rayon thread pool to never use more than `TY_MAX_PARALLELISM` threads.
fn setup_rayon() {
    ThreadPoolBuilder::default()
        .num_threads(max_parallelism().get())
        // Use a reasonably large stack size to avoid running into stack overflows too easily. The
        // size was chosen in such a way as to still be able to handle large expressions involving
        // binary operators (x + x + … + x) both during the AST walk in semantic index building as
        // well as during type checking. Using this stack size, we can handle handle expressions
        // that are several times larger than the corresponding limits in existing type checkers.
        .stack_size(16 * 1024 * 1024)
        .build_global()
        .unwrap();
}
