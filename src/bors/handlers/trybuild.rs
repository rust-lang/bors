use std::sync::Arc;

use super::has_permission;
use super::{PullRequestData, deny_request};
use crate::PgDbClient;
use crate::bors::build::{CancelBuildConclusion, CancelBuildError, cancel_build};
use crate::bors::build::{
    StartBuildCheckRun, StartBuildContext, StartBuildError, StartBuildOutcome, start_build,
};
use crate::bors::command::{CommandPrefix, Parent};
use crate::bors::comment::try_build_cancelled_with_failed_workflow_cancel_comment;
use crate::bors::comment::{CommentTag, no_try_build_in_progress_comment};
use crate::bors::comment::{
    cant_find_last_parent_comment, merge_attempt_merge_conflict_comment, try_build_started_comment,
};
use crate::bors::comment::{too_many_try_jobs_comment, try_build_cancelled_comment};
use crate::bors::{
    BuildKind, MergeType, RepositoryState, TRY_BRANCH_NAME, bors_commit_author,
    create_merge_commit_message, hide_tagged_comments,
};
use crate::database::{BuildModel, BuildStatus, ExclusiveOperationOutcome, PullRequestModel};
use crate::github::{CommitSha, GithubUser, PullRequestNumber};
use crate::permissions::PermissionType;
use anyhow::Context;

// This branch serves for preparing the final commit.
// It will be reset to master and merged with the branch that should be tested.
// Because this action (reset + merge) is not atomic, this branch should not run CI checks to avoid
// starting them twice.
pub(super) const TRY_MERGE_BRANCH_NAME: &str = "automation/bors/try-merge";

// The name of the check run seen in the GitHub UI.
pub(super) const TRY_BUILD_CHECK_RUN_NAME: &str = "Bors try build";

/// Maximum number of jobs in a single try command.
const MAX_TRY_JOBS_COUNT: usize = 20;

/// Performs a so-called try build - merges the PR branch into a special branch designed
/// for running CI checks.
///
/// If `parent` is set, it will use it as a base commit for the merge.
/// Otherwise, it will use the latest commit on the main repository branch.
#[expect(clippy::too_many_arguments)]
pub(super) async fn command_try_build(
    repo: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
    parent: Option<Parent>,
    jobs: Vec<String>,
    nolimit: bool,
    fail_fast: bool,
    bot_prefix: &CommandPrefix,
) -> anyhow::Result<()> {
    let repo = repo.as_ref();
    if !has_permission(repo, author, pr, PermissionType::Try).await? {
        deny_request(repo, &db, pr.number(), author, PermissionType::Try).await?;
        return Ok(());
    }

    // Rust CI currently allows specifying 20 jobs max
    if jobs.len() > MAX_TRY_JOBS_COUNT && !nolimit {
        repo.client
            .post_comment(
                pr.number(),
                too_many_try_jobs_comment(MAX_TRY_JOBS_COUNT),
                &db,
            )
            .await?;
        return Ok(());
    }

    if Some(Parent::Last) == parent && pr.db.try_build.is_none() {
        tracing::warn!("try build was requested with parent=last but no previous build was found");
        repo.client
            .post_comment(pr.number(), cant_find_last_parent_comment(), &db)
            .await?;
        return Ok(());
    };

    let base_sha = match get_base_sha(pr.db, parent) {
        Some(base_sha) => base_sha,
        None => repo
            .client
            .get_branch_sha(&pr.github.base.name)
            .await
            .context(format!("Cannot get SHA for branch {}", pr.github.base.name))?,
    };

    let res = db
        .ensure_not_concurrent(BuildKind::Try, repo.repository(), async |proof| {
            // Try to cancel any previously running try build workflows
            let cancelled_workflow_urls = if let Some(build) = get_pending_try_build(pr.db) {
                let res = cancel_previous_try_build(repo, &db, build).await?;
                // Also try to hide previous "Try build started" comments that weren't hidden yet
                if let Err(error) =
                    hide_tagged_comments(repo, &db, pr.db, CommentTag::TryBuildStarted).await
                {
                    tracing::error!(
                        "Failed to hide previous try build started comment(s): {error:?}"
                    );
                }

                res
            } else {
                vec![]
            };

            let build_commit_result = start_build(
                &db,
                repo,
                &proof,
                StartBuildContext {
                    merge_branch: TRY_MERGE_BRANCH_NAME.to_string(),
                    ci_branch: TRY_BRANCH_NAME.to_string(),
                    base_sha: base_sha.clone(),
                    head_sha: pr.github.head.sha.clone(),
                    message: create_merge_commit_message(
                        pr,
                        MergeType::Try {
                            try_jobs: jobs,
                            nolimit,
                            fail_fast,
                        },
                    ),
                    author: bors_commit_author(),
                    check_run: Some(StartBuildCheckRun {
                        name: TRY_BUILD_CHECK_RUN_NAME.to_string(),
                        title: TRY_BUILD_CHECK_RUN_NAME.to_string(),
                    }),
                    build_kind: BuildKind::Try,
                },
                pr.db,
            )
            .await
            .map_err(|error| match error {
                StartBuildError::Github(error) | StartBuildError::Database(error) => error,
                StartBuildError::ConfigCheck(error) => {
                    anyhow::anyhow!("Invalid bors config: {error:?}")
                }
            })?;

            match build_commit_result {
                StartBuildOutcome::Success {
                    build_commit_sha,
                    build_id: _,
                } => {
                    repo.client
                        .post_comment(
                            pr.number(),
                            try_build_started_comment(
                                &pr.github.head.sha,
                                &build_commit_sha,
                                bot_prefix,
                                cancelled_workflow_urls,
                            ),
                            &db,
                        )
                        .await?;
                }
                StartBuildOutcome::MergeConflict => {
                    repo.client
                        .post_comment(
                            pr.number(),
                            merge_attempt_merge_conflict_comment(&pr.github.head.name),
                            &db,
                        )
                        .await?;
                }
            }
            Ok(())
        })
        .await?;
    match res {
        ExclusiveOperationOutcome::Performed(res) => res,
        ExclusiveOperationOutcome::Skipped => {
            tracing::warn!("Try build was not performed due to other concurrent bors instance");
            Ok(())
        }
    }
}

/// Cancels a previously running try build and returns a list of cancelled workflow URLs.
async fn cancel_previous_try_build(
    repo: &RepositoryState,
    db: &PgDbClient,
    build: &BuildModel,
) -> anyhow::Result<Vec<String>> {
    assert_eq!(build.status, BuildStatus::Pending);

    match cancel_build(&repo.client, db, build, CancelBuildConclusion::Cancel).await {
        Ok(workflows) => {
            tracing::info!("Try build cancelled");
            Ok(workflows.into_iter().map(|w| w.url).collect())
        }
        Err(CancelBuildError::FailedToMarkBuildAsCancelled(error)) => Err(error),
        Err(CancelBuildError::FailedToCancelWorkflows(error)) => {
            tracing::error!(
                "Could not cancel workflows for SHA {}: {error:?}",
                build.commit_sha
            );
            Ok(vec![])
        }
    }
}

fn get_base_sha(pr_model: &PullRequestModel, parent: Option<Parent>) -> Option<CommitSha> {
    let last_parent = pr_model
        .try_build
        .as_ref()
        .map(|build| CommitSha(build.parent.clone()));

    match parent.clone() {
        Some(parent) => match parent {
            Parent::Last => last_parent,
            Parent::CommitSha(parent) => Some(parent),
        },
        None => None,
    }
}

pub(super) async fn command_try_cancel(
    repo: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    pr: PullRequestData<'_>,
    author: &GithubUser,
) -> anyhow::Result<()> {
    let repo = repo.as_ref();
    if !has_permission(repo, author, pr, PermissionType::Try).await? {
        deny_request(repo, &db, pr.number(), author, PermissionType::Try).await?;
        return Ok(());
    }

    let pr_number: PullRequestNumber = pr.number();
    let Some(build) = get_pending_try_build(pr.db) else {
        tracing::info!("No try build found when trying to cancel a try build");
        repo.client
            .post_comment(pr_number, no_try_build_in_progress_comment(), &db)
            .await?;
        return Ok(());
    };

    match cancel_build(
        &repo.client,
        db.as_ref(),
        build,
        CancelBuildConclusion::Cancel,
    )
    .await
    {
        Ok(workflows) => {
            tracing::info!("Try build cancelled");

            repo.client
                .post_comment(
                    pr_number,
                    try_build_cancelled_comment(workflows.into_iter().map(|w| w.url)),
                    &db,
                )
                .await?
        }
        Err(CancelBuildError::FailedToMarkBuildAsCancelled(error)) => {
            return Err(error);
        }
        Err(CancelBuildError::FailedToCancelWorkflows(error)) => {
            tracing::error!(
                "Could not cancel workflows for try build with SHA {}: {error:?}",
                build.commit_sha
            );
            repo.client
                .post_comment(
                    pr_number,
                    try_build_cancelled_with_failed_workflow_cancel_comment(),
                    &db,
                )
                .await?
        }
    };

    Ok(())
}

fn get_pending_try_build(pr: &PullRequestModel) -> Option<&BuildModel> {
    pr.try_build
        .as_ref()
        .and_then(|b| (b.status == BuildStatus::Pending).then_some(b))
}

#[cfg(test)]
mod tests {
    use crate::bors::handlers::trybuild::{
        TRY_BRANCH_NAME, TRY_BUILD_CHECK_RUN_NAME, TRY_MERGE_BRANCH_NAME,
    };
    use crate::database::WorkflowStatus;
    use crate::database::operations::get_all_workflows;
    use crate::github::CommitSha;
    use crate::github::api::client::HideCommentReason;
    use crate::tests::default_repo_name;
    use crate::tests::{BorsTester, Branch, Commit};
    use crate::tests::{Comment, GitHub, User, WorkflowEvent, run_test};
    use octocrab::params::checks::{CheckRunConclusion, CheckRunStatus};

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_success(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.workflow_full_success(ctx.try_workflow()).await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @r#"
            :sunny: Try build successful ([Workflow1](https://github.com/rust-lang/borstest/actions/runs/1))
            Build commit: merge-0-pr-1-d7d45f1f-reauthored-to-bors (`merge-0-pr-1-d7d45f1f-reauthored-to-bors`)
            Base parent: main-sha1 (`main-sha1`)

            <!-- homu: {"type":"TryBuildCompleted","merge_sha":"merge-0-pr-1-d7d45f1f-reauthored-to-bors"} -->
            "#
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_failure(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.workflow_full_failure(ctx.try_workflow()).await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @":broken_heart: Test for merge-0-pr-1-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1)"
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_failure_job(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            let run_id = ctx.try_workflow();
            ctx.modify_workflow(run_id, |w| {
                w.add_job(WorkflowStatus::Failure);
                w.add_job(WorkflowStatus::Failure);
                w.add_job(WorkflowStatus::Success);
            });

            ctx.workflow_full_failure(run_id).await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :broken_heart: Test for merge-0-pr-1-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1). Failed jobs:

            - `Job 1000` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `Job 1001` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))
            "
            );
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_no_permissions(pool: sqlx::PgPool) {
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
    async fn try_only_requires_try_permission(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(Comment::from("@bors try").with_author(User::try_user()))
                .await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            "
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_comment(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            insta::assert_snapshot!(
                ctx.get_next_comment_text(()).await?,
                @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            "
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_commit_message_strip_description(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.edit_pr((), |pr| {
                pr.description = r"This is a very good PR.

It fixes so many issues, sir."
                    .to_string();
            })
            .await?;

            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            insta::assert_snapshot!(ctx.try_branch().get_commit().message(), @"
            Auto merge of #1 - default-user:pr/1, r=<try>

            Title of PR 1
            ");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_commit_message_strip_description_keep_try_jobs(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.edit_pr((), |pr| {
                pr.description = r"This is a very good PR.

try-job: Foo
try-jobs: Bar

It fixes so many issues, sir.

try-job: Bar
"
                .to_string();
            })
            .await?;

            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            insta::assert_snapshot!(ctx.try_branch().get_commit().message(), @"
            Auto merge of #1 - default-user:pr/1, r=<try>

            Title of PR 1

            try-job: Foo
            try-jobs: Bar
            try-job: Bar
            ");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_commit_message_overwrite_try_jobs(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.edit_pr((), |pr| {
                pr.description = r"This is a very good PR.

try-job: Foo
try-job: Bar
"
                .to_string();
            })
            .await?;

            ctx.post_comment("@bors try jobs=Baz,Baz2").await?;
            ctx.expect_comments((), 1).await;

            insta::assert_snapshot!(ctx.try_branch().get_commit().message(), @"
            Auto merge of #1 - default-user:pr/1, r=<try>

            Title of PR 1


            try-job: Baz
            try-job: Baz2
            ");
            Ok(())
        })
        .await;
    }

    const TOO_MANY_JOBS: &str = "Baz,Baz2,Baz3,Baz4,Baz5,Baz6,Baz7,Baz8,Baz9,Baz10,Baz11,Baz12,Baz13,Baz14,Baz15,Baz16,Baz17,Baz18,Baz19,Baz20,Baz21";

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_too_many_jobs(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(format!("@bors try jobs={TOO_MANY_JOBS}").as_str()).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @r#"
            :exclamation: You cannot specify more than 20 try jobs.

            *Hint*: Use `@bors try jobs=... nolimit` to allow running an arbitrary number of try jobs."
            "#);
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_too_many_jobs_nolimit(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment(format!("@bors try jobs={TOO_MANY_JOBS} nolimit").as_str())
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            Ok(())
        })
        .await;
        let message = gh
            .default_repo()
            .lock()
            .get_branch_by_name(TRY_BRANCH_NAME)
            .unwrap()
            .get_commit()
            .message()
            .to_owned();
        insta::assert_snapshot!(message, @"
        Auto merge of #1 - default-user:pr/1, r=<try>

        Title of PR 1


        try-job: Baz
        try-job: Baz2
        try-job: Baz3
        try-job: Baz4
        try-job: Baz5
        try-job: Baz6
        try-job: Baz7
        try-job: Baz8
        try-job: Baz9
        try-job: Baz10
        try-job: Baz11
        try-job: Baz12
        try-job: Baz13
        try-job: Baz14
        try-job: Baz15
        try-job: Baz16
        try-job: Baz17
        try-job: Baz18
        try-job: Baz19
        try-job: Baz20
        try-job: Baz21
        try-nolimit
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_fail_fast(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try fail-fast").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            Ok(())
        })
        .await;
        let message = gh
            .default_repo()
            .lock()
            .get_branch_by_name(TRY_BRANCH_NAME)
            .unwrap()
            .get_commit()
            .message()
            .to_owned();
        insta::assert_snapshot!(message, @"
        Auto merge of #1 - default-user:pr/1, r=<try>

        Title of PR 1


        try-fail-fast
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_branch_history(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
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
        insta::assert_snapshot!(gh.get_sha_history(
            (),
            TRY_BRANCH_NAME,
        ), @"merge-0-pr-1-d7d45f1f-reauthored-to-bors");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_commit_author(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            Ok(())
        })
        .await;
        let author = gh
            .default_repo()
            .lock()
            .get_branch_by_name(TRY_BRANCH_NAME)
            .unwrap()
            .get_commit()
            .author()
            .clone();
        insta::assert_debug_snapshot!(author, @r#"
        GitUser {
            name: "bors",
            email: "bors@rust-lang.org",
        }
        "#);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_explicit_parent(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_repo((), |repo| {
                repo.add_branch(Branch::new(
                    "test",
                    Commit::new("ea9c1b050cc8b420c2c211d2177811e564a4dc60", "test"),
                ));
            });
            ctx.post_comment("@bors try parent=ea9c1b050cc8b420c2c211d2177811e564a4dc60")
                .await?;
            ctx.expect_comments((), 1).await;
            Ok(())
        })
        .await;
        insta::assert_snapshot!(gh.get_sha_history(
            (),
            TRY_MERGE_BRANCH_NAME,
        ), @"
        ea9c1b050cc8b420c2c211d2177811e564a4dc60
        merge-0-pr-1-d7d45f1f
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_last_parent(pool: sqlx::PgPool) {
        let gh = run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_repo((), |repo| {
                repo.add_branch(Branch::new(
                    "test",
                    Commit::new("ea9c1b050cc8b420c2c211d2177811e564a4dc60", "test"),
                ));
            });
            ctx.post_comment("@bors try parent=ea9c1b050cc8b420c2c211d2177811e564a4dc60")
                .await?;
            ctx.expect_comments((), 1).await;
            ctx.workflow_full_success(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;
            ctx.post_comment("@bors try parent=last").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-1-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            Ok(())
        })
        .await;
        insta::assert_snapshot!(gh.get_sha_history(
            (),
            TRY_MERGE_BRANCH_NAME,
        ), @"
        ea9c1b050cc8b420c2c211d2177811e564a4dc60
        merge-0-pr-1-d7d45f1f
        ea9c1b050cc8b420c2c211d2177811e564a4dc60
        merge-1-pr-1-d7d45f1f
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_last_parent_unknown(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx
                .post_comment("@bors try parent=last")
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":exclamation: There was no previous build. Please set an explicit parent or remove the `parent=last` argument to use the default parent.");
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_conflict(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_branch(TRY_MERGE_BRANCH_NAME, |branch| branch.merge_conflict = true);
            ctx
                .post_comment("@bors try")
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @r#"
            :lock: Merge conflict

            A merge attempt failed due to a merge conflict. Please rebase on top of the latest base
            branch, and let the reviewer approve again.

            <details><summary>How do I rebase?</summary>

            Assuming `self` is your fork and `upstream` is this repository,
             you can resolve the conflict following these steps:

            1. `git checkout pr/1` *(switch to your branch)*
            2. `git fetch upstream HEAD` *(retrieve the latest base branch)*
            3. `git rebase upstream/HEAD -p` *(rebase on top of it)*
            4. Follow the on-screen instruction to resolve conflicts (check `git status` if you got lost).
            5. `git push self pr/1 --force-with-lease` *(update this PR)*

            You may also read
             [*Git Rebasing to Resolve Conflicts* by Drew Blessing](http://blessing.io/git/git-rebase/open-source/2015/08/23/git-rebasing-to-resolve-conflicts.html)
             for a short tutorial.

            Please avoid the ["**Resolve conflicts**" button](https://help.github.com/articles/resolving-a-merge-conflict-on-github/) on GitHub.
             It uses `git merge` instead of `git rebase` which makes the PR commit history more difficult to read.

            Sometimes step 4 will complete without asking for resolution. This is usually due to difference between how `Cargo.lock` conflict is
            handled during merge and rebase. This is normal, and you should still perform step 5 to update this PR.

            </details>
            "#);
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_merge_insert_into_db(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            assert!(
                ctx.db()
                    .find_build(
                        &default_repo_name(),
                        TRY_BRANCH_NAME,
                        CommitSha(ctx.try_branch().get_commit().sha().to_owned()),
                    )
                    .await?
                    .is_some()
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_previous_build_no_workflows(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.post_comment("@bors try").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-1-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            Ok(())
        })
        .await;
    }

    // Make sure that the second try command knows about the result of the first one.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn multiple_commands_in_one_comment(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx
                .post_comment(
                    r#"
@bors try
@bors try cancel
"#,
                )
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            Try build cancelled. Cancelled workflows:

            **Hint**: if you want to run another try build, you do not need to manually cancel the previous one. Just run `@bors try` and bors will cancel the previous build automatically.
            ");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_previous_build_running_workflows(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            let run_id = ctx.try_workflow();
            ctx.workflow_start(run_id).await?;

            ctx.post_comment("@bors try").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-1-pr-1-d7d45f1f-reauthored-to-bors…

            (The previously running try build was automatically cancelled.)

            To cancel the try build, run the command `@bors try cancel`.
            ");
            ctx.expect_cancelled_workflows((), &[run_id]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_again_after_checks_finish(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx
                .workflow_full_success(ctx.try_workflow())
                .await?;
            ctx.expect_comments((), 1).await;

            ctx.post_comment("@bors try").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-1-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            ctx
                .workflow_full_success(ctx.try_workflow())
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @r#"
            :sunny: Try build successful ([Workflow1](https://github.com/rust-lang/borstest/actions/runs/2))
            Build commit: merge-1-pr-1-d7d45f1f-reauthored-to-bors (`merge-1-pr-1-d7d45f1f-reauthored-to-bors`)
            Base parent: main-sha1 (`main-sha1`)

            <!-- homu: {"type":"TryBuildCompleted","merge_sha":"merge-1-pr-1-d7d45f1f-reauthored-to-bors"} -->
            "#);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_no_running_build(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try cancel").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @":exclamation: There is currently no try build in progress on this PR.");
            Ok(())
        })
            .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_cancel_workflows(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            let w1 = ctx.try_workflow();
            let w2 = ctx.try_workflow();
            ctx.workflow_event(WorkflowEvent::started(w1)).await?;
            ctx.workflow_event(WorkflowEvent::started(w2)).await?;
            ctx.post_comment("@bors try cancel").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            Try build cancelled. Cancelled workflows:
            - https://github.com/rust-lang/borstest/actions/runs/1
            - https://github.com/rust-lang/borstest/actions/runs/2

            **Hint**: if you want to run another try build, you do not need to manually cancel the previous one. Just run `@bors try` and bors will cancel the previous build automatically.
            ");
            ctx.expect_cancelled_workflows((), &[w1, w2]);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_error(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_repo((), |repo| repo.workflow_cancel_error = true);
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx
                .workflow_event(WorkflowEvent::started(ctx.try_workflow()))
                .await?;
            ctx.post_comment("@bors try cancel").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"Try build was cancelled. It was not possible to cancel some workflows.");
            ctx.pr(()).await.expect_try_build_cancelled();

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_cancel_in_db(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.modify_repo((), |repo| repo.workflow_cancel_error = true);
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.post_comment("@bors try cancel").await?;
            ctx.expect_comments((), 1).await;

            ctx.pr(()).await.expect_try_build_cancelled();
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_ignore_finished_workflows(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            let w1 = ctx.try_workflow();
            let w2 = ctx.try_workflow();
            let w3 = ctx.try_workflow();

            ctx.workflow_full_success(w1).await?;
            ctx.workflow_full_success(w2).await?;
            ctx.workflow_start(w3).await?;
            ctx.post_comment("@bors try cancel").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            Try build cancelled. Cancelled workflows:
            - https://github.com/rust-lang/borstest/actions/runs/3

            **Hint**: if you want to run another try build, you do not need to manually cancel the previous one. Just run `@bors try` and bors will cancel the previous build automatically.
            ");
            ctx.expect_cancelled_workflows((), &[w3]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_workflow_start_after_cancel(pool: sqlx::PgPool) {
        run_test(pool.clone(), async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.post_comment("@bors try cancel").await?;
            ctx.expect_comments((), 1).await;

            ctx.workflow_event(WorkflowEvent::started(ctx.try_workflow()))
                .await?;
            Ok(())
        })
        .await;
        assert_eq!(get_all_workflows(&pool).await.unwrap().len(), 0);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_build_failed_modify_labels(pool: sqlx::PgPool) {
        let gh = GitHub::default().append_to_default_config(
            r#"
[labels]
try_failed = ["+foo", "+bar", "-baz"]
"#,
        );
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            ctx.edit_pr((), |pr| pr.labels.push("baz".to_string()))
                .await?;
            ctx.post_comment("@bors try").await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(()).await?, @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");
            ctx.pr(()).await.expect_added_labels(&[]);
            ctx.workflow_full_failure(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;
            ctx.pr(())
                .await
                .expect_added_labels(&["foo", "bar"])
                .expect_removed_labels(&["baz"]);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_build_creates_check_run(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::InProgress,
                None,
            );

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_build_updates_check_run_on_success(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            ctx.workflow_full_success(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;

            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::Completed,
                Some(CheckRunConclusion::Success),
            );

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_build_updates_check_run_on_failure(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            ctx.workflow_full_failure(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;

            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::Completed,
                Some(CheckRunConclusion::Failure),
            );

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn try_cancel_updates_check_run_to_cancelled(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            ctx.post_comment("@bors try cancel").await?;
            ctx.expect_comments((), 1).await;

            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::Completed,
                Some(CheckRunConclusion::Cancelled),
            );

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn new_try_build_cancels_previous_and_updates_check_run(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            let prev_sha = ctx.pr(()).await.get_gh_pr().head_sha();
            ctx.push_to_pr((), Commit::from_sha("foo")).await?;
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;

            ctx.expect_check_run(
                &prev_sha,
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::Completed,
                Some(CheckRunConclusion::Cancelled),
            );
            ctx.expect_check_run(
                &ctx.pr(()).await.get_gh_pr().head_sha(),
                TRY_BUILD_CHECK_RUN_NAME,
                "Bors try build",
                CheckRunStatus::InProgress,
                None,
            );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn hide_try_build_started_comment_after_success(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            let comment = ctx.get_next_comment(()).await?;
            ctx.workflow_full_success(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_hidden_comment(&comment, HideCommentReason::Outdated);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn hide_try_build_started_comment_after_failure(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            let comment = ctx.get_next_comment(()).await?;
            ctx.workflow_full_failure(ctx.try_workflow()).await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_hidden_comment(&comment, HideCommentReason::Outdated);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn hide_try_build_started_comment_after_restart(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            let comment = ctx.get_next_comment(()).await?;

            // Hide the previous "Try build started" comment when we restart the build
            ctx.post_comment("@bors try").await?;
            ctx.expect_comments((), 1).await;
            ctx.expect_hidden_comment(&comment, HideCommentReason::Outdated);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn update_try_build_started_comment_after_workflow_starts(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.post_comment("@bors try").await?;
            let comment = ctx.get_next_comment(()).await?;

            ctx.workflow_start(ctx.try_workflow()).await?;

            // Check that the comment text has been updated with a link to the started workflow
            let updated_comment = ctx
                .get_comment_by_node_id(&comment.node_id().unwrap())
                .unwrap();
            insta::assert_snapshot!(updated_comment.content(), @"
            :hourglass: Trying commit pr-1-sha with merge merge-0-pr-1-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.

            **Workflow**: https://github.com/rust-lang/borstest/actions/runs/1
            ");

            Ok(())
        })
        .await;
    }
}
