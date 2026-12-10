mod parser;
use std::fmt;
use std::fmt::{Display, Formatter};
use std::str::FromStr;

use crate::permissions::PermissionType;
use crate::{database::DelegatedPermission, github::CommitSha};
pub use parser::{CommandParseError, CommandParser};

/// Priority of a commit.
pub type Priority = u32;

/// Command prefix used to identify bors commands, e.g. `@bors`.
pub struct CommandPrefix(String);

impl From<String> for CommandPrefix {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl Display for CommandPrefix {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl AsRef<str> for CommandPrefix {
    fn as_ref(&self) -> &str {
        self.0.as_str()
    }
}

/// Type of parent allowed in a try build
#[derive(Clone, Debug, PartialEq)]
pub enum Parent {
    /// Regular commit sha: parent="<sha>"
    CommitSha(CommitSha),
    /// Use last build's parent: parent="last"
    Last,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Approver {
    /// The approver is the same as the comment author.
    Myself,
    /// The approver is specified by the user.
    Specified(String),
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub enum RollupMode {
    Always,
    Iffy,
    Maybe,
    Never,
}

impl fmt::Display for RollupMode {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match self {
            RollupMode::Always => "always",
            RollupMode::Iffy => "iffy",
            RollupMode::Never => "never",
            RollupMode::Maybe => "maybe",
        };
        write!(f, "{s}")
    }
}

// Has to be kept in sync with the `Display` implementation above.
impl FromStr for RollupMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "always" => Ok(RollupMode::Always),
            "iffy" => Ok(RollupMode::Iffy),
            "never" => Ok(RollupMode::Never),
            "maybe" => Ok(RollupMode::Maybe),
            _ => Err(format!(
                "Invalid rollup mode `{s}`. Possible values are always/iffy/never/maybe"
            )),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Delegatee {
    /// Delegate to the PR author.
    PullRequestAuthor,
    /// Legacy way to delegate to the PR author, via e.g. `@bors delegate=try`.
    PullRequestAuthorLegacy,
    /// Delegate to a specific user.
    User(String),
}

#[derive(Debug, PartialEq)]
pub struct DelegateCommand {
    pub delegatee: Delegatee,
    pub permission: DelegatedPermission,
}

#[derive(Debug, PartialEq, Default)]
pub enum SquashCommitMessage {
    /// Set the commit message based on the messages of the squashed commits.
    SquashedCommits,
    /// Set the commit message to the PR body.
    #[default]
    PullRequestDescription,
    /// Set an explicit commit message.
    Explicit(String),
}

#[derive(Debug, PartialEq)]
pub struct QueueProperties {
    /// If the PR is being re-approved, who is approving the commit
    pub approver: Option<Approver>,
    /// Approve immediately without waiting for PR CI.
    pub force: bool,
    /// Priority of the commit.
    /// If `None`, does not change priority.
    pub priority: Option<Priority>,
    /// Rollup status of the commit.
    /// If `None`, does not change rollup status.
    pub rollup: Option<RollupMode>,
    /// Note attached at the end of the command.
    /// If `None`, does not change the note.
    pub note: Option<String>,
}

impl QueueProperties {
    pub fn is_empty(&self) -> bool {
        matches!(
            self,
            QueueProperties {
                approver: None,
                force: false,
                priority: None,
                rollup: None,
                note: None,
            }
        )
    }

    pub fn required_permissions(&self) -> PermissionType {
        match self {
            // Require only try for rollup commands and notes, because rust-timer uses them, and we don't want to
            // grant it approve permissions.
            QueueProperties {
                rollup: _,
                approver: None,
                force: false,
                priority: None,
                note: _,
            } => PermissionType::Try,
            _ => PermissionType::Review,
        }
    }
}

/// Bors command specified by a user.
///
/// When modifying commands, remember to also update:
/// - `templates/help.html` (HTML help page)
/// - `src/bors/handlers/help.rs` (the `@bors help` command output)
#[derive(Debug, PartialEq)]
pub enum BorsCommand {
    /// Approve a commit and/or change queue state of the PR without approving it.
    ApproveAndChangeQueueState(QueueProperties),
    /// Squash all commits of a pull request into a single commit, then execute
    /// `ApproveAndChangeQueueState`.
    SquashAndChangeQueueState {
        /// Squash message for the commit
        commit_message: SquashCommitMessage,
        queue_properties: QueueProperties,
    },
    /// Unapprove a commit.
    Unapprove,
    /// Print help.
    Help,
    /// Ping the bot.
    Ping,
    /// Perform a try build.
    Try {
        /// Parent commit which should be used as the merge base.
        parent: Option<Parent>,
        /// The CI workflow to run.
        jobs: Vec<String>,
        /// Allow running an arbitrary number of try jobs.
        nolimit: bool,
        /// Use a fail fast mode for the try build.
        fail_fast: bool,
    },
    /// Cancel a try build currently running on a given PR.
    TryCancel,
    /// Get information about the current PR.
    Info,
    /// Delegate approval authority to the pull request author.
    Delegate(DelegateCommand),
    /// Revoke any previously granted delegation.
    Undelegate,
    /// Open the repository tree for merging.
    OpenTree,
    /// Set the tree closed with a priority level.
    TreeClosed {
        priority: Priority,
        reason: Option<String>,
    },
    /// Clear a failed auto build status from an approved PR.
    /// This will cause the merge queue to eventually attempt to try to test the PR again.
    Retry,
    /// Cancel an auto build currently running on a given PR (without removing it from the queue).
    Cancel,
    /// Can be used on a rollup to unapprove a member of that rollup.
    /// It will forward the logs of the failed job to the member.
    Cause { cause_pr: String },
}
