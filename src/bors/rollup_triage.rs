use crate::PgDbClient;
use crate::bors::RepositoryState;
use crate::bors::build::load_workflow_runs;
use crate::bors::build_queue::failed_workflow_runs;
use crate::database::{BuildModel, PullRequestModel};
use futures::StreamExt;
use std::fmt::Write;
use tracing::log;

pub async fn rollup_triage(
    repo: &RepositoryState,
    db: &PgDbClient,
    rollup: &PullRequestModel,
    build: &BuildModel,
) -> anyhow::Result<Option<String>> {
    let rollup_members = db.get_rollup_members(rollup).await?;
    if rollup_members.is_empty() {
        return Ok(None); // not a rollup
    }

    let mut caused_files_text = String::new();
    let cause_files = build_fail_causes(repo, db, build).await?;
    if !cause_files.is_empty() {
        writeln!(
            &mut caused_files_text,
            "The files that were determined to be the place where the failure occurred:"
        )
        .unwrap();
    }
    for cause in cause_files {
        writeln!(&mut caused_files_text, "* {cause}").unwrap();
    }

    let member_ids = rollup_members.iter().map(|m| m.member).collect::<Vec<_>>();
    let changed_files = futures::stream::iter(member_ids)
        .map(
            async |member| match repo.client.get_pull_request_changed_files(member).await {
                Ok(files) => files,
                Err(e) => {
                    log::warn!("Failed to get member `{}` changed files: {e:?}", member);
                    vec![]
                }
            },
        )
        .buffered(8)
        .collect::<Vec<Vec<String>>>()
        .await;

    let mut changed_files_text = String::new();
    for (member, mut changed_files) in rollup_members.iter().zip(changed_files) {
        writeln!(&mut changed_files_text, "* #{}", member.member).unwrap();

        changed_files.sort();
        for file in changed_files {
            writeln!(&mut changed_files_text, "  * {file}").unwrap();
        }
        writeln!(&mut changed_files_text).unwrap();
    }

    Ok(Some(format!(
        "To unapprove a member PR for this failure, use `@bors cause <PR>`.

<details>
<summary><i>Rollup triage information</i></summary>
The information below can be used to quickly search for which member in this rollup changed a certain file.

{caused_files_text}
The changed files for each rollup member.
{changed_files_text}
</details>"
    )))
}

/// Returns the files in which the given `build` failed.
/// This is a heuristic based on parsing build logs.
async fn build_fail_causes(
    repo: &RepositoryState,
    db: &PgDbClient,
    build: &BuildModel,
) -> anyhow::Result<Vec<String>> {
    let workflows = load_workflow_runs(repo, db, build).await?;
    let workflows = failed_workflow_runs(repo, workflows).await;

    let mut failed_files = Vec::new();
    let mut job_stream = futures::stream::iter(
        workflows
            .into_iter()
            .flat_map(|w| w.failed_jobs)
            // the downloaded logs are quite big, and if we can't find a cause in the first 3 failed jobs we probably won't find one at all
            .take(3),
    )
    .map(async |job| {
        let logs = match repo.client.download_job_logs(&job).await {
            Ok(logs) => logs,
            Err(err) => {
                // Sometimes github just fails to save job logs, we ignore these cases
                log::warn!("Failed to download job logs of job {}: {err:?}", job.id);
                return vec![];
            }
        };
        analyze_failed_build_log(&logs)
    })
    // download the logs concurrently
    .buffered(3);
    while let Some(files) = job_stream.next().await {
        failed_files.extend(files);
    }

    failed_files.sort();
    failed_files.dedup();

    Ok(failed_files)
}

/// Takes in a log of a failed job, and returns a list of file paths in which the failure happened.
fn analyze_failed_build_log(log: &[u8]) -> Vec<String> {
    let mut files = Vec::new();

    let mut lines = log
        .split(|b| *b == b'\n')
        .filter_map(|l| str::from_utf8(l).ok());
    while let Some(line) = lines.next() {
        // test fail, example:
        // `2026-12-08T10:36:16.3739302Z test [ui] tests/ui/abi/stack-probes.rs#x64 ... FAILED`
        if let Some(line) = line.strip_suffix(" ... FAILED")
            && let Some((_, file)) = line.rsplit_once("] ")
        {
            let (file, _revision) = file.split_once("#").unwrap_or((file, ""));
            files.push(normalize_file_name(file));
        }

        // compile fail, example:
        // ```
        // 2026-11-27T19:06:43.7769013Z [1m[91merror[0m[1m: none of the predicates in this `cfg_select` evaluated to true[0m
        // 2026-11-27T19:06:43.7769520Z   [1m[94m--> [0mlibrary/core/src/os/windows.rs:58:9
        // ```
        if let Some((_, line1)) = line.split_once(' ')
            && line1.starts_with("[1m[91merror")
            && let Some(line2) = lines.next()
            && let Some((_, line2)) = line2.split_once(' ')
            && let Some(line2) = line2.trim().strip_prefix("[1m[94m--> [0m")
            && let Some((file, _)) = line2.split_once(":")
        {
            files.push(normalize_file_name(file));
        }
    }

    files
}

fn normalize_file_name(file: &str) -> String {
    // windows uses \
    let file = file.replace("\\", "/");

    // some jobs mount sources in different locations
    let mut file = file
        .trim_start_matches("/checkout/")
        .trim_start_matches("/Users/runner/work/rust/rust/");

    // /rustc-dev/757c999f7b4944536266c31b5928bed86658fed8/...
    // /rustc/757c999f7b4944536266c31b5928bed86658fed8/...
    if let Some(rest) = file
        .strip_prefix("/rustc-dev/")
        .or(file.strip_prefix("/rustc/"))
    {
        file = rest.split_once("/").unwrap_or(("", rest)).1;
    }

    file.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bors::unroll_queue::tests::prepare_rollup;
    use crate::database::WorkflowStatus;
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
            let auto = ctx.auto_workflow();
            ctx.modify_workflow(auto, |w| {
                w.add_job_detailed(WorkflowStatus::Failure, None, r#"
                2026-12-08T10:36:16.3739302Z test [ui] tests/job1.rs ... FAILED
                "#);
                w.add_job_detailed(WorkflowStatus::Failure, None, r#"
                2026-12-08T10:36:16.3739302Z test [ui] tests/job2.rs ... FAILED
                "#);
                // Even if job 3 contains something that looks like a failure,
                // we don't show it because the job status is success
                w.add_job_detailed(WorkflowStatus::Success, None, r#"
                2026-12-08T10:36:16.3739302Z test [ui] tests/job3.rs ... FAILED
                "#);
            });
            ctx.workflow_full_failure(auto).await?;

            insta::assert_snapshot!(ctx.get_next_comment_text(rollup).await?, @"
            :broken_heart: Test for merge-0-merge-2-pr-4-7d70df92-d7d45f1f-reauthored-to-bors failed: [Workflow1](https://github.com/rust-lang/borstest/actions/runs/1). Failed jobs:

            - `Job 1000` ([web logs](https://github.com/job-logs/1000), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1000))
            - `Job 1001` ([web logs](https://github.com/job-logs/1001), [enhanced plaintext logs](https://triage.rust-lang.org/gha-logs/rust-lang/borstest/1001))

            To unapprove a member PR for this failure, use `@bors cause <PR>`.

            <details>
            <summary><i>Rollup triage information</i></summary>
            The information below can be used to quickly search for which member in this rollup changed a certain file.

            The files that were determined to be the place where the failure occurred:
            * tests/job1.rs
            * tests/job2.rs

            The changed files for each rollup member.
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

    #[test]
    fn test_analyze_failed_build_log() {
        // ui test
        assert_eq!(analyze_failed_build_log(br#"
2026-11-13T18:25:42.5897970Z test [ui] tests/ui/feature-gates/feature-gate-explicit-extern-abis.rs#future ... ok
2026-11-13T18:25:42.5999820Z test [ui] tests/ui/feature-gates/feature-gate-explicit_tail_calls.rs ... ok
2026-11-13T18:25:42.6105040Z test [ui] tests/ui/feature-gates/feature-gate-export_stable.rs ... ok
2026-11-13T18:25:42.6315710Z test [ui] tests/ui/feature-gates/feature-gate-extern-item-impls.rs ... ok
2026-11-13T18:25:42.6417310Z test [ui] tests/ui/feature-gates/feature-gate-extern-item-default-impls.rs ... FAILED
2026-11-13T18:25:42.6518870Z test [ui] tests/ui/feature-gates/feature-gate-extern_absolute_paths.rs ... ok
2026-11-13T18:25:42.6620340Z test [ui] tests/ui/feature-gates/feature-gate-extern_types.rs ... ok
        "#), vec![
            "tests/ui/feature-gates/feature-gate-extern-item-default-impls.rs".to_string()
        ]);

        // ui test with revisions
        assert_eq!(
            analyze_failed_build_log(
                br#"
2026-11-29T06:01:34.3497037Z test [ui] tests/ui/abi/stack-probes.rs#x64 ... FAILED
        "#
            ),
            vec!["tests/ui/abi/stack-probes.rs".to_string()]
        );

        // run-make test on windows
        assert_eq!(
            analyze_failed_build_log(
                br#"
2026-12-03T13:45:19.1303853Z test [run-make] tests\run-make\codegen-options-parsing ... ok
2026-12-03T13:45:20.6895149Z test [run-make] tests\run-make\cpp-global-destructors ... ok
2026-12-03T13:45:21.7795251Z test [run-make] tests\run-make\crate-circular-deps-link ... FAILED
2026-12-03T13:45:22.6011240Z test [run-make] tests\run-make\crate-data-smoke ... ok
        "#
            ),
            vec!["tests/run-make/crate-circular-deps-link".to_string()]
        );

        // simple compile fail
        assert_eq!(analyze_failed_build_log(br#"
2026-11-30T21:09:17.3970850Z [RUSTC-TIMING] rustc_resolve test:false 70.881
2026-11-30T21:09:17.4444020Z [1m[92m   Compiling[0m rustc_sanitizers v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_sanitizers)
2026-11-30T21:09:39.0104290Z [RUSTC-TIMING] rustc_hir_analysis test:false 58.417
2026-11-30T21:09:39.0418090Z [1m[92m   Compiling[0m rustc_hir_typeck v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_hir_typeck)
2026-11-30T21:09:39.2595020Z [RUSTC-TIMING] rustc_sanitizers test:false 4.180
2026-11-30T21:09:39.2794300Z [1m[92m   Compiling[0m rustc_codegen_llvm v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_codegen_llvm)
2026-11-30T21:09:41.0390870Z [RUSTC-TIMING] rustc_hir_typeck test:false 48.032
2026-11-30T21:09:41.0529280Z [1m[92m   Compiling[0m rustc_mir_transform v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_mir_transform)
2026-11-30T21:09:41.1820710Z [RUSTC-TIMING] rustc_query_impl test:false 91.132
2026-11-30T21:09:41.2124680Z [1m[92m   Compiling[0m rustc_passes v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_passes)
2026-11-30T21:09:43.0870510Z [RUSTC-TIMING] rustc_passes test:false 18.566
2026-11-30T21:09:43.1178580Z [1m[92m   Compiling[0m rustc_traits v0.0.0 (/Users/runner/work/rust/rust/compiler/rustc_traits)
2026-11-30T21:09:44.8516480Z [1m[91merror[E0308][0m[1m: mismatched types[0m
2026-11-30T21:09:44.8619130Z     [1m[94m--> [0mcompiler/rustc_codegen_llvm/src/debuginfo/metadata.rs:184:17
2026-11-30T21:09:44.8720490Z      [1m[94m|[0m
2026-11-30T21:09:44.8870700Z [1m[94m 181[0m [1m[94m|[0m             llvm::LLVMDIBuilderCreateQualifiedType(
2026-11-30T21:09:44.8871800Z      [1m[94m|[0m             [1m[94m--------------------------------------[0m [1m[94marguments to this function are incorrect[0m
2026-11-30T21:09:44.8973300Z [1m[94m...[0m
2026-11-30T21:09:44.9075070Z [1m[94m 184[0m [1m[94m|[0m                 pointee_type_di_node,
2026-11-30T21:09:44.9178270Z      [1m[94m|[0m                 [1m[91m^^^^^^^^^^^^^^^^^^^^[0m [1m[91mexpected `&llvm::ffi::Metadata`, found `Option<&llvm::ffi::Metadata>`[0m
2026-11-30T21:09:44.9281070Z      [1m[94m|[0m
2026-11-30T21:09:44.9384440Z     [1m[94m::: [0mcompiler/rustc_codegen_llvm/src/llvm/ffi.rs:711:5
2026-11-30T21:09:44.9486670Z      [1m[94m|[0m
2026-11-30T21:09:44.9588460Z [1m[94m 711[0m [1m[94m|[0m     pub(crate) type Metadata;
2026-11-30T21:09:44.9691590Z      [1m[94m|[0m     [1m[94m------------------------[0m
2026-11-30T21:09:44.9794820Z      [1m[94m|[0m     [1m[94m|[0m
2026-11-30T21:09:44.9898210Z      [1m[94m|[0m     [1m[94mthe expected foreign type[0m
2026-11-30T21:09:45.0005700Z      [1m[94m|[0m     [1m[94mthe found foreign type[0m
2026-11-30T21:09:45.0108480Z      [1m[94m|[0m
2026-11-30T21:09:45.0211350Z      [1m[94m= [0m[1mnote[0m: expected reference `[1m[35m&[0m[1m[35mllvm::ffi::Metadata[0m`
2026-11-30T21:09:45.0314010Z                      found enum `[1m[35mstd::option::Option<&llvm::ffi::Metadata>[0m`
2026-11-30T21:09:45.0420230Z [1m[92mnote[0m: function defined here
2026-11-30T21:09:45.0522090Z     [1m[94m--> [0mcompiler/rustc_codegen_llvm/src/llvm/ffi.rs:1938:19
2026-11-30T21:09:45.0623790Z      [1m[94m|[0m
2026-11-30T21:09:45.0725620Z [1m[94m1938[0m [1m[94m|[0m     pub(crate) fn LLVMDIBuilderCreateQualifiedType<'ll>(
2026-11-30T21:09:45.0831110Z      [1m[94m|[0m                   [1m[92m^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^[0m
2026-11-30T21:09:45.0932630Z [1m[94m...[0m
2026-11-30T21:09:45.1035510Z [1m[94m1941[0m [1m[94m|[0m         Type: &'ll Metadata,
2026-11-30T21:09:45.1140050Z      [1m[94m|[0m         [1m[94m----[0m
2026-11-30T21:09:45.1241890Z [1m[96mhelp[0m: consider using `Option::expect` to unwrap the `std::option::Option<&llvm::ffi::Metadata>` value, panicking if the value is an `Option::None`
2026-11-30T21:09:45.1343960Z      [1m[94m|[0m
2026-11-30T21:09:45.1449520Z [1m[94m 184[0m [1m[94m| [0m                pointee_type_di_node[92m.expect("REASON")[0m,
2026-11-30T21:09:45.1555390Z      [1m[94m|[0m                                     [92m+++++++++++++++++[0m
2026-11-30T21:09:45.1656520Z
        "#), vec![
            "compiler/rustc_codegen_llvm/src/debuginfo/metadata.rs".to_string()
        ]);

        // compile fail in doctest
        assert_eq!(analyze_failed_build_log(br#"
2026-11-27T19:06:42.3033725Z [1m[92m   Doc-tests[0m core
2026-11-27T19:06:43.7769013Z [1m[91merror[0m[1m: none of the predicates in this `cfg_select` evaluated to true[0m
2026-11-27T19:06:43.7769520Z   [1m[94m--> [0mlibrary/core/src/os/windows.rs:58:9
2026-11-27T19:06:43.7770019Z    [1m[94m|[0m
2026-11-27T19:06:43.7770330Z [1m[94m58[0m [1m[94m|[0m [1m[91m/[0m         cfg_select! {
2026-11-27T19:06:43.7770772Z [1m[94m59[0m [1m[94m|[0m [1m[91m|[0m             // Miri does not support inline assembly
2026-11-27T19:06:43.7775990Z [1m[94m60[0m [1m[94m|[0m [1m[91m|[0m             miri => crate::intrinsics::abort_immediate(),
2026-11-27T19:06:43.7776561Z [1m[94m61[0m [1m[94m|[0m [1m[91m|[0m             any(target_arch = "x86", target_arch = "x86_64") => {
2026-11-27T19:06:43.7776936Z [1m[94m...[0m  [1m[91m|[0m
2026-11-27T19:06:43.7777227Z [1m[94m70[0m [1m[94m|[0m [1m[91m|[0m         }
2026-11-27T19:06:43.7777513Z    [1m[94m|[0m [1m[91m|_________^[0m
2026-11-27T19:06:43.7777664Z
2026-11-27T19:06:49.2873583Z [1m[91merror[0m[1m: aborting due to 1 previous error[0m
        "#), vec![
            "library/core/src/os/windows.rs".to_string()
        ]);

        // compile fail with `/rustc` mount
        assert_eq!(analyze_failed_build_log(br#"
2026-11-28T22:08:00.9997866Z [1m[91merror[E0609][0m[1m: no field `nofollow` on type `&sys::fs::unsupported::OpenOptions`[0m
2026-11-28T22:08:00.9999473Z   [1m[94m--> [0m/rustc/2a760bdec20ba2bbffe5a26ce1702bb0fb16ed5f/library/std/src/sys/fs/common.rs:71:17
2026-11-28T22:08:01.0000558Z    [1m[94m|[0m
2026-11-28T22:08:01.0001299Z [1m[94m71[0m [1m[94m|[0m         if opts.nofollow && path.is_symlink() {
2026-11-28T22:08:01.0002292Z    [1m[94m|[0m                 [1m[91m^^^^^^^^[0m [1m[91munknown field[0m
2026-11-28T22:08:01.0002816Z
        "#), vec![
            "library/std/src/sys/fs/common.rs".to_string()
        ]);

        // compile fail with `/rustc-dev` mount
        assert_eq!(analyze_failed_build_log(br#"
2026-11-30T20:49:29.4039952Z [1m[91merror[E0308][0m[1m: mismatched types[0m
2026-11-30T20:49:29.4060870Z     [1m[94m--> [0m/rustc-dev/d4580163eadc0ead79ac3a987b1c255df5f3fee4/compiler/rustc_codegen_llvm/src/debuginfo/metadata.rs:184:17
2026-11-30T20:49:29.4062338Z      [1m[94m|[0m
2026-11-30T20:49:29.4068965Z [1m[94m 181[0m [1m[94m|[0m             llvm::LLVMDIBuilderCreateQualifiedType(
2026-11-30T20:49:29.4070196Z      [1m[94m|[0m             [1m[94m--------------------------------------[0m [1m[94marguments to this function are incorrect[0m
2026-11-30T20:49:29.4071049Z [1m[94m...[0m
2026-11-30T20:49:29.4071662Z [1m[94m 184[0m [1m[94m|[0m                 pointee_type_di_node,
2026-11-30T20:49:29.4072953Z      [1m[94m|[0m                 [1m[91m^^^^^^^^^^^^^^^^^^^^[0m [1m[91mexpected `&llvm::ffi::Metadata`, found `Option<&llvm::ffi::Metadata>`[0m
2026-11-30T20:49:29.4073849Z      [1m[94m|[0m
        "#), vec![
            "compiler/rustc_codegen_llvm/src/debuginfo/metadata.rs".to_string()
        ]);

        // compile fail on windows
        assert_eq!(analyze_failed_build_log(br#"
2026-11-30T22:28:23.8997281Z [1m[91merror[E0433][0m[1m: failed to resolve: could not resolve path `libc::O_NONBLOCK`[0m
2026-11-30T22:28:23.8998027Z    [1m[94m--> [0mlibrary\std\src\os\unix\fs.rs:621:44
2026-11-30T22:28:23.8998347Z     [1m[94m|[0m
2026-11-30T22:28:23.8999304Z [1m[94m621[0m [1m[94m|[0m         if nonblocking { self.custom_flags(libc::O_NONBLOCK) } else { self }
2026-11-30T22:28:23.9000407Z     [1m[94m|[0m                                            [1m[91m^^^^^^^^^^^^^^^^[0m [1m[91mcould not resolve path `libc::O_NONBLOCK`[0m
2026-11-30T22:28:23.9000868Z     [1m[94m|[0m
2026-11-30T22:28:23.9001301Z     [1m[94m= [0m[1mnote[0m: this error was originally ignored because you are running `rustdoc`
2026-11-30T22:28:23.9001971Z     [1m[94m= [0m[1mnote[0m: try running again with `rustc` or `cargo check` and you may get a more detailed error
2026-11-30T22:28:23.9002349Z
        "#), vec![
            "library/std/src/os/unix/fs.rs".to_string()
        ]);
    }
}
