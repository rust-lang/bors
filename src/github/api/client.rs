use anyhow::Context;
use base64::Engine;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use octocrab::models::checks::CheckRun;
use octocrab::models::pulls::MergeableState;
use octocrab::models::{CheckRunId, Repository, RunId, RunnerGroupId, UserId};
use octocrab::params::checks::{CheckRunConclusion, CheckRunStatus};
use octocrab::{Octocrab, Page};
use serde::{Deserialize, Serialize};
use std::fmt::Debug;
use std::time::Duration;
use tracing::log;

use crate::PgDbClient;
use crate::bors::event::PullRequestComment;
use crate::bors::{Comment, PullRequestStatus, WorkflowRun};
use crate::config::{CONFIG_FILE_PATH, RepositoryConfig, deserialize_config};
use crate::database::WorkflowStatus;
use crate::github::api::CommitAuthor;
use crate::github::api::operations::{
    BranchUpdateError, Commit, CommitCreateError, ForcePush, MergeError, create_branch,
    create_check_run, create_commit, merge_branches, set_branch_to_commit, update_check_run,
};
use crate::github::{
    CommitSha, GithubRepoName, GithubUser, PullRequest, PullRequestInfo, PullRequestNumber, TreeSha,
};
use crate::utils::timing::{RetryMethod, RetryableOpError, ShouldRetry, perform_retryable};
use futures::TryStreamExt;
use http::{Response, StatusCode};
use http_body_util::combinators::BoxBody;
use octocrab::models::actions::SelfHostedRunnerJitConfig;
use octocrab::models::workflows::{Job, Run};
use serde::de::DeserializeOwned;
use url::Url;

/// Provides access to a single app installation (repository) using the GitHub API.
pub struct GithubRepositoryClient {
    /// HTML URL of the author, to recognize
    author_html_url: Url,
    /// The client caches the access token for this given repository and refreshes it once it
    /// expires.
    client: Octocrab,
    // We store the name separately, because repository has an optional owner, but at this point
    // we must always have some owner of the repo.
    repo_name: GithubRepoName,
}

pub enum WorkflowSource<'a> {
    Push(CommitSha),
    PullRequest(&'a PullRequest),
}

impl GithubRepositoryClient {
    pub fn new(author_html_url: Url, client: Octocrab, repo_name: GithubRepoName) -> Self {
        Self {
            author_html_url,
            client,
            repo_name,
        }
    }

    pub fn client(&self) -> &Octocrab {
        &self.client
    }

    pub fn repository(&self) -> &GithubRepoName {
        &self.repo_name
    }

    /// Was the comment created by the bot?
    pub async fn is_comment_internal(&self, comment: &PullRequestComment) -> anyhow::Result<bool> {
        Ok(comment.author.html_url == self.author_html_url)
    }

    /// Load information of the given GitHub user.
    pub async fn get_user(&self, username: &str) -> anyhow::Result<GithubUser> {
        let user = perform_retryable::<GithubUser, anyhow::Error, _, _, _>(
            "get_user",
            RetryMethod::default(),
            || async {
                // We could use octocrab's user profile method, but the profile has many attributes,
                // making it more difficult to mock.
                #[derive(Deserialize)]
                struct UserResponse {
                    id: UserId,
                    login: String,
                    email: Option<String>,
                    html_url: Url,
                }

                let response: UserResponse = self
                    .client
                    .get(format!("/users/{username}"), None::<&()>)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Could not fetch user `{username}`: {error:?}")
                    })?;
                anyhow::Ok(GithubUser {
                    id: response.id,
                    username: response.login,
                    email: response.email,
                    html_url: response.html_url,
                })
            },
        )
        .await?;
        Ok(user)
    }

    /// Load repository information for the current client
    pub async fn get_repo(&self) -> anyhow::Result<Repository> {
        let repo = perform_retryable::<Repository, anyhow::Error, _, _, _>(
            "get_repo",
            RetryMethod::default(),
            || async {
                let response = self
                    .client
                    .repos(&self.repo_name.owner, &self.repo_name.name)
                    .get()
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Could not fetch repository {}: {error:?}", self.repo_name)
                    })?;
                anyhow::Ok(response)
            },
        )
        .await?;
        Ok(repo)
    }

    /// Create a new pull request at the specified repository.
    pub async fn create_pr(
        &self,
        repo: &GithubRepoName,
        title: &str,
        head: &str,
        base: &str,
        description: &str,
    ) -> anyhow::Result<PullRequest> {
        let pr = perform_retryable::<PullRequest, anyhow::Error, _, _, _>(
            "create_pr",
            RetryMethod::default(),
            || async {
                let pr = self
                    .client
                    .pulls(repo.owner(), repo.name())
                    .create(title, head, base)
                    .body(description)
                    .send()
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Could not create pull request `{title}` in `{repo}`: {error:?}",
                        )
                    })?;
                anyhow::Ok(pr.into())
            },
        )
        .await?;
        Ok(pr)
    }

    /// Loads repository configuration from a file located at `[CONFIG_FILE_PATH]` in the main
    /// branch.
    pub async fn load_config(&self) -> anyhow::Result<RepositoryConfig> {
        let content = self.load_file_at(CONFIG_FILE_PATH, None).await?;
        let Some(content) = content else {
            return Err(anyhow::anyhow!("Bors configuration file not found"));
        };
        let config: RepositoryConfig = deserialize_config(&content).map_err(|error| {
            anyhow::anyhow!("Could not deserialize repository config: {error:?}")
        })?;
        Ok(config)
    }

    /// Loads a file at the specified `path` and commit `sha`.
    /// If the commit SHA is not specified, loads the file from the default branch.
    pub async fn load_file_at(
        &self,
        path: &str,
        sha: Option<CommitSha>,
    ) -> anyhow::Result<Option<String>> {
        use std::fmt::Write;

        let content = perform_retryable::<Option<String>, anyhow::Error, _, _, _>(
            "load_file_at",
            RetryMethod::default(),
            || async {
                let mut uri = format!("/repos/{}/contents/{path}", self.repository());
                if let Some(sha) = &sha {
                    write!(uri, "?ref={sha}").unwrap();
                }

                #[derive(serde::Deserialize)]
                struct Response {
                    content: String,
                }

                let response = self.client._get(&uri).await?;
                let contents = get_optional::<Response>(&self.client, response)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Could not fetch {path} from {}: {error:?}", self.repo_name)
                    })?;
                let Some(content) = contents.map(|c| c.content) else {
                    return Ok(None);
                };
                let mut content = content.into_bytes();

                // Copied from octocrab
                // Get rid of invalid (?) base64 characters
                content.retain(|b| !b" \n\t\r\x0b\x0c".contains(b));
                let content = base64::prelude::BASE64_STANDARD.decode(&content)?;
                anyhow::Ok(Some(String::from_utf8_lossy(&content).into_owned()))
            },
        )
        .await?;
        Ok(content)
    }

    /// Return the current SHA of the given branch.
    pub async fn get_branch_sha(&self, name: &str) -> anyhow::Result<CommitSha> {
        let commit_sha = perform_retryable("get_branch_sha", RetryMethod::default(), || async {
            // https://docs.github.com/en/rest/branches/branches?apiVersion=2022-11-28#get-a-branch
            let branch: octocrab::models::repos::Branch = self
                .get_request(&format!("branches/{name}"))
                .await
                .context("Cannot deserialize branch")?;
            anyhow::Ok(CommitSha(branch.commit.sha))
        })
        .await?;
        Ok(commit_sha)
    }

    /// Resolve a pull request from this repository by it's number.
    pub async fn get_pull_request(&self, number: PullRequestNumber) -> anyhow::Result<PullRequest> {
        let pr = self.get_pull_request_opt(number).await?;
        match pr {
            Some(pr) => Ok(pr),
            None => Err(anyhow::anyhow!("Cannot find pull request {number}")),
        }
    }

    /// Resolve a pull request from this repository by it's number.
    /// If it cannot be found, return `Ok(None)`.
    pub async fn get_pull_request_opt(
        &self,
        pr: PullRequestNumber,
    ) -> anyhow::Result<Option<PullRequest>> {
        let prs = perform_retryable("get_pull_request_opt", RetryMethod::default(), || async {
            let response = self
                .client
                ._get(&format!("/repos/{}/pulls/{pr}", self.repository()))
                .await?;
            let pr = get_optional::<octocrab::models::pulls::PullRequest>(&self.client, response)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Could not get PR {}/{}: {error:?}", self.repository(), pr.0)
                })?;
            anyhow::Ok(pr.map(PullRequest::from))
        })
        .await?;
        Ok(prs)
    }

    pub async fn get_pull_request_commits(
        &self,
        number: PullRequestNumber,
    ) -> anyhow::Result<Vec<Commit>> {
        let commits = perform_retryable(
            "get_pull_request_commits",
            RetryMethod::default(),
            || async {
                let response = self
                    .client
                    .pulls(self.repository().owner(), self.repository().name())
                    .pr_commits(number.0)
                    .per_page(100)
                    .send()
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "Could not get PR {}#{number} commits: {error:?}",
                            self.repository()
                        )
                    })?;

                let mut commits = Vec::new();
                let mut stream = std::pin::pin!(response.into_stream(&self.client));
                while let Some(gh_commit) = stream.try_next().await? {
                    let commit = Commit {
                        sha: CommitSha(gh_commit.sha),
                        parents: gh_commit
                            .parents
                            .into_iter()
                            .filter_map(|p| p.sha.map(CommitSha))
                            .collect(),
                        tree: TreeSha(gh_commit.commit.tree.sha),
                        author: CommitAuthor::from_gh(gh_commit.commit.author),
                        message: gh_commit.commit.message,
                    };
                    commits.push(commit);
                }
                anyhow::Ok(commits)
            },
        )
        .await?;
        Ok(commits)
    }

    /// Returns the paths of files changed by a PR, limited to at most 100.
    /// For renamed files, includes both the old and the new name.
    pub async fn get_pull_request_changed_files(
        &self,
        pr: PullRequestNumber,
    ) -> anyhow::Result<Vec<String>> {
        let commits = perform_retryable(
            "get_pull_request_changed_files",
            RetryMethod::default(),
            || async {
                #[derive(Debug, Deserialize)]
                struct ChangedFile {
                    pub filename: String,
                    pub previous_filename: Option<String>,
                }

                let files: Vec<ChangedFile> = self
                    .get_request(&format!("pulls/{pr}/files?per_page=100"))
                    .await?;
                anyhow::Ok(
                    files
                        .into_iter()
                        .flat_map(|file| [Some(file.filename), file.previous_filename])
                        .flatten()
                        .collect(),
                )
            },
        )
        .await?;
        Ok(commits)
    }

    /// Post a comment to the pull request with the given number.
    /// The comment will be posted as the Github App user of the bot.
    pub async fn post_comment(
        &self,
        pr: PullRequestNumber,
        comment: Comment,
        db: &PgDbClient,
    ) -> anyhow::Result<octocrab::models::issues::Comment> {
        let gh_comment = perform_retryable("post_comment", RetryMethod::default(), || async {
            self.client
                .issues(&self.repository().owner, &self.repository().name)
                .create_comment(pr.0, comment.render())
                .await
                .with_context(|| format!("Cannot post comment to {}", self.format_pr(pr)))
        })
        .await?;

        if let Some(tag) = comment.tag() {
            db.record_tagged_bot_comment(self.repository(), pr, tag, &gh_comment.node_id)
                .await?;
        }

        Ok(gh_comment)
    }

    /// Close the given pull request.
    pub async fn close_pr(&self, pr: PullRequestNumber) -> anyhow::Result<()> {
        perform_retryable("close_pr", RetryMethod::default(), || async {
            self.client
                .pulls(&self.repository().owner, &self.repository().name)
                .update(pr.0)
                .state(octocrab::params::pulls::State::Closed)
                .send()
                .await
                .with_context(|| format!("Cannot close PR {}", self.format_pr(pr)))
        })
        .await?;
        Ok(())
    }

    /// Set the given branch to a commit with the given `sha`.
    pub async fn set_branch_to_sha(
        &self,
        branch: &str,
        sha: &CommitSha,
        force: ForcePush,
    ) -> Result<(), BranchUpdateError> {
        perform_retryable("set_branch_to_sha", RetryMethod::default(), || async {
            set_branch_to_commit(self, branch.to_string(), sha, force)
                .await
                .map_err(|e| match e {
                    error @ (BranchUpdateError::Conflict(_)
                    | BranchUpdateError::ValidationFailed(_)) => ShouldRetry::No(error),
                    error => ShouldRetry::Yes(error),
                })
        })
        .await
        .map_err(|error| match error {
            RetryableOpError::Err(error) => error,
            RetryableOpError::AllAttemptsExhausted(_) => BranchUpdateError::Timeout,
        })
    }

    /// Creates a new branch and pushes the given `sha` to it.
    pub async fn create_branch(&self, branch: &str, sha: &CommitSha) -> anyhow::Result<()> {
        perform_retryable("create_branch", RetryMethod::default(), || async {
            anyhow::Ok(
                create_branch(self, branch.to_string(), sha)
                    .await
                    .map_err(|err| anyhow::anyhow!("{err}"))?,
            )
        })
        .await?;
        Ok(())
    }

    /// Merge `head` into `base`. Returns the SHA of the merge commit.
    pub async fn merge_branches(
        &self,
        base: &str,
        head: &CommitSha,
        commit_message: &str,
    ) -> Result<Commit, MergeError> {
        perform_retryable(
            "merge_branches",
            RetryMethod::default().with_timeout(Duration::from_secs(30)),
            || async {
                merge_branches(self, base, head, commit_message)
                    .await
                    .map_err(|e| match e {
                        error @ (MergeError::AlreadyMerged
                        | MergeError::Conflict
                        | MergeError::NotFound) => ShouldRetry::No(error),
                        error => ShouldRetry::Yes(error),
                    })
            },
        )
        .await
        .map_err(|error| match error {
            RetryableOpError::Err(error) => error,
            RetryableOpError::AllAttemptsExhausted(_) => MergeError::Timeout,
        })
    }

    /// Get message of a commit with the given SHA.
    pub async fn get_commit_message(
        &self,
        commit_sha: &CommitSha,
    ) -> anyhow::Result<Option<String>> {
        let message = perform_retryable("get_commit_message", RetryMethod::default(), || async {
            #[derive(serde::Deserialize)]
            struct CommitData {
                message: String,
            }

            #[derive(serde::Deserialize)]
            struct CommitResponse {
                commit: CommitData,
            }
            let response = self
                .client
                ._get(format!("/repos/{}/commits/{commit_sha}", self.repo_name))
                .await?;

            anyhow::Ok(
                get_optional::<CommitResponse>(&self.client, response)
                    .await?
                    .map(|r| r.commit.message),
            )
        })
        .await?;
        Ok(message)
    }

    /// Create a new commit with the given author.
    pub async fn create_commit(
        &self,
        tree: &TreeSha,
        parents: &[CommitSha],
        message: &str,
        author: &CommitAuthor,
    ) -> Result<CommitSha, CommitCreateError> {
        perform_retryable("create_commit", RetryMethod::default(), || async {
            create_commit(self, tree, parents, message, author)
                .await
                .map_err(|e| match e {
                    error @ (CommitCreateError::ValidationFailed
                    | CommitCreateError::Conflict
                    | CommitCreateError::TreeOrParentsNotFound) => ShouldRetry::No(error),
                    error => ShouldRetry::Yes(error),
                })
        })
        .await
        .map_err(|error| match error {
            RetryableOpError::Err(error) => error,
            RetryableOpError::AllAttemptsExhausted(_) => CommitCreateError::Timeout,
        })
    }

    /// Create a check run for the given commit.
    pub async fn create_check_run(
        &self,
        name: &str,
        head_sha: &CommitSha,
        status: CheckRunStatus,
        output: CheckRunOutput,
        external_id: &str,
    ) -> anyhow::Result<CheckRun> {
        let check_run = perform_retryable("create_check_run", RetryMethod::no_retry(), || {
            let output = output.clone();
            async {
                create_check_run(self, name, head_sha, status, output, external_id)
                    .await
                    .context("Cannot create check run")
            }
        })
        .await?;
        Ok(check_run)
    }

    /// Update a check run with the given check run ID.
    pub async fn update_check_run(
        &self,
        check_run_id: CheckRunId,
        status: CheckRunStatus,
        conclusion: Option<CheckRunConclusion>,
    ) -> anyhow::Result<CheckRun> {
        let check_run = perform_retryable("update_check_run", RetryMethod::no_retry(), || async {
            update_check_run(self, check_run_id, status, conclusion)
                .await
                .context("Cannot update check run")
        })
        .await?;
        Ok(check_run)
    }

    /// Find all workflows attached to a specific commit SHA, filtered by trigger event.
    pub async fn get_workflow_runs_for_commit_sha(
        &self,
        source: WorkflowSource<'_>,
    ) -> anyhow::Result<Vec<WorkflowRun>> {
        let runs = perform_retryable("get_workflows_for_commit_sha", RetryMethod::default(), || async {
            let workflows = self.client.workflows(self.repo_name.owner(), self.repo_name.name());
            let request = match &source {
                WorkflowSource::Push(commit_sha) => workflows
                    .list_all_runs()
                    .head_sha(&commit_sha.0)
                    .event("push"),
                WorkflowSource::PullRequest(pr) => workflows
                    .list_all_runs()
                    .head_sha(&pr.head.sha.0)
                    .branch(&pr.head.name)
                    .event("pull_request"),
            };

            // Octocrab doesn't expose `run_started_at`, so we create our own wrapper.
            // And we also use a custom get method to change the return type.
            #[derive(serde::Deserialize)]
            struct RunResponse {
                #[serde(flatten)]
                run: Run,
                run_started_at: DateTime<Utc>,
            }

            let route = format!("/repos/{}/{}/actions/runs", self.repo_name.owner(), self.repo_name.name());
            let response: Page<RunResponse> = self.client.get(route, Some(&request)).await?;
            let mut runs = Vec::with_capacity(
                response
                    .total_count
                    .map(|v| v as usize)
                    .unwrap_or(response.items.len()),
            );

            // https://docs.github.com/en/webhooks/webhook-events-and-payloads#workflow_run
            fn get_status(run: &Run) -> WorkflowStatus {
                match run.status.as_str() {
                    "completed" => match run.conclusion.as_deref() {
                        Some("success") => WorkflowStatus::Success,
                        Some(_) => WorkflowStatus::Failure,
                        None => {
                            tracing::warn!("Received completed status with empty conclusion for workflow run {}", run.id);
                            WorkflowStatus::Failure
                        }
                    },
                    _ => WorkflowStatus::Pending
                }
            }

            let mut stream = std::pin::pin!(response.into_stream(&self.client));
            while let Some(run) = stream.try_next().await? {
                let status = get_status(&run.run);
                let duration = match status {
                    WorkflowStatus::Pending => None,
                    WorkflowStatus::Success |
                    WorkflowStatus::Failure => {
                        let start = run.run_started_at;
                        let end = run.run.updated_at;
                        (end - start).to_std().ok()
                    }
                };

                let run = WorkflowRun {
                    id: run.run.id,
                    name: run.run.name,
                    url: run.run.html_url.to_string(),
                    status,
                    workflow_id: run.run.workflow_id,
                    last_attempt_started_at: run.run_started_at,
                    duration,
                };
                runs.push(run);
            }
            anyhow::Ok(runs)
        })
            .await?;
        Ok(runs)
    }

    /// Find all jobs for the latest execution of a workflow run with the given ID.
    pub async fn get_jobs_for_workflow_run(&self, run_id: RunId) -> anyhow::Result<Vec<Job>> {
        let jobs = perform_retryable(
            "get_jobs_for_workflow_run",
            RetryMethod::no_retry(),
            || async {
                let response = self
                    .client
                    .workflows(&self.repo_name.owner, &self.repo_name.name)
                    .list_jobs(run_id)
                    .per_page(100)
                    .send()
                    .await?;

                let mut jobs = Vec::with_capacity(
                    response
                        .total_count
                        .map(|v| v as usize)
                        .unwrap_or(response.items.len()),
                );
                let mut stream = std::pin::pin!(response.into_stream(&self.client));
                while let Some(job) = stream.try_next().await? {
                    jobs.push(job);
                }
                anyhow::Ok(jobs)
            },
        )
        .await?;
        Ok(jobs)
    }

    pub async fn download_job_logs(&self, job: &Job) -> anyhow::Result<Bytes> {
        Ok(self
            .client
            .workflows(&self.repo_name.owner, &self.repo_name.name)
            .download_job_logs(job.id)
            .await?)
    }

    /// Cancels Github Actions workflows.
    pub async fn cancel_workflows(&self, run_ids: &[RunId]) -> anyhow::Result<()> {
        perform_retryable("cancel_workflows", RetryMethod::no_retry(), || async {
            let actions = self.client.actions();

            // Cancel all workflows in parallel
            futures::future::join_all(run_ids.iter().map(|run_id| {
                actions.cancel_workflow_run(self.repo_name.owner(), self.repo_name.name(), *run_id)
            }))
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;

            anyhow::Ok(())
        })
        .await?;
        Ok(())
    }

    /// Add a set of labels to a PR.
    pub async fn add_labels(&self, pr: PullRequestNumber, labels: &[String]) -> anyhow::Result<()> {
        perform_retryable("add_labels", RetryMethod::default(), || async {
            if !labels.is_empty() {
                let client = self
                    .client
                    .issues(self.repository().owner(), self.repository().name());
                client
                    .add_labels(pr.0, labels)
                    .await
                    .context("Cannot add label(s) to PR")?;
            }

            anyhow::Ok(())
        })
        .await?;
        Ok(())
    }

    /// Remove a set of labels from a PR.
    pub async fn remove_labels(
        &self,
        pr: PullRequestNumber,
        labels: &[String],
    ) -> anyhow::Result<()> {
        perform_retryable("remove_labels", RetryMethod::default(), || async {
            let client = self
                .client
                .issues(self.repository().owner(), self.repository().name());
            // The GitHub API only allows removing labels one by one, so we remove all of them in
            // parallel to speed it up a little.
            let labels_to_remove_futures =
                labels.iter().map(|label| client.remove_label(pr.0, label));
            futures::future::join_all(labels_to_remove_futures)
                .await
                .into_iter()
                .filter(|result| match result {
                    Ok(_) => false,
                    Err(error) => match error {
                        // This error is returned if we try to remove a label that does not exist on the issue.
                        // This should be a no-op, rather than an error, therefore we swallow this error.
                        octocrab::Error::GitHub { source, .. }
                            if source.message.contains("Label does not exist") =>
                        {
                            log::trace!("Trying to remove label which does not exist on PR {pr}");
                            false
                        }
                        _ => true,
                    },
                })
                .collect::<Result<Vec<_>, _>>()
                .context("Cannot remove label(s) from PR")?;
            anyhow::Ok(())
        })
        .await?;
        Ok(())
    }

    pub async fn fetch_nonclosed_pull_requests(&self) -> anyhow::Result<Vec<PullRequest>> {
        let prs = perform_retryable(
            "fetch_nonclosed_pull_requests",
            // This operation can take a long time
            RetryMethod::default().with_timeout(Duration::from_secs(40)),
            || async {
                let stream = self
                    .client
                    .pulls(self.repo_name.owner(), self.repo_name.name())
                    .list()
                    .state(octocrab::params::State::Open)
                    .per_page(100)
                    .send()
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Could not fetch PRs from {}: {error:?}", self.repo_name)
                    })?
                    .into_stream(&self.client);

                let mut stream = std::pin::pin!(stream);
                let mut prs = Vec::new();
                while let Some(pr) = stream.try_next().await? {
                    prs.push(pr.into());
                }
                anyhow::Ok(prs)
            },
        )
        .await?;
        Ok(prs)
    }

    pub async fn create_repo_jit_runner_config(
        &self,
        org: &str,
        repo: &str,
        runner_name: &str,
        runner_group_id: RunnerGroupId,
        labels: Vec<String>,
    ) -> anyhow::Result<SelfHostedRunnerJitConfig> {
        let jitconfig = perform_retryable(
            "create_repo_jit_runner_config",
            RetryMethod::default(),
            || {
                let labels = labels.clone();
                async move {
                    anyhow::Ok(
                        self.client
                            .actions()
                            .create_repo_jit_runner_config(
                                org,
                                repo,
                                runner_name,
                                runner_group_id,
                                labels,
                            )
                            .send()
                            .await?,
                    )
                }
            },
        )
        .await?;
        Ok(jitconfig)
    }

    pub async fn create_org_jit_runner_config(
        &self,
        org: &str,
        runner_name: &str,
        runner_group_id: RunnerGroupId,
        labels: Vec<String>,
    ) -> anyhow::Result<SelfHostedRunnerJitConfig> {
        let jitconfig = perform_retryable(
            "create_org_jit_runner_config",
            RetryMethod::default(),
            || {
                let labels = labels.clone();
                async move {
                    anyhow::Ok(
                        self.client
                            .actions()
                            .create_org_jit_runner_config(org, runner_name, runner_group_id, labels)
                            .send()
                            .await?,
                    )
                }
            },
        )
        .await?;
        Ok(jitconfig)
    }

    async fn get_request<T: DeserializeOwned + Debug>(&self, path: &str) -> anyhow::Result<T> {
        let url = format!(
            "/repos/{}/{}/{path}",
            self.repo_name.owner(),
            self.repo_name.name(),
        );
        tracing::debug!("Sending GET request to {url}");
        let response: T = self.client.get(url.as_str(), None::<&()>).await?;
        tracing::debug!("Received response: {response:?}");
        Ok(response)
    }

    fn format_pr(&self, pr: PullRequestNumber) -> String {
        format!("{}/{}", self.repository(), pr)
    }
}

async fn get_optional<T>(
    client: &Octocrab,
    response: Response<BoxBody<Bytes, octocrab::Error>>,
) -> anyhow::Result<Option<T>>
where
    T: DeserializeOwned,
{
    match response.status() {
        StatusCode::OK => {
            let text = client.body_to_string(response).await?;
            let data = serde_json::from_str::<T>(&text)?;
            anyhow::Ok(Some(data))
        }
        StatusCode::NOT_FOUND => Ok(None),
        status => {
            let text = client.body_to_string(response).await.unwrap_or_default();
            Err(anyhow::anyhow!(
                "Could not read response ({status}): {text}"
            ))
        }
    }
}

/// GraphQL APIs
impl GithubRepositoryClient {
    async fn graphql<T, V>(&self, query: &str, variables: V) -> anyhow::Result<T>
    where
        T: DeserializeOwned,
        V: Serialize,
    {
        #[derive(Serialize)]
        struct Payload<'a, V> {
            query: &'a str,
            variables: V,
        }

        self.client
            .graphql::<T>(&Payload { query, variables })
            .await
            .context("GraphQL request failed")
    }

    /// Hides a comment on an Issue, Commit, Pull Request, or Gist.
    ///
    /// GitHub Docs: <https://docs.github.com/en/graphql/reference/mutations#minimizecomment>
    pub async fn hide_comment(
        &self,
        node_id: &str,
        reason: HideCommentReason,
    ) -> anyhow::Result<()> {
        const QUERY: &str = "mutation($node_id: ID!, $reason: ReportedContentClassifiers!) {
            minimizeComment(input: {subjectId: $node_id, classifier: $reason}) {
                __typename
            }
        }";

        #[derive(Serialize)]
        struct Variables<'a> {
            node_id: &'a str,
            reason: HideCommentReason,
        }

        #[derive(Deserialize)]
        struct Output {}

        tracing::debug!(node_id, ?reason, "Hiding comment");
        perform_retryable("hide_comment", RetryMethod::default(), || async {
            self.graphql::<Output, Variables>(QUERY, Variables { node_id, reason })
                .await
                .context("Failed to hide comment")?;
            anyhow::Ok(())
        })
        .await?;
        Ok(())
    }

    pub async fn get_comment_content(&self, node_id: &str) -> anyhow::Result<String> {
        const QUERY: &str = r#"
            query($node_id: ID!) {
                node(id: $node_id) {
                    ... on IssueComment {
                        body
                    }
                }
            }
        "#;

        #[derive(Serialize)]
        struct Variables<'a> {
            node_id: &'a str,
        }

        #[derive(Deserialize)]
        struct Output {
            node: Option<IssueCommentNode>,
        }

        #[derive(Deserialize)]
        struct IssueCommentNode {
            body: String,
        }

        tracing::debug!(node_id, "Fetching comment content");

        let output = perform_retryable("get_comment_content", RetryMethod::default(), || async {
            self.graphql::<Output, Variables>(QUERY, Variables { node_id })
                .await
                .context("Failed to fetch comment content")
        })
        .await?;

        match output.node {
            Some(comment) => Ok(comment.body),
            None => anyhow::bail!("No comment found for node_id: {node_id}"),
        }
    }
    pub async fn update_comment_content(
        &self,
        node_id: &str,
        new_body: &str,
    ) -> anyhow::Result<()> {
        const QUERY: &str = r#"
            mutation($id: ID!, $body: String!) {
                updateIssueComment(input: {id: $id, body: $body}) {
                    issueComment {
                        id
                    }
                }
            }
        "#;

        #[derive(Serialize)]
        struct Variables<'a> {
            id: &'a str,
            body: &'a str,
        }

        #[derive(Deserialize)]
        struct Output {}

        tracing::debug!(node_id, "Updating comment content");

        perform_retryable("update_comment_content", RetryMethod::default(), || async {
            self.graphql::<Output, Variables>(
                QUERY,
                Variables {
                    id: node_id,
                    body: new_body,
                },
            )
            .await
            .context("Failed to update comment")
        })
        .await?;
        Ok(())
    }

    /// Resolve pull requests from this repository by base branch.
    pub async fn get_pull_requests_by_base_branch(
        &self,
        base_branch: &str,
    ) -> anyhow::Result<Vec<PullRequestInfo>> {
        const QUERY: &str = r#"
            query($owner: String!, $name: String!, $base_branch: String!, $after: String) {
                repository(owner: $owner, name: $name) {
                    pullRequests(
                        baseRefName: $base_branch,
                        states: [OPEN],
                        first: 100,
                        after: $after,
                        orderBy: {field: CREATED_AT, direction: DESC},
                    ) {
                        nodes {
                            number
                            mergedAt
                            closedAt
                            isDraft
                            mergeable
                            baseRefOid
                            labels(first: 100){
                                nodes {
                                    name
                                }
                                pageInfo {
                                    endCursor
                                    hasNextPage
                                }
                            }
                        }
                        pageInfo {
                            endCursor
                            hasNextPage
                        }
                    }
                }
            }
        "#;
        #[derive(serde::Serialize)]
        struct Variables<'v> {
            owner: &'v str,
            name: &'v str,
            base_branch: &'v str,
            after: Option<String>,
        }

        #[derive(serde::Deserialize)]
        struct Output {
            repository: RepositoryNode,
        }
        #[derive(serde::Deserialize)]
        struct RepositoryNode {
            #[serde(rename = "pullRequests")]
            pull_requests: Connection<PullRequestNode>,
        }
        #[derive(serde::Deserialize)]
        struct Connection<T> {
            nodes: Vec<T>,
            #[serde(rename = "pageInfo")]
            page_info: PageInfo,
        }
        #[derive(serde::Deserialize)]
        struct PageInfo {
            #[serde(rename = "hasNextPage")]
            has_next_page: bool,
            #[serde(rename = "endCursor")]
            end_cursor: Option<String>,
        }
        #[derive(serde::Deserialize)]
        struct PullRequestNode {
            number: u64,
            #[serde(rename = "mergedAt")]
            merged_at: Option<DateTime<Utc>>,
            #[serde(rename = "closedAt")]
            closed_at: Option<DateTime<Utc>>,
            #[serde(rename = "isDraft")]
            is_draft: bool,
            mergeable: GraphQLMergeableState,
            #[serde(rename = "baseRefOid")]
            base_ref_oid: String,
            labels: Connection<LabelNode>,
        }
        #[derive(serde::Deserialize)]
        enum GraphQLMergeableState {
            #[serde(rename = "MERGEABLE")]
            Mergeable,
            #[serde(rename = "CONFLICTING")]
            Conflicting,
            #[serde(rename = "UNKNOWN")]
            Unknown,
        }

        #[derive(serde::Deserialize, Clone)]
        struct LabelNode {
            name: String,
        }

        let mut vars = Variables {
            owner: self.repo_name.owner(),
            name: self.repo_name.name(),
            base_branch,
            after: None,
        };
        let mut result = Vec::new();

        loop {
            let response: Output = self.graphql(QUERY, &vars).await?;

            result.extend(
                response
                    .repository
                    .pull_requests
                    .nodes
                    .into_iter()
                    .map(|n| PullRequestInfo {
                        number: PullRequestNumber(n.number),
                        status: if n.merged_at.is_some() {
                            PullRequestStatus::Merged
                        } else if n.closed_at.is_some() {
                            PullRequestStatus::Closed
                        } else if n.is_draft {
                            PullRequestStatus::Draft
                        } else {
                            PullRequestStatus::Open
                        },
                        mergeable_state: match n.mergeable {
                            GraphQLMergeableState::Mergeable => MergeableState::Clean,
                            GraphQLMergeableState::Conflicting => MergeableState::Dirty,
                            GraphQLMergeableState::Unknown => MergeableState::Unknown,
                        },
                        labels: n.labels.nodes.into_iter().map(|label| label.name).collect(),
                        base_sha: CommitSha(n.base_ref_oid),
                    }),
            );

            vars.after = response
                .repository
                .pull_requests
                .page_info
                .has_next_page
                .then_some(response.repository.pull_requests.page_info.end_cursor)
                .flatten();

            if vars.after.is_none() {
                break;
            }
        }

        Ok(result)
    }
}

/// The reasons a piece of content can be reported or hidden.
///
/// GitHub Docs: <https://docs.github.com/en/graphql/reference/enums#reportedcontentclassifiers>
#[derive(Debug, Copy, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HideCommentReason {
    /// An abusive or harassing piece of content.
    Abuse,
    /// A duplicated piece of content.
    Duplicate,
    /// An irrelevant piece of content.
    OffTopic,
    /// An outdated piece of content.
    Outdated,
    /// The content has been resolved.
    Resolved,
    /// A spammy piece of content.
    Spam,
}

/// We have our own version to make it `Clone`, in order for retried requests to work.
#[derive(serde::Serialize, Clone)]
pub struct CheckRunOutput {
    pub title: String,
    pub summary: String,
}

#[cfg(test)]
mod tests {
    use crate::github::GithubRepoName;
    use crate::github::api::load_repositories;
    use crate::permissions::PermissionType;
    use crate::tests::ExternalHttpMock;
    use crate::tests::Repo;
    use crate::tests::{GitHub, User};
    use octocrab::models::UserId;
    use parking_lot::Mutex;
    use std::sync::Arc;

    #[tokio::test]
    async fn load_installed_repos() {
        let mock = ExternalHttpMock::start(Arc::new(Mutex::new(
            GitHub::default()
                .with_repo(
                    Repo::new(User::new(2, "foo"), "bar")
                        .with_user_perms(User::new(1, "user"), &[PermissionType::Try]),
                )
                .with_repo(Repo::new(User::new(2, "foo"), "baz")),
        )))
        .await;
        let client = mock.github_client();
        let team_api_client = mock.team_api_client();
        let mut repos = load_repositories(&client, &team_api_client).await.unwrap();
        assert_eq!(repos.len(), 3);

        let repo = repos
            .remove(&GithubRepoName::new("foo", "bar"))
            .unwrap()
            .unwrap();
        assert!(
            repo.permissions
                .load()
                .has_permission(UserId(1), PermissionType::Try)
        );
        assert!(
            !repo
                .permissions
                .load()
                .has_permission(UserId(1), PermissionType::Review)
        );
    }
}
