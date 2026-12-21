use clap::Parser;
use ruff_db::system::SystemPathBuf;
use ruff_ranged_value::RangedValue;
use ty_project::metadata::{
    Options,
    options::{EnvironmentOptions, SrcOptions, TerminalOptions},
    value::{RelativeGlobPattern, RelativePathBuf},
};

use crate::logging::Verbosity;
use ruff_extras::{AnalysisExtension, Entrypoint};

#[derive(Debug, Parser)]
#[command(
    author,
    name = "ruff-extras",
    about = "Static-analysize tool for making sure you document your exceptions."
)]
pub struct Cli {
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, clap::Subcommand)]
pub(crate) enum Command {
    /// Check a project for errors documenting errors.
    Check(CheckCommand),
    /// List the uv workspace packages affected by a diff, including transitive dependents.
    Affected(AffectedCommand),
    /// List the pytest tests affected by a change: tests that changed, and tests depending on
    /// changed code.
    AffectedTests(AffectedTestsCommand),
}

#[derive(Debug, Parser)]
pub(crate) struct AffectedTestsCommand {
    /// The git revision or range to take changes from [default: HEAD].
    ///
    /// A single revision, such as `HEAD` or `main`, is compared with the working tree, which
    /// includes uncommitted changes and untracked files. A range compares two commits:
    /// `main..HEAD`, or `main...HEAD` to compare with the merge base. Line numbers are taken
    /// from the files on disk, so files that differ from the end of a range are treated as
    /// changed entirely.
    #[arg(value_name = "REVISION", conflicts_with_all = ["base", "diff"])]
    pub(crate) revision: Option<String>,

    /// Compare the working tree with the merge base of the given git ref.
    #[arg(long, value_name = "REF", conflicts_with = "diff")]
    pub(crate) base: Option<String>,

    /// Read the changes from a diff in a file instead of from git (`-` reads from stdin).
    ///
    /// Accepts unified diffs, such as the output of `git diff`, and lists of paths, such as the
    /// output of `git diff --name-only`. Paths are resolved relative to the git repository root.
    #[arg(long, value_name = "PATH")]
    pub(crate) diff: Option<std::path::PathBuf>,

    /// A directory inside the project or uv workspace [default: the current working directory].
    #[arg(long, value_name = "PROJECT")]
    pub(crate) project: Option<std::path::PathBuf>,

    /// The format to print affected tests in.
    #[arg(long, value_name = "FORMAT", default_value = "text")]
    pub(crate) output_format: AffectedTestsOutputFormat,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum AffectedTestsOutputFormat {
    /// Print pytest node IDs, one per line. Files and classes are printed instead of their
    /// tests when all of them are affected.
    Text,
    /// Print each affected test and the reason it is affected as JSON.
    Json,
}

#[derive(Debug, Parser)]
pub(crate) struct AffectedCommand {
    /// Only list the packages affected through these files or directories [default: all
    /// packages].
    ///
    /// When following dependencies, these are the packages inside a directory and the package
    /// a file or directory belongs to. With `--trace imports`, a package is only affected by
    /// what its code in these paths reaches, and by changes to its files in them.
    #[arg(value_name = "PATH")]
    pub(crate) paths: Vec<std::path::PathBuf>,

    /// Read the diff from a file instead of stdin (`-` reads from stdin).
    ///
    /// Accepts unified diffs, such as the output of `git diff`, and lists of paths, such as the
    /// output of `git diff --name-only`. Paths are resolved relative to the git repository root.
    #[arg(long, value_name = "PATH", conflicts_with = "base")]
    pub(crate) diff: Option<std::path::PathBuf>,

    /// Compute the diff against the merge base of the given git ref and the working tree.
    #[arg(long, value_name = "REF")]
    pub(crate) base: Option<String>,

    /// A directory inside the uv workspace [default: the current working directory].
    #[arg(long, value_name = "PROJECT")]
    pub(crate) project: Option<std::path::PathBuf>,

    /// How changes propagate between packages.
    #[arg(long, value_name = "MODE", default_value = "dependencies")]
    pub(crate) trace: AffectedTrace,

    /// The format to print affected packages in.
    #[arg(long, value_name = "FORMAT", default_value = "text")]
    pub(crate) output_format: AffectedOutputFormat,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum AffectedTrace {
    /// Follow dependencies declared in `pyproject.toml`: any change to a package affects every
    /// package depending on it.
    Dependencies,
    /// Follow imports in Python code: a package is affected when its code reaches a changed
    /// top-level symbol.
    Imports,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum AffectedOutputFormat {
    /// Print affected package names, one per line.
    Text,
    /// Print affected packages and the reason they are affected as JSON.
    Json,
}

#[derive(Debug, Parser)]
pub(crate) struct CheckCommand {
    /// List of files or directories to check.
    #[clap(
        help = "List of files or directories to check [default: the project root]",
        value_name = "PATH"
    )]
    pub paths: Vec<SystemPathBuf>,

    /// Run the command within the given project directory.
    ///
    /// All `pyproject.toml` files will be discovered by walking up the directory tree from the given project directory,
    /// as will the project's virtual environment (`.venv`).
    ///
    /// Other command-line arguments (such as relative paths) will be resolved relative to the current working directory.
    #[arg(long, value_name = "PROJECT")]
    pub(crate) project: Option<SystemPathBuf>,

    /// Set base exceptions to target when analyzing.
    #[arg(long, value_name = "FILTER")]
    pub(crate) target_exceptions: Vec<String>,

    /// Enable an analysis extension (can be passed multiple times).
    #[arg(long = "extension", value_name = "EXTENSION")]
    pub(crate) extensions: Vec<AnalysisExtension>,

    /// Restrict diagnostics to selected analysis entrypoints (can be passed multiple times).
    /// Transitive calls from selected entrypoints are still analyzed.
    #[arg(long = "entrypoint", value_name = "SELECTOR")]
    pub(crate) entrypoints: Vec<Entrypoint>,

    /// Path to the Python environment.
    ///
    /// ruff-extras uses the Python environment to resolve type information and third-party dependencies.
    ///
    /// If not specified, ruff-extras will attempt to infer it from the `VIRTUAL_ENV` or `CONDA_PREFIX`
    /// environment variables, or discover a `.venv` directory in the project root or working
    /// directory.
    ///
    /// If a path to a Python interpreter is provided, e.g., `.venv/bin/python3`, ruff-extras will attempt to
    /// find an environment two directories up from the interpreter's path, e.g., `.venv`. At this
    /// time, ruff-extras does not invoke the interpreter to determine the location of the environment. This
    /// means that ruff-extras will not resolve dynamic executables such as a shim.
    ///
    /// ruff-extras will search in the resolved environment's `site-packages` directories for type
    /// information and third-party imports.
    #[arg(long, value_name = "PATH")]
    pub(crate) python: Option<SystemPathBuf>,

    /// Custom directory to use for stdlib typeshed stubs.
    #[arg(long, value_name = "PATH")]
    pub(crate) typeshed: Option<SystemPathBuf>,

    /// Additional path to use as a module-resolution source (can be passed multiple times).
    #[arg(long, value_name = "PATH")]
    pub(crate) extra_search_path: Option<Vec<SystemPathBuf>>,

    #[clap(flatten)]
    pub(crate) verbosity: Verbosity,

    /// The format to use for printing diagnostic messages.
    #[arg(long)]
    pub(crate) output_format: Option<OutputFormat>,

    /// Report places where exception analysis is incomplete.
    #[arg(
        long = "show-analysis-gaps",
        value_name = "LEVEL",
        default_missing_value = "summary",
        num_args = 0..=1,
        require_equals = true
    )]
    pub(crate) analysis_gaps: Option<AnalysisGapOutput>,

    /// Control when colored output is used.
    #[arg(long, value_name = "WHEN")]
    pub(crate) color: Option<TerminalColor>,

    /// Respect file exclusions via `.gitignore` and other standard ignore files.
    /// Use `--no-respect-gitignore` to disable.
    #[arg(
        long,
        overrides_with("no_respect_ignore_files"),
        help_heading = "File selection",
        default_missing_value = "true",
        num_args = 0..1
    )]
    respect_ignore_files: Option<bool>,
    #[clap(long, overrides_with("respect_ignore_files"), hide = true)]
    no_respect_ignore_files: bool,

    /// Glob patterns for files to exclude from static analysis.
    ///
    /// Uses gitignore-style syntax to exclude files and directories from type checking.
    /// Supports patterns like `tests/`, `*.tmp`, `**/__pycache__/**`.
    #[arg(long, help_heading = "File selection")]
    exclude: Option<Vec<String>>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AnalysisGapOutput {
    /// Print counts grouped by the reason analysis was incomplete.
    Summary,
    /// Print source diagnostics as well as the summary.
    Full,
}

impl CheckCommand {
    pub(crate) fn options(&self) -> Options {
        // --no-respect-gitignore defaults to false and is set true by CLI flag. If passed, override config file
        // Otherwise, only pass this through if explicitly set (don't default to anything here to
        // make sure that doesn't take precedence over an explicitly-set config file value)
        let respect_ignore_files = self
            .no_respect_ignore_files
            .then_some(false)
            .or(self.respect_ignore_files);
        Options {
            environment: Some(EnvironmentOptions {
                python_version: None,
                python_platform: None,
                python: self.python.clone().map(RelativePathBuf::cli),
                typeshed: self.typeshed.clone().map(RelativePathBuf::cli),
                extra_paths: self.extra_search_path.clone().map(|extra_search_paths| {
                    extra_search_paths
                        .into_iter()
                        .map(RelativePathBuf::cli)
                        .collect()
                }),
                ..EnvironmentOptions::default()
            }),
            terminal: Some(TerminalOptions {
                output_format: self
                    .output_format
                    .map(|output_format| RangedValue::cli(output_format.into())),
                error_on_warning: None,
            }),
            src: Some(SrcOptions {
                respect_ignore_files,
                exclude: self.exclude.clone().map(|excludes| {
                    RangedValue::cli(excludes.iter().map(RelativeGlobPattern::cli).collect())
                }),
                ..SrcOptions::default()
            }),
            rules: None,
            ..Options::default()
        }
    }
}

/// The diagnostic output format.
#[derive(
    Copy,
    Clone,
    Hash,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    clap::ValueEnum,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum OutputFormat {
    /// Print diagnostics verbosely, with context and helpful hints \[default\].
    ///
    /// Diagnostic messages may include additional context and
    /// annotations on the input to help understand the message.
    #[default]
    #[value(name = "full")]
    Full,
    /// Print diagnostics concisely, one per line.
    ///
    /// This will guarantee that each diagnostic is printed on
    /// a single line. Only the most important or primary aspects
    /// of the diagnostic are included. Contextual information is
    /// dropped.
    #[value(name = "concise")]
    Concise,
}

impl From<OutputFormat> for ty_project::metadata::options::OutputFormat {
    fn from(format: OutputFormat) -> ty_project::metadata::options::OutputFormat {
        match format {
            OutputFormat::Full => Self::Full,
            OutputFormat::Concise => Self::Concise,
        }
    }
}

/// Control when colored output is used.
#[derive(
    Copy,
    Clone,
    Hash,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    clap::ValueEnum,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TerminalColor {
    /// Display colors if the output goes to an interactive terminal.
    #[default]
    Auto,

    /// Always display colors.
    Always,

    /// Never display colors.
    Never,
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{
        AffectedOutputFormat, AnalysisExtension, AnalysisGapOutput, Cli, Command, Entrypoint,
    };

    #[test]
    fn analysis_gap_output_is_opt_in() {
        let cli = Cli::try_parse_from(["ruff-extras", "check"]).unwrap();
        let Command::Check(check) = cli.command else {
            panic!("expected check command");
        };
        assert_eq!(check.analysis_gaps, None);
    }

    #[test]
    fn analysis_gap_output_defaults_to_summary() {
        let cli = Cli::try_parse_from(["ruff-extras", "check", "--show-analysis-gaps"]).unwrap();
        let Command::Check(check) = cli.command else {
            panic!("expected check command");
        };
        assert_eq!(check.analysis_gaps, Some(AnalysisGapOutput::Summary));
    }

    #[test]
    fn analysis_gap_output_accepts_full() {
        let cli =
            Cli::try_parse_from(["ruff-extras", "check", "--show-analysis-gaps=full"]).unwrap();
        let Command::Check(check) = cli.command else {
            panic!("expected check command");
        };
        assert_eq!(check.analysis_gaps, Some(AnalysisGapOutput::Full));
    }

    #[test]
    fn accepts_fastapi_extension() {
        let cli = Cli::try_parse_from(["ruff-extras", "check", "--extension", "fastapi"]).unwrap();
        let Command::Check(check) = cli.command else {
            panic!("expected check command");
        };
        assert_eq!(check.extensions, vec![AnalysisExtension::Fastapi]);
    }

    #[test]
    fn accepts_fastapi_route_entrypoint() {
        let cli =
            Cli::try_parse_from(["ruff-extras", "check", "--entrypoint", "fastapi:route"]).unwrap();
        let Command::Check(check) = cli.command else {
            panic!("expected check command");
        };
        assert_eq!(check.entrypoints, vec![Entrypoint::FastapiRoute]);
    }

    #[test]
    fn affected_reads_base_and_format() {
        let cli = Cli::try_parse_from([
            "ruff-extras",
            "affected",
            "--base",
            "origin/main",
            "--output-format",
            "json",
        ])
        .unwrap();
        let Command::Affected(affected) = cli.command else {
            panic!("expected affected command");
        };
        assert_eq!(affected.base.as_deref(), Some("origin/main"));
        assert_eq!(affected.output_format, AffectedOutputFormat::Json);
    }

    #[test]
    fn affected_tests_reads_revision() {
        let cli = Cli::try_parse_from(["ruff-extras", "affected-tests", "main...HEAD"]).unwrap();
        let Command::AffectedTests(affected) = cli.command else {
            panic!("expected affected-tests command");
        };
        assert_eq!(affected.revision.as_deref(), Some("main...HEAD"));
        assert_eq!(affected.base, None);
    }

    #[test]
    fn affected_tests_rejects_conflicting_sources() {
        for arguments in [
            ["main", "--base", "main"],
            ["main", "--diff", "-"],
            ["--base", "main", "--diff=-"],
        ] {
            let arguments = ["ruff-extras", "affected-tests"]
                .into_iter()
                .chain(arguments);
            assert!(Cli::try_parse_from(arguments).is_err());
        }
    }

    #[test]
    fn affected_reads_paths() {
        let cli = Cli::try_parse_from([
            "ruff-extras",
            "affected",
            "--trace",
            "imports",
            "apps/api/",
            "packages/core/src/core/math.py",
        ])
        .unwrap();
        let Command::Affected(affected) = cli.command else {
            panic!("expected affected command");
        };
        assert_eq!(affected.trace, super::AffectedTrace::Imports);
        assert_eq!(affected.paths.len(), 2);
    }

    #[test]
    fn affected_rejects_diff_with_base() {
        assert!(
            Cli::try_parse_from(["ruff-extras", "affected", "--diff", "-", "--base", "main"])
                .is_err()
        );
    }
}
