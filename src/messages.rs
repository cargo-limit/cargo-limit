use crate::{io::Buffers, models::Location, options::Options, process};
use anyhow::Result;
use cargo_metadata::{
    CompilerMessage, Message,
    diagnostic::{
        DiagnosticLevel, DiagnosticSpan, DiagnosticSpanBuilder, DiagnosticSpanLineBuilder,
    },
};
use itertools::{Either, Itertools};
use process::CargoProcess;
use std::{iter::empty, path::Path};

#[derive(Default, Debug)]
pub struct Messages {
    internal_compiler_errors: Vec<CompilerMessage>,
    errors: Vec<CompilerMessage>,
    non_errors: Vec<CompilerMessage>,
    build_failed: bool,
    pub child_killed: bool,
}

struct FilteredAndOrderedMessages {
    errors: Vec<(CompilerMessage, Location)>,
    warnings: Vec<(CompilerMessage, Location)>,
}

struct TransformedMessages {
    messages: Vec<Message>,
    locations_in_consistent_order: Vec<Location>,
}

#[derive(Clone, PartialEq, PartialOrd, Ord, Eq, Hash)]
struct SpanKey {
    file_name: String,
    line: usize,
    column: usize,
}

pub fn transform_and_process_messages(
    buffers: &mut Buffers,
    messages: Messages,
    options: &Options,
    workspace_root: Option<&Path>,
    mut process: impl FnMut(&mut Buffers, Vec<Message>, Vec<Location>, &Path) -> Result<()>,
) -> Result<()> {
    if let Some(workspace_root) = workspace_root {
        let TransformedMessages {
            messages,
            locations_in_consistent_order,
        } = TransformedMessages::transform(messages, options, workspace_root)?;
        process(
            buffers,
            messages,
            locations_in_consistent_order,
            workspace_root,
        )?;
    }
    Ok(())
}

impl Messages {
    pub fn parse_with_timeout_on_error(
        buffers: &mut Buffers,
        cargo_process: Option<&CargoProcess>,
        options: &Options,
        workspace_root: Option<&Path>,
    ) -> Result<Self> {
        let mut result = Messages::default();
        if options.help || options.version {
            return Ok(result);
        }

        let mut has_matching_errors = false;
        for message in buffers.map_child_stdout_reader(Message::parse_stream) {
            match message? {
                Message::CompilerMessage(compiler_message) => {
                    let is_error = matches!(
                        compiler_message.message.level,
                        DiagnosticLevel::Ice | DiagnosticLevel::Error
                    );
                    if is_error && !has_matching_errors {
                        has_matching_errors = options.file_filters.is_empty()
                            || primary_span(&compiler_message, workspace_root).is_some_and(
                                |(_, span)| matches_file_filter(&span, options, workspace_root),
                            );
                    }
                    match compiler_message.message.level {
                        DiagnosticLevel::Ice => {
                            result.internal_compiler_errors.push(compiler_message)
                        },
                        DiagnosticLevel::Error => result.errors.push(compiler_message),
                        _ => result.non_errors.push(compiler_message),
                    }
                },
                Message::BuildFinished(build) => {
                    result.build_failed = !build.success;
                    break;
                },
                _ => (),
            }

            if let Some(cargo_process) = cargo_process
                && has_matching_errors
                && let Some(time_limit) = options.time_limit_after_error
            {
                cargo_process.kill_after_timeout(time_limit);
            }
        }

        result.child_killed = if let Some(cargo_process) = cargo_process {
            cargo_process.wait_if_killing_is_in_progress() == process::State::NotRunning
        } else {
            false
        };

        Ok(result)
    }

    pub fn merge(&mut self, other: Self) {
        self.internal_compiler_errors
            .extend(other.internal_compiler_errors);
        self.errors.extend(other.errors);
        self.non_errors.extend(other.non_errors);
        self.build_failed |= other.build_failed;
        self.child_killed |= other.child_killed;
    }
}

impl FilteredAndOrderedMessages {
    fn filter(messages: Messages, options: &Options, workspace_root: &Path) -> Self {
        let non_errors = if messages.build_failed
            && messages.internal_compiler_errors.is_empty()
            && messages.errors.is_empty()
            && !options.show_warnings_if_errors_exist
        {
            // A build can fail without any compiler error, e.g. in a build script.
            // Cargo reports it directly to stderr, so warnings must not bury it.
            Either::Left(empty())
        } else {
            Either::Right(messages.non_errors.into_iter())
        };

        let warnings = if options.show_dependencies_warnings {
            Either::Left(non_errors)
        } else {
            Either::Right(non_errors.filter(|i| i.target.src_path.starts_with(workspace_root)))
        };
        let warnings = Self::filter_and_order_messages(warnings, options, workspace_root);

        let errors = messages
            .internal_compiler_errors
            .into_iter()
            .chain(messages.errors);
        let errors = Self::filter_and_order_messages(errors, options, workspace_root);

        Self { errors, warnings }
    }

    fn filter_and_order_messages(
        messages: impl IntoIterator<Item = CompilerMessage>,
        options: &Options,
        workspace_root: &Path,
    ) -> Vec<(CompilerMessage, Location)> {
        messages
            .into_iter()
            .flat_map(|i| {
                let (key, span) = primary_span(&i, Some(workspace_root))?;
                matches_file_filter(&span, options, Some(workspace_root)).then_some((key, span, i))
            })
            .sorted_by_key(|(key, span, message)| {
                let is_dependency = !message.target.src_path.starts_with(workspace_root);
                let is_relative = Path::new(&span.file_name).is_relative();
                (is_dependency, is_relative, key.clone())
            })
            .unique_by(|(key, _, _)| key.clone())
            .map(|(_, span, message)| {
                let location = Location::new(span, &message.message, workspace_root);
                (message, location)
            })
            .collect()
    }

    fn find_leaf_project_expansion(mut span: DiagnosticSpan) -> DiagnosticSpan {
        while let Some(expansion) = span.expansion {
            span = expansion.span;
        }
        span
    }
}

fn primary_span(
    message: &CompilerMessage,
    workspace_root: Option<&Path>,
) -> Option<(SpanKey, DiagnosticSpan)> {
    if message.message.level == DiagnosticLevel::Error && message.message.spans.is_empty() {
        parse_incomplete_message(message, workspace_root?).ok()
    } else {
        message
            .message
            .spans
            .iter()
            .filter(|span| span.is_primary)
            .cloned()
            .map(|span| {
                let leaf = FilteredAndOrderedMessages::find_leaf_project_expansion(span);
                (SpanKey::new(&leaf), leaf)
            })
            .min_by_key(|(key, _)| key.clone())
    }
}

fn matches_file_filter(
    span: &DiagnosticSpan,
    options: &Options,
    workspace_root: Option<&Path>,
) -> bool {
    if options.file_filters.is_empty() {
        return true;
    }
    let file_name = workspace_root
        .and_then(|root| Path::new(&span.file_name).strip_prefix(root).ok())
        .and_then(|relative| relative.to_str())
        .unwrap_or(&span.file_name);
    options.matches_file_filter(file_name)
}

fn parse_incomplete_message(
    i: &CompilerMessage,
    workspace_root: &Path,
) -> Result<(SpanKey, DiagnosticSpan)> {
    let is_project_file = i.target.src_path.starts_with(workspace_root);
    let path = if is_project_file {
        i.target.src_path.strip_prefix(workspace_root)?.to_string()
    } else {
        i.target.src_path.to_string()
    };

    let line = i
        .message
        .children
        .iter()
        .find(|child| child.message.starts_with("rust-lld: error:"))
        .and_then(|child| child.message.rsplit_once(&format!("({path}:")))
        .and_then(|(_, end)| end.split_once(")\n"))
        .and_then(|(line, _)| line.parse().ok())
        .unwrap_or(1usize);

    let ignored_span_values = DiagnosticSpanBuilder::default()
        .byte_start(0u32)
        .byte_end(0u32)
        .line_end(0usize)
        .column_end(0usize)
        .is_primary(true)
        .label(None)
        .suggested_replacement(None)
        .suggestion_applicability(None)
        .expansion(None);
    let ignored_line_values = DiagnosticSpanLineBuilder::default()
        .highlight_start(0usize)
        .highlight_end(0usize);

    let span = ignored_span_values
        .file_name(path)
        .column_start(1usize)
        .line_start(line)
        .text(vec![ignored_line_values.text(&i.message.message).build()?])
        .build()?;

    Ok((SpanKey::new(&span), span))
}

impl TransformedMessages {
    fn transform(
        messages: Messages,
        options: &Options,
        workspace_root: &Path,
    ) -> Result<TransformedMessages> {
        let FilteredAndOrderedMessages { errors, warnings } =
            FilteredAndOrderedMessages::filter(messages, options, workspace_root);
        let has_errors = !errors.is_empty();

        let errors = errors.into_iter();
        let warnings = warnings.into_iter();
        let messages = if options.show_warnings_if_errors_exist {
            Either::Left(errors.chain(warnings))
        } else {
            Either::Right(if has_errors {
                Either::Left(errors)
            } else {
                Either::Right(warnings)
            })
        };

        let limit_messages = options.limit_messages;
        let no_limit = limit_messages == 0;
        let (messages, locations): (Vec<_>, Vec<_>) = {
            if no_limit {
                Either::Left(messages)
            } else {
                Either::Right(messages.take(limit_messages))
            }
        }
        .unzip();

        let locations_in_consistent_order = locations
            .into_iter()
            .filter(|i| {
                if options.open_in_external_app_on_warnings {
                    true
                } else {
                    matches!(i.level, DiagnosticLevel::Error | DiagnosticLevel::Ice)
                }
            })
            .collect();

        let messages = messages.into_iter();
        let messages = {
            if options.ascending_messages_order {
                Either::Left(messages)
            } else {
                Either::Right(messages.rev())
            }
        }
        .map(Message::CompilerMessage)
        .collect();

        Ok(Self {
            messages,
            locations_in_consistent_order,
        })
    }
}

impl SpanKey {
    fn new(span: &DiagnosticSpan) -> Self {
        Self {
            file_name: span.file_name.clone(),
            line: span.line_start,
            column: span.column_start,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::FileFilter;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    fn make_compiler_message(
        workspace_root: &Path,
        file_name: &str,
        line: usize,
        level: &str,
        text: &str,
    ) -> CompilerMessage {
        let src_path = workspace_root.join("src/lib.rs");
        serde_json::from_value(serde_json::json!({
            "package_id": "test 0.1.0 (path+file:///workspace)",
            "manifest_path": workspace_root.join("Cargo.toml"),
            "target": {
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": "test",
                "src_path": src_path,
                "edition": "2024",
                "doc": true,
                "doctest": true,
                "test": true
            },
            "message": {
                "rendered": text,
                "message": text,
                "code": null,
                "level": level,
                "spans": [{
                    "file_name": file_name,
                    "byte_start": 0,
                    "byte_end": 1,
                    "line_start": line,
                    "line_end": line,
                    "column_start": 1,
                    "column_end": 2,
                    "is_primary": true,
                    "text": [],
                    "label": null,
                    "suggested_replacement": null,
                    "suggestion_applicability": null,
                    "expansion": null
                }],
                "children": []
            }
        }))
        .expect("valid compiler message")
    }

    #[test]
    fn filters_errors_warnings_and_locations_by_regex() -> Result<()> {
        let workspace_root = Path::new("/tmp/my-workspace");
        let messages = Messages {
            errors: vec![
                make_compiler_message(workspace_root, "src/foo.rs", 10, "error", "err foo"),
                make_compiler_message(workspace_root, "src/bar.rs", 20, "error", "err bar"),
                make_compiler_message(workspace_root, "src/baz.rs", 30, "error", "err baz"),
            ],
            non_errors: vec![
                make_compiler_message(workspace_root, "src/foo.rs", 5, "warning", "warn foo"),
                make_compiler_message(workspace_root, "src/bar.rs", 15, "warning", "warn bar"),
            ],
            ..Messages::default()
        };

        let mut options = Options::default();
        options.file_filters = vec![
            FileFilter::new(r"^src/foo\.rs$")?,
            FileFilter::new(r"baz\.rs$")?,
        ];
        options.show_warnings_if_errors_exist = true;
        options.open_in_external_app_on_warnings = true;
        options.ascending_messages_order = true;

        let transformed = TransformedMessages::transform(messages, &options, workspace_root)?;
        let paths: Vec<PathBuf> = transformed
            .locations_in_consistent_order
            .into_iter()
            .map(|loc| loc.path)
            .collect();

        assert_eq!(transformed.messages.len(), 3);
        assert_eq!(
            paths,
            vec![
                workspace_root.join("src/baz.rs"),
                workspace_root.join("src/foo.rs"),
                workspace_root.join("src/foo.rs"),
            ]
        );
        Ok(())
    }

    #[test]
    fn filtered_out_errors_do_not_hide_matching_warnings() -> Result<()> {
        let workspace_root = Path::new("/tmp/my-workspace");
        let messages = Messages {
            errors: vec![make_compiler_message(
                workspace_root,
                "src/other.rs",
                10,
                "error",
                "err other",
            )],
            non_errors: vec![make_compiler_message(
                workspace_root,
                "src/target.rs",
                5,
                "warning",
                "warn target",
            )],
            ..Messages::default()
        };

        let mut options = Options::default();
        options.file_filters = vec![FileFilter::new("target")?];
        options.show_warnings_if_errors_exist = false;
        options.open_in_external_app_on_warnings = true;

        let transformed = TransformedMessages::transform(messages, &options, workspace_root)?;
        assert_eq!(transformed.messages.len(), 1);
        assert_eq!(transformed.locations_in_consistent_order.len(), 1);
        assert_eq!(
            transformed.locations_in_consistent_order[0].path,
            workspace_root.join("src/target.rs")
        );
        Ok(())
    }

    #[test]
    fn strips_workspace_root_before_matching_absolute_spans() -> Result<()> {
        let workspace_root = Path::new("/tmp/secret-workspace");
        let messages = Messages {
            errors: vec![
                make_compiler_message(
                    workspace_root,
                    "/tmp/secret-workspace/src/foo.rs",
                    1,
                    "error",
                    "err foo",
                ),
                make_compiler_message(
                    workspace_root,
                    "/tmp/secret-workspace/src/bar.rs",
                    2,
                    "error",
                    "err bar",
                ),
            ],
            ..Messages::default()
        };

        let mut anchored_options = Options::default();
        anchored_options.file_filters = vec![FileFilter::new(r"^src/foo\.rs$")?];
        let transformed =
            TransformedMessages::transform(messages, &anchored_options, workspace_root)?;
        assert_eq!(transformed.messages.len(), 1);
        assert_eq!(
            transformed.locations_in_consistent_order[0].path,
            workspace_root.join("src/foo.rs")
        );

        let messages = Messages {
            errors: vec![make_compiler_message(
                workspace_root,
                "/tmp/secret-workspace/src/bar.rs",
                2,
                "error",
                "err bar",
            )],
            ..Messages::default()
        };
        let mut workspace_name_filter = Options::default();
        workspace_name_filter.file_filters = vec![FileFilter::new("secret-workspace")?];
        let transformed =
            TransformedMessages::transform(messages, &workspace_name_filter, workspace_root)?;
        assert!(transformed.messages.is_empty());
        Ok(())
    }

    #[test]
    fn msg_limit_applies_after_file_filter() -> Result<()> {
        let workspace_root = Path::new("/tmp/my-workspace");
        let messages = Messages {
            errors: vec![
                make_compiler_message(workspace_root, "src/a.rs", 1, "error", "err a"),
                make_compiler_message(workspace_root, "src/b.rs", 2, "error", "err b"),
                make_compiler_message(workspace_root, "src/c.rs", 3, "error", "err c"),
            ],
            ..Messages::default()
        };

        let mut options = Options::default();
        options.file_filters = vec![FileFilter::new(r"c\.rs$")?];
        options.limit_messages = 1;

        let transformed = TransformedMessages::transform(messages, &options, workspace_root)?;
        assert_eq!(transformed.messages.len(), 1);
        assert_eq!(
            transformed.locations_in_consistent_order[0].path,
            workspace_root.join("src/c.rs")
        );
        Ok(())
    }
}
