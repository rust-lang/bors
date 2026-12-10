//! Defines parsers for bors commands.

mod change_queue_state;

use crate::bors::command::parser::change_queue_state::{
    parse_priority_value, parser_change_queue_state,
};
use crate::bors::command::{BorsCommand, CommandPrefix, DelegateCommand, Delegatee, Parent};
use crate::database::DelegatedPermission;
use crate::github::CommitSha;
use pulldown_cmark::{Event, Parser, Tag, TagEnd, TextMergeStream};
use std::collections::HashSet;
use std::str::FromStr;

#[derive(Debug, PartialEq)]
pub enum CommandParseError {
    MissingCommand,
    UnknownCommand(String),
    MissingArgValue { arg: String },
    UnknownArg { arg: String, did_you_mean: String },
    DuplicateArg(String),
    ValidationError(String),
    UnclosedQuote,
}

/// Part of a command, either a bare string like `try` or a key value like `parent=<sha>`.
#[derive(Debug, PartialEq, Copy, Clone)]
enum CommandPart<'a> {
    Bare(&'a str),
    KeyValue { key: &'a str, value: &'a str },
}

impl<'a> CommandPart<'a> {
    fn as_key(&self) -> &'a str {
        match self {
            CommandPart::Bare(item) => item,
            CommandPart::KeyValue { key, value: _ } => key,
        }
    }
}

pub struct CommandParser {
    prefix: CommandPrefix,
    parsers: Vec<ParserFn>,
}

impl CommandParser {
    pub fn new(prefix: CommandPrefix) -> Self {
        Self {
            prefix,
            parsers: DEFAULT_PARSERS.to_vec(),
        }
    }

    /// Prefix of the bot, used to invoke commands from PR comments.
    /// For example `@bors`.
    pub fn prefix(&self) -> &CommandPrefix {
        &self.prefix
    }

    /// Parses bors commands from the given string.
    ///
    /// Assumes that each command spans at most one line and that there are not more commands on
    /// each line.
    pub fn parse_commands(&self, text: &str) -> Vec<Result<BorsCommand, CommandParseError>> {
        let segments = extract_text_from_markdown(text);
        segments
            .lines()
            .filter_map(|line| match line.find(self.prefix.as_ref()) {
                Some(index) => {
                    let input = &line[index + self.prefix.as_ref().len()..];
                    parse_command(input, &self.parsers)
                }
                None => None,
            })
            .collect()
    }
}

/// Extract text segments from a Markdown `text`.
fn extract_text_from_markdown(text: &str) -> String {
    let md_parser = TextMergeStream::new(Parser::new(text));
    let mut stack = vec![];
    let mut cleaned_text = String::new();

    for event in md_parser.into_iter() {
        match event {
            Event::Text(text) | Event::Html(text) if stack.is_empty() => {
                // Only consider commands in raw text outside of wrapping elements
                cleaned_text.push_str(&text);
            }
            Event::SoftBreak | Event::HardBreak | Event::End(TagEnd::Paragraph) => {
                cleaned_text.push('\n');
            }
            Event::Start(tag) => match tag {
                // Ignore content in the following wrapping elements
                Tag::BlockQuote(_)
                | Tag::CodeBlock(_)
                | Tag::Link { .. }
                | Tag::Heading { .. }
                | Tag::Image { .. } => {
                    stack.push(tag);
                }
                // Special case to support `*foo*`, which is used for custom try jobs using `glob`.
                Tag::Emphasis => {
                    cleaned_text.push('*');
                }
                _ => {}
            },
            Event::End(TagEnd::Emphasis) => {
                cleaned_text.push('*');
            }
            Event::End(tag) => {
                if let Some(start_tag) = stack.last() {
                    match (start_tag, tag) {
                        (Tag::BlockQuote(_), TagEnd::BlockQuote(_))
                        | (Tag::CodeBlock(_), TagEnd::CodeBlock)
                        | (Tag::Link { .. }, TagEnd::Link)
                        | (Tag::Heading { .. }, TagEnd::Heading(_))
                        | (Tag::Image { .. }, TagEnd::Image) => {
                            stack.pop();
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    cleaned_text
}

type ParseResult<T = BorsCommand> = Option<Result<T, CommandParseError>>;
type ParserFn = fn(&CommandPart<'_>, &[CommandPart<'_>]) -> ParseResult;

// The order of the parsers in the vector is important
const DEFAULT_PARSERS: &[ParserFn] = &[
    parser_change_queue_state,
    parser_unapprove,
    parser_try_cancel,
    parser_try,
    parser_delegate,
    parser_undelegate,
    parser_info,
    parser_help,
    parser_ping,
    parser_retry,
    parser_tree_ops,
    parser_cancel,
    parser_cause,
];

fn parse_command(input: &str, parsers: &[ParserFn]) -> ParseResult {
    match parse_parts(input) {
        Ok(parts) => match parts.as_slice() {
            [] => Some(Err(CommandParseError::MissingCommand)),
            [command, arguments @ ..] => {
                for parser in parsers {
                    if let Some(result) = parser(command, arguments) {
                        return Some(result);
                    }
                }
                let unknown = match command {
                    CommandPart::Bare(c) => c,
                    CommandPart::KeyValue { key, .. } => key,
                };
                Some(Err(CommandParseError::UnknownCommand(unknown.to_string())))
            }
        },
        Err(error) => Some(Err(error)),
    }
}

fn parse_parts(input: &str) -> Result<Vec<CommandPart<'_>>, CommandParseError> {
    let mut parts = vec![];
    let mut seen_keys = HashSet::new();
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        // Skip whitespace
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        // Stop parsing, as this is a command for another bot, such as `@rust-timer queue`.
        if bytes[i] == b'@' {
            break;
        }

        let start = i;
        let mut eq_pos = None;
        let mut in_quotes = false;
        let mut quote_start = None;
        let mut quote_end = None;

        // Parse a `bare` part or a `key=value` part
        while i < len {
            let b = bytes[i];

            if in_quotes {
                if b == b'"' {
                    quote_end = Some(i);
                    i += 1;
                    break; // End of quoted value means end of this part
                }
                i += 1;
            } else {
                if b.is_ascii_whitespace() {
                    break;
                }
                if b == b'=' && eq_pos.is_none() {
                    eq_pos = Some(i);
                    i += 1;
                    // Check if value starts with quote
                    if i < len && bytes[i] == b'"' {
                        in_quotes = true;
                        quote_start = Some(i);
                        i += 1;
                    }
                    continue;
                }
                i += 1;
            }
        }

        if in_quotes && quote_end.is_none() {
            return Err(CommandParseError::UnclosedQuote);
        }

        let end = i;

        match eq_pos {
            Some(eq_idx) => {
                let key = &input[start..eq_idx];
                let value = if let (Some(qs), Some(qe)) = (quote_start, quote_end) {
                    &input[qs + 1..qe] // Strip quotes
                } else {
                    &input[eq_idx + 1..end]
                };

                if value.is_empty() {
                    return Err(CommandParseError::MissingArgValue {
                        arg: key.to_string(),
                    });
                }
                if seen_keys.contains(key) {
                    return Err(CommandParseError::DuplicateArg(key.to_string()));
                }
                seen_keys.insert(key);
                parts.push(CommandPart::KeyValue { key, value });
            }
            None => {
                parts.push(CommandPart::Bare(&input[start..end]));
            }
        }
    }
    Ok(parts)
}

/// Parses "@bors r-"
fn parser_unapprove(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if let CommandPart::Bare("r-") = command {
        Some(Ok(BorsCommand::Unapprove))
    } else {
        None
    }
}

/// Parses "@bors help".
fn parser_help(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if let CommandPart::Bare("help") = command {
        Some(Ok(BorsCommand::Help))
    } else {
        None
    }
}

/// Parses "@bors ping".
fn parser_ping(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if let CommandPart::Bare("ping") = command {
        Some(Ok(BorsCommand::Ping))
    } else {
        None
    }
}

fn parse_sha(input: &str) -> Result<CommitSha, String> {
    if input.len() != 40 {
        return Err("SHA must have exactly 40 characters".to_string());
    }
    Ok(CommitSha(input.to_string()))
}

/// Parses "@bors try <parent=sha>".
fn parser_try(command: &CommandPart<'_>, parts: &[CommandPart<'_>]) -> ParseResult {
    if *command != CommandPart::Bare("try") {
        return None;
    }

    let mut parent = None;
    let mut jobs = Vec::new();
    let mut nolimit = false;
    let mut fail_fast = false;

    for part in parts {
        match part {
            CommandPart::Bare("nolimit") => {
                if nolimit {
                    return Some(Err(CommandParseError::DuplicateArg("nolimit".to_string())));
                }
                nolimit = true;
            }
            CommandPart::Bare("fail-fast") => {
                if fail_fast {
                    return Some(Err(CommandParseError::DuplicateArg(
                        "fail-fast".to_string(),
                    )));
                }
                fail_fast = true;
            }
            CommandPart::Bare(key) => {
                return Some(Err(CommandParseError::UnknownArg {
                    arg: key.to_string(),
                    did_you_mean: "jobs=<jobs>|parent=<parent>".to_string(),
                }));
            }
            CommandPart::KeyValue { key, value } => match (*key, *value) {
                ("parent", "last") => parent = Some(Parent::Last),
                ("parent", value) => match parse_sha(value) {
                    Ok(sha) => parent = Some(Parent::CommitSha(sha)),
                    Err(error) => {
                        return Some(Err(CommandParseError::ValidationError(format!(
                            "Try parent has to be a valid commit SHA: {error}"
                        ))));
                    }
                },
                ("job" | "jobs", value) => {
                    let raw_jobs: Vec<_> = value.split(',').map(|s| s.to_string()).collect();
                    if raw_jobs.is_empty() {
                        return Some(Err(CommandParseError::ValidationError(
                            "Try jobs must not be empty".to_string(),
                        )));
                    }

                    jobs = raw_jobs;
                }
                _ => {
                    return Some(Err(CommandParseError::UnknownArg {
                        arg: key.to_string(),
                        did_you_mean: "jobs=<jobs>|parent=<parent>".to_string(),
                    }));
                }
            },
        }
    }
    Some(Ok(BorsCommand::Try {
        parent,
        jobs,
        nolimit,
        fail_fast,
    }))
}

/// Parses "@bors try cancel".
fn parser_try_cancel(command: &CommandPart<'_>, parts: &[CommandPart<'_>]) -> ParseResult {
    match (command, parts) {
        (CommandPart::Bare("try"), [CommandPart::Bare("cancel"), ..]) => {
            Some(Ok(BorsCommand::TryCancel))
        }
        _ => None,
    }
}

/// Parses:
/// - `@bors delegate+`
/// - `@bors delegate=<username>`
/// - `@bors delegate <try|review>`
///
/// And also the legacy format:
/// - `@bors delegate=<try|review>`
fn parser_delegate(command: &CommandPart<'_>, parts: &[CommandPart<'_>]) -> ParseResult {
    let parse_permission = || {
        let mut permission = None;
        for part in parts {
            match part {
                CommandPart::Bare("try") => {
                    if permission.is_some() {
                        return Err(CommandParseError::ValidationError(
                            "Only one `try` or `review` argument can be specified".to_string(),
                        ));
                    }
                    permission = Some(DelegatedPermission::Try);
                }
                CommandPart::Bare("review") => {
                    if permission.is_some() {
                        return Err(CommandParseError::ValidationError(
                            "Only one try or review argument can be specified".to_string(),
                        ));
                    }
                    permission = Some(DelegatedPermission::Review);
                }
                CommandPart::Bare(arg) => {
                    return Err(CommandParseError::UnknownArg {
                        arg: arg.to_string(),
                        did_you_mean: "`try` or `review`".to_string(),
                    });
                }
                CommandPart::KeyValue { key, .. } => {
                    return Err(CommandParseError::ValidationError(format!(
                        "Key-value argument `{key}` is not supported"
                    )));
                }
            }
        }
        let permission = permission.unwrap_or(DelegatedPermission::Review);
        Ok(permission)
    };

    match command {
        CommandPart::Bare("delegate+" | "delegate") => {
            Some(Ok(BorsCommand::Delegate(DelegateCommand {
                delegatee: Delegatee::PullRequestAuthor,
                permission: match parse_permission() {
                    Ok(p) => p,
                    Err(err) => return Some(Err(err)),
                },
            })))
        }
        CommandPart::KeyValue {
            key: "delegate",
            value,
        } => match DelegatedPermission::from_str(value) {
            // The legacy format, delegate=try or delegate=review was used.
            Ok(permission) => Some(Ok(BorsCommand::Delegate(DelegateCommand {
                delegatee: Delegatee::PullRequestAuthorLegacy,
                permission,
            }))),
            Err(_) => {
                // The value is the username of the delegatee
                Some(Ok(BorsCommand::Delegate(DelegateCommand {
                    delegatee: Delegatee::User(value.to_string()),
                    permission: match parse_permission() {
                        Ok(p) => p,
                        Err(err) => return Some(Err(err)),
                    },
                })))
            }
        },
        _ => None,
    }
}

/// Parses "@bors delegate-"
fn parser_undelegate(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if let CommandPart::Bare("delegate-") = command {
        Some(Ok(BorsCommand::Undelegate))
    } else {
        None
    }
}

/// Parses "@bors info"
fn parser_info(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if *command == CommandPart::Bare("info") {
        Some(Ok(BorsCommand::Info))
    } else {
        None
    }
}

/// Parses `@bors retry`
fn parser_retry(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    if let CommandPart::Bare("retry") = command {
        Some(Ok(BorsCommand::Retry))
    } else {
        None
    }
}

/// Parses `@bors treeclosed-`, `@bors treeopen` and `@bors treeclosed=<priority>`
fn parser_tree_ops(command: &CommandPart<'_>, parts: &[CommandPart<'_>]) -> ParseResult {
    match command {
        CommandPart::Bare("treeclosed-") | CommandPart::Bare("treeopen") => {
            Some(Ok(BorsCommand::OpenTree))
        }
        CommandPart::Bare("treeclosed") => Some(Err(CommandParseError::ValidationError(
            "The `treeclosed` command requires a priority: `treeclosed=<INT>`".into(),
        ))),
        CommandPart::KeyValue {
            key: "treeclosed",
            value,
        } => {
            let priority = match parse_priority_value(value) {
                Ok(p) => p,
                Err(error) => return Some(Err(error)),
            };
            let reason = join_parts(parts);

            Some(Ok(BorsCommand::TreeClosed { priority, reason }))
        }
        _ => None,
    }
}

/// Join all the command parts into a single string.
/// If there are no other parts, returns `None`.
fn join_parts(parts: &[CommandPart<'_>]) -> Option<String> {
    if parts.is_empty() {
        None
    } else {
        Some(
            parts
                .iter()
                .map(|part| match part {
                    CommandPart::Bare(v) => v.to_string(),
                    CommandPart::KeyValue { key, value } => {
                        format!("{key}={value}")
                    }
                })
                .collect::<Vec<String>>()
                .join(" "),
        )
    }
}

/// Parses `@bors cancel` command.
/// Also has an alias of `@bors yield`.
fn parser_cancel(command: &CommandPart<'_>, _parts: &[CommandPart<'_>]) -> ParseResult {
    match command {
        CommandPart::Bare("cancel" | "yield") => Some(Ok(BorsCommand::Cancel)),
        _ => None,
    }
}

/// Parses `@bors cause` command.
fn parser_cause(command: &CommandPart<'_>, parts: &[CommandPart<'_>]) -> ParseResult {
    let CommandPart::Bare("cause") = command else {
        return None;
    };
    let [CommandPart::Bare(pr), ..] = parts else {
        return Some(Err(CommandParseError::ValidationError(
            "The `cause` command requires a PR number as an argument".to_string(),
        )));
    };

    Some(Ok(BorsCommand::Cause {
        cause_pr: pr.to_string(),
    }))
}

#[cfg(test)]
mod tests {
    use crate::bors::command::BorsCommand;
    use crate::bors::command::parser::{CommandParseError, CommandParser};

    #[test]
    fn no_commands() {
        let cmds = parse_commands(r#"Hi, this PR looks nice!"#);
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn missing_command() {
        let cmds = parse_commands("@bors");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Err(CommandParseError::MissingCommand)));
    }

    #[test]
    fn unknown_command() {
        let cmds = parse_commands("@bors foo");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::UnknownCommand("foo".to_string()))
        );
    }

    #[test]
    fn parse_arg_no_value() {
        let cmds = parse_commands("@bors ping a=");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::MissingArgValue {
                arg: "a".to_string()
            })
        );
    }

    #[test]
    fn parse_duplicate_key() {
        let cmds = parse_commands("@bors ping a=b a=c");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::DuplicateArg("a".to_string()))
        );
    }

    #[test]
    fn parse_default_approve() {
        let cmds = parse_commands("@bors r+");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_force_approve() {
        let cmds = parse_commands("@bors r+ force p=1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: Some(
                        Myself,
                    ),
                    force: true,
                    priority: Some(
                        1,
                    ),
                    rollup: None,
                    note: None,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_approve_on_behalf() {
        let cmds = parse_commands("@bors r=user1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: Some(
                        Specified(
                            "user1",
                        ),
                    ),
                    force: false,
                    priority: None,
                    rollup: None,
                    note: None,
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_approve_on_behalf_of_only_one_approver() {
        let cmds = parse_commands("@bors r=user1,user2");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: Some(
                        Specified(
                            "user1,user2",
                        ),
                    ),
                    force: false,
                    priority: None,
                    rollup: None,
                    note: None,
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_approve_empty_reviewer() {
        let cmds = parse_commands("@bors r=");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "r",
            },
        )
        "#);
    }

    #[test]
    fn parse_approve_space_after_r() {
        let cmds = parse_commands("@bors r= user1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "r",
            },
        )
        "#);
    }

    #[test]
    fn parse_approve_with_priority() {
        let cmds = parse_commands("@bors r+ p=1");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_approve_on_behalf_with_priority() {
        let cmds = parse_commands("@bors r=user1 p=2");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user1",
                            ),
                        ),
                        force: false,
                        priority: Some(
                            2,
                        ),
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_multiple_priority_commands() {
        let cmds = parse_commands(
            r#"
@bors r+ p=1
@bors r=user2 p=2
        "#,
        );
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: None,
                        note: None,
                    },
                ),
            ),
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user2",
                            ),
                        ),
                        force: false,
                        priority: Some(
                            2,
                        ),
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_negative_priority_invalid() {
        let cmds = parse_commands("@bors r+ p=-1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Priority must be a non-negative integer",
            ),
        )
        "#);
    }

    #[test]
    fn parse_approve_on_behalf_with_priority_alias() {
        let cmds = parse_commands("@bors r=user1 priority=2");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user1",
                            ),
                        ),
                        force: false,
                        priority: Some(
                            2,
                        ),
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_priority_invalid() {
        let cmds = parse_commands("@bors r+ p=abc");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Priority must be a non-negative integer",
            ),
        )
        "#);
    }

    #[test]
    fn parse_approve_priority_empty() {
        let cmds = parse_commands("@bors r+ p=");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "p",
            },
        )
        "#);
    }

    #[test]
    fn parse_priority_exceeds_max_u32() {
        let cmds = parse_commands("@bors p=4294967296");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Priority must be a non-negative integer",
            ),
        )
        "#);
    }

    #[test]
    fn parse_priority() {
        let cmds = parse_commands("@bors p=5");
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: None,
                    force: false,
                    priority: Some(
                        5,
                    ),
                    rollup: None,
                    note: None,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_priority_alias() {
        let cmds = parse_commands("@bors priority=5");
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: None,
                    force: false,
                    priority: Some(
                        5,
                    ),
                    rollup: None,
                    note: None,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_priority_empty() {
        let cmds = parse_commands("@bors p=");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "p",
            },
        )
        "#);
    }

    #[test]
    fn parse_priority_invalid() {
        let cmds = parse_commands("@bors p=abc");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Priority must be a non-negative integer",
            ),
        )
        "#);
    }

    #[test]
    fn parse_priority_negative() {
        let cmds = parse_commands("@bors p=-1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Priority must be a non-negative integer",
            ),
        )
        "#);
    }

    #[test]
    fn parse_priority_explicit_note() {
        let cmds = parse_commands("@bors p=1 note=a");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: None,
                        note: Some(
                            "a",
                        ),
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_priority_unknown_arg() {
        let cmds = parse_commands("@bors p=1 a");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: None,
                        note: Some(
                            "a",
                        ),
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_with_rollup() {
        let cmds = parse_commands("@bors r+ rollup");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_approve_on_behalf_with_rollup_value() {
        let cmds = parse_commands("@bors r=user1 rollup=never");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user1",
                            ),
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Never,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_on_behalf_with_rollup_bare() {
        let cmds = parse_commands("@bors r=user1 rollup");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user1",
                            ),
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_on_behalf_with_rollup_bare_maybe() {
        let cmds = parse_commands("@bors r=user1 rollup-");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user1",
                            ),
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Maybe,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_multiple_rollup_commands() {
        let cmds = parse_commands(
            r#"
@bors r+ rollup
@bors r=user2 rollup=iffy
        "#,
        );
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Specified(
                                "user2",
                            ),
                        ),
                        force: false,
                        priority: None,
                        rollup: Some(
                            Iffy,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_with_invalid_rollup_status() {
        let cmds = parse_commands("@bors r+ rollup=abc");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Invalid rollup mode `abc`. Possible values are always/iffy/never/maybe",
            ),
        )
        "#);
    }

    #[test]
    fn parse_approve_rollup_empty() {
        let cmds = parse_commands("@bors r+ rollup=");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "rollup",
            },
        )
        "#);
    }

    #[test]
    fn parse_rollup_bare() {
        let cmds = parse_commands("@bors rollup");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_rollup_bare_maybe() {
        let cmds = parse_commands("@bors rollup-");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: Some(
                            Maybe,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_priority_rollup() {
        let cmds = parse_commands("@bors rollup=always");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_rollup_empty() {
        let cmds = parse_commands("@bors rollup=");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            MissingArgValue {
                arg: "rollup",
            },
        )
        "#);
    }

    #[test]
    fn parse_rollup_invalid_with_int() {
        let cmds = parse_commands("@bors rollup=3");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Invalid rollup mode `3`. Possible values are always/iffy/never/maybe",
            ),
        )
        "#);
    }

    #[test]
    fn parse_rollup_explicit_note() {
        let cmds = parse_commands("@bors rollup note=a");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: Some(
                            "a",
                        ),
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_rollup_unknown_arg() {
        let cmds = parse_commands("@bors rollup a");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: Some(
                            Always,
                        ),
                        note: Some(
                            "a",
                        ),
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_approve_with_rollup_bare_priority() {
        let cmds = parse_commands("@bors r+ rollup p=1");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_approve_with_rollup_value_priority() {
        let cmds = parse_commands("@bors r+ rollup=iffy p=1");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: Some(
                            Iffy,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_approve_complete() {
        let cmds = parse_commands(r#"@bors r+ rollup=iffy p=1 note="foo bar""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: Some(
                            Iffy,
                        ),
                        note: Some(
                            "foo bar",
                        ),
                    },
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_unapprove() {
        let cmds = parse_commands("@bors r-");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Unapprove)));
    }

    #[test]
    fn parse_help() {
        let cmds = parse_commands("@bors help");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Help)));
    }

    #[test]
    fn parse_help_unknown_arg() {
        let cmds = parse_commands("@bors help a");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Help)));
    }

    #[test]
    fn parse_ping() {
        let cmds = parse_commands("@bors ping");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Ping)));
    }

    #[test]
    fn parse_ping_unknown_arg() {
        let cmds = parse_commands("@bors ping a");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Ping)));
    }

    #[test]
    fn parse_command_multiline() {
        let cmds = parse_commands(
            r#"
line one
@bors try
line two
"#,
        );
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Try {
                parent: None,
                jobs: [],
                nolimit: false,
                fail_fast: false,
            },
        )
        ");
    }

    #[test]
    fn parse_try() {
        let cmds = parse_commands("@bors try");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Try {
                parent: None,
                jobs: [],
                nolimit: false,
                fail_fast: false,
            },
        )
        ");
    }

    #[test]
    fn parse_try_parent() {
        let cmds = parse_commands("@bors try parent=ea9c1b050cc8b420c2c211d2177811e564a4dc60");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: Some(
                        CommitSha(
                            CommitSha(
                                "ea9c1b050cc8b420c2c211d2177811e564a4dc60",
                            ),
                        ),
                    ),
                    jobs: [],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_parent_last() {
        let cmds = parse_commands("@bors try parent=last");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                Try {
                    parent: Some(
                        Last,
                    ),
                    jobs: [],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_try_parent_invalid() {
        let cmds = parse_commands("@bors try parent=foo");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Try parent has to be a valid commit SHA: SHA must have exactly 40 characters",
            ),
        )
        "#);
    }

    #[test]
    fn parse_try_jobs() {
        let cmds = parse_commands("@bors try jobs=ci,lint");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "ci",
                        "lint",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_jobs_glob() {
        let cmds = parse_commands("@bors try jobs=ci-1,lint_2,foo*");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "ci-1",
                        "lint_2",
                        "foo*",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    // Make sure that *foo* gets parsed as foo, ignoring the Markdown italics.
    #[test]
    fn parse_try_jobs_glob_2() {
        let cmds = parse_commands("@bors try jobs=*x86_64-msvc*");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "*x86_64-msvc*",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    // Make sure that foo\\* gets parsed as foo*, so that people can escape * to avoid weird
    // rendering on GitHub.
    #[test]
    fn parse_try_jobs_glob_3() {
        let cmds = parse_commands("@bors try jobs=\\*x86_64-msvc\\*,foo\\*");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "*x86_64-msvc*",
                        "foo*",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_jobs_empty() {
        let cmds = parse_commands("@bors try jobs=");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                MissingArgValue {
                    arg: "jobs",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_jobs_nolimit() {
        let cmds = parse_commands("@bors try jobs=ci,lint nolimit");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "ci",
                        "lint",
                    ],
                    nolimit: true,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_complete() {
        let cmds = parse_commands("@bors try jobs=ci,lint nolimit fail-fast");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "ci",
                        "lint",
                    ],
                    nolimit: true,
                    fail_fast: true,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_md_paragraph() {
        let cmds = parse_commands(
            "@bors try

for the crater",
        );
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Try {
                parent: None,
                jobs: [],
                nolimit: false,
                fail_fast: false,
            },
        )
        ");
    }

    #[test]
    fn parse_try_unknown_arg() {
        let cmds = parse_commands("@bors try a");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "a",
                    did_you_mean: "jobs=<jobs>|parent=<parent>",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_unknown_kv_arg() {
        let cmds = parse_commands("@bors try a=b");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "a",
                    did_you_mean: "jobs=<jobs>|parent=<parent>",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_try_with_rust_timer() {
        let cmds = parse_commands(
            r#"
@bors try @rust-timer queue
"#,
        );
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Try {
                parent: None,
                jobs: [],
                nolimit: false,
                fail_fast: false,
            },
        )
        ")
    }

    #[test]
    fn parse_info() {
        let cmds = parse_commands("@bors info");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Info)));
    }

    #[test]
    fn parse_info_unknown_arg() {
        let cmds = parse_commands("@bors info a");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Info)));
    }

    #[test]
    fn parse_retry() {
        let cmds = parse_commands("@bors retry");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Retry)));
    }

    #[test]
    fn parse_retry_unknown_arg() {
        let cmds = parse_commands("@bors retry xyz");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::Retry)));
    }

    #[test]
    fn parse_try_cancel() {
        let cmds = parse_commands("@bors try cancel");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Ok(BorsCommand::TryCancel)));
    }

    #[test]
    fn parse_delegate_plus_author() {
        let cmds = parse_commands("@bors delegate+");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthor,
                    permission: Review,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_author() {
        let cmds = parse_commands("@bors delegate");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthor,
                    permission: Review,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_try() {
        let cmds = parse_commands("@bors delegate try");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                Delegate(
                    DelegateCommand {
                        delegatee: PullRequestAuthor,
                        permission: Try,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_delegate_legacy_review_author() {
        let cmds = parse_commands("@bors delegate=review");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthorLegacy,
                    permission: Review,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_legacy_try_author() {
        let cmds = parse_commands("@bors delegate=try");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthorLegacy,
                    permission: Try,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_try_author() {
        let cmds = parse_commands("@bors delegate try");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthor,
                    permission: Try,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_review_author() {
        let cmds = parse_commands("@bors delegate review");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: PullRequestAuthor,
                    permission: Review,
                },
            ),
        )
        ");
    }

    #[test]
    fn parse_delegate_named_user() {
        let cmds = parse_commands("@bors delegate=foo");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: User(
                        "foo",
                    ),
                    permission: Review,
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_delegate_named_user_try() {
        let cmds = parse_commands("@bors delegate=foo try");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            Delegate(
                DelegateCommand {
                    delegatee: User(
                        "foo",
                    ),
                    permission: Try,
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_delegate_multiple_args() {
        let cmds = parse_commands("@bors delegate try review");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Only one try or review argument can be specified",
            ),
        )
        "#);
    }

    #[test]
    fn parse_delegate_key_value_arg() {
        let cmds = parse_commands("@bors delegate review=foo");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            ValidationError(
                "Key-value argument `review` is not supported",
            ),
        )
        "#);
    }

    #[test]
    fn parse_delegate_author_unknown_arg() {
        let cmds = parse_commands("@bors delegate+ a");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Err(
            UnknownArg {
                arg: "a",
                did_you_mean: "`try` or `review`",
            },
        )
        "#);
    }

    #[test]
    fn parse_undelegate() {
        let cmds = parse_commands("@bors delegate-");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Ok(BorsCommand::Undelegate));
    }

    #[test]
    fn parse_tree_closed() {
        let cmds = parse_commands("@bors treeclosed=5");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Ok(BorsCommand::TreeClosed {
                priority: 5,
                reason: None
            })
        );
    }

    #[test]
    fn parse_tree_closed_invalid() {
        let cmds = parse_commands("@bors treeclosed=abc");
        assert_eq!(cmds.len(), 1);
        assert!(matches!(
            cmds[0],
            Err(CommandParseError::ValidationError(_))
        ));
    }

    #[test]
    fn parse_tree_closed_empty() {
        let cmds = parse_commands("@bors treeclosed=");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::MissingArgValue {
                arg: "treeclosed".to_string()
            })
        );
    }

    #[test]
    fn parse_tree_closed_comment() {
        let cmds = parse_commands("@bors treeclosed=1 foo bar baz");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Ok(BorsCommand::TreeClosed {
                priority: 1,
                reason: Some("foo bar baz".to_string())
            })
        );
    }

    #[test]
    fn parse_tree_closed_minus() {
        let cmds = parse_commands("@bors treeclosed-");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Ok(BorsCommand::OpenTree));
    }

    #[test]
    fn parse_tree_closed_minus_alias() {
        let cmds = parse_commands("@bors treeopen");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Ok(BorsCommand::OpenTree));
    }

    #[test]
    fn parse_tree_closed_unknown_command() {
        let cmds = parse_commands("@bors tree closed 5");
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::UnknownCommand("tree".to_string()))
        );
    }

    #[test]
    fn parse_cancel() {
        let cmds = parse_commands("@bors cancel");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Ok(BorsCommand::Cancel));
    }

    #[test]
    fn parse_yield() {
        let cmds = parse_commands("@bors yield");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Ok(BorsCommand::Cancel));
    }

    #[test]
    fn parse_squash() {
        let cmds = parse_commands("@bors squash");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_msg() {
        let cmds = parse_commands("@bors squash msg=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo",
                    ),
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_message() {
        let cmds = parse_commands("@bors squash message=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo",
                    ),
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_message_quoted() {
        let cmds = parse_commands(r#"@bors squash message="foo bar baz""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo bar baz",
                    ),
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_msg_description() {
        let cmds = parse_commands("@bors squash msg=description");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_unknown_arg() {
        let cmds = parse_commands("@bors squash commit=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "commit",
                    did_you_mean: "[r+] [r=<user>] [p=<priority>] [rollup=<never|iffy|maybe|always>] [force] [note=<note>] [squash [message/msg=<msg>]]",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_extra_args() {
        let cmds = parse_commands("@bors squash message=foo baz");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "baz",
                    did_you_mean: "[r+] [r=<user>] [p=<priority>] [rollup=<never|iffy|maybe|always>] [force] [note=<note>] [squash [message/msg=<msg>]]",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve() {
        let cmds = parse_commands("@bors r+ squash");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_approve_msg() {
        let cmds = parse_commands("@bors r+ squash msg=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo",
                    ),
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve_message() {
        let cmds = parse_commands("@bors r+ squash message=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo",
                    ),
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve_message_quoted() {
        let cmds = parse_commands(r#"@bors r+ squash message="foo bar baz""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo bar baz",
                    ),
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve_msg_description() {
        let cmds = parse_commands("@bors r+ squash msg=description");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_approve_msg_desc_rollup_priority() {
        let cmds = parse_commands("@bors r+ rollup p=1 squash msg=description");
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                },
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_approve_unknown_arg() {
        let cmds = parse_commands("@bors r+ squash commit=foo");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "commit",
                    did_you_mean: "[r+] [r=<user>] [p=<priority>] [rollup=<never|iffy|maybe|always>] [force] [note=<note>] [squash [message/msg=<msg>]]",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve_extra_args() {
        let cmds = parse_commands("@bors r+ squash message=foo baz");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: Explicit(
                        "foo",
                    ),
                    queue_properties: QueueProperties {
                        approver: Some(
                            Myself,
                        ),
                        force: false,
                        priority: None,
                        rollup: None,
                        note: Some(
                            "baz",
                        ),
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_approve_wrong_pos_args() {
        let cmds = parse_commands("@bors r+ squash message=foo baz p=1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            SquashAndChangeQueueState {
                commit_message: Explicit(
                    "foo",
                ),
                queue_properties: QueueProperties {
                    approver: Some(
                        Myself,
                    ),
                    force: false,
                    priority: None,
                    rollup: None,
                    note: Some(
                        "baz p=1",
                    ),
                },
            },
        )
        "#);
    }

    #[test]
    fn parse_squash_approve_args() {
        let cmds = parse_commands("@bors r+ squash message=foo p=1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            SquashAndChangeQueueState {
                commit_message: Explicit(
                    "foo",
                ),
                queue_properties: QueueProperties {
                    approver: Some(
                        Myself,
                    ),
                    force: false,
                    priority: Some(
                        1,
                    ),
                    rollup: None,
                    note: None,
                },
            },
        )
        "#);
    }

    #[test]
    fn parse_squash_approve_p1() {
        let cmds = parse_commands("@bors r+ squash p=1");
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @"
        Ok(
            SquashAndChangeQueueState {
                commit_message: PullRequestDescription,
                queue_properties: QueueProperties {
                    approver: Some(
                        Myself,
                    ),
                    force: false,
                    priority: Some(
                        1,
                    ),
                    rollup: None,
                    note: None,
                },
            },
        )
        ");
    }

    #[test]
    fn parse_in_html_command() {
        let cmds = parse_commands(
            r#"
<!--
I am markdown HTML comment
@bors try
-->
"#,
        );
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        ");
    }

    #[test]
    fn ignore_markdown_codeblock() {
        let cmds = parse_commands(
            r#"
```rust
@bors try
```
"#,
        );
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn ignore_markdown_backtikcs() {
        let cmds = parse_commands("Don't do `@bors try`!");
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn ignore_markdown_link() {
        let cmds = parse_commands("Ignore [me](@bors-try).");
        assert_eq!(cmds.len(), 0);
    }

    #[test]
    fn parse_unicode() {
        let cmds = parse_commands(r#"@bors r=čaujaksemáš"#);
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            ApproveAndChangeQueueState(
                QueueProperties {
                    approver: Some(
                        Specified(
                            "čaujaksemáš",
                        ),
                    ),
                    force: false,
                    priority: None,
                    rollup: None,
                    note: None,
                },
            ),
        )
        "#);
    }

    #[test]
    fn parse_quoted_value_without_spaces() {
        let cmds = parse_commands(r#"@bors try jobs="ci""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "ci",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_quoted_value_with_spaces() {
        let cmds = parse_commands(r#"@bors try jobs="foo bar baz""#);
        assert_eq!(cmds.len(), 1);
        insta::assert_debug_snapshot!(cmds[0], @r#"
        Ok(
            Try {
                parent: None,
                jobs: [
                    "foo bar baz",
                ],
                nolimit: false,
                fail_fast: false,
            },
        )
        "#);
    }

    #[test]
    fn parse_unclosed_quote() {
        let cmds = parse_commands(r#"@bors try jobs="ci"#);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0], Err(CommandParseError::UnclosedQuote));
    }

    #[test]
    fn parse_empty_quoted_value() {
        let cmds = parse_commands(r#"@bors try jobs="""#);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0],
            Err(CommandParseError::MissingArgValue {
                arg: "jobs".to_string()
            })
        );
    }

    #[test]
    fn parse_quoted_and_unquoted_args() {
        let cmds = parse_commands(r#"@bors try parent=last jobs="ci, lint""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: Some(
                        Last,
                    ),
                    jobs: [
                        "ci",
                        " lint",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_quoted_value_followed_by_more_args() {
        let cmds = parse_commands(r#"@bors try jobs="ci, lint" parent=last"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: Some(
                        Last,
                    ),
                    jobs: [
                        "ci",
                        " lint",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_at_inside_quoted_value() {
        let cmds = parse_commands(r#"@bors try jobs="test@windows""#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Try {
                    parent: None,
                    jobs: [
                        "test@windows",
                    ],
                    nolimit: false,
                    fail_fast: false,
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_approve() {
        let cmds = parse_commands(r#"@bors r+ r+"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "approval",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_rollup() {
        let cmds = parse_commands(r#"@bors rollup rollup=never"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "rollup",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_priority() {
        let cmds = parse_commands("@bors p=1 p=2");
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "p",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_note1() {
        let cmds = parse_commands(r#"@bors note=1 note=2"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "note",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_note2() {
        let cmds = parse_commands(r#"@bors note=1 2"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "note",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_duplicate_squash() {
        let cmds = parse_commands(r#"@bors squash squash"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                DuplicateArg(
                    "squash",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_force_without_approve() {
        let cmds = parse_commands(r#"@bors force"#);
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: true,
                        priority: None,
                        rollup: None,
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_msg_without_squash() {
        let cmds = parse_commands(r#"@bors msg=hey"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                ValidationError(
                    "The `msg` argument cannot be used without `squash`",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_unknown_arg() {
        let cmds = parse_commands(r#"@bors love=yes"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownCommand(
                    "love",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_prio_rollup() {
        let cmds = parse_commands(r#"@bors p=1 rollup"#);
        insta::assert_debug_snapshot!(cmds, @"
        [
            Ok(
                ApproveAndChangeQueueState(
                    QueueProperties {
                        approver: None,
                        force: false,
                        priority: Some(
                            1,
                        ),
                        rollup: Some(
                            Always,
                        ),
                        note: None,
                    },
                ),
            ),
        ]
        ");
    }

    #[test]
    fn parse_squash_note1() {
        let cmds = parse_commands(r#"@bors squash a b c"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                UnknownArg {
                    arg: "a",
                    did_you_mean: "[r+] [r=<user>] [p=<priority>] [rollup=<never|iffy|maybe|always>] [force] [note=<note>] [squash [message/msg=<msg>]]",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_squash_note2() {
        let cmds = parse_commands(r#"@bors squash note=a"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                SquashAndChangeQueueState {
                    commit_message: PullRequestDescription,
                    queue_properties: QueueProperties {
                        approver: None,
                        force: false,
                        priority: None,
                        rollup: None,
                        note: Some(
                            "a",
                        ),
                    },
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_treeclosed_without_prio() {
        let cmds = parse_commands(r#"@bors treeclosed"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                ValidationError(
                    "The `treeclosed` command requires a priority: `treeclosed=<INT>`",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_cause_empty() {
        let cmds = parse_commands(r#"@bors cause"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Err(
                ValidationError(
                    "The `cause` command requires a PR number as an argument",
                ),
            ),
        ]
        "#);
    }

    #[test]
    fn parse_cause_num() {
        let cmds = parse_commands(r#"@bors cause 123"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Cause {
                    cause_pr: "123",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_cause_hash_num() {
        let cmds = parse_commands(r#"@bors cause #123"#);
        insta::assert_debug_snapshot!(cmds, @r##"
        [
            Ok(
                Cause {
                    cause_pr: "#123",
                },
            ),
        ]
        "##);
    }

    #[test]
    fn parse_cause_url1() {
        let cmds = parse_commands(r#"@bors cause https://github.com/rust-lang/rust/pull/123"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Cause {
                    cause_pr: "https://github.com/rust-lang/rust/pull/123",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_cause_url2() {
        let cmds = parse_commands(r#"@bors cause https://github.com/rust-lang/rust/pull/123/"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Cause {
                    cause_pr: "https://github.com/rust-lang/rust/pull/123/",
                },
            ),
        ]
        "#);
    }

    #[test]
    fn parse_cause_invalid() {
        // This is checked outside the command parser, because it needs the repo name
        let cmds = parse_commands(r#"@bors cause meow"#);
        insta::assert_debug_snapshot!(cmds, @r#"
        [
            Ok(
                Cause {
                    cause_pr: "meow",
                },
            ),
        ]
        "#);
    }

    fn parse_commands(text: &str) -> Vec<Result<BorsCommand, CommandParseError>> {
        CommandParser::new("@bors".to_string().into()).parse_commands(text)
    }
}
