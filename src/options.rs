use crate::{NVIM, cargo_toml::CargoToml, env_vars, process::CARGO_EXECUTABLE};
use anyhow::{Context, Result, format_err};
use const_format::concatcp;
use itertools::Either;
use regex::Regex;
use std::{env, io, io::IsTerminal, iter, path::Path, str::FromStr, time::Duration};
use which::which;

const EXECUTABLE_PREFIX: &str = concatcp!(CARGO_EXECUTABLE, "-l");

const APP_ARGS_DELIMITER: &str = "--";

const MESSAGE_FORMAT: &str = "--message-format=";
const MESSAGE_FORMAT_JSON: &str = concatcp!(MESSAGE_FORMAT, JSON_FORMAT);
const MESSAGE_FORMAT_JSON_WITH_COLORS: &str = concatcp!(MESSAGE_FORMAT, JSON_FORMAT_WITH_COLORS);
const MESSAGE_FORMAT_JSON_SHORT: &str = concatcp!(MESSAGE_FORMAT, JSON_FORMAT_SHORT);

const JSON_FORMAT: &str = "json";
const JSON_FORMAT_WITH_COLORS: &str = "json-diagnostic-rendered-ansi";
const JSON_FORMAT_SHORT: &str = "json-diagnostic-short";
const SHORT_FORMAT: &str = "short";
const HUMAN_FORMAT: &str = "human";
const VALID_MESSAGE_FORMATS: &[&str] = &[
    HUMAN_FORMAT,
    SHORT_FORMAT,
    JSON_FORMAT,
    JSON_FORMAT_SHORT,
    JSON_FORMAT_WITH_COLORS,
    JSON_FORMAT_SHORT,
];

const COLOR: &str = "--color=";
const COLOR_AUTO: &str = "auto";
pub const COLOR_ALWAYS: &str = "always";
pub const COLOR_NEVER: &str = "never";
const VALID_COLORS: &[&str] = &[COLOR_AUTO, COLOR_ALWAYS, COLOR_NEVER];

const FILTER: &str = "--filter=";

#[derive(Debug, Clone)]
pub struct FileFilter(Regex);

impl PartialEq for FileFilter {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl FileFilter {
    pub fn new(pattern: &str) -> Result<Self> {
        Ok(Self(Regex::new(pattern)?))
    }

    pub fn is_match(&self, file_name: &str) -> bool {
        self.0.is_match(file_name)
    }
}

#[derive(Debug, PartialEq)]
pub struct Options {
    cargo_args: Vec<String>,
    args_after_app_args_delimiter: Vec<String>,
    terminal_supports_colors: bool,

    pub color: String,
    pub limit_messages: usize,
    pub time_limit_after_error: Option<Duration>,
    pub ascending_messages_order: bool,
    pub show_warnings_if_errors_exist: bool,
    pub show_dependencies_warnings: bool,
    pub open_in_external_app: String,
    pub open_in_external_app_on_warnings: bool,
    pub file_filters: Vec<FileFilter>,
    pub help: bool,
    pub version: bool,
    pub keep_going: bool,
    pub json_message_format: bool,
    short_message_format: bool,
}

#[derive(Debug, PartialEq)]
struct ParsedSubcommand {
    subcommand: String,
    open_in_external_app_on_warnings: bool,
    remaining_args: Vec<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            cargo_args: Vec::new(),
            args_after_app_args_delimiter: Vec::new(),
            terminal_supports_colors: true,
            color: COLOR_AUTO.to_string(),
            limit_messages: 0,
            time_limit_after_error: Some(Duration::from_secs(1)),
            ascending_messages_order: false,
            show_warnings_if_errors_exist: false,
            show_dependencies_warnings: false,
            open_in_external_app: which(NVIM)
                .ok()
                .map(|_| "_cargo-limit-open-in-nvim")
                .unwrap_or_default()
                .to_owned(),
            open_in_external_app_on_warnings: false,
            file_filters: Vec::new(),
            help: false,
            version: false,
            keep_going: false,
            json_message_format: false,
            short_message_format: false,
        }
    }
}

impl Options {
    pub fn all_args(&self) -> impl Iterator<Item = String> {
        let delimiter = if self.args_after_app_args_delimiter.is_empty() {
            Either::Left(iter::empty())
        } else {
            Either::Right(iter::once(APP_ARGS_DELIMITER.to_owned()))
        };
        self.cargo_args
            .clone()
            .into_iter()
            .chain(delimiter)
            .chain(self.args_after_app_args_delimiter.clone())
    }

    pub fn matches_file_filter(&self, file_name: &str) -> bool {
        self.file_filters.is_empty() || self.file_filters.iter().any(|f| f.is_match(file_name))
    }

    pub fn from_os_env(current_exe: String, workspace_root: Option<&Path>) -> Result<Self> {
        Self::new()?.process_args(current_exe, env::args(), workspace_root)
    }

    fn new() -> Result<Self> {
        let mut result = Self {
            terminal_supports_colors: io::stderr().is_terminal(),
            ..Self::default()
        };

        {
            let mut seconds = result
                .time_limit_after_error
                .as_ref()
                .map(Duration::as_secs)
                .unwrap_or(0);
            Self::parse_var(env_vars::TIME_LIMIT, &mut seconds)?;

            let duration = Duration::from_secs(seconds);
            result.time_limit_after_error = if duration > Duration::from_secs(0) {
                Some(duration)
            } else {
                None
            };
        }

        Self::parse_var(env_vars::MSG_LIMIT, &mut result.limit_messages)?;
        Self::parse_var(env_vars::ASC, &mut result.ascending_messages_order)?;
        Self::parse_var(
            env_vars::FORCE_WARN,
            &mut result.show_warnings_if_errors_exist,
        )?;
        Self::parse_var(env_vars::DEPS_WARN, &mut result.show_dependencies_warnings)?;
        Self::parse_var(env_vars::EDITOR, &mut result.open_in_external_app)?;
        result.file_filters = Self::parse_env_filter(env::var(env_vars::FILTER).ok().as_deref())?;

        Ok(result)
    }

    fn parse_env_filter(value: Option<&str>) -> Result<Vec<FileFilter>> {
        match value {
            Some(filter) if !filter.is_empty() => {
                Ok(vec![FileFilter::new(filter).with_context(|| {
                    format!("invalid {} value", env_vars::FILTER)
                })?])
            },
            _ => Ok(Vec::new()),
        }
    }

    fn process_args(
        mut self,
        current_exe: String,
        args: impl Iterator<Item = String>,
        workspace_root: Option<&Path>,
    ) -> Result<Self> {
        let ParsedSubcommand {
            subcommand,
            open_in_external_app_on_warnings,
            remaining_args,
        } = ParsedSubcommand::parse(args, current_exe)?;
        self.open_in_external_app_on_warnings = open_in_external_app_on_warnings;

        let mut args = remaining_args.into_iter();
        self.cargo_args.push(subcommand.clone());

        let mut app_args_started = false;
        let mut args_before_app_args_delimiter = Vec::new();

        self.parse_options(
            &mut args,
            &mut args_before_app_args_delimiter,
            &mut app_args_started,
        )?;
        self.cargo_args.push(self.message_format().to_owned());
        self.cargo_args.extend(args_before_app_args_delimiter);

        let mut app_color_is_set = false;
        if app_args_started {
            self.process_args_after_app_args_delimiter(args, &mut app_color_is_set);
        }

        self.process_custom_runners(subcommand, app_color_is_set, workspace_root)?;

        Ok(self)
    }

    fn parse_options(
        &mut self,
        passed_args: &mut impl Iterator<Item = String>,
        args_before_app_args_delimiter: &mut Vec<String>,
        app_args_started: &mut bool,
    ) -> Result<()> {
        let mut unstable_flag_started = false;
        let mut cli_file_filters = Vec::new();
        while let Some(arg) = passed_args.next() {
            if arg == "-Z" {
                unstable_flag_started = true;
                args_before_app_args_delimiter.push(arg);
            } else if unstable_flag_started {
                if arg == "help" {
                    self.help = true;
                }
                args_before_app_args_delimiter.push(arg);
                unstable_flag_started = false;
            } else if arg == "-h" || arg == "--help" {
                self.help = true;
                args_before_app_args_delimiter.push(arg);
            } else if arg == "-V" || arg == "--version" {
                self.version = true;
                args_before_app_args_delimiter.push(arg);
            } else if arg == "--keep-going" {
                self.keep_going = true;
                self.time_limit_after_error = None;
                args_before_app_args_delimiter.push(arg);
            } else if arg == COLOR[..COLOR.len() - 1] {
                self.color = passed_args.next().context(
                    "the argument '--color <WHEN>' requires a value but none was supplied",
                )?;
                self.validate_color()?;
            } else if let Some(color_value) = arg.strip_prefix(COLOR) {
                self.color = color_value.to_owned();
                self.validate_color()?;
            } else if arg == MESSAGE_FORMAT[..MESSAGE_FORMAT.len() - 1] {
                let format = passed_args.next().context(
                    "the argument '--message-format <FMT>' requires a value but none was supplied",
                )?;
                Self::validate_message_format(&format)?;
                if format.starts_with(JSON_FORMAT) {
                    self.json_message_format = true;
                } else if format == SHORT_FORMAT {
                    self.short_message_format = true;
                }
            } else if let Some(format) = arg.strip_prefix(MESSAGE_FORMAT) {
                Self::validate_message_format(format)?;
                if format.starts_with(JSON_FORMAT) {
                    self.json_message_format = true;
                } else if format == SHORT_FORMAT {
                    self.short_message_format = true;
                }
            } else if arg == FILTER[..FILTER.len() - 1] {
                let filter = passed_args.next().context(
                    "the argument '--filter <REGEX>' requires a value but none was supplied",
                )?;
                cli_file_filters.push(FileFilter::new(&filter).with_context(|| {
                    format!("invalid {} regex '{filter}'", &FILTER[..FILTER.len() - 1])
                })?);
            } else if let Some(filter) = arg.strip_prefix(FILTER) {
                cli_file_filters.push(FileFilter::new(filter).with_context(|| {
                    format!("invalid {} regex '{filter}'", &FILTER[..FILTER.len() - 1])
                })?);
            } else if arg == APP_ARGS_DELIMITER {
                *app_args_started = true;
                break;
            } else {
                args_before_app_args_delimiter.push(arg);
            }
        }

        if !cli_file_filters.is_empty() {
            self.file_filters = cli_file_filters;
        }

        Ok(())
    }

    fn message_format(&self) -> &str {
        if self.short_message_format {
            MESSAGE_FORMAT_JSON_SHORT
        } else if self.json_message_format {
            MESSAGE_FORMAT_JSON
        } else if self.color == COLOR_AUTO {
            if self.terminal_supports_colors {
                MESSAGE_FORMAT_JSON_WITH_COLORS
            } else {
                MESSAGE_FORMAT_JSON
            }
        } else if self.color == COLOR_ALWAYS {
            MESSAGE_FORMAT_JSON_WITH_COLORS
        } else if self.color == COLOR_NEVER {
            MESSAGE_FORMAT_JSON
        } else {
            unreachable!()
        }
    }

    fn process_custom_runners(
        &mut self,
        subcommand: String,
        app_color_is_set: bool,
        workspace_root: Option<&Path>,
    ) -> Result<()> {
        let is_test = subcommand == "test";
        let is_bench = subcommand == "bench";
        let command_supports_color_arg = is_test || is_bench;
        if command_supports_color_arg
            && !app_color_is_set
            && self.terminal_supports_colors
            && let Some(workspace_root) = workspace_root
        {
            let cargo_toml = CargoToml::parse(workspace_root)?;
            let all_items_have_harness = if is_test {
                cargo_toml.all_tests_have_harness()
            } else if is_bench {
                cargo_toml.all_benchmarks_have_harness()
            } else {
                unreachable!()
            };
            if all_items_have_harness {
                // Workaround for apps that can't understand that terminal supports colors.
                // To fix that properly we need to run apps in pty.
                // https://github.com/cargo-limit/cargo-limit/issues/4#issuecomment-833692334
                self.add_color_arg(COLOR_ALWAYS);
            }
        }
        Ok(())
    }

    fn process_args_after_app_args_delimiter(
        &mut self,
        passed_args: impl Iterator<Item = String>,
        app_color_is_set: &mut bool,
    ) {
        for arg in passed_args {
            if arg == COLOR[..COLOR.len() - 1] || arg.starts_with(COLOR) {
                *app_color_is_set = true;
            }
            self.args_after_app_args_delimiter.push(arg);
        }
    }

    fn parse_var<T: FromStr>(key: &str, value: &mut T) -> Result<()>
    where
        <T as FromStr>::Err: std::error::Error + Sync + Send + 'static,
    {
        if let Ok(new_value) = env::var(key) {
            *value = new_value
                .parse()
                .with_context(|| format!("invalid {key} value"))?;
        }
        Ok(())
    }

    fn validate_color(&self) -> Result<()> {
        if !VALID_COLORS.contains(&self.color.as_str()) {
            return Err(format_err!(
                "argument for {} must be {} (was {})",
                &COLOR[..COLOR.len() - 1],
                VALID_COLORS.join(", "),
                self.color
            ));
        }
        Ok(())
    }

    fn validate_message_format(format: &str) -> Result<()> {
        if !VALID_MESSAGE_FORMATS.contains(&format) {
            return Err(format_err!(
                "argument for {} must be {} (was {format})",
                &MESSAGE_FORMAT[..MESSAGE_FORMAT.len() - 1],
                VALID_MESSAGE_FORMATS.join(", "),
            ));
        }
        Ok(())
    }

    fn add_color_arg(&mut self, value: &str) {
        self.args_after_app_args_delimiter
            .push(format!("{COLOR}{value}"));
    }
}

impl ParsedSubcommand {
    fn parse(args: impl Iterator<Item = String>, current_exe: String) -> Result<Self> {
        let current_exe = current_exe.to_lowercase();
        let (_, subcommand) = current_exe
            .split_once(EXECUTABLE_PREFIX)
            .context("invalid arguments")?;
        let (open_in_external_app_on_warnings, subcommand) = if subcommand.starts_with('l') {
            let (_, subcommand) = subcommand.split_once('l').context("invalid arguments")?;
            (true, subcommand)
        } else {
            (false, subcommand)
        };

        let mut peekable_args = args.peekable();
        loop {
            let arg = peekable_args.peek();
            let executable = arg
                .and_then(|arg| Path::new(arg).file_stem())
                .map(|i| i.to_string_lossy());
            if let Some(executable) = executable {
                if executable == CARGO_EXECUTABLE
                    || executable == current_exe
                    || executable == format!("l{subcommand}")
                    || executable == format!("ll{subcommand}")
                {
                    let _ = peekable_args.next();
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        Ok(Self {
            subcommand: subcommand.to_owned(),
            open_in_external_app_on_warnings,
            remaining_args: peekable_args.collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    const STUB_MINIMAL: &str = "minimal";
    const STUB_CUSTOM_TEST_RUNNER: &str = "custom_test_runner";
    const STUB_CUSTOM_BENCH_RUNNER: &str = "custom_bench_runner";

    #[test]
    fn smoke() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-lrun", "--", "app-argument"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["app-argument"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-vvv", "--", "-c", "app-config.yml"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-vvv",
            ],
            vec!["-c", "app-config.yml"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-p=app", "--", "-c", "app-config.yml"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-p=app",
            ],
            vec!["-c", "app-config.yml"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-p", "app", "--", "-c", "app-config.yml"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-p",
                "app",
            ],
            vec!["-c", "app-config.yml"],
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-lclippy", "--help"],
            vec![
                "clippy",
                "--message-format=json-diagnostic-rendered-ansi",
                "--help",
            ],
            vec![],
            Options {
                help: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-lclippy", "--version"],
            vec![
                "clippy",
                "--message-format=json-diagnostic-rendered-ansi",
                "--version",
            ],
            vec![],
            Options {
                version: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-lclippy", "-V"],
            vec![
                "clippy",
                "--message-format=json-diagnostic-rendered-ansi",
                "-V",
            ],
            vec![],
            Options {
                version: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-ltest", "--", "--help"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--help", "--color=always"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--verbose"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "--verbose",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-v"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-v",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-vv"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-vv",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-v", "-v"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-v",
                "-v",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-v", "-v", "app-arg"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-v",
                "-v",
                "app-arg",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_options(
            vec![
                "cargo-lrun",
                "-v",
                "--message-format=short",
                "-v",
                "app-arg",
            ],
            vec![
                "run",
                "--message-format=json-diagnostic-short",
                "-v",
                "-v",
                "app-arg",
            ],
            vec![],
            Options {
                short_message_format: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec![
                "cargo-lrun",
                "-v",
                "--message-format",
                "short",
                "-v",
                "app-arg",
            ],
            vec![
                "run",
                "--message-format=json-diagnostic-short",
                "-v",
                "-v",
                "app-arg",
            ],
            vec![],
            Options {
                short_message_format: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec![
                "cargo-lrun",
                "-v",
                "-v",
                "--message-format=human",
                "app-arg",
            ],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-v",
                "-v",
                "app-arg",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-lrun", "-v", "-v", "--message-format=json", "app-arg"],
            vec!["run", "--message-format=json", "-v", "-v", "app-arg"],
            vec![],
            Options {
                json_message_format: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-llrun"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec![],
            Options {
                open_in_external_app_on_warnings: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn weird_args() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-lrun", "app-arg"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "app-arg",
            ],
            vec![],
            STUB_MINIMAL,
        )?;
        assert_cargo_args(
            vec!["cargo-lrun", "-v", "-v", "-v", "app-arg"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-v",
                "-v",
                "-v",
                "app-arg",
            ],
            vec![],
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn test_with_message_format() -> Result<()> {
        assert_options(
            vec!["cargo-ltest", "--message-format=json"],
            vec!["test", "--message-format=json"],
            vec!["--color=always"],
            Options {
                json_message_format: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-ltest", "--message-format=short"],
            vec!["test", "--message-format=json-diagnostic-short"],
            vec!["--color=always"],
            Options {
                short_message_format: true,
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn run_with_color_args() -> Result<()> {
        assert_options(
            vec!["cargo-lrun", "--color=always"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec![],
            Options {
                color: COLOR_ALWAYS.to_string(),
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec!["cargo-lrun", "--color=never"],
            vec!["run", "--message-format=json"],
            vec![],
            Options {
                color: COLOR_NEVER.to_string(),
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--", "--color=always"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--color=always"],
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn colored_testing_and_compiling_1() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-ltest"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--color=always"],
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn colored_testing_and_compiling_2() -> Result<()> {
        assert_options(
            vec!["cargo-ltest", "--color=always"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--color=always"],
            Options {
                color: COLOR_ALWAYS.to_string(),
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn colored_testing_and_compiling_3() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-ltest", "--", "--color=always"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--color=always"],
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn colored_testing_and_monochrome_compiling() -> Result<()> {
        assert_options(
            vec!["cargo-ltest", "--color=never"],
            vec!["test", "--message-format=json"],
            vec!["--color=always"],
            Options {
                color: COLOR_NEVER.to_string(),
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn monochrome_testing_and_colored_compiling() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-ltest", "--", "--color=never"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--color=never"],
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn monochrome() -> Result<()> {
        assert_options(
            vec!["cargo-ltest", "--color", "never", "--", "--color=never"],
            vec!["test", "--message-format=json"],
            vec!["--color=never"],
            Options {
                color: COLOR_NEVER.to_string(),
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;
        Ok(())
    }

    #[test]
    fn custom_runners_should_not_have_color_args() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-ltest"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec![],
            STUB_CUSTOM_TEST_RUNNER,
        )?;

        assert_cargo_args(
            vec!["cargo-ltest", "--", "--runner-arg"],
            vec!["test", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--runner-arg"],
            STUB_CUSTOM_TEST_RUNNER,
        )?;

        assert_cargo_args(
            vec!["cargo-lbench"],
            vec!["bench", "--message-format=json-diagnostic-rendered-ansi"],
            vec![],
            STUB_CUSTOM_BENCH_RUNNER,
        )?;

        assert_options(
            vec!["cargo-lbench", "--help"],
            vec![
                "bench",
                "--message-format=json-diagnostic-rendered-ansi",
                "--help",
            ],
            vec![],
            Options {
                help: true,
                ..Options::default()
            },
            STUB_CUSTOM_BENCH_RUNNER,
        )?;

        Ok(())
    }

    #[test]
    fn double_two_dashes() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-lrun", "--", "--"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--", "--", "1"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--", "1"],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--", "-", "1", "2", "3"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["-", "1", "2", "3"],
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn app_args_without_two_dashes_splitter() -> Result<()> {
        assert_cargo_args(
            vec!["cargo-lrun", "app-argument"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "app-argument",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi", "-"],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "1", "2", "3"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "1",
                "2",
                "3",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "-", "1", "2", "3"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "-",
                "1",
                "2",
                "3",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--verbose", "app-argument"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "--verbose",
                "app-argument",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--bin", "app", "app-argument"],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "--bin",
                "app",
                "app-argument",
            ],
            vec![],
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec![
                "cargo-lrun",
                "--example",
                "example-app",
                "--",
                "app-argument",
            ],
            vec![
                "run",
                "--message-format=json-diagnostic-rendered-ansi",
                "--example",
                "example-app",
            ],
            vec!["app-argument"],
            STUB_MINIMAL,
        )?;

        Ok(())
    }

    #[test]
    fn parse_subcommand() -> Result<()> {
        assert_parse_subcommand(vec!["cargo-lrun"], "run", vec![])?;
        assert_parse_subcommand(vec!["cargo-lrun.exe"], "run", vec![])?;
        assert_parse_subcommand(vec!["CARGO-LRUN.EXE"], "run", vec![])?;
        assert_parse_subcommand(
            vec!["cargo-lrun", "app-arg-1", "app-arg-2"],
            "run",
            vec!["app-arg-1", "app-arg-2"],
        )?;
        assert_parse_subcommand(
            vec!["relative/path/to/cargo-lrun", "app-arg"],
            "run",
            vec!["app-arg"],
        )?;
        assert_parse_subcommand(
            vec!["/full/path/to/cargo-lrun", "app-arg"],
            "run",
            vec!["app-arg"],
        )?;

        assert_parse_subcommand(
            vec!["cargo-lrun", "cargo-lrun", "app-arg"],
            "run",
            vec!["app-arg"],
        )?;

        assert_parse_subcommand(
            vec!["cargo-lrun", "cargo-lrun", "cargo-lrun", "app-arg"],
            "run",
            vec!["app-arg"],
        )?;

        assert_parse_subcommand(
            vec!["cargo-lrun", "cargo-ltest", "app-arg"],
            "run",
            vec!["cargo-ltest", "app-arg"],
        )?;

        Ok(())
    }

    #[test]
    fn filter_args() -> Result<()> {
        assert_options(
            vec!["cargo-lcheck", "--filter", r"^src/foo\.rs$"],
            vec!["check", "--message-format=json-diagnostic-rendered-ansi"],
            vec![],
            Options {
                file_filters: vec![FileFilter::new(r"^src/foo\.rs$")?],
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_options(
            vec![
                "cargo-lcheck",
                r"--filter=^src/foo\.rs$",
                "--filter",
                r"bar\.rs$",
                "--all-targets",
            ],
            vec![
                "check",
                "--message-format=json-diagnostic-rendered-ansi",
                "--all-targets",
            ],
            vec![],
            Options {
                file_filters: vec![
                    FileFilter::new(r"^src/foo\.rs$")?,
                    FileFilter::new(r"bar\.rs$")?,
                ],
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        assert_cargo_args(
            vec!["cargo-lrun", "--", "--filter", "app-arg"],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--filter", "app-arg"],
            STUB_MINIMAL,
        )?;

        assert_options(
            vec![
                "cargo-lrun",
                "--filter",
                "src/main",
                "--",
                "--filter",
                "app-arg",
            ],
            vec!["run", "--message-format=json-diagnostic-rendered-ansi"],
            vec!["--filter", "app-arg"],
            Options {
                file_filters: vec![FileFilter::new("src/main")?],
                ..Options::default()
            },
            STUB_MINIMAL,
        )?;

        let missing_value = Options::default()
            .process_args(
                "cargo-lcheck".to_owned(),
                to_string(vec!["cargo-lcheck", "--filter"]),
                Some(&Path::new("tests/stubs").join(STUB_MINIMAL)),
            )
            .unwrap_err();
        assert!(missing_value.to_string().contains("--filter <REGEX>"));

        let invalid_separate = Options::default()
            .process_args(
                "cargo-lcheck".to_owned(),
                to_string(vec!["cargo-lcheck", "--filter", "[unclosed"]),
                Some(&Path::new("tests/stubs").join(STUB_MINIMAL)),
            )
            .unwrap_err();
        assert!(invalid_separate.to_string().contains("invalid --filter"));

        let invalid_equals = Options::default()
            .process_args(
                "cargo-lcheck".to_owned(),
                to_string(vec!["cargo-lcheck", "--filter=[unclosed"]),
                Some(&Path::new("tests/stubs").join(STUB_MINIMAL)),
            )
            .unwrap_err();
        assert!(invalid_equals.to_string().contains("invalid --filter"));

        Ok(())
    }

    #[test]
    fn filter_env_and_override() -> Result<()> {
        assert_eq!(Options::parse_env_filter(None)?, vec![]);
        assert_eq!(Options::parse_env_filter(Some(""))?, vec![]);
        assert_eq!(
            Options::parse_env_filter(Some("src/foo"))?,
            vec![FileFilter::new("src/foo")?]
        );
        let invalid_env = Options::parse_env_filter(Some("[unclosed")).unwrap_err();
        assert!(invalid_env.to_string().contains(env_vars::FILTER));

        let stub = Path::new("tests/stubs").join(STUB_MINIMAL);

        let preserved = Options {
            file_filters: vec![FileFilter::new("from_env")?],
            ..Options::default()
        }
        .process_args(
            "cargo-lcheck".to_owned(),
            to_string(vec!["cargo-lcheck"]),
            Some(&stub),
        )?;
        assert_eq!(preserved.file_filters, vec![FileFilter::new("from_env")?]);

        let overridden = Options {
            file_filters: vec![FileFilter::new("from_env")?],
            ..Options::default()
        }
        .process_args(
            "cargo-lcheck".to_owned(),
            to_string(vec!["cargo-lcheck", "--filter", "from_cli"]),
            Some(&stub),
        )?;
        assert_eq!(overridden.file_filters, vec![FileFilter::new("from_cli")?]);

        Ok(())
    }

    #[test]
    fn matches_file_filter() -> Result<()> {
        let empty = Options::default();
        assert!(empty.matches_file_filter("src/anything.rs"));

        let filtered = Options {
            file_filters: vec![
                FileFilter::new(r"^src/api/")?,
                FileFilter::new(r"options\.rs$")?,
            ],
            ..Options::default()
        };
        assert!(filtered.matches_file_filter("src/api/routes.rs"));
        assert!(filtered.matches_file_filter("src/options.rs"));
        assert!(!filtered.matches_file_filter("src/messages.rs"));
        assert!(!filtered.matches_file_filter("tests/api/routes.rs"));

        Ok(())
    }

    fn assert_cargo_args(
        input: Vec<&str>,
        expected_cargo_args: Vec<&str>,
        expected_args_after_app_args_delimiter: Vec<&str>,
        stub: &str,
    ) -> Result<()> {
        assert_options(
            input,
            expected_cargo_args,
            expected_args_after_app_args_delimiter,
            Default::default(),
            stub,
        )
    }

    fn assert_options(
        input: Vec<&str>,
        expected_cargo_args: Vec<&str>,
        expected_args_after_app_args_delimiter: Vec<&str>,
        expected_options: Options,
        stub: &str,
    ) -> Result<()> {
        let options = Options::default().process_args(
            input[0].to_owned(),
            to_string(input),
            Some(&Path::new("tests/stubs").join(Path::new(stub))),
        )?;

        let expected = Options {
            cargo_args: to_string(expected_cargo_args).collect(),
            args_after_app_args_delimiter: to_string(expected_args_after_app_args_delimiter)
                .collect(),
            ..expected_options
        };

        assert_eq!(options, expected);
        Ok(())
    }

    fn assert_parse_subcommand(
        input: Vec<&str>,
        expected_subcommand: &str,
        expected_remaining_args: Vec<&str>,
    ) -> Result<()> {
        let subcommand = Path::new(input[0])
            .file_stem()
            .expect("invalid subcommand")
            .to_string_lossy()
            .to_string();
        let mut args = to_string(input.into_iter().skip(1));
        let expected_remaining_args = to_string(expected_remaining_args).collect();
        assert_eq!(
            ParsedSubcommand::parse(&mut args, subcommand)?,
            ParsedSubcommand {
                subcommand: expected_subcommand.to_owned(),
                open_in_external_app_on_warnings: false,
                remaining_args: expected_remaining_args,
            }
        );
        Ok(())
    }

    fn to_string<'item>(
        iter: impl IntoIterator<Item = &'item str> + 'item,
    ) -> impl Iterator<Item = String> + 'item {
        iter.into_iter().map(|i| i.to_owned())
    }
}
