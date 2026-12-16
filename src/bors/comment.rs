use crate::bors::approval::ApprovalNote;
use crate::bors::command::CommandPrefix;
use crate::bors::{FailedWorkflowRun, WorkflowRun};
use crate::database::PullRequestModel;
use crate::github::{GithubRepoName, GithubUser, PullRequest, PullRequestNumber};
use crate::utils::text::pluralize;
use crate::{TreeState, database::WorkflowStatus, github::CommitSha};
use itertools::Itertools;
use octocrab::models::workflows::{Conclusion, Job};
use serde::Serialize;
use std::fmt::Write;
use std::time::Duration;

/// A comment that can be posted to a pull request.
pub struct Comment {
    text: String,
    metadata: Option<CommentMetadata>,
    tag: Option<CommentTag>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
pub enum CommentMetadata {
    TryBuildCompleted { merge_sha: String },
    BuildCompleted { base_ref: String, merge_sha: String },
}

/// A tag for a comment, used to identify the comment.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum CommentTag {
    TryBuildStarted,
    AutoBuildStarted,
    MergeConflict,
    /// A squash operation was started on a PR.
    SquashStarted,
}

impl Comment {
    pub fn new(text: String) -> Self {
        Self {
            text,
            metadata: None,
            tag: None,
        }
    }

    pub fn with_tag(mut self, tag: CommentTag) -> Self {
        self.tag = Some(tag);
        self
    }

    pub fn tag(&self) -> Option<CommentTag> {
        self.tag
    }

    pub fn render(&self) -> String {
        if let Some(metadata) = &self.metadata {
            format!(
                "{}\n<!-- homu: {} -->",
                self.text,
                serde_json::to_string(metadata).unwrap()
            )
        } else {
            self.text.clone()
        }
    }
}

pub fn try_build_succeeded_comment(
    mut workflows: Vec<WorkflowRun>,
    commit_sha: CommitSha,
    parent_sha: CommitSha,
) -> Comment {
    let mut text = String::from(":sunny: Try build successful");

    workflows.sort_by(|a, b| a.name.cmp(&b.name));

    // If there is only a single workflow (the common case), compress the output
    // so that it doesn't take so much space
    if workflows.len() == 1 {
        writeln!(text, " ([{}]({}))", workflows[0].name, workflows[0].url).unwrap();
    } else {
        let workflows_status = list_workflows_status(&workflows);
        writeln!(text, "\n{workflows_status}").unwrap();
    }
    writeln!(
        text,
        r#"Build commit: {commit_sha} (`{commit_sha}`)
Base parent: {parent_sha} (`{parent_sha}`)"#,
    )
    .unwrap();

    Comment {
        text,
        metadata: Some(CommentMetadata::TryBuildCompleted {
            merge_sha: commit_sha.to_string(),
        }),
        tag: None,
    }
}

pub fn cant_find_last_parent_comment() -> Comment {
    Comment::new(":exclamation: There was no previous build. Please set an explicit parent or remove the `parent=last` argument to use the default parent.".to_string())
}

pub fn too_many_try_jobs_comment(max_jobs: usize) -> Comment {
    Comment::new(format!(
        r#":exclamation: You cannot specify more than {max_jobs} try jobs.

*Hint*: Use `@bors try jobs=... nolimit` to allow running an arbitrary number of try jobs."
"#
    ))
}

pub fn no_try_build_in_progress_comment() -> Comment {
    Comment::new(
        ":exclamation: There is currently no try build in progress on this PR.".to_string(),
    )
}

pub fn no_auto_build_in_progress_comment(
    bot_prefix: &CommandPrefix,
    has_pending_try_build: bool,
) -> Comment {
    let mut msg =
        ":exclamation: There is currently no auto build in progress on this PR.".to_string();
    if has_pending_try_build {
        writeln!(
            msg,
            "\n\n*Hint*: There is a pending try build on this PR. Maybe you meant to cancel it? You can do that using `{bot_prefix} try cancel`."
        )
            .unwrap();
    }
    Comment::new(msg)
}

pub fn try_build_cancelled_with_failed_workflow_cancel_comment() -> Comment {
    Comment::new(
        "Try build was cancelled. It was not possible to cancel some workflows.".to_string(),
    )
}

pub fn try_build_cancelled_comment(workflow_urls: impl Iterator<Item = String>) -> Comment {
    let mut comment = r#"Try build cancelled. Cancelled workflows:"#.to_string();
    for url in workflow_urls {
        comment += format!("\n- {url}").as_str();
    }
    writeln!(comment, "\n\n**Hint**: if you want to run another try build, you do not need to manually cancel the previous one. Just run `@bors try` and bors will cancel the previous build automatically.").unwrap();

    Comment::new(comment)
}

pub fn build_failed_comment(
    repo: &GithubRepoName,
    commit_sha: CommitSha,
    failed_workflows: Vec<FailedWorkflowRun>,
    error_context: Option<String>,
    rollup_triage: Option<String>,
) -> Comment {
    let mut msg = format!(":broken_heart: Test for {commit_sha} failed");
    let mut workflow_links = failed_workflows
        .iter()
        .map(|w| format!("[{}]({})", w.workflow_run.name, w.workflow_run.url));
    if !failed_workflows.is_empty() {
        write!(msg, ": {}", workflow_links.join(", ")).unwrap();
        write!(msg, "{}", format_failed_jobs(failed_workflows, repo, false)).unwrap();
    }

    if let Some(error_context) = error_context {
        writeln!(msg, "\n{error_context}").unwrap();
    }
    if let Some(rollup_triage) = rollup_triage {
        writeln!(msg, "\n{rollup_triage}").unwrap();
    }

    Comment::new(msg)
}

/// A hardcoded logic for rust-lang/rust, to strip auto/try prefixes.
pub fn normalize_job_name(name: &str) -> String {
    name.split_once(" - ")
        .map(|(_, rest)| rest)
        .unwrap_or(name)
        .to_string()
}

pub fn format_failed_jobs(
    failed_workflows: Vec<FailedWorkflowRun>,
    repo: &GithubRepoName,
    include_bors_try: bool,
) -> String {
    let mut failed_jobs: Vec<Job> = failed_workflows
        .into_iter()
        .flat_map(|w| w.failed_jobs)
        // When multiple jobs are executed and one fails, the rest is cancelled.
        // But showing the cancelled jobs as failed is not very useful, so we filter them out
        .filter(|j| j.conclusion != Some(Conclusion::Cancelled))
        .collect();
    failed_jobs.sort_by(|l, r| l.name.cmp(&r.name));

    if failed_jobs.is_empty() {
        return String::new();
    }

    let mut msg = format!(". Failed {}:\n\n", pluralize("job", failed_jobs.len()));

    let max_jobs_to_show = 5;
    for job in failed_jobs.iter().take(max_jobs_to_show) {
        // Ignore this special conclusion job, as it's not very useful to show its error
        if job.name == "bors build finished" {
            continue;
        }

        let logs_url = job.html_url.to_string();
        let enhanced_logs_url = format!(
            "https://triage.rust-lang.org/gha-logs/{}/{}/{}",
            repo.owner(),
            repo.name(),
            job.id
        );
        writeln!(
            msg,
            "- `{}` ([web logs]({}), [enhanced plaintext logs]({}))",
            job.name, logs_url, enhanced_logs_url
        )
        .unwrap();
    }
    if failed_jobs.len() > max_jobs_to_show {
        let remaining = failed_jobs.len() - max_jobs_to_show;
        writeln!(
            msg,
            "- (and {remaining} other {})",
            pluralize("job", remaining)
        )
        .unwrap();
    }
    if include_bors_try {
        writeln!(msg, "\nAfter fixing the problem, consider running a try job for the failed job before re-approving:").unwrap();
        writeln!(msg, "```").unwrap();
        writeln!(
            msg,
            "@bors try jobs={}",
            failed_jobs
                .iter()
                .take(max_jobs_to_show)
                .map(|job| normalize_job_name(&job.name))
                .join(",")
        )
        .unwrap();
        write!(msg, "```").unwrap();
    }

    msg
}

pub fn try_build_started_comment(
    head_sha: &CommitSha,
    merge_sha: &CommitSha,
    bot_prefix: &CommandPrefix,
    cancelled_workflow_urls: Vec<String>,
) -> Comment {
    let mut msg = format!(":hourglass: Trying commit {head_sha} with merge {merge_sha}…\n\n");

    if !cancelled_workflow_urls.is_empty() {
        writeln!(
            msg,
            "(The previously running try build was automatically cancelled.)\n"
        )
        .unwrap();
    }

    writeln!(
        msg,
        "To cancel the try build, run the command `{bot_prefix} try cancel`."
    )
    .unwrap();

    Comment::new(msg).with_tag(CommentTag::TryBuildStarted)
}

pub fn append_workflow_links_to_comment(comment_content: &mut String, workflow_urls: Vec<String>) {
    if !comment_content.ends_with("\n") {
        comment_content.push('\n');
    }

    if workflow_urls.len() == 1 {
        comment_content.push_str(&format!("\n**Workflow**: {}", workflow_urls[0]));
    } else {
        comment_content.push_str("\n**Workflows**:\n\n");
        for url in workflow_urls {
            comment_content.push_str(&format!("- {url}\n"));
        }
    }
}

pub fn merge_attempt_merge_conflict_comment(branch: &str) -> Comment {
    let message = format!(
        r#":lock: Merge conflict

A merge attempt failed due to a merge conflict. Please rebase on top of the latest base
branch, and let the reviewer approve again.

<details><summary>How do I rebase?</summary>

Assuming `self` is your fork and `upstream` is this repository,
 you can resolve the conflict following these steps:

1. `git checkout {branch}` *(switch to your branch)*
2. `git fetch upstream HEAD` *(retrieve the latest base branch)*
3. `git rebase upstream/HEAD -p` *(rebase on top of it)*
4. Follow the on-screen instruction to resolve conflicts (check `git status` if you got lost).
5. `git push self {branch} --force-with-lease` *(update this PR)*

You may also read
 [*Git Rebasing to Resolve Conflicts* by Drew Blessing](http://blessing.io/git/git-rebase/open-source/2015/08/23/git-rebasing-to-resolve-conflicts.html)
 for a short tutorial.

Please avoid the ["**Resolve conflicts**" button](https://help.github.com/articles/resolving-a-merge-conflict-on-github/) on GitHub.
 It uses `git merge` instead of `git rebase` which makes the PR commit history more difficult to read.

Sometimes step 4 will complete without asking for resolution. This is usually due to difference between how `Cargo.lock` conflict is
handled during merge and rebase. This is normal, and you should still perform step 5 to update this PR.

</details>
"#
    );
    Comment::new(message).with_tag(CommentTag::MergeConflict)
}

#[allow(clippy::too_many_arguments)]
pub fn approved_comment(
    web_url: &str,
    repo: &GithubRepoName,
    commit_sha: &CommitSha,
    reviewer: &str,
    unknown_reviewers: Vec<String>,
    tree_state: TreeState,
    had_failed_auto_build: bool,
    note: Option<ApprovalNote>,
    merge_queue_enabled: bool,
    suspicious_self_approve: bool,
) -> Comment {
    let approve_emoji = if is_holiday_season() {
        "star2"
    } else {
        "pushpin"
    };

    let tentative_approval = matches!(note, Some(ApprovalNote::TentativeApproval));
    let mut comment = if tentative_approval {
        format!(
            r":{approve_emoji}: Commit {commit_sha} has been tentatively approved by `{reviewer}`

It will be put into the [queue]({web_url}/queue/{}) for this repository once PR CI succeeds.
",
            repo.name()
        )
    } else {
        format!(
            r":{approve_emoji}: Commit {commit_sha} has been approved by `{reviewer}`

It is now in the [queue]({web_url}/queue/{}) for this repository.
",
            repo.name()
        )
    };

    if had_failed_auto_build {
        writeln!(
            comment,
            "\nA failed build status on this PR was cleared due to the approval."
        )
        .unwrap();
    }

    if let Some(note) = note {
        match note {
            ApprovalNote::PrCiIsFailing => {
                writeln!(
                    comment,
                    "\n> [!WARNING]\n> This PR was force-approved despite failing PR CI."
                )
                .unwrap();
            }
            ApprovalNote::TentativeApproval => {}
        }
    }

    if !unknown_reviewers.is_empty() {
        writeln!(
            comment,
            "\n:warning: The following reviewer(s) could not be found: `{}`",
            unknown_reviewers.join(", ")
        )
        .unwrap();
    }
    if let TreeState::Closed {
        priority,
        source,
        reason,
    } = tree_state
    {
        let tree_emoji = if is_holiday_season() {
            "christmas_tree"
        } else {
            "evergreen_tree"
        };
        writeln!(comment, "\n:{tree_emoji}: The tree is currently [closed]({source}) for pull requests below priority {priority}. This pull request will be tested once the tree is reopened.").unwrap();
        if let Some(reason) = reason {
            writeln!(
                comment,
                r#"
Reason for tree closure: `{reason}`
"#
            )
            .unwrap();
        }
    }
    if !merge_queue_enabled {
        writeln!(
            comment,
            r#"

> [!WARNING]
> Bors is not used for merging PRs on this repository.
> You may want to use `@rustbot merge` or merge the PR via the GitHub UI instead.
"#
        )
        .unwrap();
    }
    if suspicious_self_approve {
        writeln!(
            comment,
            r#"

> [!WARNING]
> You used `r+` on your own PR. Check if you didn't forget to `r=` some reviewer(s)!
"#
        )
        .unwrap();
    }

    Comment::new(comment)
}

pub fn tentative_approval_removed_comment(
    repo: &GithubRepoName,
    pr: &PullRequest,
    approved_sha: &str,
) -> Comment {
    Comment::new(format!(
        r#":x: Commit {approved_sha} has been unapproved due to PR CI failure. Reapprove it with `@bors r+ force` if you want to ignore the failure.

[View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/{}/{}/{}/{}..{approved_sha})
"#,
        repo.owner(),
        repo.name(),
        pr.number,
        pr.base.sha
    ))
}

pub fn tentative_approval_timed_out_comment(commit_sha: &CommitSha, timeout: Duration) -> Comment {
    Comment::new(format!(
        ":x: Commit {commit_sha} has been unapproved because PR CI timed out after `{}s`.",
        timeout.as_secs()
    ))
}

pub fn tentative_approval_failed_comment(commit_sha: &CommitSha) -> Comment {
    Comment::new(format!(
        ":x: Cannot approve commit {commit_sha}, because CI currently fails on this PR. Use `@bors r+ force` to override the PR CI check."
    ))
}

pub fn approve_non_open_pr_comment() -> Comment {
    Comment::new(":clipboard: Only open, non-draft PRs can be approved.".to_string())
}

pub fn force_non_approve_pr_comment() -> Comment {
    Comment::new(":clipboard: Only approved PRs can be forced.".to_string())
}

pub fn unapprove_non_open_pr_comment() -> Comment {
    Comment::new(":clipboard: Only unclosed PRs can be unapproved.".to_string())
}

pub fn unapprove_not_approved() -> Comment {
    Comment::new("This pull request was not previously approved.".to_string())
}

pub fn approve_wip_title(keyword: &str) -> Comment {
    Comment::new(format!(
        r":clipboard: Looks like this PR is still in progress, ignoring approval.

*Hint*: Remove **{keyword}** from this PR's title when it is ready for review.
"
    ))
}

pub fn approve_blocking_labels_present(blocking_labels: &[&str]) -> Comment {
    let labels = blocking_labels
        .iter()
        .map(|label| format!("`{label}`"))
        .join(", ");
    let label_removals = blocking_labels
        .iter()
        .map(|label| format!("-{label}"))
        .join(" ");
    Comment::new(format!(
        r#":clipboard: This PR cannot be approved because it currently has the following {}: {labels}.

**Hint**: If these labels are no longer accurate, you can remove them with `@rustbot label {label_removals}`."#,
        pluralize("label", blocking_labels.len()),
    ))
}

pub fn approve_merge_conflict_comment() -> Comment {
    Comment::new(
        ":clipboard: This PR cannot be approved because it has merge conflicts. Please [resolve the merge conflicts by rebasing](https://rustc-dev-guide.rust-lang.org/git.html#rebasing-and-conflicts), and try again.".to_string()
    )
}

pub fn delegate_try_builds_comment(
    delegatee: &GithubUser,
    legacy: bool,
    bot_prefix: &CommandPrefix,
) -> Comment {
    Comment::new(format!(
        r":v: @{}, you can now perform try builds on this pull request!
{}
You can now post `{bot_prefix} try` to start a try build.
    ",
        delegatee.username,
        delegation_legacy_warning(legacy)
    ))
}

/// `delegatee` is the user who received the delegation privileges, while `delegator` is the user
/// who gave these privileges to the `delegatee`.
pub fn delegate_comment(
    pr: &PullRequestModel,
    base_sha: &CommitSha,
    current_sha: &CommitSha,
    delegatee: &GithubUser,
    delegator: &str,
    legacy: bool,
    bot_prefix: &CommandPrefix,
) -> Comment {
    Comment::new(format!(
        r#":v: @{}, you can now approve this pull request!

If @{delegator} told you to "`r=me`" after making some further change, then please make that change and post `{bot_prefix} r={delegator}`.
{}
[View changes since this delegation](https://triage.rust-lang.org/gh-changes-since/{}/{}/{}/{base_sha}..{current_sha}).
"#,
        delegatee.username,
        delegation_legacy_warning(legacy),
        pr.repository.owner(),
        pr.repository.name(),
        pr.number,
    ))
}

fn delegation_legacy_warning(legacy: bool) -> String {
    if legacy {
        r#"
> [!WARNING]
> You used the legacy format of the delegate command.
> The new format is `@bors delegate[=<username>] [<try|review>]`.
"#
        .to_string()
    } else {
        String::new()
    }
}

pub fn build_timed_out_comment(timeout: Duration) -> Comment {
    Comment::new(format!(
        ":boom: Test timed out after `{}`s",
        timeout.as_secs()
    ))
}

fn list_workflows_status(workflows: &[WorkflowRun]) -> String {
    workflows
        .iter()
        .map(|w| {
            format!(
                "- [{}]({}) {}",
                w.name,
                w.url,
                match w.status {
                    WorkflowStatus::Success => ":white_check_mark:",
                    WorkflowStatus::Failure => ":x:",
                    WorkflowStatus::Pending => ":question:",
                }
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn auto_build_started_comment(head_sha: &CommitSha, merge_sha: &CommitSha) -> Comment {
    Comment::new(format!(
        ":hourglass: Testing commit {head_sha} with merge {merge_sha}..."
    ))
    .with_tag(CommentTag::AutoBuildStarted)
}

pub fn auto_build_succeeded_comment(
    mut workflows: Vec<WorkflowRun>,
    approved_by: &str,
    merge_sha: &CommitSha,
    base_ref: &str,
    duration: Option<Duration>,
) -> Comment {
    workflows.sort_by(|a, b| a.name.cmp(&b.name));
    let urls = workflows
        .iter()
        .map(|w| format!("[{}]({})", w.name, w.url))
        .collect::<Vec<_>>()
        .join(", ");

    let duration = if let Some(dur) = duration {
        format_duration(dur)
    } else {
        "Unknown duration".to_string()
    };

    Comment {
        text: format!(
            r#":sunny: Test successful - {urls}
Approved by: `{approved_by}`
Duration: `{duration}`
Pushing {merge_sha} to `{base_ref}`..."#
        ),
        metadata: Some(CommentMetadata::BuildCompleted {
            base_ref: base_ref.to_owned(),
            merge_sha: merge_sha.0.clone(),
        }),
        tag: None,
    }
}

fn format_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;

    let mut res = String::new();

    if hours > 0 {
        res.push_str(&format!("{hours}h "));
    }
    if minutes > 0 {
        res.push_str(&format!("{minutes}m "));
    }
    if seconds > 0 {
        res.push_str(&format!("{seconds}s"));
    }

    res.trim().to_string()
}

pub fn auto_build_push_failed_comment(error: &str) -> Comment {
    Comment::new(format!(
        ":eyes: Test was successful, but fast-forwarding failed: {error}"
    ))
}

pub fn merge_conflict_comment(
    pr_db: &PullRequestModel,
    base_sha: &CommitSha,
    source: Option<PullRequestNumber>,
    unapproved_sha: Option<&str>,
) -> Comment {
    Comment::new(format!(
        r#":umbrella: The latest upstream changes{} made this pull request unmergeable. Please [resolve the merge conflicts by rebasing](https://rustc-dev-guide.rust-lang.org/git.html#rebasing-and-conflicts).{}"#,
        source
            .map(|n| format!(" (presumably #{n})"))
            .unwrap_or_default(),

        // The PR was unapproved
        if let Some(unapproved_sha) = unapproved_sha {
            format!(r#"

This pull request was unapproved.

[View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/{}/{}/{}/{base_sha}..{unapproved_sha})
"#,
                    pr_db.repository.owner(),
                    pr_db.repository.name(),
                    pr_db.number,
            )
        } else {
            String::new()
        }
    )).with_tag(CommentTag::MergeConflict)
}

// :-)
fn is_holiday_season() -> bool {
    #[cfg(test)]
    return false;
    #[cfg(not(test))]
    {
        use chrono::{Datelike, Utc};
        let now = Utc::now();
        now.month() == 12 && now.day() <= 25
    }
}
