use crate::PgDbClient;
use crate::bors::build::load_workflow_runs;
use crate::bors::build_queue::failed_workflow_runs;
use crate::bors::comment::{format_failed_jobs, unapprove_not_approved};
use crate::bors::handlers::{
    InvalidationCommentPrefix, InvalidationInfo, InvalidationReason, PullRequestData, deny_request,
    has_permission, invalidate_pr,
};
use crate::bors::{Comment, FailedWorkflowRun, RepositoryState};
use crate::database::BuildModel;
use crate::github::{GithubRepoName, GithubUser, PullRequestNumber};
use crate::permissions::PermissionType;
use std::sync::Arc;

pub(super) async fn command_cause(
    repo: Arc<RepositoryState>,
    db: Arc<PgDbClient>,
    rollup: PullRequestData<'_>,
    author: &GithubUser,
    comment_url: &str,
    cause: &str,
) -> anyhow::Result<()> {
    if !has_permission(&repo, author, rollup, PermissionType::Review).await? {
        deny_request(&repo, &db, rollup.number(), author, PermissionType::Review).await?;
        return Ok(());
    };

    let cause = match parse_cause(repo.repository(), cause) {
        Ok(pr) => pr,
        Err(err) => {
            repo.client
                .post_comment(rollup.number(), Comment::new(err.to_string()), &db)
                .await?;
            return Ok(());
        }
    };

    if !db.is_rollup(rollup.db).await? {
        repo.client
            .post_comment(
                rollup.number(),
                Comment::new("`@bors cause` can only be used on rollups".to_string()),
                &db,
            )
            .await?;
        return Ok(());
    }
    let members = db.get_rollup_members(rollup.db).await?;
    let Some(rollup_member) = members.iter().find(|m| m.member == cause) else {
        repo.client
            .post_comment(
                rollup.number(),
                Comment::new(format!("PR #{cause} is not a member of this rollup.")),
                &db,
            )
            .await?;
        return Ok(());
    };
    let member_db = db
        .get_pull_request_by_id(rollup_member.member_id)
        .await?
        .unwrap();
    let member_gh = repo.client.get_pull_request(member_db.number).await?;

    let Some(_approved_sha) = member_db.approved_sha() else {
        repo.client
            .post_comment(member_db.number, unapprove_not_approved(), &db)
            .await?;
        return Ok(());
    };

    let failed_runs = select_failed_runs_for_pr(&rollup, &db, &repo).await?;
    if failed_runs.is_empty() {
        repo.client
            .post_comment(
                rollup.number(),
                Comment::new("Could not find any failed jobs on this rollup.".to_string()),
                &db,
            )
            .await?;
        return Ok(());
    }

    // Send comment on member
    let jobs = format_failed_jobs(failed_runs, &rollup.db.repository, true);

    invalidate_pr(
        &repo,
        &db,
        &member_db,
        &member_gh,
        InvalidationInfo {
            reason: InvalidationReason::Unapproval,
            comment_url: None,
        },
        Some(InvalidationCommentPrefix {
            base_text: format!(
":broken_heart: This PR is [suspected by `@{}`]({comment_url}) to have failed tests as part of a rollup{jobs}", author.username),
            post_always: false,
        })
    ).await?;

    Ok(())
}

fn parse_cause(repo: &GithubRepoName, pr: &str) -> Result<PullRequestNumber, &'static str> {
    let pr = pr
        .strip_prefix(&format!("https://github.com/{repo}/pull/"))
        .unwrap_or(pr);
    let pr = pr.strip_suffix("/").unwrap_or(pr);
    let pr = pr.strip_prefix("#").unwrap_or(pr);
    let pr = pr.trim();

    let Ok(pr) = pr.parse::<u64>() else {
        return Err("The PR argument should be a PR number or a GitHub URL to a PR.");
    };
    Ok(PullRequestNumber(pr))
}

async fn select_failed_runs_for_pr(
    pr: &PullRequestData<'_>,
    db: &PgDbClient,
    repo: &RepositoryState,
) -> anyhow::Result<Vec<FailedWorkflowRun>> {
    let try_job_failures = failed_runs_for_build(pr.db.try_build.as_ref(), db, repo).await?;
    let auto_job_failures = failed_runs_for_build(pr.db.auto_build.as_ref(), db, repo).await?;

    // If both failed, prefer the auto job failures since those are more likely to be relevant
    Ok(
        match (try_job_failures.is_empty(), auto_job_failures.is_empty()) {
            (true, true) => vec![],
            (false, true) => try_job_failures,
            (_, false) => auto_job_failures,
        },
    )
}

async fn failed_runs_for_build(
    build: Option<&BuildModel>,
    db: &PgDbClient,
    repo: &RepositoryState,
) -> anyhow::Result<Vec<FailedWorkflowRun>> {
    if let Some(build) = build {
        let workflow_runs = load_workflow_runs(repo, db, build).await?;
        let mut runs = failed_workflow_runs(repo, workflow_runs).await;
        runs.retain(|run| !run.failed_jobs.is_empty());
        Ok(runs)
    } else {
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use crate::bors::unroll_queue::tests::prepare_rollup;
    use crate::database::WorkflowStatus;
    use crate::github::rollup_state;
    use crate::tests::{BorsTester, Comment, run_test};

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_simple_auto(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            ctx.approve(pr4.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3, &pr4]).await?;

            ctx.start_auto_build(rollup).await?;
            let auto_workflow = ctx.auto_workflow();
            ctx.modify_workflow(auto_workflow, |w| {
                w.add_job_detailed(WorkflowStatus::Failure, Some("auto - job1"), "");
                w.add_job_detailed(WorkflowStatus::Failure, Some("auto - job2"), "");
                w.add_job_detailed(WorkflowStatus::Success, Some("auto - job3"), "");
            });
            ctx.workflow_full_failure(auto_workflow).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :broken_heart: Test for merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1). Failed jobs:

            - `auto - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `auto - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            To unapprove a member PR for this failure, use `@bors cause <PR>`.

            <details>
            <summary><i>Rollup triage information</i></summary>
            The information below can be used to quickly search for which member in this rollup changed a certain file.


            The changed files for each rollup member.
            * #2

            * #3

            * #4


            </details>
            ");

            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3).await?, @"
            :broken_heart: This PR is [suspected by `@reviewer`](https://github.com/rust-lang/borstest/pull/5#issuecomment-5) to have failed tests as part of a rollup. Failed jobs:

            - `auto - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `auto - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            After fixing the problem, consider running a try job for the failed job before re-approving:
            ```
            @bors try jobs=job1,job2
            ```

            This pull request was unapproved.

            This PR was contained in a rollup (#5), which was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"PR #3, which is a member of this rollup, was unapproved.");

            Ok(())
        }).await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_simple_try(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            ctx.approve(pr4.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3, &pr4]).await?;

            ctx.post_comment(Comment::new(rollup, "@bors try")).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :hourglass: Trying commit merge-2-pr-4-7d70df92 with merge merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors…

            To cancel the try build, run the command `@bors try cancel`.
            ");

            let try_workflow = ctx.try_workflow();
            ctx.modify_workflow(try_workflow, |w| {
                w.add_job_detailed(WorkflowStatus::Failure, Some("try - job1"), "");
                w.add_job_detailed(WorkflowStatus::Failure, Some("try - job2"), "");
                w.add_job_detailed(WorkflowStatus::Success, Some("try - job3"), "");
            });
            ctx.workflow_full_failure(try_workflow).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :broken_heart: Test for merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1). Failed jobs:

            - `try - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `try - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            To unapprove a member PR for this failure, use `@bors cause <PR>`.

            <details>
            <summary><i>Rollup triage information</i></summary>
            The information below can be used to quickly search for which member in this rollup changed a certain file.


            The changed files for each rollup member.
            * #2

            * #3

            * #4


            </details>
            ");

            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3).await?, @"
            :broken_heart: This PR is [suspected by `@reviewer`](https://github.com/rust-lang/borstest/pull/5#issuecomment-6) to have failed tests as part of a rollup. Failed jobs:

            - `try - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `try - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            After fixing the problem, consider running a try job for the failed job before re-approving:
            ```
            @bors try jobs=job1,job2
            ```

            This pull request was unapproved.

            This PR was contained in a rollup (#5), which was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            PR #3, which is a member of this rollup, was unapproved.

            This rollup was thus unapproved.
            ");

            Ok(())
        }).await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_non_rollup(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr = ctx.open_pr((), |_| {}).await?;
            ctx.post_comment(Comment::new(pr.id(), &format!("@bors cause #{}", pr.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr).await?, @"`@bors cause` can only be used on rollups");

            Ok(())
        }).await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_non_member(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3]).await?;

            let pr5 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr5.id()).await?;

            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr5.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"PR #5 is not a member of this rollup.");

            Ok(())
        }).await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_not_failed(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3]).await?;

            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"Could not find any failed jobs on this rollup.");

            ctx.start_auto_build(rollup).await?;
            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"Could not find any failed jobs on this rollup.");

            ctx.modify_workflow(ctx.auto_workflow(), |w| {
                w.add_job(WorkflowStatus::Pending);
                w.add_job(WorkflowStatus::Pending);
                w.add_job(WorkflowStatus::Success);
            });
            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"Could not find any failed jobs on this rollup.");

            Ok(())
        }).await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn cause_auto_twice(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            ctx.approve(pr4.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3, &pr4]).await?;

            ctx.start_auto_build(rollup).await?;
            let auto_workflow = ctx.auto_workflow();
            ctx.modify_workflow(auto_workflow, |w| {
                w.add_job_detailed(WorkflowStatus::Failure, Some("auto - job1"), "");
                w.add_job_detailed(WorkflowStatus::Failure, Some("auto - job2"), "");
                w.add_job_detailed(WorkflowStatus::Success, Some("auto - job3"), "");
            });
            ctx.workflow_full_failure(auto_workflow).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :broken_heart: Test for merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1). Failed jobs:

            - `auto - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `auto - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            To unapprove a member PR for this failure, use `@bors cause <PR>`.

            <details>
            <summary><i>Rollup triage information</i></summary>
            The information below can be used to quickly search for which member in this rollup changed a certain file.


            The changed files for each rollup member.
            * #2

            * #3

            * #4


            </details>
            ");

            // Run cause once
            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr3.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3).await?, @"
            :broken_heart: This PR is [suspected by `@reviewer`](https://github.com/rust-lang/borstest/pull/5#issuecomment-5) to have failed tests as part of a rollup. Failed jobs:

            - `auto - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `auto - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            After fixing the problem, consider running a try job for the failed job before re-approving:
            ```
            @bors try jobs=job1,job2
            ```

            This pull request was unapproved.

            This PR was contained in a rollup (#5), which was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"PR #3, which is a member of this rollup, was unapproved.");

            // Run cause again, because we changed our mind, the actual problem was pr 4!
            ctx.post_comment(Comment::new(rollup, &format!("@bors cause #{}", pr4.id().number))).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr4).await?, @"
            :broken_heart: This PR is [suspected by `@reviewer`](https://github.com/rust-lang/borstest/pull/5#issuecomment-7) to have failed tests as part of a rollup. Failed jobs:

            - `auto - job1` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `auto - job2` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            After fixing the problem, consider running a try job for the failed job before re-approving:
            ```
            @bors try jobs=job1,job2
            ```

            This pull request was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/4/main-sha1..pr-4-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"PR #4, which is a member of this rollup, was unapproved.");

            Ok(())
        }).await;
    }
}
