use crate::config::RepositoryConfig;
use crate::github::GithubRepoName;
use crate::github::api::client::{GithubRepositoryClient, HideCommentReason};
use crate::permissions::UserPermissions;
#[cfg(test)]
use crate::tests::TestSyncMarker;
use arc_swap::ArcSwap;
use chrono::{DateTime, Utc};
pub use command::CommandParser;
pub use command::RollupMode;
pub use comment::Comment;
pub use context::BorsContext;
pub use handlers::{handle_bors_global_event, handle_bors_repository_event};
use itertools::Itertools;
use octocrab::models::workflows::Job;
use octocrab::models::{RunId, WorkflowId};
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::Duration;

mod approval;
mod approval_queue;
mod build;
mod build_queue;
mod command;
pub mod comment;
mod context;
pub mod event;
mod gitops;
pub mod gitops_queue;
mod handlers;
mod job_cache;
mod labels;
pub mod merge_queue;
pub mod mergeability_queue;
pub mod process;
pub mod rollup_triage;
pub mod unroll_queue;

use crate::PgDbClient;
use crate::bors::command::{BorsCommand, QueueProperties};
use crate::bors::comment::CommentTag;
use crate::database::{PullRequestModel, WorkflowStatus};
use crate::github::api::operations::CommitAuthor;
pub use command::CommandPrefix;
pub use gitops::Git;
pub use job_cache::WorkflowJobData;

/// Branch where CI checks run for auto builds.
/// This branch should run CI checks.
pub const AUTO_BRANCH_NAME: &str = "automation/bors/auto";

/// Branch where CI checks run for try builds.
/// This branch should run CI checks.
pub const TRY_BRANCH_NAME: &str = "automation/bors/try";

/// Branch where CI checks run for unrolled perf builds.
/// This branch should run CI checks.
pub const TRY_PERF_BRANCH_NAME: &str = "automation/bors/try-perf";

#[derive(PartialEq, Eq, Copy, Clone, Debug)]
pub enum BuildKind {
    /// Try build on a PR, to test a set of CI jobs.
    Try,
    /// Merge build, which attempts to merge a PR into the target branch.
    Auto,
    /// Unrolled build of a rollup member, designed for compiler performance tests.
    UnrolledMember,
}

/// Format the bors command help in Markdown format.
pub fn format_help() -> &'static str {
    // The help is generated manually to have a nicer structure.
    // We do a no-op destructuring of `BorsCommand` to make it harder to modify help in case new
    // commands are added though.
    match BorsCommand::Ping {
        BorsCommand::ApproveAndChangeQueueState(QueueProperties {
            approver: _,
            force: _,
            rollup: _,
            priority: _,
            note: _,
        }) => {}
        BorsCommand::SquashAndChangeQueueState { .. } => {}
        BorsCommand::Unapprove => {}
        BorsCommand::Help => {}
        BorsCommand::Ping => {}
        BorsCommand::Try {
            parent: _,
            jobs: _,
            nolimit: _,
            fail_fast: _,
        } => {}
        BorsCommand::TryCancel => {}
        BorsCommand::Info => {}
        BorsCommand::Delegate(_) => {}
        BorsCommand::Undelegate => {}
        BorsCommand::OpenTree => {}
        BorsCommand::TreeClosed { .. } => {}
        BorsCommand::Retry => {}
        BorsCommand::Cancel => {}
        BorsCommand::Cause { .. } => {}
    }

    r#"
You can use the following commands:

## PR management: Approval
These commands can be arbitrarily chained into one single command.
For example: `@bors r+ squash rollup` will squash the PR, approve it, and mark it rollup-able.

- `r+`: Approve this PR on your behalf
- `r=<user>`: Approve this PR on behalf of `<user>`
- `p=<priority>`: Set the priority of this PR. Higher number is higher priority.
- `rollup=<never|iffy|maybe|always>`: Set the rollup status of the PR.
- `rollup`: Short for `rollup=always`
- `rollup-`: Short for `rollup=maybe`
- `force`: The default is for approvals to remain tentative until PR CI succeeds. Pass `force` to approve the PR immediately.
- `note=<note>`: Attach a `<note>` to the PR that will be displayed on the queue page.
- `squash [msg|message=<commit-message>|description|commits]`: Squash the commits of a PR into a single commit.
    - Optionally, you can specify a `<commit-message>` for the created commit. If not specified, `msg=description` will be used by default.
    - If you specify `msg=description`, then the PR title and body will be used as the squashed commit message.
    - If you specify `msg=commits`, then the combined messages of the squashed commits will be used as the squashed commit message.

## PR management: Other
- `r-`: Unapprove this PR
- `cause <PR>`: Unapprove a member of a rollup, and send a comment with the logs of the failed job(s) to that member `<PR>`.
- `delegate[=<user>] [try|review]`: Delegate permissions for running try builds or approving to the PR author or the specified `<user>`.
    - If no `<user>` is specified, the PR author is delegated the permission.
    - The default permission is `review`.
    - `try` allows the delegatee to start try builds.
    - `review` allows the delegatee to both start try builds and approve the PR.
- `delegate` | `delegate+`: Delegate approval permissions to the PR author
    - Shortcut for `delegate review`
- `delegate-`: Remove any previously granted permission delegation
- `try [parent=<parent>] [job|jobs=<jobs>] [nolimit] [fail-fast]`: Start a try build.
    - Optionally, you can specify a `<parent>` SHA with which will the PR be merged. You can specify `parent=last` to use the same parent SHA as the previous try build.
    - Optionally, you can select a comma-separated list of CI `<jobs>` to run in the try build.
      Examples:
        - `@bors try jobs=x86_64-gnu-nopt`
        - `@bors try jobs=x86_64-gnu-nopt,x86_64-mingw-*` (matches `x86_64-gnu-nopt` and jobs starting with `x86_64-mingw-`)
    - Optionally, you can turn off the limit on the number of executed try jobs with `nolimit`.
    - Optionally, you can turn on a fail fast mode, where the workflow fails as soon as a single job fails, with `fail-fast`.
- `try cancel`: Cancel a running try build on the current PR.
- `retry`: Clear a failed auto build status from an approved PR. This will cause the merge queue to eventually attempt to merge the PR again.
- `cancel` | `yield`: Cancel a running auto build on the current PR.
- `info`: Get information about the current PR

## Repository management
- `treeclosed=<priority> [reason]`: Close the tree for PRs with priority less than `<priority>`. Optionally, you can specify a `<reason>`.
- `treeclosed-` or `treeopen`: Open the repository tree for merging

## Meta commands
- `ping`: Check if the bot is alive
- `help`: Print this help message
"#
}

#[cfg(test)]
pub static WAIT_FOR_BUILD_QUEUE: TestSyncMarker = TestSyncMarker::new();

#[cfg(test)]
pub static WAIT_FOR_APPROVAL_QUEUE: TestSyncMarker = TestSyncMarker::new();

/// The approval queue has handled a workflow completed event.
#[cfg(test)]
pub static WAIT_FOR_APPROVAL_WORKFLOW_COMPLETED_HANDLED: TestSyncMarker = TestSyncMarker::new();

#[cfg(test)]
pub static WAIT_FOR_MERGEABILITY_STATUS_REFRESH: TestSyncMarker = TestSyncMarker::new();

#[cfg(test)]
pub static WAIT_FOR_PR_STATUS_REFRESH: TestSyncMarker = TestSyncMarker::new();

/// Wait until a PR webhook has been handled.
#[cfg(test)]
pub static WAIT_FOR_WEBHOOK_COMPLETED: TestSyncMarker = TestSyncMarker::new();

#[cfg(test)]
pub static WAIT_FOR_MERGE_QUEUE: TestSyncMarker = TestSyncMarker::new();

/// The merge queue has attempted to merge a PR.
#[cfg(test)]
pub static WAIT_FOR_MERGE_QUEUE_MERGE_ATTEMPT: TestSyncMarker = TestSyncMarker::new();

/// The build queue has handled a workflow completed event.
#[cfg(test)]
pub static WAIT_FOR_WORKFLOW_COMPLETED_HANDLED: TestSyncMarker = TestSyncMarker::new();

#[cfg(not(test))]
pub(crate) fn now() -> DateTime<Utc> {
    Utc::now()
}

#[cfg(test)]
thread_local! {
    static MOCK_TIME: std::cell::RefCell<Option<DateTime<Utc>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn now() -> DateTime<Utc> {
    MOCK_TIME.with(|time| time.borrow_mut().unwrap_or_else(Utc::now))
}

#[cfg(test)]
async fn with_mocked_time<Fut: Future<Output = R>, R>(in_future: Duration, future: Fut) -> R {
    use tokio::runtime::RuntimeFlavor;

    // It is important to use this function only with a single threaded runtime,
    // otherwise the `MOCK_TIME` variable might get mixed up between different threads.
    assert_eq!(
        tokio::runtime::Handle::current().runtime_flavor(),
        RuntimeFlavor::CurrentThread
    );
    MOCK_TIME.with(|time| {
        *time.borrow_mut() = Some(Utc::now() + chrono::Duration::from_std(in_future).unwrap());
    });
    let res = future.await;
    MOCK_TIME.with(|time| {
        *time.borrow_mut() = None;
    });
    res
}

fn elapsed_time_since(date: DateTime<Utc>) -> Duration {
    let time: DateTime<Utc> = now();
    (time - date).to_std().unwrap_or(Duration::ZERO)
}

/// Corresponds to a single execution of a workflow.
#[derive(Clone, Debug)]
pub struct WorkflowRun {
    pub id: RunId,
    pub name: String,
    pub url: String,
    pub status: WorkflowStatus,
    /// ID of the executed workflow file
    pub workflow_id: WorkflowId,
    /// Returns the time of the latest run attempt of this run.
    pub last_attempt_started_at: DateTime<Utc>,
    pub duration: Option<Duration>,
}

pub struct FailedWorkflowRun {
    pub workflow_run: WorkflowRun,
    pub failed_jobs: Vec<Job>,
}

/// An access point to a single repository.
/// Can be used to query permissions for the repository, and also to perform various
/// actions using the stored client.
pub struct RepositoryState {
    pub client: GithubRepositoryClient,
    pub permissions: ArcSwap<UserPermissions>,
    pub config: ArcSwap<RepositoryConfig>,
}

impl RepositoryState {
    pub fn repository(&self) -> &GithubRepoName {
        self.client.repository()
    }

    /// Does this repository care about precise mergeability checks?
    pub fn cares_about_mergeability(&self) -> bool {
        let config = self.config.load();
        config.merge_queue_enabled || config.report_merge_conflicts
    }
}

#[derive(Default)]
pub struct RepositoryStore {
    repositories: RwLock<HashMap<GithubRepoName, Arc<RepositoryState>>>,
}

impl RepositoryStore {
    pub fn get(&self, name: &GithubRepoName) -> Option<Arc<RepositoryState>> {
        self.repositories.read().unwrap().get(name).cloned()
    }

    /// Adds a new repository to the store or updates the previous one.
    /// Returns true if a new repository was added.
    pub fn insert(&self, repo: RepositoryState) -> bool {
        self.repositories
            .write()
            .unwrap()
            .insert(repo.repository().clone(), Arc::new(repo))
            .is_none()
    }
    pub fn repo_count(&self) -> usize {
        self.repositories.read().unwrap().len()
    }
    pub fn repositories(&self) -> Vec<Arc<RepositoryState>> {
        self.repositories
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }
    pub fn repository_names(&self) -> Vec<GithubRepoName> {
        self.repositories.read().unwrap().keys().cloned().collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
pub enum PullRequestStatus {
    Closed,
    Draft,
    Merged,
    Open,
}

impl fmt::Display for PullRequestStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status_str = match self {
            PullRequestStatus::Closed => "closed",
            PullRequestStatus::Draft => "draft",
            PullRequestStatus::Merged => "merged",
            PullRequestStatus::Open => "open",
        };
        write!(f, "{status_str}")
    }
}

// Has to be kept in sync with the `Display` implementation above.
impl FromStr for PullRequestStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "closed" => Ok(PullRequestStatus::Closed),
            "draft" => Ok(PullRequestStatus::Draft),
            "merged" => Ok(PullRequestStatus::Merged),
            "open" => Ok(PullRequestStatus::Open),
            status => Err(format!("Invalid PR status {status}")),
        }
    }
}

#[derive(Debug, Clone)]
pub enum MergeType {
    Try {
        try_jobs: Vec<String>,
        nolimit: bool,
        fail_fast: bool,
    },
    Auto,
}

/// Commit author used to emulate old bors (homu).
fn bors_commit_author() -> CommitAuthor {
    CommitAuthor {
        name: "bors".to_string(),
        email: "bors@rust-lang.org".to_string(),
    }
}

/// HTML comment that marks the start of a bors ignore block.
/// The block is called "homu" to maintain compatibility with the old bors implementation
/// (called homu).
pub const IGNORE_BLOCK_START: &str = "<!-- homu-ignore:start -->";
/// HTML comment that marks the end of a bors ignore block.
pub const IGNORE_BLOCK_END: &str = "<!-- homu-ignore:end -->";

/// HTML comment that is not visible in a GitHub PR description, but is visible in the
/// generated auto-commit message
pub const COMMIT_BLOCK_START: &str = "<!-- bors-commit:start ";
pub const COMMIT_BLOCK_END: &str = " bors-commit:end -->";

/// Returns a string with the given content that will be ignored by bors on GitHub.
pub fn make_text_ignored_by_bors(text: &str) -> String {
    format!("{IGNORE_BLOCK_START}\n{text}\n{IGNORE_BLOCK_END}")
}

/// Remove homu-ignore blocks from the merge message and rewrite auto closing keywords.
pub fn normalize_merge_message(message: &str) -> String {
    let message = remove_homu_ignore_blocks(message);
    let message = remove_commit_block_markers(&message);
    neutralize_auto_closing_keywords(&message)
}

fn remove_homu_ignore_blocks(message: &str) -> String {
    static IGNORE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
        RegexBuilder::new(r"<!--\s*homu-ignore:start\s*-->.*?<!--\s*homu-ignore:end\s*-->")
            .multi_line(true)
            .case_insensitive(true)
            .dot_matches_new_line(true)
            .build()
            .unwrap()
    });

    IGNORE_REGEX.replace_all(message, "").into_owned()
}

/// Remove commit block header and footer, while keeping the content.
fn remove_commit_block_markers(message: &str) -> String {
    message
        .replace(COMMIT_BLOCK_START, "")
        .replace(COMMIT_BLOCK_END, "")
}

/// Rewrites issue closing keywords (`Fixes #1` -> `issue: #1`), so that the commit
/// doesn't re-close issues when pushed to forks or subtree repositories.
/// See <https://docs.github.com/en/get-started/writing-on-github/working-with-advanced-formatting/using-keywords-in-issues-and-pull-requests>
fn neutralize_auto_closing_keywords(message: &str) -> String {
    static CLOSING_KEYWORD_REGEX: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?xi)
            \b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)  # closing keyword
            (?:\s*:\s*|\s+)                              # `:` and/or whitespace
            (?P<reference>
                (?:[\w.-]+/[\w.-]+)?\#\d+                # #1 or owner/repo#1
                |
                https?://github\.com/[\w.-]+/[\w.-]+/issues/\d+  # full issue URL
            )
            ",
        )
        .unwrap()
    });
    CLOSING_KEYWORD_REGEX
        .replace_all(message, "issue: $reference")
        .into_owned()
}

pub fn create_merge_commit_message(pr: handlers::PullRequestData, merge_type: MergeType) -> String {
    use std::fmt::Write;

    /// Prefixes used to specify custom try jobs in PR descriptions.
    const CUSTOM_TRY_JOB_PREFIXES: &[&str] = &["try-job:", "try-jobs:"];

    let pr_number = pr.number();

    let reviewer = match &merge_type {
        MergeType::Try { .. } => "<try>",
        MergeType::Auto => pr.db.approver().unwrap_or("<unknown>"),
    };

    let pr_description = match &merge_type {
        // Only keep any lines starting with `CUSTOM_TRY_JOB_PREFIX`.
        // If we do not have any custom try jobs, keep the ones that might be in the PR
        // description.
        MergeType::Try {
            try_jobs,
            nolimit: _,
            fail_fast: _,
        } if try_jobs.is_empty() => pr
            .github
            .message
            .lines()
            .map(|l| l.trim())
            .filter(|l| {
                CUSTOM_TRY_JOB_PREFIXES
                    .iter()
                    .any(|prefix| l.starts_with(prefix))
            })
            .join("\n"),
        // If we do have custom jobs, ignore the original description completely
        MergeType::Try { .. } => String::new(),
        MergeType::Auto => pr.github.message.clone(),
    };
    let pr_description = normalize_merge_message(&pr_description);

    let mut message = format!(
        r#"Auto merge of #{pr_number} - {pr_label}, r={reviewer}

{pr_title}

{pr_description}"#,
        pr_label = pr.github.head_label,
        pr_title = pr.github.title,
    );

    match merge_type {
        MergeType::Try {
            try_jobs,
            nolimit,
            fail_fast,
        } => {
            for job in try_jobs {
                write!(message, "\n{} {job}", CUSTOM_TRY_JOB_PREFIXES[0]).unwrap();
            }
            if nolimit {
                writeln!(message, "\ntry-nolimit").unwrap();
            }
            if fail_fast {
                writeln!(message, "\ntry-fail-fast").unwrap();
            }
        }
        MergeType::Auto => {}
    }
    message
}

/// Hide all previous comments on the given PR with the given tag.
async fn hide_tagged_comments(
    repo: &RepositoryState,
    db: &PgDbClient,
    pr: &PullRequestModel,
    tag: CommentTag,
) -> anyhow::Result<()> {
    let outdated = db
        .get_tagged_bot_comments(repo.repository(), pr.number, tag)
        .await?;
    for comment in outdated {
        let hide_comment = repo
            .client
            .hide_comment(&comment.node_id, HideCommentReason::Outdated);
        let delete_comment_from_db = db.delete_tagged_bot_comment(&comment);

        // Send the requests concurrently, as they are independent of one another.
        // If we fail to hide the comment, delete it from the DB anyway, it is best-effort after
        // all.
        let (res1, res2) = tokio::join!(hide_comment, delete_comment_from_db);
        res1?;
        res2?;
    }
    Ok(())
}
