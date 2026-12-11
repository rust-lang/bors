use crate::PgDbClient;
use crate::bors::RepositoryState;
use crate::database::PullRequestModel;
use futures::StreamExt;
use std::fmt::Write;

pub async fn rollup_triage(
    repo: &RepositoryState,
    db: &PgDbClient,
    rollup: &PullRequestModel,
) -> anyhow::Result<Option<String>> {
    let rollup_members = db.get_rollup_members(rollup).await?;
    if rollup_members.is_empty() {
        return Ok(None); // not a rollup
    }

    let mut changed_files_text = String::new();
    let mut stream = futures::stream::iter(rollup_members)
        .map(async |member| {
            let files = repo
                .client
                .get_pull_request_changed_files(member.member)
                .await;
            (member, files)
        })
        .buffered(8);
    while let Some((member, changed_files)) = stream.next().await {
        writeln!(&mut changed_files_text, "* #{}", member.member).unwrap();

        let mut changed_files = changed_files?;
        changed_files.sort();
        for file in changed_files {
            writeln!(&mut changed_files_text, "  * {file}").unwrap();
        }
        writeln!(&mut changed_files_text).unwrap();
    }

    Ok(Some(format!(
        "<details>
<summary><i>Rollup triage information</i></summary>
Below are the changed files for each rollup member.
This can be used to quickly search for which member in this rollup changed a certain file.

{changed_files_text}
</details>"
    )))
}

#[cfg(test)]
mod tests {
    use crate::bors::unroll_queue::tests::prepare_rollup;
    use crate::github::rollup_state;
    use crate::tests::{BorsTester, run_test};

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_triage_comment(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |pr| {
                pr.add_changed_files(["1.rs".to_string(), "2.rs".to_string(), "3.rs".to_string()])
            }).await?;
            let pr3 = ctx.open_pr((), |pr| {
                pr.add_changed_files(["tests/ui/4.rs".to_string(), "src/5.rs".to_string()])
            }).await?;
            let pr4 = ctx.open_pr((), |pr| {
                pr.add_changed_files(["apple/pear/meow.txt".to_string()])
            }).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            ctx.approve(pr4.id()).await?;
            let rollup = prepare_rollup(ctx, &[&pr2, &pr3, &pr4]).await?;

            ctx.start_auto_build(rollup).await?;
            ctx.workflow_full_failure(ctx.auto_workflow()).await?;

            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :broken_heart: Test for merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1)
            <details>
            <summary><i>Rollup triage information</i></summary>
            Below are the changed files for each rollup member.
            This can be used to quickly search for which member in this rollup changed a certain file.

            * #2
              * 1.rs
              * 2.rs
              * 3.rs

            * #3
              * src/5.rs
              * tests/ui/4.rs

            * #4
              * apple/pear/meow.txt


            </details>
            ");

            Ok(())
        }).await;
    }
}
