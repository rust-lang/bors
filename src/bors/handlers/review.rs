use crate::bors::RepositoryState;
use crate::bors::approval::{ApprovalNote, PrCiStatus, get_pr_ci_status};
use crate::bors::command::{Approver, CommandPrefix, Delegatee, QueueProperties};
use crate::bors::command::{DelegateCommand, RollupMode};
use crate::bors::comment::{
    approve_blocking_labels_present, approve_merge_conflict_comment, approve_non_open_pr_comment,
    approve_wip_title, approved_comment, delegate_comment, delegate_try_builds_comment,
    force_non_approve_pr_comment, tentative_approval_failed_comment, unapprove_non_open_pr_comment,
    unapprove_not_approved,
};
use crate::bors::handlers::{InvalidationInfo, InvalidationReason, PullRequestData, deny_request};
use crate::bors::handlers::{has_permission, invalidate_pr};
use crate::bors::labels::handle_label_trigger;
use crate::bors::merge_queue::MergeQueueSender;
use crate::bors::{Comment, PullRequestStatus};
use crate::database::{ApprovalInfo, ApprovalMode, PullRequestModel};
use crate::database::{ApprovalStatus, DelegatedPermission};
use crate::database::{MergeableState, TreeState};
use crate::github::{CommitSha, LabelTrigger, PullRequest, PullRequestInfo};
use crate::github::{GithubUser, PullRequestNumber};
use crate::permissions::PermissionType;
use crate::{BorsContext, PgDbClient, ZulipClient};
use std::sync::Arc;
use tracing::log;

/// Change queue properties (approval status, rollup mode, etc.) of a pull request.
pub(super) async fn command_change_queue_properties(
    ctx: Arc<BorsContext>,
    repo: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    comment_author: &GithubUser,
    props: QueueProperties,
    merge_queue_tx: &MergeQueueSender,
) -> anyhow::Result<()> {
    assert!(!props.is_empty());

    // Permission check
    let permission = props.required_permissions();
    if !has_permission(&repo, comment_author, pr, permission).await? {
        deny_request(&repo, &db, pr.number(), comment_author, permission).await?;
        return Ok(());
    }

    // Check rollup mode validity
    let is_rollup = db.is_rollup(pr.db).await?;
    if let Some(rollup) = props.rollup
        && rollup != RollupMode::Never
        && is_rollup
    {
        repo.client
            .post_comment(pr.number(), rollup_pr_invalid_rollup_mode_comment(), &db)
            .await?;
        return Ok(());
    }

    // We are (also) approving, which has a lot of additional logic
    if let Some(approver) = &props.approver {
        tracing::info!("Approving: {props:?}");

        let pr_ci_status = get_pr_ci_status(&repo, pr.github).await?;
        let approval_mode = compute_approval_mode_for_approval(pr, &pr_ci_status, props.force);

        if let Some(error_comment) = check_pr_approval_validity(pr, &repo).await? {
            repo.client
                .post_comment(pr.number(), error_comment, &db)
                .await?;
            return Ok(());
        }

        if matches!(approval_mode, ApprovalMode::Tentative)
            && matches!(pr_ci_status, PrCiStatus::Failed)
        {
            repo.client
                .post_comment(
                    pr.number(),
                    tentative_approval_failed_comment(&pr.github.head.sha),
                    &db,
                )
                .await?;
            return Ok(());
        }

        let suspicious_self_approve =
            is_suspicious_self_approve(pr, comment_author, approver, is_rollup);

        let approver = match approver {
            Approver::Myself => comment_author.username.clone(),
            Approver::Specified(approver) => normalize_approvers(approver).join(","),
        };

        let approved_sha = pr.github.head.sha.clone();
        let approval_info = ApprovalInfo {
            approver: approver.clone(),
            sha: approved_sha.to_string(),
        };

        db.set_pr_queue_properties(
            pr.db,
            Some(approval_info),
            // We always overwrite the approval mode
            Some(approval_mode),
            props.rollup,
            props.priority,
            props.note,
        )
        .await?;

        let priority = props.priority.or(pr.db.priority.map(|p| p as u32));

        let unknown_reviewers = check_unknown_reviewers(&repo, &approver);
        let had_failed_auto_build = pr
            .db
            .auto_build
            .as_ref()
            .map(|b| b.status.is_failure())
            .unwrap_or(false);

        // Re-approval should act as a retry
        if had_failed_auto_build {
            ctx.db.clear_auto_build(pr.db).await?;
        }

        let mut tree_state = ctx
            .db
            .get_repository(repo.repository())
            .await?
            .map(|r| r.tree_state.clone())
            .unwrap_or(TreeState::Open);

        // If the PR has high enough priority, do not post the tree closed message
        if let TreeState::Closed {
            priority: tree_priority,
            ..
        } = &tree_state
            && let Some(priority) = priority
            && priority >= *tree_priority
        {
            tree_state = TreeState::Open;
        }

        let approval_note = if matches!(pr_ci_status, PrCiStatus::Failed) {
            Some(ApprovalNote::PrCiIsFailing)
        } else if matches!(approval_mode, ApprovalMode::Tentative) {
            Some(ApprovalNote::TentativeApproval)
        } else {
            None
        };

        let merge_queue_enabled = repo.config.load().merge_queue_enabled;

        // We send the response comment eagerly, even if the approval is tentative
        // This is an optimistic happy path, which reduces the total number of sent comments on average
        // If we only responded with a temporary tentative approval comment, we would then have to
        // confirm it with another comment once PR CI would succeed.
        // In this way, we will only send another comment if PR CI fails.
        repo.client
            .post_comment(
                pr.db.number,
                approved_comment(
                    ctx.get_web_url(),
                    repo.repository(),
                    &approved_sha,
                    &approver,
                    unknown_reviewers,
                    tree_state,
                    had_failed_auto_build,
                    approval_note,
                    merge_queue_enabled,
                    suspicious_self_approve,
                ),
                &ctx.db,
            )
            .await?;

        // Eagerly apply label changes, even if we are only in a tentative approval, so that the PR
        // gets out of the reviewer's GitHub queue
        handle_label_trigger(
            &repo,
            &PullRequestInfo::from(pr.github.clone()),
            LabelTrigger::Approved,
        )
        .await?;
    } else {
        tracing::info!("Changing queue properties: {props:?}");

        let approval_mode = if props.force {
            let is_at_least_tentatively_approved = match pr.db.approval_status {
                ApprovalStatus::NotApproved => false,
                ApprovalStatus::TentativelyApproved(_) | ApprovalStatus::Approved(_) => true,
            };
            if !is_at_least_tentatively_approved {
                repo.client
                    .post_comment(pr.number(), force_non_approve_pr_comment(), &db)
                    .await?;
                return Ok(());
            }

            Some(ApprovalMode::Eager)
        } else {
            None
        };
        db.set_pr_queue_properties(
            pr.db,
            None,
            approval_mode,
            props.rollup,
            props.priority,
            props.note,
        )
        .await?;
    };

    // Notify the merge queue that the queue properties of some PR have changed
    merge_queue_tx.notify().await?;
    Ok(())
}

/// Suspicious self approvals are when a PR author r+ their own PR.
/// The "suspicious" part relates not to the approval itself, but to the possibility of the PR
/// author forgetting to r= a reviewer.
/// See https://github.com/rust-lang/bors/issues/918 for more details.
fn is_suspicious_self_approve(
    pr: PullRequestData<'_>,
    comment_author: &GithubUser,
    approver: &Approver,
    is_rollup: bool,
) -> bool {
    // Only check this for r+
    let Approver::Myself = approver else {
        return false;
    };

    // Do not consider rollups, for those the author almost always uses r+.
    if is_rollup {
        return false;
    }

    pr.github.author.id == comment_author.id
}

/// Calculates the command approval mode when we are doing an approval (`r+` or `r=`).
fn compute_approval_mode_for_approval(
    pr: PullRequestData<'_>,
    pr_ci_status: &PrCiStatus,
    is_force: bool,
) -> ApprovalMode {
    let already_fully_approved = pr.db.is_fully_approved();
    match (is_force, pr_ci_status) {
        // If force is explicitly provided, force approval
        (true, _) => ApprovalMode::Eager,
        // Otherwise, if PR CI is already green, just treat the approval as eager
        (false, PrCiStatus::Success) => ApprovalMode::Eager,
        // In other situations, it will be a tentative approval...
        (false, PrCiStatus::Failed | PrCiStatus::Pending { .. } | PrCiStatus::NotStarted) => {
            // ...unless when the PR was already fully approved previously.
            // Then we keep its full approval status.
            if already_fully_approved {
                ApprovalMode::Eager
            } else {
                ApprovalMode::Tentative
            }
        }
    }
}

/// Check if the specified approvers exist as GitHub users or teams.
fn check_unknown_reviewers(repo: &RepositoryState, approvers: &str) -> Vec<String> {
    let directory = repo.permissions.load();

    approvers
        .split(',')
        .filter(|approver| !directory.user_exists(approver) && !directory.team_exists(approver))
        .map(str::to_string)
        .collect()
}

/// Normalize approvers (given after @bors r=) by removing leading @, possibly from multiple
/// usernames split by a comma.
fn normalize_approvers(approvers: &str) -> Vec<String> {
    approvers
        .split(',')
        .map(|approver| approver.trim_start_matches('@').to_string())
        .collect::<Vec<String>>()
}

/// Keywords that will prevent an approval if they appear in the PR's title.
/// They are checked in a case-insensitive manner.
const WIP_KEYWORDS: &[&str] = &["wip", "[do not merge]"];

/// Check that the given PR can be approved in its current state.
/// Returns `Ok(Some(comment))` if it **cannot** be approved; the comment should be sent to the
/// pull request.
async fn check_pr_approval_validity(
    pr: PullRequestData<'_>,
    repo: &RepositoryState,
) -> anyhow::Result<Option<Comment>> {
    // Check PR status
    if !matches!(pr.github.status, PullRequestStatus::Open) {
        return Ok(Some(approve_non_open_pr_comment()));
    }

    // Check WIP title
    let title = pr.github.title.to_lowercase();
    if let Some(wip_kw) = WIP_KEYWORDS.iter().find(|kw| title.contains(*kw)) {
        return Ok(Some(approve_wip_title(wip_kw)));
    }

    // Check blocking labels
    let config = repo.config.load();
    let blocking_labels: Vec<&str> = pr
        .github
        .labels
        .iter()
        .map(|label| label.as_str())
        .filter(|label| {
            config
                .labels_blocking_approval
                .iter()
                .any(|blocking_label| blocking_label == label)
        })
        .collect();
    if !blocking_labels.is_empty() {
        return Ok(Some(approve_blocking_labels_present(&blocking_labels)));
    }

    let mergeable_state = MergeableState::from(pr.github.mergeable_state.clone());
    if mergeable_state == MergeableState::HasConflicts {
        return Ok(Some(approve_merge_conflict_comment()));
    }

    Ok(None)
}

/// Unapprove a pull request.
/// Pull request's author can also unapprove the pull request.
pub(super) async fn command_unapprove(
    repo_state: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
    comment_url: &str,
) -> anyhow::Result<()> {
    let pr_num = pr.number();

    tracing::info!("Unapproving PR {pr_num}");
    let can_unapprove = has_permission(&repo_state, author, pr, PermissionType::Review).await?
        || author.id == pr.github.author.id;
    if !can_unapprove {
        deny_request(&repo_state, &db, pr_num, author, PermissionType::Review).await?;
        return Ok(());
    };

    if !matches!(
        pr.github.status,
        PullRequestStatus::Open | PullRequestStatus::Draft
    ) {
        repo_state
            .client
            .post_comment(pr_num, unapprove_non_open_pr_comment(), &db)
            .await?;
        return Ok(());
    }

    let Some(approved_sha) = pr.db.approved_sha() else {
        repo_state
            .client
            .post_comment(pr_num, unapprove_not_approved(), &db)
            .await?;
        return Ok(());
    };

    invalidate_pr(
        &repo_state,
        &db,
        pr.db,
        pr.github,
        InvalidationInfo::new(InvalidationReason::Unapproval {
            base_sha: pr.github.base.sha.clone(),
            previously_approved_sha: CommitSha(approved_sha.to_owned()),
        })
        .with_comment_url(comment_url.to_string()),
        None,
    )
    .await?;

    Ok(())
}

/// Delegate permissions of a pull request to its author.
pub(super) async fn command_delegate(
    repo_state: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
    delegate_cmd: DelegateCommand,
    bot_prefix: &CommandPrefix,
) -> anyhow::Result<()> {
    tracing::info!(
        "Delegating PR {} to {} ({} permission)",
        pr.number(),
        match &delegate_cmd.delegatee {
            Delegatee::PullRequestAuthor | Delegatee::PullRequestAuthorLegacy => "PR author",
            Delegatee::User(user) => user,
        },
        delegate_cmd.permission
    );
    if !sufficient_delegate_permission(repo_state.clone(), author) {
        deny_request(
            &repo_state,
            &db,
            pr.number(),
            author,
            PermissionType::Review,
        )
        .await?;
        return Ok(());
    }

    let delegatee = match &delegate_cmd.delegatee {
        Delegatee::PullRequestAuthor | Delegatee::PullRequestAuthorLegacy => {
            pr.github.author.clone()
        }
        Delegatee::User(username) => {
            let user = repo_state.client.get_user(username).await;
            match user {
                Ok(user) => user,
                Err(error) => {
                    log::error!("Cannot fetch delegatee username `{username}`: {error:?}");
                    repo_state
                        .client
                        .post_comment(
                            pr.number(),
                            Comment::new(format!(
                                "Cannot fetch information about user `{username}`."
                            )),
                            &db,
                        )
                        .await?;
                    return Ok(());
                }
            }
        }
    };

    db.delegate(pr.db, delegatee.id, delegate_cmd.permission)
        .await?;
    notify_of_delegation(
        &repo_state,
        &db,
        pr.db,
        pr.github,
        &author.username,
        &delegatee,
        delegate_cmd,
        bot_prefix,
    )
    .await
}

/// Revoke any previously granted delegation.
pub(super) async fn command_undelegate(
    repo_state: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
) -> anyhow::Result<()> {
    tracing::info!("Undelegating PR {} approval", pr.number());
    if !has_permission(&repo_state, author, pr, PermissionType::Review).await? {
        deny_request(
            &repo_state,
            &db,
            pr.number(),
            author,
            PermissionType::Review,
        )
        .await?;
        return Ok(());
    }
    db.undelegate(pr.db).await
}

pub struct TreeCloseArguments<'a> {
    pub priority: u32,
    pub reason: Option<String>,
    pub comment_url: &'a str,
}

pub(super) async fn command_close_tree(
    repo_state: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
    args: TreeCloseArguments<'_>,
    merge_queue_tx: &MergeQueueSender,
    zulip_api: Option<&ZulipClient>,
) -> anyhow::Result<()> {
    use std::fmt::Write;

    let TreeCloseArguments {
        priority,
        reason,
        comment_url,
    } = args;

    if !sufficient_approve_permission(repo_state.clone(), author) {
        deny_request(
            &repo_state,
            &db,
            pr.number(),
            author,
            PermissionType::Review,
        )
        .await?;
        return Ok(());
    };
    db.upsert_repository(
        repo_state.repository(),
        TreeState::Closed {
            priority,
            reason: reason.clone(),
            source: comment_url.to_string(),
        },
    )
    .await?;

    if let Some(zulip_api) = zulip_api {
        let mut message = format!(
            r#"The tree of `{}` was [closed]({}) for PRs with priority below `{priority}` by `{}`."#,
            repo_state.repository(),
            comment_url,
            author.username
        );
        if let Some(reason) = reason {
            // Just as a pre-caution, to avoid pinging anyone.
            let reason = reason.replace("@", "");
            writeln!(message, "\n\nReason: {reason}").unwrap();
        }

        // This should not break the command execution
        if let Err(error) = zulip_api
            .send_message(zulip_api.tree_ops_topic(), &message)
            .await
        {
            tracing::error!("Could not send Zulip message when closing a tree: {error:?}");
        }
    }

    merge_queue_tx.notify().await?;
    notify_of_tree_closed(&repo_state, &db, pr.number(), priority).await
}

pub(super) async fn command_open_tree(
    repo_state: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
    comment_url: &str,
    merge_queue_tx: &MergeQueueSender,
    zulip_api: Option<&ZulipClient>,
) -> anyhow::Result<()> {
    if !sufficient_delegate_permission(repo_state.clone(), author) {
        deny_request(
            &repo_state,
            &db,
            pr.number(),
            author,
            PermissionType::Review,
        )
        .await?;
        return Ok(());
    }

    db.upsert_repository(repo_state.repository(), TreeState::Open)
        .await?;

    if let Some(zulip_api) = zulip_api {
        let message = format!(
            "The tree of `{}` was [reopened]({comment_url}) by `{}`.",
            repo_state.repository(),
            author.username
        );
        if let Err(error) = zulip_api
            .send_message(zulip_api.tree_ops_topic(), &message)
            .await
        {
            tracing::error!("Could not send Zulip message when opening a tree: {error:?}");
        }
    }

    merge_queue_tx.notify().await?;
    notify_of_tree_open(&repo_state, &db, pr.number()).await
}

fn sufficient_approve_permission(repo: Arc<RepositoryState>, author: &GithubUser) -> bool {
    repo.permissions
        .load()
        .has_permission(author.id, PermissionType::Review)
}

fn sufficient_delegate_permission(repo: Arc<RepositoryState>, author: &GithubUser) -> bool {
    repo.permissions
        .load()
        .has_permission(author.id, PermissionType::Review)
}

async fn notify_of_tree_closed(
    repo: &RepositoryState,
    db: &PgDbClient,
    pr_number: PullRequestNumber,
    priority: u32,
) -> anyhow::Result<()> {
    repo.client
        .post_comment(
            pr_number,
            Comment::new(format!(
                "Tree closed for PRs with priority less than {priority}."
            )),
            db,
        )
        .await?;
    Ok(())
}

async fn notify_of_tree_open(
    repo: &RepositoryState,
    db: &PgDbClient,
    pr_number: PullRequestNumber,
) -> anyhow::Result<()> {
    repo.client
        .post_comment(
            pr_number,
            Comment::new("Tree is now open for merging.".to_string()),
            db,
        )
        .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn notify_of_delegation(
    repo: &RepositoryState,
    db: &PgDbClient,
    pr_db: &PullRequestModel,
    pr_gh: &PullRequest,
    delegator: &str,
    delegatee: &GithubUser,
    delegate_cmd: DelegateCommand,
    bot_prefix: &CommandPrefix,
) -> anyhow::Result<()> {
    let legacy = match delegate_cmd.delegatee {
        Delegatee::PullRequestAuthorLegacy => true,
        Delegatee::PullRequestAuthor | Delegatee::User(_) => false,
    };

    let comment = match delegate_cmd.permission {
        DelegatedPermission::Try => delegate_try_builds_comment(delegatee, legacy, bot_prefix),
        DelegatedPermission::Review => delegate_comment(
            pr_db,
            &pr_gh.base.sha,
            &pr_gh.head.sha,
            delegatee,
            delegator,
            legacy,
            bot_prefix,
        ),
    };

    repo.client.post_comment(pr_db.number, comment, db).await?;
    Ok(())
}

fn rollup_pr_invalid_rollup_mode_comment() -> Comment {
    Comment::new(":exclamation: Rollup PRs can only be marked as rollup=never.".to_string())
}

#[cfg(test)]
mod tests {
    use octocrab::params::checks::{CheckRunConclusion, CheckRunStatus};

    use crate::bors::TRY_BRANCH_NAME;
    use crate::bors::merge_queue::AUTO_BUILD_CHECK_RUN_NAME;
    use crate::database::{
        DelegatedPermission, DelegationStatus, OctocrabMergeableState, TreeState,
    };
    use crate::permissions::PermissionType;
    use crate::tests::default_repo_name;
    use crate::tests::{BorsTester, Commit};
    use crate::{
        bors::{RollupMode, handlers::trybuild::TRY_MERGE_BRANCH_NAME},
        tests::{BorsBuilder, Comment, GitHub, Permissions, User, run_test},
    };

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn default_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );

            ctx.pr(())
                .await
                .expect_rollup(None)
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_passing_ci_is_forced(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            let workflow = ctx.pr_ci_workflow(());
            ctx.pr_workflow_success(workflow).await?;

            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            ");

            ctx.pr(()).await.expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_pending_ci_is_tentative(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.pr_ci_workflow(());

            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been tentatively approved by `reviewer`

            It will be put into the [queue](https://bors-test.com/queue/borstest) for this repository once PR CI succeeds.
            ");

            ctx.pr(())
                .await
                .expect_approver(&User::reviewer().name)
                .expect_tentative_approval();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_pending_ci_applies_options_immediately(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.pr_ci_workflow(());

            ctx.post_comment(r#"@bors r+ p=5 rollup=never note="foo bar""#)
                .await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_priority(Some(5))
                .expect_rollup(Some(RollupMode::Never))
                .expect_note(Some("foo bar"))
                .expect_tentative_approval();
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_failed_ci_is_immediately_rejected(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            let workflow = ctx.pr_ci_workflow(());
            ctx.pr_workflow_failure(workflow).await?;

            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :x: Cannot approve commit pr-1-sha, because CI currently fails on this PR. Use `@bors r+ force` to override the PR CI check.
            ");

            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_disabled_merge_queue(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::default().with_default_config(
                r#"
merge_queue_enabled = false
"#,
            ))
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment("@bors r+").await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :pushpin: Commit pr-1-sha has been approved by `reviewer`

                It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.


                > [!WARNING]
                > Bors is not used for merging PRs on this repository.
                > You may want to use `@rustbot merge` or merge the PR via the GitHub UI instead.
                ");
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn force_approve_bypasses_failed_ci(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            let workflow = ctx.pr_ci_workflow(());
            ctx.pr_workflow_failure(workflow).await?;

            ctx.post_comment("@bors r+ force").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            > [!WARNING]
            > This PR was force-approved despite failing PR CI.
            ");

            ctx.pr(()).await.expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn force_after_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+").await?;
            ctx.post_comment("@bors force").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            ");

            ctx.pr(()).await.expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn force_after_tentative_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.pr_ci_workflow(());
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been tentatively approved by `reviewer`

            It will be put into the [queue](https://bors-test.com/queue/borstest) for this repository once PR CI succeeds.
            ");
            ctx.post_comment("@bors force").await?;

            ctx.pr(())
                .await
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn force_without_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors force").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":clipboard: Only approved PRs can be forced.");

            ctx.pr(())
                .await
                .expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_add_label(pool: sqlx::PgPool) {
        let gh = GitHub::default().append_to_default_config(
            r#"
[labels]
approved = ["+approved"]
"#,
        );
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.pr(()).await.expect_added_labels(&["approved"]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_on_behalf(pool: sqlx::PgPool) {
        let approve_user_id = 200;
        let approve_user = "user1";
        let mut gh = GitHub::default();
        gh.add_user(User::new(approve_user_id, approve_user));
        gh.default_repo().lock().permissions.users.insert(
            User::new(approve_user_id, approve_user),
            vec![PermissionType::Review],
        );

        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.post_comment(format!(r#"@bors r={approve_user}"#).as_str())
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `user1`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );

            ctx.pr(()).await.expect_approved_by(approve_user);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_normalize_approver(pool: sqlx::PgPool) {
        let mut gh = GitHub::default();
        gh.add_user(User::new(201, "foo"));
        gh.default_repo()
            .lock()
            .permissions
            .users
            .insert(User::new(201, "foo"), vec![PermissionType::Review]);

        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=@foo").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `foo`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );

            ctx.pr(()).await.expect_approved_by("foo");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_normalize_approver_multiple(pool: sqlx::PgPool) {
        let mut gh = GitHub::default();
        for (id, name) in [(202, "foo"), (203, "bar"), (204, "baz")] {
            gh.add_user(User::new(id, name));
            gh.default_repo()
                .lock()
                .permissions
                .users
                .insert(User::new(id, name), vec![PermissionType::Review]);
        }

        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=@foo,bar,@baz").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `foo,bar,baz`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );

            ctx.pr(()).await.expect_approved_by("foo,bar,baz");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_unknown_reviewer(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            // Approve with a user that doesn't exist
            ctx.post_comment("@bors r=nonexistent-user").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `nonexistent-user`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            :warning: The following reviewer(s) could not be found: `nonexistent-user`
            "
            );

            ctx.pr(()).await.expect_approved_by("nonexistent-user");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_unknown_team(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=nonexistent-team").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `nonexistent-team`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            :warning: The following reviewer(s) could not be found: `nonexistent-team`
            "
            );

            ctx.pr(()).await.expect_approved_by("nonexistent-team");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_known_team(pool: sqlx::PgPool) {
        let mut gh = GitHub::default();
        gh.add_team("team1");

        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=team1").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `team1`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );

            ctx.pr(()).await.expect_approved_by("team1");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_known_reviewer_different_case(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=DEFAULT-USER").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `DEFAULT-USER`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn insufficient_permission_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(Comment::from("@bors try").with_author(User::unprivileged()))
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"@unprivileged-user: :key: Insufficient privileges: not in try users"
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn insufficient_permission_set_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(Comment::from("@bors p=2").with_author(User::unprivileged()))
                .await?;
            ctx.post_comment("@bors p=2").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"@unprivileged-user: :key: Insufficient privileges: not in review users"
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_while_tree_is_closed(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors treeclosed=100").await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_zulip_messages(1).await;
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            :evergreen_tree: The tree is currently [closed](https://github.com/rust-lang/borstest/pull/1#issuecomment-1) for pull requests below priority 100. This pull request will be tested once the tree is reopened.
            "
            );
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_while_tree_is_closed_high_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors treeclosed=100").await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_zulip_messages(1).await;
            ctx.post_comment("@bors r+ p=101").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            "
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_do_not_unnecessarily_modify_labels(pool: sqlx::PgPool) {
        let gh = GitHub::default().append_to_default_config(
            r#"
[labels]
approved = ["+foo", "+baz", "-bar", "-foo2"]
"#,
        );
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            let pr = ctx
                .open_pr((), |pr| {
                    pr.labels.push("foo".to_string());
                    pr.labels.push("foo2".to_string());
                })
                .await?;
            ctx.post_comment(Comment::new(pr.id(), "@bors r+")).await?;
            ctx.expect_comments(pr.id(), 1).await;

            // Do not add already present labels
            // Do not remove non-present labels
            ctx.pr(pr.id())
                .await
                .expect_added_labels(&["baz"])
                .expect_removed_labels(&["foo2"]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn label_respect_unless(pool: sqlx::PgPool) {
        let gh = GitHub::default().append_to_default_config(
            r#"
[labels]
approved = { modifications = ["+foo", "+baz"], unless = ["label1", "label2"] }
"#,
        );
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            let pr2 = ctx
                .open_pr((), |pr| {
                    pr.labels.push("label2".to_string());
                })
                .await?;
            ctx.post_comment(Comment::new(pr2.id(), "@bors r+")).await?;
            ctx.expect_comments(pr2.id(), 1).await;
            ctx.pr(pr2.id()).await.expect_added_labels(&[]);

            ctx.edit_pr(pr2.id(), |pr| pr.labels.clear()).await?;
            ctx.post_comment(Comment::new(pr2.id(), "@bors r+")).await?;
            ctx.expect_comments(pr2.id(), 1).await;
            ctx.pr(pr2.id()).await.expect_added_labels(&["foo", "baz"]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            ",
            );
            ctx.pr(())
                .await
                .expect_approved_by(&User::reviewer().name);
            ctx.post_comment("@bors r-").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            This pull request was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha)
            ");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_lacking_permissions(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.post_comment(Comment::from("@bors r-").with_author(User::unprivileged()))
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"@unprivileged-user: :key: Insufficient privileges: not in review users"
            );

            ctx.pr(()).await.expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_closed_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.set_pr_status_closed(()).await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"This pull request was unapproved due to being closed."
            );
            ctx.post_comment("@bors r-").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @":clipboard: Only unclosed PRs can be unapproved."
            );

            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_unapproved_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r-").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"This pull request was not previously approved."
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_author(pool: sqlx::PgPool) {
        run_test(
            (pool, GitHub::unauthorized_pr_author()),
            async |ctx: &mut BorsTester| {
                ctx.post_comment(Comment::from("@bors r+").with_author(User::reviewer()))
                    .await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :pushpin: Commit pr-1-sha has been approved by `reviewer`

                It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
                ");
                ctx.post_comment("@bors r-").await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                This pull request was unapproved.

                [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha)
                ");
                ctx.pr(()).await.expect_unapproved();

                Ok(())
            },
        )
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ p=10").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_priority(Some(10))
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_on_behalf_with_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=user1 p=10").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_priority(Some(10))
                .expect_approved_by("user1");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors p=5").await?;
            ctx.wait_for_pr((), |pr| pr.priority == Some(5)).await?;
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn priority_preserved_after_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors p=5").await?;
            ctx.wait_for_pr((), |pr| pr.priority == Some(5)).await?;

            ctx.approve(()).await?;

            ctx.pr(()).await.expect_priority(Some(5));

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn priority_overridden_on_approve_with_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors p=5").await?;
            ctx.wait_for_pr((), |pr| pr.priority == Some(5)).await?;

            ctx.post_comment("@bors r+ p=10").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(()).await.expect_priority(Some(10));

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tree_closed_with_priority(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors treeclosed=5").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"Tree closed for PRs with priority less than 5."
            );
            let messages = ctx.zulip_messages().await;
            insta::assert_debug_snapshot!(messages, @r#"
            [
                ZulipMessage {
                    recipient: Stream {
                        id: 242791,
                        topic: "Tree ops",
                    },
                    content: "The tree of `rust-lang/borstest` was [closed](https://github.com/rust-lang/borstest/pull/1#issuecomment-1) for PRs with priority below `5` by `reviewer`.",
                },
            ]
            "#);

            let repo = ctx.db().get_repository(&default_repo_name()).await?;
            assert_eq!(
                repo.unwrap().tree_state,
                TreeState::Closed {
                    priority: 5,
                    reason: None,
                    source: format!(
                        "https://github.com/{}/pull/1#issuecomment-1",
                        default_repo_name()
                    ),
                }
            );

            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tree_closed_with_reason(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors treeclosed=5 CI is flaky (@infra)")
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"Tree closed for PRs with priority less than 5."
            );

            let messages = ctx.zulip_messages().await;

            // Ensure that messages are stripped from the reason before it is sent to Zulip.
            insta::assert_debug_snapshot!(messages, @r#"
            [
                ZulipMessage {
                    recipient: Stream {
                        id: 242791,
                        topic: "Tree ops",
                    },
                    content: "The tree of `rust-lang/borstest` was [closed](https://github.com/rust-lang/borstest/pull/1#issuecomment-1) for PRs with priority below `5` by `reviewer`.\n\nReason: CI is flaky (infra)\n",
                },
            ]
            "#);

            let repo = ctx.db().get_repository(&default_repo_name()).await?;
            assert_eq!(
                repo.unwrap().tree_state,
                TreeState::Closed {
                    priority: 5,
                    reason: Some("CI is flaky (@infra)".to_string()),
                    source: format!(
                        "https://github.com/{}/pull/1#issuecomment-1",
                        default_repo_name()
                    ),
                }
            );

            let pr = ctx.open_pr((), |_| {}).await?;
            ctx.post_comment(Comment::new(pr.id(), "@bors r+")).await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(pr.id()).await?,
                @"
            :pushpin: Commit pr-2-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            :evergreen_tree: The tree is currently [closed](https://github.com/rust-lang/borstest/pull/1#issuecomment-1) for pull requests below priority 5. This pull request will be tested once the tree is reopened.

            Reason for tree closure: `CI is flaky (@infra)`
            "
            );

            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tree_open(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors treeclosed=5").await?;
            ctx.expect_comments((), 1).await;

            ctx.post_comment("@bors treeopen").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"Tree is now open for merging."
            );

            let messages = ctx.zulip_messages().await;
            insta::assert_debug_snapshot!(messages, @r#"
            [
                ZulipMessage {
                    recipient: Stream {
                        id: 242791,
                        topic: "Tree ops",
                    },
                    content: "The tree of `rust-lang/borstest` was [closed](https://github.com/rust-lang/borstest/pull/1#issuecomment-1) for PRs with priority below `5` by `reviewer`.",
                },
                ZulipMessage {
                    recipient: Stream {
                        id: 242791,
                        topic: "Tree ops",
                    },
                    content: "The tree of `rust-lang/borstest` was [reopened](https://github.com/rust-lang/borstest/pull/1#issuecomment-3) by `reviewer`.",
                },
            ]
            "#);

            let repo = ctx.db().get_repository(&default_repo_name()).await?;
            assert_eq!(repo.unwrap().tree_state, TreeState::Open);

            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn insufficient_permission_tree_closed(pool: sqlx::PgPool) {
        let gh = GitHub::default();
        gh.default_repo().lock().permissions = Permissions::empty();

        BorsBuilder::new(pool)
            .github(gh)
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment("@bors treeclosed=5").await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@reviewer: :key: Insufficient privileges: not in review users"
                );
                Ok(())
            })
            .await;
    }

    fn review_comment(text: &str) -> Comment {
        Comment::from(text).with_author(User::reviewer())
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cannot_approve_without_delegation(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(
                    Comment::new((), "@bors r+").with_author(User::default_pr_author()),
                )
                .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@default-user: :key: Insufficient privileges: not in review users"
                );
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_author(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx
                    .post_comment(review_comment("@bors delegate+"))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @r#"
                :v: @default-user, you can now approve this pull request!

                If @reviewer told you to "`r=me`" after making some further change, then please make that change and post `@bors r=reviewer`.

                [View changes since this delegation](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha).
                "#
                );

                ctx
                    .pr(())
                    .await
                    .expect_delegated(User::default_pr_author().github_id, DelegatedPermission::Review);
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegatee_can_approve(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;

                ctx.approve(()).await?;

                ctx.pr(()).await.expect_approved_by(&User::reviewer().name);
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegatee_custom_user_can_approve(pool: sqlx::PgPool) {
        let user = User::new(1000, "user1");
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author().with_user(user.clone()))
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate=user1"))
                    .await?;
                ctx.expect_comments((), 1).await;

                ctx.post_comment(Comment::new((), "@bors r+").with_author(user.clone()))
                    .await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :pushpin: Commit pr-1-sha has been approved by `user1`

                It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
                ");

                ctx.pr(()).await.expect_approved_by(&user.name);
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_error_message(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate foo"))
                    .await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @r#"Unknown argument "foo". Did you mean to use `@bors `try` or `review``? Run `@bors help` or go to <https://bors-test.com/help> to see available commands."#);
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegatee_can_try(pool: sqlx::PgPool) {
        let gh = BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;
                ctx.post_comment("@bors try").await?;
                ctx.expect_comments((), 1).await;

                Ok(())
            })
            .await;
        insta::assert_snapshot!(gh.get_sha_history(
            (),
            TRY_MERGE_BRANCH_NAME,
        ), @"
        main-sha1
        merge-0-pr-1-d7d45f1f
        ");
        insta::assert_snapshot!(gh.get_sha_history((), TRY_BRANCH_NAME), @"merge-0-pr-1-d7d45f1f-reauthored-to-bors");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegatee_can_set_priority(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;

                ctx.post_comment("@bors p=7").await?;
                ctx.wait_for_pr((), |pr| pr.priority == Some(7)).await?;

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_insufficient_permission(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(
                    Comment::new((), "@bors delegate+").with_author(User::default_pr_author()),
                )
                .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@default-user: :key: Insufficient privileges: not in review users"
                );
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn undelegate_by_reviewer(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;
                ctx.pr(()).await.expect_delegated(
                    User::default_pr_author().github_id,
                    DelegatedPermission::Review,
                );

                ctx.post_comment(review_comment("@bors delegate-")).await?;
                ctx.wait_for_pr((), |pr| {
                    matches!(pr.delegation, DelegationStatus::NotDelegated)
                })
                .await?;

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn undelegate_by_delegatee(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;

                ctx.post_comment("@bors delegate-").await?;
                ctx.wait_for_pr((), |pr| {
                    matches!(pr.delegation, DelegationStatus::NotDelegated)
                })
                .await?;

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn reviewer_unapprove_delegated_approval(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;

                ctx.approve(()).await?;
                ctx.pr(())
                    .await
                    .expect_approved_by(&User::reviewer().name);

                ctx.post_comment(review_comment("@bors r-")).await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                This pull request was unapproved.

                [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha)
                ");
                ctx.pr(()).await.expect_unapproved();

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn non_author_cannot_use_delegation(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate+")).await?;
                ctx.expect_comments((), 1).await;

                ctx.post_comment(Comment::from("@bors r+").with_author(User::unprivileged()))
                    .await?;
                ctx.expect_comments((), 1).await;

                ctx.pr(()).await.expect_unapproved();

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_insufficient_permission_try_user(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(Comment::from("@bors delegate+").with_author(User::try_user()))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@user-with-try-privileges: :key: Insufficient privileges: not in review users"
                );
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_rollup_value(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ rollup=never").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Never))
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_rollup_bare(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ rollup").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_rollup_bare_maybe(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ rollup-").await?;
            ctx.expect_comments((), 1).await;
            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Maybe))
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_priority_rollup(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ p=10 rollup=never").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_priority(Some(10))
                .expect_rollup(Some(RollupMode::Never))
                .expect_approved_by(&User::reviewer().name);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_with_note(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(r#"@bors r+ rollup=never p=5 note="foo bar""#)
                .await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Never))
                .expect_approved_by(&User::reviewer().name)
                .expect_note(Some("foo bar"));
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_on_behalf_with_rollup_bare(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=user1 rollup").await?;
            ctx.expect_comments((), 1).await;
            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by("user1");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_on_behalf_with_rollup_value(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=user1 rollup=always").await?;
            ctx.expect_comments((), 1).await;
            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by("user1");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_on_behalf_with_priority_rollup_value(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r=user1 rollup=always priority=10")
                .await?;
            ctx.expect_comments((), 1).await;
            ctx.pr(())
                .await
                .expect_priority(Some(10))
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by("user1");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_rollup_default(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors rollup").await?;
            ctx.wait_for_pr((), |pr| pr.rollup == Some(RollupMode::Always))
                .await?;
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_rollup_with_value(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors rollup=maybe").await?;
            ctx.wait_for_pr((), |pr| pr.rollup == Some(RollupMode::Maybe))
                .await?;
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_rollup_try_permissions(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(Comment::new((), "@bors rollup=never").with_author(User::try_user()))
                .await?;
            ctx.wait_for_pr((), |pr| pr.rollup == Some(RollupMode::Never))
                .await?;
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_preserved_after_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors rollup").await?;
            ctx.wait_for_pr((), |pr| pr.rollup == Some(RollupMode::Always))
                .await?;

            ctx.approve(()).await?;

            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by(&User::reviewer().name);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_overridden_on_approve_with_rollup(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors rollup=never").await?;
            ctx.wait_for_pr((), |pr| pr.rollup == Some(RollupMode::Never))
                .await?;

            ctx.post_comment("@bors r+ rollup").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Always))
                .expect_approved_by(&User::reviewer().name);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_rollup_with_note(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors rollup=never foo bar").await?;
            ctx.pr(())
                .await
                .expect_rollup(Some(RollupMode::Never))
                .expect_note(Some("foo bar"));

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn set_priority_with_note(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors p=5 foo").await?;
            ctx.pr(())
                .await
                .expect_priority(Some(5))
                .expect_note(Some("foo"));

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn override_note(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors r+ note=foo").await?;
            ctx.expect_comments((), 1).await;
            ctx.post_comment("@bors rollup=never bar").await?;
            ctx.pr(())
                .await
                .expect_approved_by(&User::reviewer().name)
                .expect_rollup(Some(RollupMode::Never))
                .expect_note(Some("bar"));

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_store_sha(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            let pr = ctx.pr(()).await.get_gh_pr();
            ctx.approve(()).await?;

            ctx.pr(()).await.expect_approved_sha(&pr.head_sha());

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn reapproved_pr_uses_latest_sha(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            let pr = ctx.pr(()).await.get_gh_pr();
            ctx.approve(()).await?;

            ctx.pr(()).await.expect_approved_sha(&pr.head_sha());

            ctx.push_to_pr((), Commit::from_sha("foo")).await?;
            let pr2 = ctx.pr(()).await.get_gh_pr();
            assert_ne!(pr.head_sha(), pr2.head_sha());

            ctx.expect_comments((), 1).await;

            ctx.approve(()).await?;

            ctx.pr(()).await.expect_approved_sha(&pr2.head_sha());

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_try(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate try"))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"
                :v: @default-user, you can now perform try builds on this pull request!

                You can now post `@bors try` to start a try build.
                "
                );
                ctx.pr(()).await.expect_delegated(
                    User::default_pr_author().github_id,
                    DelegatedPermission::Try,
                );
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_try_legacy(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate try"))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"
                :v: @default-user, you can now perform try builds on this pull request!

                You can now post `@bors try` to start a try build.
                "
                );
                ctx.pr(()).await.expect_delegated(
                    User::default_pr_author().github_id,
                    DelegatedPermission::Try,
                );
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegated_try_can_build(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate try"))
                    .await?;
                ctx.expect_comments((), 1).await;

                ctx.post_comment("@bors try").await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

                To cancel the try build, run the command `@bors try cancel`.
                ");

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegated_try_can_not_approve(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate try"))
                    .await?;
                ctx.expect_comments((), 1).await;
                ctx.pr(()).await.expect_delegated(
                    User::default_pr_author().github_id,
                    DelegatedPermission::Try,
                );

                ctx.post_comment(
                    Comment::new((), "@bors r+").with_author(User::default_pr_author()),
                )
                .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@default-user: :key: Insufficient privileges: not in review users"
                );
                ctx.pr(()).await.expect_unapproved();

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_custom_user(pool: sqlx::PgPool) {
        let user = User::new(1000, "user1");
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author().with_user(user.clone()))
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate=user1"))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @r#"
                :v: @user1, you can now approve this pull request!

                If @reviewer told you to "`r=me`" after making some further change, then please make that change and post `@bors r=reviewer`.

                [View changes since this delegation](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha).
                "#
                );
                ctx.pr(())
                    .await
                    .expect_delegated(user.github_id, DelegatedPermission::Review);
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn delegate_invalid_user(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::unauthorized_pr_author())
            .run_test(async |ctx: &mut BorsTester| {
                ctx.post_comment(review_comment("@bors delegate=foo"))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"Cannot fetch information about user `foo`."
                );
                ctx.pr(()).await.expect_not_delegated();
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn multiple_commands_in_one_comment(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(
                r#"
@bors r+ rollup=never
@bors p=10
"#,
            )
            .await?;
            ctx.expect_comments((), 1).await;

            ctx.wait_for_pr((), |pr| {
                pr.rollup == Some(RollupMode::Never) && pr.priority == Some(10)
            })
            .await?;
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_draft_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx
                .set_pr_status_draft(())
                .await?;
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":clipboard: Only open, non-draft PRs can be approved.");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_closed_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx
                .set_pr_status_closed(())
                .await?;
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":clipboard: Only open, non-draft PRs can be approved.");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_merged_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx
                .set_pr_status_merged(())
                .await?;
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":clipboard: Only open, non-draft PRs can be approved.");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_wip_pr(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.edit_pr((), |pr| {
                pr.title = "[do not merge] CI experiments".to_string();
            })
            .await?;
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :clipboard: Looks like this PR is still in progress, ignoring approval.

            *Hint*: Remove **[do not merge]** from this PR's title when it is ready for review.
            ");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_pr_with_blocked_label(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::default().append_to_default_config(
                r#"
labels_blocking_approval = ["proposed-final-comment-period"]
"#,
            ))
            .run_test(async |ctx: &mut BorsTester| {
                ctx
                    .edit_pr((), |pr| {
                        pr.labels = vec![
                            "S-waiting-on-review".to_string(),
                            "proposed-final-comment-period".to_string(),
                        ];
                    })
                    .await?;
                ctx.post_comment("@bors r+").await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :clipboard: This PR cannot be approved because it currently has the following label: `proposed-final-comment-period`.

                **Hint**: If these labels are no longer accurate, you can remove them with `@rustbot label -proposed-final-comment-period`.
                ");
                ctx.pr(()).await.expect_unapproved();
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_pr_with_blocked_labels(pool: sqlx::PgPool) {
        BorsBuilder::new(pool)
            .github(GitHub::default().append_to_default_config(
                r#"
labels_blocking_approval = ["proposed-final-comment-period", "final-comment-period"]
"#,
            ))
            .run_test(async |ctx: &mut BorsTester| {
                ctx
                    .edit_pr((), |pr| {
                        pr.labels = vec![
                            "S-waiting-on-review".to_string(),
                            "proposed-final-comment-period".to_string(),
                            "final-comment-period".to_string(),
                            "S-blocked".to_string(),
                        ];
                    })
                    .await?;
                ctx.post_comment("@bors r+").await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
                :clipboard: This PR cannot be approved because it currently has the following labels: `proposed-final-comment-period`, `final-comment-period`.

                **Hint**: If these labels are no longer accurate, you can remove them with `@rustbot label -proposed-final-comment-period -final-comment-period`.
                ");
                ctx.pr(()).await.expect_unapproved();
                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn tentative_approval_eagerly_applies_labels(pool: sqlx::PgPool) {
        let gh = GitHub::default().append_to_default_config(
            r#"
[labels]
approved = ["+approved"]
"#,
        );
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.pr_ci_workflow(());
            ctx.approve(()).await?;
            ctx.pr(()).await.expect_added_labels(&["approved"]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_running_auto_build_pr_comment(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            ctx.pr(()).await.expect_auto_build(|_| true);
            ctx.workflow_start(ctx.auto_workflow()).await?;
            ctx.post_comment("@bors r-").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            This pull request was unapproved.

            Auto build was cancelled due to unapproval. Cancelled workflows:

            - https://github.com/rust-lang/borstest/actions/runs/1

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha)
            ");
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_running_auto_build_pr_failed_comment(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_repo((), |pr| pr.workflow_cancel_error = true);

            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            ctx.pr(()).await.expect_auto_build(|_| true);
            ctx.workflow_start(ctx.auto_workflow()).await?;
            ctx.post_comment("@bors r-").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            This pull request was unapproved.

            Auto build was cancelled due to unapproval. It was not possible to cancel some workflows.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/1/main-sha1..pr-1-sha)
            ");
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn unapprove_running_auto_build_updates_check_run(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            ctx.pr(()).await.expect_auto_build(|_| true);

            ctx.workflow_start(ctx.auto_workflow()).await?;
            ctx.post_comment("@bors r-").await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                AUTO_BUILD_CHECK_RUN_NAME,
                AUTO_BUILD_CHECK_RUN_NAME,
                CheckRunStatus::Completed,
                Some(CheckRunConclusion::Cancelled),
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_pr_with_merge_conflict_dirty(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_pr_in_gh((), |pr| {
                pr.mergeable_state = OctocrabMergeableState::Dirty;
            });
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":clipboard: This PR cannot be approved because it has merge conflicts. Please [resolve the merge conflicts by rebasing](https://rustc-dev-guide.rust-lang.org/git.html#rebasing-and-conflicts), and try again.");
            ctx.pr(()).await.expect_unapproved();
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn approve_pr_with_merge_conflict_blocked(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_pr_in_gh((), |pr| {
                pr.mergeable_state = OctocrabMergeableState::Blocked;
            });
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
            ");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn reapprove_works_as_retry(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            ctx.workflow_full_failure(ctx.auto_workflow()).await?;
            ctx.expect_comments((), 1).await; // build failed
            ctx.post_comment("@bors r+").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :pushpin: Commit pr-1-sha has been approved by `reviewer`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.

            A failed build status on this PR was cleared due to the approval.
            ");
            ctx.start_and_finish_auto_build(()).await?;

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rust_timer_permissions(pool: sqlx::PgPool) {
        let github = GitHub::default();

        // Rust-timer has `try` permissions
        let user = User::new(9999, "rust-timer");
        github
            .default_repo()
            .lock()
            .permissions
            .users
            .insert(user.clone(), vec![PermissionType::Try]);

        BorsBuilder::new(pool)
            .github(github)
            .run_test(async |ctx: &mut BorsTester| {
                // Can set PR properties
                ctx.post_comment(
                    Comment::from("@bors rollup=never rust-timer").with_author(user.clone()),
                )
                .await?;

                // Cannot approve
                ctx.post_comment(Comment::from("@bors r+").with_author(user.clone()))
                    .await?;
                insta::assert_snapshot!(
                    ctx.get_next_comment_text(()).await?,
                    @"@rust-timer: :key: Insufficient privileges: not in review users"
                );
                ctx.pr(()).await.expect_unapproved();

                Ok(())
            })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn self_approve(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(Comment::new((), "@bors r+").with_author(User::default_pr_author()))
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :pushpin: Commit pr-1-sha has been approved by `default-user`

            It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.


            > [!WARNING]
            > You used `r+` on your own PR. Check if you didn't forget to `r=` some reviewer(s)!
            "
            );
            ctx.pr(())
                .await
                .expect_approved_by(&User::default_pr_author().name);

            Ok(())
        })
        .await;
    }
}
