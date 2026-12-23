use super::{CommitSha, GithubRepoName, PullRequest, PullRequestNumber};
use crate::PgDbClient;
use crate::bors::{
    BuildKind, COMMIT_BLOCK_END, COMMIT_BLOCK_START, IGNORE_BLOCK_END, IGNORE_BLOCK_START,
    RollupMode, make_text_ignored_by_bors, normalize_merge_message,
};
use crate::database::{BuildModel, PullRequestModel, QueueStatus, RegisterRollupMemberParams};
use crate::github::api::client::GithubRepositoryClient;
use crate::github::api::operations::{ForcePush, MergeError};
use crate::github::oauth::{OAuthClient, UserGitHubClient};
use crate::permissions::PermissionType;
use crate::server::ServerStateRef;
use crate::templates::RUSTC_PERF_NOTE;
use crate::utils::sort_queue::sort_queue_prs;
use anyhow::Context;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use futures::StreamExt;
use itertools::Itertools;
use rand::{RngExt, distr::Alphanumeric};
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::sync::Arc;
use tracing::Instrument;

/// Maximum number of PRs that can be rolled up at once.
const ROLLUP_PR_LIMIT: u64 = 50;

/// Query parameters received from GitHub's OAuth callback.
///
/// Documentation: https://docs.github.com/en/apps/oauth-apps/building-oauth-apps/authorizing-oauth-apps#2-users-are-redirected-back-to-your-site-by-github
#[derive(serde::Deserialize)]
pub struct OAuthCallbackQuery {
    /// Temporary code from GitHub to exchange for an access token (expires in 10m).
    code: String,
    /// State passed in the initial OAuth request - contains rollup info created from the queue page.
    state: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct OAuthRollupState {
    pr_nums: Vec<u32>,
    repo_name: String,
    repo_owner: String,
}

#[derive(Debug)]
pub enum RollupError {
    BaseRepoNotFound { repo_name: GithubRepoName },
    ForkNotFound { repo_name: GithubRepoName },
    Generic(anyhow::Error),
    PullRequestNotRollupable { pr: PullRequestNumber },
    PullRequestNotFound { pr: PullRequestNumber },
    NoPullRequestsSelected,
    TooManyPullRequests,
    NotAuthenticated,
}

impl IntoResponse for RollupError {
    fn into_response(self) -> Response {
        match self {
            RollupError::Generic(error) => {
                (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:?}"))
            }
            RollupError::BaseRepoNotFound { repo_name } => (
                StatusCode::BAD_REQUEST,
                format!("Repository {repo_name} was not found"),
            ),
            RollupError::ForkNotFound { repo_name } => (
                StatusCode::BAD_REQUEST,
                format!("Fork {repo_name} not found, create it before opening the rollup"),
            ),
            RollupError::PullRequestNotRollupable { pr } => (
                StatusCode::BAD_REQUEST,
                format!("Pull request #{pr} cannot be included in a rollup"),
            ),
            RollupError::PullRequestNotFound { pr } => (
                StatusCode::BAD_REQUEST,
                format!("Pull request #{pr} was not found"),
            ),
            RollupError::NoPullRequestsSelected => (
                StatusCode::BAD_REQUEST,
                "No pull requests were selected".to_string(),
            ),
            RollupError::TooManyPullRequests => (
                StatusCode::BAD_REQUEST,
                format!("Rolling up too many pull requests, at most {ROLLUP_PR_LIMIT} is allowed"),
            ),
            RollupError::NotAuthenticated => (
                StatusCode::FORBIDDEN,
                "You are not allowed to create rollups. Review permissions are required."
                    .to_string(),
            ),
        }
        .into_response()
    }
}

impl<E> From<E> for RollupError
where
    E: Into<anyhow::Error>,
{
    fn from(err: E) -> Self {
        Self::Generic(err.into())
    }
}

pub async fn oauth_callback_handler(
    State(db): State<Arc<PgDbClient>>,
    State(oauth): State<Option<OAuthClient>>,
    State(ServerStateRef(state)): State<ServerStateRef>,
    Query(callback): Query<OAuthCallbackQuery>,
) -> Result<impl IntoResponse, RollupError> {
    let Some(oauth_client) = oauth else {
        let error =
            anyhow::anyhow!("OAuth not configured. Please set CLIENT_ID and CLIENT_SECRET.");
        tracing::error!("{error}");
        return Err(error.into());
    };

    let oauth_state: OAuthRollupState = serde_json::from_str(&callback.state)
        .map_err(|_| anyhow::anyhow!("Invalid state parameter"))?;

    let repo_name = GithubRepoName::new(&oauth_state.repo_owner, &oauth_state.repo_name);
    let Some(repo_state) = state.get_repo(&repo_name) else {
        return Err(RollupError::BaseRepoNotFound { repo_name });
    };

    let user_client = oauth_client
        .get_authenticated_client(repo_name.clone(), &callback.code)
        .await?;

    // The rollup author is expected to r+ the rollup, so they must have review permissions to
    // create it in the first place.
    if !repo_state
        .permissions
        .load()
        .has_permission(user_client.user.id, PermissionType::Review)
    {
        return Err(RollupError::NotAuthenticated);
    }

    let span = tracing::info_span!(
        "create_rollup",
        repo = %repo_name,
        pr_nums = ?oauth_state.pr_nums
    );

    let pr = match create_rollup(
        db,
        oauth_state,
        state.get_web_url(),
        &repo_state.client,
        user_client,
    )
    .instrument(span.clone())
    .await
    {
        Ok(pr) => pr,
        Err(err) => {
            tracing::error!("Failed to create rollup: {err:?}");
            return Err(err);
        }
    };

    let _guard = span.enter();
    let pr_url = pr
        .html_url
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("GitHub returned PR without html_url"))?
        .to_string();

    tracing::info!("Rollup created successfully, redirecting to: {pr_url}");
    Ok(Redirect::to(&pr_url).into_response())
}

/// Creates a rollup PR by merging multiple approved PRs into a single branch
/// in the user's fork, then opens a PR to the upstream repository.
async fn create_rollup(
    db: Arc<PgDbClient>,
    rollup_state: OAuthRollupState,
    web_url: &str,
    gh_client: &GithubRepositoryClient,
    user_client: UserGitHubClient,
) -> Result<PullRequest, RollupError> {
    let OAuthRollupState {
        repo_name,
        repo_owner,
        mut pr_nums,
    } = rollup_state;
    // Repository where we will create the PR
    let base_repo = GithubRepoName::new(&repo_owner, &repo_name);

    let username = user_client.user.username;

    tracing::info!("User {username} is creating a rollup with PRs: {pr_nums:?}");

    // Filter out duplicates
    let mut pr_set = HashSet::new();
    pr_nums.retain(|&pr| pr_set.insert(pr));

    if pr_nums.len() as u64 > ROLLUP_PR_LIMIT {
        return Err(RollupError::TooManyPullRequests);
    }
    if pr_nums.is_empty() {
        return Err(RollupError::NoPullRequestsSelected);
    }

    // Ensure user has a fork
    if user_client.client.get_repo().await.is_err() {
        return Err(RollupError::ForkNotFound {
            repo_name: user_client.client.repository().clone(),
        });
    };

    // Validate PRs
    let mut rollup_prs = Vec::new();
    for &num in &pr_nums {
        match db.get_pull_request(&base_repo, (num as u64).into()).await? {
            Some(pr) => {
                if !pr.is_rollupable() {
                    return Err(RollupError::PullRequestNotRollupable {
                        pr: PullRequestNumber(num as u64),
                    });
                }
                rollup_prs.push(pr);
            }
            None => {
                return Err(RollupError::PullRequestNotFound {
                    pr: PullRequestNumber(num as u64),
                });
            }
        }
    }

    let queue_prs = db.get_nonclosed_pull_requests(&base_repo).await?;
    let queue_prs = sort_queue_prs(queue_prs);
    let pr_to_queue_order: HashMap<PullRequestNumber, usize> = queue_prs
        .into_iter()
        .enumerate()
        .map(|(index, pr)| (pr.number, index))
        .collect();

    // Sort PRs by queue order
    // We want to try to merge PRs with higher queue order first, so that in case of conflicts they
    // get in, rather than being left out.
    rollup_prs.sort_by(|a, b| {
        let queue_a = pr_to_queue_order.get(&a.number);
        let queue_b = pr_to_queue_order.get(&b.number);
        let ordering = if let (Some(a), Some(b)) = (queue_a, queue_b) {
            // "Smaller" position in the queue goes first (#1 < #2)
            a.cmp(b)
        } else {
            // Otherwise, higher priority goes first
            a.priority.cmp(&b.priority).reverse()
        };

        // If everything is the same, just compare by PR number
        ordering.then(a.number.cmp(&b.number))
    });

    // Fetch the first PR from GitHub to determine the target base branch
    let first_pr_github = gh_client.get_pull_request(rollup_prs[0].number).await?;
    let base_branch = first_pr_github.base.name.clone();

    // Fetch the current SHA of the base branch - this is the commit our
    // rollup branch starts from.
    let base_branch_sha = gh_client.get_branch_sha(&base_branch).await?;

    let branch_suffix: String = rand::rng()
        .sample_iter(Alphanumeric)
        .take(7)
        .map(char::from)
        .collect();
    let rollup_branch = format!("rollup-{branch_suffix}");

    tracing::debug!(
        "Setting rollup branch {rollup_branch} to SHA {base_branch_sha} ({base_branch})"
    );

    // Create the branch on the user's fork
    user_client
        .client
        .create_branch(&rollup_branch, &base_branch_sha)
        .await
        .map_err(|error| {
            anyhow::anyhow!("Could not create rollup branch {rollup_branch}: {error:?}")
        })?;

    let mut successes: Vec<RegisterRollupMemberParams> = Vec::new();
    let mut failures = Vec::new();

    let mut github_prs = Vec::with_capacity(pr_nums.len());
    github_prs.push(first_pr_github);

    // Download the rest of the PRs concurrently, with at most 10 concurrent requests in-flight
    {
        // The collect here is because of implementation of `FnOnce` is not general enough :(
        let pr_nums = rollup_prs
            .iter()
            .skip(1)
            .map(|pr| pr.number)
            .collect::<Vec<_>>();
        let mut pr_stream = futures::stream::iter(
            pr_nums
                .into_iter()
                .map(|pr_num| gh_client.get_pull_request(pr_num)),
        )
        .buffered(10);
        while let Some(pr) = pr_stream.next().await {
            github_prs.push(pr?);
        }
    }

    assert_eq!(rollup_prs.len(), github_prs.len());

    // Merge each PR's commits into the rollup branch
    for (pr, pr_github) in rollup_prs.into_iter().zip(github_prs) {
        assert_eq!(pr.number, pr_github.number);

        // Skip PRs that don't target the same base branch
        if pr_github.base.name != *base_branch {
            failures.push(pr);
            continue;
        }

        let head_sha = pr_github.head.sha.clone();
        let merge_msg = format!(
            "Rollup merge of #{} - {}, r={}\n\n{}\n\n{}",
            pr.number.0,
            pr_github.head_label,
            pr.approver().unwrap_or("unknown"),
            pr.title,
            pr_github.message
        );
        let merge_msg = normalize_merge_message(&merge_msg);

        // Merge the PR's head commit into the rollup branch
        let merge_attempt = user_client
            .client
            .merge_branches(&rollup_branch, &head_sha, &merge_msg)
            .await;

        match merge_attempt {
            Ok(merge_commit) => {
                successes.push(RegisterRollupMemberParams {
                    member: pr,
                    rolled_up_head_sha: head_sha,
                    rolled_up_merge_sha: merge_commit.sha,
                });
            }
            Err(error) => match error {
                MergeError::Conflict => {
                    failures.push(pr);
                }
                error => {
                    return Err(anyhow::anyhow!(
                        "Merge of #{} failed with error: {error:?}",
                        pr.number
                    )
                    .into());
                }
            },
        }
    }

    fn render_pr_for_rollup(gh_client: &GithubRepositoryClient, pr: &PullRequestModel) -> String {
        let meta_info = [
            match pr.rollup {
                // Not interesting
                Some(RollupMode::Always | RollupMode::Maybe) | None => None,
                // Interesting
                Some(mode) => Some(mode.to_string()),
            },
            pr.note().map(|s| {
                if s == RUSTC_PERF_NOTE {
                    "perf-sensitive".to_string()
                } else {
                    s.to_string()
                }
            }),
        ]
        .iter()
        .flatten()
        .join(", ");

        format!(
            " - {}#{} {COMMIT_BLOCK_START}({}){COMMIT_BLOCK_END} {}\n",
            gh_client.repository(),
            pr.number.0,
            pr.title,
            if !meta_info.is_empty() {
                format!("{IGNORE_BLOCK_START}({meta_info}){IGNORE_BLOCK_END}")
            } else {
                String::new()
            }
        )
    }

    let mut body = "Successful merges:\n\n".to_string();
    for successful_merge in &successes {
        body.push_str(&render_pr_for_rollup(gh_client, &successful_merge.member));
    }

    if !failures.is_empty() {
        body.push_str("\nFailed merges:\n\n");
        for pr in &failures {
            body.push_str(&render_pr_for_rollup(gh_client, pr));
        }
    }

    match find_pending_auto_build(&db, &base_repo, &base_branch).await {
        Ok(Some((pending_auto_build, pending_auto_pr_number))) => {
            if let Some(rollup_head) = successes.last()
                && has_pending_auto_build_conflict(
                    &user_client.client,
                    &rollup_branch,
                    &rollup_head.rolled_up_merge_sha,
                    &pending_auto_build,
                    pending_auto_pr_number,
                )
                .await?
            {
                write!(
                    body,
                    "\n> [!WARNING]\n> This rollup conflicts with pending auto build #{pending_auto_pr_number} and may need to be recreated if the pending build succeeds.\n",
                )?;
            }
        }
        Ok(None) => {}
        Err(error) => {
            tracing::warn!(
                "Could not load the pending auto build for the rollup conflict check: {error:?}"
            );
        }
    }

    let ignored_body = format!(
        "r? @ghost\n\n\
        [Create a similar rollup]({web_url}/queue/{repo_name}?prs={pr_nums})",
        pr_nums = pr_nums.iter().copied().map(|s| s.to_string()).join(",")
    );
    writeln!(body, "\n{}\n", make_text_ignored_by_bors(&ignored_body))?;

    let title = format!("Rollup of {} pull requests", successes.len());

    // Create the rollup PR from the user's fork branch to the main repo base branch
    let pr = user_client
        .client
        .create_pr(
            &base_repo,
            &title,
            &format!("{username}:{rollup_branch}"),
            &base_branch,
            &body,
        )
        .await
        .context("Cannot create PR")?;

    // Store the rollup PR into the DB
    let rollup_db = db
        .upsert_pull_request(&base_repo, pr.clone().into())
        .await
        .context("Cannot store the created rollup into the DB")?;

    // Mark it as rollup=never
    db.set_pr_queue_properties(&rollup_db, None, None, Some(RollupMode::Never), None, None)
        .await?;

    // And register its rollup member PRs
    db.register_rollup_members(&rollup_db, &successes)
        .await
        .context("Cannot register rollup members")?;

    // Set the rollup label
    gh_client
        .add_labels(pr.number, &["rollup".to_string()])
        .await?;

    Ok(pr)
}

async fn find_pending_auto_build(
    db: &PgDbClient,
    repo: &GithubRepoName,
    base_branch: &str,
) -> anyhow::Result<Option<(BuildModel, PullRequestNumber)>> {
    let Some(pending_auto_build) = db
        .get_pending_builds(repo)
        .await?
        .into_iter()
        .find(|build| build.kind == BuildKind::Auto)
    else {
        return Ok(None);
    };

    let Some(pr) = db.find_pr_by_build(&pending_auto_build).await? else {
        tracing::warn!(
            build_id = pending_auto_build.id,
            "Ignoring an orphaned pending auto build during the rollup conflict check"
        );
        return Ok(None);
    };

    if pr.base_branch != base_branch {
        return Ok(None);
    }

    if !matches!(
        pr.queue_status(),
        QueueStatus::Pending(_, attached_build) if attached_build.id == pending_auto_build.id
    ) {
        tracing::warn!(
            build_id = pending_auto_build.id,
            pr = %pr.number,
            "Ignoring a stale pending auto build during the rollup conflict check"
        );
        return Ok(None);
    }

    Ok(Some((pending_auto_build, pr.number)))
}

/// Temporarily merges the pending auto build's commit into the rollup branch
/// Returns Ok(true) if there is a conflict between the current rollup branch and the pending build.
async fn has_pending_auto_build_conflict(
    client: &GithubRepositoryClient,
    rollup_branch: &str,
    rollup_branch_sha: &CommitSha,
    pending_auto_build: &BuildModel,
    pending_auto_pr_number: PullRequestNumber,
) -> Result<bool, RollupError> {
    let merge_message =
        format!("Rollup compatibility check against pending auto build {pending_auto_pr_number}");
    // Merge the pending auto build's commit into the rollup branch
    let has_conflict = match client
        .merge_branches(
            rollup_branch,
            &CommitSha(pending_auto_build.commit_sha.clone()),
            &merge_message,
        )
        .await
    {
        Err(MergeError::Conflict) => {
            tracing::info!(
                pending_pr = %pending_auto_pr_number,
                "Rollup conflicts with the pending auto build"
            );
            true
        }
        Ok(_) => {
            tracing::info!(
                pending_pr = %pending_auto_pr_number,
                "Rollup is compatible with the pending auto build"
            );
            false
        }
        Err(MergeError::AlreadyMerged) => {
            tracing::info!(
                pending_pr = %pending_auto_pr_number,
                "Rollup already contains the pending auto build"
            );
            false
        }
        Err(error) => {
            tracing::warn!(
                "Could not check for conflicts with pending auto build #{pending_auto_pr_number}: {error:?}"
            );
            false
        }
    };

    // Restore the rollup branch after the temporary merge
    client
        .set_branch_to_sha(rollup_branch, rollup_branch_sha, ForcePush::Yes)
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Could not restore rollup branch {rollup_branch} to {rollup_branch_sha}: {error:?}"
            )
        })?;

    Ok(has_conflict)
}

#[cfg(test)]
pub mod tests {
    use crate::bors::{PullRequestStatus, RollupMode};
    use crate::database::UnrollState;
    use crate::database::operations::get_rollup_members;
    use crate::github::rollup::OAuthRollupState;
    use crate::github::{GithubRepoName, PullRequestNumber};
    use crate::permissions::PermissionType;
    use crate::tests::{
        ApiRequest, ApiResponse, BorsTester, BranchPushBehaviour, BranchPushError, Comment, Commit,
        GitHub, MergeBehavior, PullRequest, Repo, User, default_repo_name, run_test,
    };
    use http::StatusCode;
    use std::collections::{HashMap, HashSet};

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_missing_fork(pool: sqlx::PgPool) {
        let mut gh = GitHub::default();
        gh.add_user(rollup_user());
        gh.get_repo(())
            .lock()
            .permissions
            .users
            .insert(rollup_user(), vec![PermissionType::Review]);

        run_test((pool, gh), async |ctx: &mut BorsTester| {
            let pr1 = ctx.open_pr((), |_| {}).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;

            make_rollup(ctx, &[&pr1, &pr2])
                .await?
                .assert_status(StatusCode::BAD_REQUEST)
                .assert_body(&format!(
                    "Fork rolluper/{} not found, create it before opening the rollup",
                    pr1.repo().name()
                ));
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_non_rollupable_pr(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr1 = ctx.open_pr((), |_| {}).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;

            make_rollup(ctx, &[&pr1, &pr2])
                .await?
                .assert_status(StatusCode::BAD_REQUEST)
                .assert_body(&format!(
                    "Pull request #{} cannot be included in a rollup",
                    pr1.number()
                ));
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_nonexistent_pr(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.api_request(rollup_request(
                &rollup_user().name,
                default_repo_name(),
                &[50u64.into()],
            ))
            .await?
            .assert_status(StatusCode::BAD_REQUEST)
            .assert_body("Pull request #50 was not found");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_too_many_prs(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let prs = (1..60).map(PullRequestNumber).collect::<Vec<_>>();
            ctx.api_request(rollup_request(
                &rollup_user().name,
                default_repo_name(),
                &prs,
            ))
            .await?
            .assert_status(StatusCode::BAD_REQUEST)
            .assert_body("Rolling up too many pull requests, at most 50 is allowed");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_missing_review_permissions(pool: sqlx::PgPool) {
        let mut gh = GitHub::default();
        gh.add_user(rollup_user());
        run_test((pool, gh), async |ctx: &mut BorsTester| {
            let pr1 = ctx.open_pr((), |_| {}).await?;

            make_rollup(ctx, &[&pr1])
                .await?
                .assert_status(StatusCode::FORBIDDEN)
                .assert_body(
                    "You are not allowed to create rollups. Review permissions are required.",
                );
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_merge_conflict(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.modify_repo(fork_repo(), |repo| {
                let mut n = 0;
                repo.merge_behavior = MergeBehavior::Custom(Box::new(move || {
                    n += 1;
                    // Cause a conflict on the third merge
                    if n == 3 {
                        Some(StatusCode::CONFLICT)
                    } else {
                        None
                    }
                }));
            });
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            let pr5 = ctx.open_pr((), |_| {}).await?;
            for pr in &[&pr2, &pr3, &pr4, &pr5] {
                ctx.approve(pr.id()).await?;
            }

            make_rollup(ctx, &[&pr2, &pr3, &pr4, &pr5])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            assert_eq!(
                ctx.db().get_nonclosed_rollups(&default_repo_name()).await?,
                HashMap::from([(
                    PullRequestNumber(6),
                    HashSet::from_iter(vec![
                        PullRequestNumber(2),
                        PullRequestNumber(3),
                        PullRequestNumber(5)
                    ])
                )])
            );
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(6).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 
         - rust-lang/borstest#5 <!-- bors-commit:start (Title of PR 5) bors-commit:end --> 

        Failed merges:

         - rust-lang/borstest#4 <!-- bors-commit:start (Title of PR 4) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3,4,5)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_pending_auto_build_conflict(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            ctx.modify_repo(fork_repo(), |repo| {
                let mut merge_count = 0;
                repo.merge_behavior = MergeBehavior::Custom(Box::new(move || {
                    merge_count += 1;
                    (merge_count == 3).then_some(StatusCode::CONFLICT)
                }));
            });

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;

        insta::assert_snapshot!(gh.get_repo(()).lock().get_pr(4).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        > [!WARNING]
        > This rollup conflicts with pending auto build #1 and may need to be recreated if the pending build succeeds.

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_pending_auto_build_mergeable(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;

        let rollup_branch = gh.get_repo(()).lock().get_pr(4).head_branch_copy();
        assert_eq!(rollup_branch.get_commits().len(), 1);
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_pending_auto_conflict_check_is_best_effort(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;

            ctx.modify_repo(fork_repo(), |repo| {
                let mut merge_count = 0;
                repo.merge_behavior = MergeBehavior::Custom(Box::new(move || {
                    merge_count += 1;
                    (merge_count == 2).then_some(StatusCode::NOT_FOUND)
                }));
            });

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_pending_auto_conflict_restoration_failure_aborts_creation(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            ctx.approve(()).await?;
            ctx.start_auto_build(()).await?;
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;

            ctx.modify_repo(fork_repo(), |repo| {
                let mut merge_count = 0;
                repo.merge_behavior = MergeBehavior::Custom(Box::new(move || {
                    merge_count += 1;
                    (merge_count == 2).then_some(StatusCode::CONFLICT)
                }));
                repo.push_behaviour =
                    BranchPushBehaviour::always_fail(BranchPushError::InternalServerError);
            });

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::INTERNAL_SERVER_ERROR);
            Ok(())
        })
        .await;

        assert!(!gh.get_repo(()).lock().pulls().contains_key(&3));
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_different_base_branch(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let beta = ctx.create_branch("beta");
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx
                .open_pr((), |pr| {
                    pr.base_branch = beta;
                })
                .await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            for pr in &[&pr2, &pr3, &pr4] {
                ctx.approve(pr.id()).await?;
            }

            make_rollup(ctx, &[&pr2, &pr3, &pr4])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(5).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#4 <!-- bors-commit:start (Title of PR 4) bors-commit:end --> 

        Failed merges:

         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3,4)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_recover_merge_error(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            let mut fail_counter = 2u32;
            ctx.modify_repo(fork_repo(), |repo| {
                repo.merge_behavior = MergeBehavior::Custom(Box::new(move || {
                    fail_counter = fail_counter.saturating_sub(1);
                    if fail_counter == 0 {
                        None
                    } else {
                        Some(StatusCode::INTERNAL_SERVER_ERROR)
                    }
                }))
            });

            let pr_url = make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER)
                .get_header("location");
            insta::assert_snapshot!(pr_url, @"https://github.com/rust-lang/borstest/pull/4");

            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(4).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            let pr_url = make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER)
                .get_header("location");
            insta::assert_snapshot!(pr_url, @"https://github.com/rust-lang/borstest/pull/4");

            ctx.pr(4).await.expect_added_labels(&["rollup"]);
            assert_eq!(
                ctx.db().get_nonclosed_rollups(pr2.repo()).await?,
                HashMap::from([(
                    PullRequestNumber(4),
                    HashSet::from_iter(vec![PullRequestNumber(3), PullRequestNumber(2)])
                )])
            );

            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(4).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_iffy_note(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.post_comment(Comment::new(pr2.id(), "@bors rollup=iffy"))
                .await?;
            ctx.approve(pr3.id()).await?;
            ctx.post_comment(Comment::new(pr3.id(), "@bors note=rust-timer"))
                .await?;
            ctx.approve(pr4.id()).await?;
            ctx.post_comment(Comment::new(
                pr4.id(),
                "@bors rollup=iffy note=\"a very strange pr\"",
            ))
            .await?;

            make_rollup(ctx, &[&pr2, &pr3, &pr4]).await?;
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(5).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> <!-- homu-ignore:start -->(iffy)<!-- homu-ignore:end -->
         - rust-lang/borstest#4 <!-- bors-commit:start (Title of PR 4) bors-commit:end --> <!-- homu-ignore:start -->(iffy, a very strange pr)<!-- homu-ignore:end -->
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> <!-- homu-ignore:start -->(rust-timer)<!-- homu-ignore:end -->

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3,4)
        <!-- homu-ignore:end -->
        ");
    }

    /// Ensure that a PR can be associated to multiple rollups.
    /// This can happen when opening a new rollup similar to an existing one, before closing the old one.
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn multiple_rollups_same_pr(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3]).await?;
            make_rollup(ctx, &[&pr3]).await?;
            assert_eq!(
                ctx.db().get_nonclosed_rollups(pr2.repo()).await?,
                HashMap::from([
                    (
                        PullRequestNumber(4),
                        HashSet::from_iter(vec![PullRequestNumber(2), PullRequestNumber(3)])
                    ),
                    (
                        PullRequestNumber(5),
                        HashSet::from_iter(vec![PullRequestNumber(3)])
                    )
                ])
            );
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(4).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_order_by_priority(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            let pr4 = ctx.open_pr((), |_| {}).await?;
            let pr5 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;
            ctx.post_comment(Comment::new(pr3.id(), "@bors p=5"))
                .await?;
            ctx.approve(pr4.id()).await?;
            ctx.approve(pr4.id()).await?;
            ctx.post_comment(Comment::new(pr4.id(), "@bors p=1"))
                .await?;
            ctx.approve(pr5.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3, &pr4, &pr5])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(6).description, @"
        Successful merges:

         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 
         - rust-lang/borstest#4 <!-- bors-commit:start (Title of PR 4) bors-commit:end --> 
         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#5 <!-- bors-commit:start (Title of PR 5) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=2,3,4,5)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_duplicates(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr3, &pr2, &pr3, &pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;
        let repo = gh.get_repo(());
        insta::assert_snapshot!(repo.lock().get_pr(4).description, @"
        Successful merges:

         - rust-lang/borstest#2 <!-- bors-commit:start (Title of PR 2) bors-commit:end --> 
         - rust-lang/borstest#3 <!-- bors-commit:start (Title of PR 3) bors-commit:end --> 

        <!-- homu-ignore:start -->
        r? @ghost

        [Create a similar rollup](https://bors-test.com/queue/borstest?prs=3,2)
        <!-- homu-ignore:end -->
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_remove_homu_ignore_block(pool: sqlx::PgPool) {
        let gh = run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx
                .open_pr((), |pr| {
                    pr.description = r"This is a very good PR.

<!-- homu-ignore:start -->
ignore this 1
<!-- homu-ignore:end -->

include this

<!-- homu-ignore:start -->
ignore this 2
<!-- homu-ignore:end -->

also include this pls"
                        .to_string();
                })
                .await?;
            ctx.approve(pr2.id()).await?;

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            Ok(())
        })
        .await;
        let rollup_branch = gh
            .get_repo(fork_repo())
            .lock()
            .branches()
            .iter()
            .find(|branch| branch.name().starts_with("rollup"))
            .unwrap()
            .clone();
        // Find the rollup merge commit
        let rollup_merge_commit = rollup_branch.get_commit_history().last().unwrap().clone();
        insta::assert_snapshot!(rollup_merge_commit.message(), @"
        Rollup merge of #2 - default-user:pr/2, r=reviewer

        Title of PR 2

        This is a very good PR.



        include this



        also include this pls
        ");
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_marked_as_rollup_never(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.pr(3).await.expect_rollup(Some(RollupMode::Never));
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_mark_as_rollup_always(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.post_comment(Comment::new(3, "@bors rollup=always"))
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(3).await?, @":exclamation: Rollup PRs can only be marked as rollup=never.");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_mark_as_rollup_always_in_approve(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;

            make_rollup(ctx, &[&pr2])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.post_comment(Comment::new(3, "@bors r+ rollup=always"))
                .await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(3).await?, @":exclamation: Rollup PRs can only be marked as rollup=never.");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_draft_pr(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;
            ctx.set_pr_status_draft(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::BAD_REQUEST)
                .assert_body("Pull request #3 cannot be included in a rollup");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_unapprove_member(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;
            ctx.post_comment(Comment::new(pr3.id(), "@bors r-")).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3.id()).await?, @"
            This pull request was unapproved.

            This PR was contained in a rollup (#4), which was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #3, which is a member of this rollup, was [unapproved](https://github.com/rust-lang/borstest/pull/3#issuecomment-3).

            This rollup was thus unapproved.
            ");

            ctx.pr(4).await.expect_unapproved();
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_unapprove_member_contained_in_multiple_rollups(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;
            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);

            ctx.approve(4).await?;
            ctx.approve(5).await?;
            ctx.post_comment(Comment::new(pr3.id(), "@bors r-")).await?;

            insta::assert_snapshot!(ctx.get_next_comment_text(pr3.id()).await?, @"
            This pull request was unapproved.

            This PR was contained in the following rollups:
            - #4 was unapproved
            - #5 was unapproved

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #3, which is a member of this rollup, was [unapproved](https://github.com/rust-lang/borstest/pull/3#issuecomment-3).

            This rollup was thus unapproved.
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(5).await?, @"
            PR #3, which is a member of this rollup, was [unapproved](https://github.com/rust-lang/borstest/pull/3#issuecomment-3).

            This rollup was thus unapproved.
            ");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_unapprove_member_rollup_not_approved(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.post_comment(Comment::new(pr3.id(), "@bors r-")).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(3).await?, @"
            This pull request was unapproved.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"PR #3, which is a member of this rollup, was [unapproved](https://github.com/rust-lang/borstest/pull/3#issuecomment-3).");
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_unapprove_member_cancel_auto_build(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.post_comment(Comment::new(4, "@bors r+ p=100")).await?;
            ctx.expect_comments(4, 1).await;
            ctx.start_auto_build(4).await?;

            ctx.post_comment(Comment::new(pr3.id(), "@bors r-")).await?;
            ctx.expect_comments(pr3.id(), 1).await;
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #3, which is a member of this rollup, was [unapproved](https://github.com/rust-lang/borstest/pull/3#issuecomment-3).

            This rollup was thus unapproved.

            Auto build was cancelled due to unapproval. Cancelled workflows:
            ");

            ctx.pr(4).await.expect_unapproved();

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_close_on_member_push(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;

            ctx.push_to_pr(pr3.id(), Commit::from_sha("foo")).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3.id()).await?, @"
            :warning: A new commit `foo` was pushed.

            This pull request was unapproved.

            This PR was contained in a rollup (#4), which was closed.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/3/main-sha1..pr-3-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #3, which is a member of this rollup, changed its commit SHA to `foo`.

            This rollup was thus unapproved due to being closed.
            ");

            let pr = ctx.pr(4).await;
            pr.expect_unapproved();
            assert_eq!(pr.get_gh_pr().status(), PullRequestStatus::Closed);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_close_on_member_close(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;

            ctx.set_pr_status_closed(pr3.id()).await?;
            insta::assert_snapshot!(ctx.get_next_comment_text(pr3.id()).await?, @"
            This pull request was unapproved due to being closed.

            This PR was contained in a rollup (#4), which was closed.
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #3, which is a member of this rollup, was closed.

            This rollup was thus unapproved due to being closed.
            ");

            let pr = ctx.pr(4).await;
            pr.expect_unapproved();
            assert_eq!(pr.get_gh_pr().status(), PullRequestStatus::Closed);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_member_sha_failed_sanity_check(pool: sqlx::PgPool) {
        run_test((pool, rollup_state()), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;

            ctx.modify_pr_in_gh(pr2.id(), |pr| {
                pr.add_commits(vec![Commit::new("foobar", "unexpected commit")]);
            });

            ctx.run_merge_queue_now().await;
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            The following member(s) of this rollup had a different HEAD SHA during a merge attempt than the one from which this rollup was created:
            - #2 (expected SHA: pr-2-sha, current SHA: foobar)

            This rollup has been unapproved.
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(2).await?, @"
            Commit SHA did not match the approved SHA during a merge attempt.
            Approved commit SHA: pr-2-sha
            Actual head SHA: foobar

            This pull request was unapproved.

            This PR was contained in a rollup (#4), which was closed.

            [View changes since this unapproval](https://triage.rust-lang.org/gh-changes-since/rust-lang/borstest/2/main-sha1..pr-2-sha)
            ");
            insta::assert_snapshot!(ctx.get_next_comment_text(3).await?, @":hourglass: Testing commit pr-3-sha with merge merge-0-pr-3-d7d45f1f-reauthored-to-bors...");
            insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
            PR #2, which is a member of this rollup, changed its commit SHA to `foobar`.

            This rollup was closed.
            ");
            assert_eq!(ctx.pr(4).await.get_gh_pr().status(), PullRequestStatus::Closed);
            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_merge_unrolled_state_waiting(pool: sqlx::PgPool) {
        run_test(
            (pool.clone(), rollup_state()),
            async |ctx: &mut BorsTester| {
                let pr2 = ctx.open_pr((), |_| {}).await?;
                ctx.approve(pr2.id()).await?;
                let pr3 = ctx.open_pr((), |_| {}).await?;
                ctx.approve(pr3.id()).await?;

                make_rollup(ctx, &[&pr2, &pr3])
                    .await?
                    .assert_status(StatusCode::SEE_OTHER);
                ctx.approve(4).await?;

                ctx.start_and_finish_auto_build(4).await?;
                ctx.pr(4).await.expect_status(PullRequestStatus::Merged);

                let pr_id = ctx.pr(4).await.get_db_pr().id;

                let members = get_rollup_members(&pool, pr_id).await.unwrap();
                assert_eq!(members.len(), 2);
                for member in members {
                    assert_eq!(
                        member.unroll_state,
                        Some(UnrollState::Waiting),
                        "Rollup member {} has invalid unroll state",
                        member.member
                    );
                }

                Ok(())
            },
        )
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_self_approve(pool: sqlx::PgPool) {
        run_test(
            (pool.clone(), rollup_state()),
            async |ctx: &mut BorsTester| {
                let pr2 = ctx.open_pr((), |_| {}).await?;
                ctx.approve(pr2.id()).await?;
                let pr3 = ctx.open_pr((), |_| {}).await?;
                ctx.approve(pr3.id()).await?;

                make_rollup(ctx, &[&pr2, &pr3])
                    .await?
                    .assert_status(StatusCode::SEE_OTHER);
                ctx.post_comment(Comment::new(4, "@bors r+").with_author(rollup_user()))
                    .await?;
                insta::assert_snapshot!(ctx.get_next_comment_text(4).await?, @"
                :pushpin: Commit merge-1-pr-3-bae0dcc8 has been approved by `rolluper`

                It is now in the [queue](https://bors-test.com/queue/borstest) for this repository.
                ");

                Ok(())
            },
        )
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_apply_merged_label_triggers_to_members(pool: sqlx::PgPool) {
        let state = rollup_state().append_to_default_config(
            r#"
[labels]
auto_build_succeeded = ["+foo"]
  "#,
        );
        run_test((pool, state), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;
            ctx.start_and_finish_auto_build(4).await?;

            ctx.pr(2).await.expect_added_labels(&["foo"]);
            ctx.pr(3).await.expect_added_labels(&["foo"]);
            ctx.pr(4).await.expect_added_labels(&["rollup", "foo"]);

            Ok(())
        })
        .await;
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn rollup_do_not_apply_failed_build_label_triggers_to_members(pool: sqlx::PgPool) {
        let state = rollup_state().append_to_default_config(
            r#"
[labels]
auto_build_failed = ["+foo"]
  "#,
        );
        run_test((pool, state), async |ctx: &mut BorsTester| {
            let pr2 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr2.id()).await?;
            let pr3 = ctx.open_pr((), |_| {}).await?;
            ctx.approve(pr3.id()).await?;

            make_rollup(ctx, &[&pr2, &pr3])
                .await?
                .assert_status(StatusCode::SEE_OTHER);
            ctx.approve(4).await?;
            ctx.start_auto_build(4).await?;
            ctx.workflow_full_failure(ctx.auto_workflow()).await?;
            ctx.expect_comments(4, 1).await;

            ctx.pr(2).await.expect_labels(&[]);
            ctx.pr(3).await.expect_labels(&[]);
            ctx.pr(4).await.expect_labels(&["rollup", "foo"]);

            Ok(())
        })
        .await;
    }

    pub async fn make_rollup(
        ctx: &mut BorsTester,
        prs: &[&PullRequest],
    ) -> anyhow::Result<ApiResponse> {
        let prs = prs.iter().map(|pr| pr.number()).collect::<Vec<_>>();
        ctx.api_request(rollup_request(
            &rollup_user().name,
            default_repo_name(),
            &prs,
        ))
        .await
    }

    pub fn rollup_state() -> GitHub {
        let mut gh = GitHub::default();
        let rolluper = rollup_user();
        gh.add_user(rolluper.clone());
        gh.get_repo(())
            .lock()
            .permissions
            .users
            .insert(rolluper.clone(), vec![PermissionType::Review]);
        let gh = gh.append_to_default_config("[unroll]");

        // Create fork
        let mut repo = Repo::new(rolluper, fork_repo().name());
        repo.fork_of = Some(gh.default_repo());
        gh.with_repo(repo)
    }

    fn rollup_user() -> User {
        User::new(2000, "rolluper")
    }

    fn fork_repo() -> GithubRepoName {
        GithubRepoName::new(&rollup_user().name, default_repo_name().name())
    }

    fn rollup_request(code: &str, repo: GithubRepoName, prs: &[PullRequestNumber]) -> ApiRequest {
        let state = OAuthRollupState {
            pr_nums: prs.iter().map(|v| v.0 as u32).collect(),
            repo_name: repo.name,
            repo_owner: repo.owner,
        };
        ApiRequest::get("/oauth/callback")
            .query("code", code)
            .query("state", &serde_json::to_string(&state).unwrap())
    }
}
