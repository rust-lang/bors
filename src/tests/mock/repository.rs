use std::ops::Deref;
use std::sync::Arc;

use crate::database::WorkflowStatus;
use crate::tests::BranchPushError;
use crate::tests::github::{CheckRunData, Commit, GitUser, WorkflowRun};
use crate::tests::mock::pull_request::mock_pull_requests;
use crate::tests::mock::workflow::GitHubWorkflowRun;
use crate::tests::mock::{GitHubUser, dynamic_mock_req};
use crate::tests::{Branch, GitHub, Repo, WorkflowJob};
use base64::Engine;
use chrono::{DateTime, Utc};
use octocrab::models::repos::Object;
use octocrab::models::workflows::{Conclusion, Status, Step};
use octocrab::models::{JobId, RunId};
use parking_lot::Mutex;
use serde::Serialize;
use sha2::{Digest, Sha256};
use url::Url;
use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{method, path},
};

pub async fn mock_repo_list(github: Arc<Mutex<GitHub>>, mock_server: &MockServer) {
    let repos = {
        let github = github.lock();
        GitHubRepositories {
            total_count: github.repos.len() as u64,
            repositories: github
                .repos
                .values()
                .map(|repo| {
                    let repo = repo.lock();
                    let repo: &Repo = &repo;
                    GitHubRepository::from(repo)
                })
                .collect(),
        }
    };

    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(repos))
        .mount(mock_server)
        .await;
}

pub async fn mock_repo(
    repo: Arc<Mutex<Repo>>,
    github: Arc<Mutex<GitHub>>,
    mock_server: &MockServer,
) {
    {
        let repo = repo.clone();
        Mock::given(method("GET"))
            .and(path(format!("/repos/{}", repo.lock().full_name())))
            .respond_with(move |_: &Request| {
                let gh_repo = GitHubRepository::from(repo.lock().deref());
                ResponseTemplate::new(200).set_body_json(gh_repo)
            })
            .mount(mock_server)
            .await;
    }

    mock_pull_requests(repo.clone(), github, mock_server).await;
    mock_branches_and_commits(repo.clone(), mock_server).await;
    mock_cancel_workflow(repo.clone(), mock_server).await;
    mock_check_runs(repo.clone(), mock_server).await;
    mock_workflow_runs(repo.clone(), mock_server).await;
    mock_repository_activities(repo.clone(), mock_server).await;
    mock_workflow_jobs(repo.clone(), mock_server).await;
    mock_contents(repo.clone(), mock_server).await;
}

async fn mock_branches_and_commits(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    mock_get_branch(repo.clone(), mock_server).await;
    mock_create_branch(repo.clone(), mock_server).await;
    mock_update_branch(repo.clone(), mock_server).await;
    mock_merge_branch(repo.clone(), mock_server).await;
    mock_get_commit(repo.clone(), mock_server).await;
    mock_create_commit(repo, mock_server).await;
}

async fn mock_cancel_workflow(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |_req: &Request, [run_id]: [&str; 1]| {
            let run_id: u64 = run_id.parse().unwrap();
            let mut repo = repo.lock();
            if repo.workflow_cancel_error {
                ResponseTemplate::new(500)
            } else {
                repo.add_cancelled_workflow(RunId(run_id));
                ResponseTemplate::new(200)
            }
        },
        "POST",
        format!("^/repos/{repo_name}/actions/runs/(.*)/cancel$"),
    )
    .mount(mock_server)
    .await;
}

async fn mock_get_branch(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |_req: &Request, [branch_name]: [&str; 1]| {
            let mut repo = repo.lock();
            let Some(branch) = repo.get_branch_by_name(branch_name) else {
                return ResponseTemplate::new(404);
            };
            let branch = GitHubBranch {
                name: branch.name().to_owned(),
                commit: GitHubCommitObject {
                    sha: branch.sha().clone(),
                    url: format!(
                        "https://github.com/branch/{}-{}",
                        branch.name(),
                        branch.sha()
                    )
                    .parse()
                    .unwrap(),
                },
                protected: false,
            };
            ResponseTemplate::new(200).set_body_json(branch)
        },
        "GET",
        format!("^/repos/{repo_name}/branches/(.*)$"),
    )
    .mount(mock_server)
    .await;
}

async fn mock_create_branch(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    Mock::given(method("POST"))
        .and(path(format!("/repos/{repo_name}/git/refs")))
        .respond_with(move |request: &Request| {
            let mut repo = repo.lock();

            #[derive(serde::Deserialize)]
            struct SetRefRequest {
                r#ref: String,
                sha: String,
            }

            let data: SetRefRequest = request.body_json().unwrap();
            let branch_name = data
                .r#ref
                .strip_prefix("refs/heads/")
                .expect("Unexpected ref name");

            let sha = data.sha;
            let commit = repo.get_commit_by_sha(&sha);
            match repo.get_branch_by_name(branch_name) {
                Some(branch) => {
                    panic!(
                        "Trying to create an already existing branch {}",
                        branch.name()
                    );
                }
                None => {
                    // Create a new branch
                    repo.add_branch(Branch::new(branch_name, commit));
                }
            }

            let url: Url = format!("https://github.com/branches/{branch_name}")
                .parse()
                .unwrap();
            let response = GitHubRef {
                ref_field: data.r#ref,
                node_id: repo.branches().len().to_string(),
                url: url.clone(),
                object: Object::Commit { sha, url },
            };
            ResponseTemplate::new(200).set_body_json(response)
        })
        .mount(mock_server)
        .await;
}

async fn mock_update_branch(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |req: &Request, [branch_name]: [&str; 1]| {
            let mut repo = repo.lock();

            #[derive(serde::Deserialize)]
            struct SetRefRequest {
                sha: String,
                force: bool,
            }

            let data: SetRefRequest = req.body_json().unwrap();

            if let Some(error_type) = repo.push_behaviour.try_push() {
                let (message, status) = match error_type {
                    BranchPushError::Conflict => ("Conflict", 409),
                    BranchPushError::ValidationFailed => {
                        ("Validation failed, or the endpoint has been spammed.", 422)
                    }
                    BranchPushError::InternalServerError => ("Internal server error", 500),
                };

                return ResponseTemplate::new(status).set_body_json(serde_json::json!({
                    "message": message,
                    "status": status,
                    "documentation_url": "https://docs.github.com/rest/git/refs#update-a-reference",
                }));
            }

            let sha = data.sha;
            if repo.get_branch_by_name(branch_name).is_some() {
                // Update branch
                let commit = repo.get_commit_by_sha(&sha);
                repo.push_commit(branch_name, commit, data.force);
            } else {
                // GitHub uses this error code in this endpoint when the branch does not exist
                return ResponseTemplate::new(422);
            }

            ResponseTemplate::new(200)
        },
        "PATCH",
        format!("^/repos/{repo_name}/git/refs/heads/(.*)$"),
    )
    .mount(mock_server)
    .await;
}

async fn mock_merge_branch(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!("/repos/{}/merges", repo.lock().full_name())))
        .respond_with(move |request: &Request| {
            let mut repo = repo.lock();

            #[derive(serde::Deserialize)]
            struct MergeRequest {
                base: String,
                head: String,
                commit_message: String,
            }

            // Simulate merge failures
            if let Some(status) = repo.merge_behavior.get_failure_status_code() {
                return ResponseTemplate::new(status);
            }

            let data: MergeRequest = request.body_json().unwrap();
            let head = repo.get_branch_by_name(&data.head);
            let head_sha = match head {
                None => {
                    // head is a SHA
                    data.head.clone()
                }
                Some(branch) => {
                    // head is a branch
                    branch.sha()
                }
            };

            let Some(base_branch) = repo.get_branch_by_name(&data.base) else {
                return ResponseTemplate::new(404);
            };

            if base_branch.merge_conflict {
                // Conflict
                return ResponseTemplate::new(409);
            }

            let source_info = if head_sha.starts_with("pr-") && head_sha.ends_with("-sha") {
                head_sha.strip_suffix("-sha").unwrap()
            } else {
                // Use the original head reference (branch name or SHA)
                &data.head
            };

            // Ensure that we have a unique-ish hash if we do both a try and auto build merge from the
            // same PR.
            let hash = hex::encode(Sha256::digest(&data.commit_message));
            let hash = &hash[..8];

            let merge_sha = format!("merge-{}-{source_info}-{hash}", base_branch.merge_counter);
            let commit = Commit::new(&merge_sha, &data.commit_message);
            base_branch.merge_counter += 1;

            let base_sha = base_branch.sha();
            let branch_name = base_branch.name().to_owned();
            repo.push_commit(&branch_name, commit, false);

            #[derive(serde::Serialize)]
            struct TreeResponse {
                sha: String,
            }

            #[derive(serde::Serialize)]
            struct CommitResponse {
                tree: TreeResponse,
                message: String,
            }

            #[derive(serde::Serialize)]
            struct ParentResponse {
                sha: String,
            }

            #[derive(serde::Serialize)]
            struct MergeResponse {
                sha: String,
                commit: CommitResponse,
                parents: Vec<ParentResponse>,
            }

            let tree_sha = format!("{merge_sha}-tree");
            let response = MergeResponse {
                sha: merge_sha,
                commit: CommitResponse {
                    tree: TreeResponse { sha: tree_sha },
                    message: data.commit_message,
                },
                parents: vec![
                    ParentResponse { sha: base_sha },
                    ParentResponse { sha: head_sha },
                ],
            };
            ResponseTemplate::new(201).set_body_json(response)
        })
        .mount(mock_server)
        .await;
}

async fn mock_get_commit(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |_: &Request, [sha]| {
            let repo = repo.lock();

            let commit = repo.get_commit_by_sha(sha);

            let response = serde_json::json!({
                "commit": {
                    "message": commit.message()
                }
            });

            ResponseTemplate::new(200).set_body_json(response)
        },
        "GET",
        format!("^/repos/{repo_name}/commits/(.*)"),
    )
    .mount(mock_server)
    .await;
}

async fn mock_create_commit(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/repos/{}/git/commits",
            repo.lock().full_name()
        )))
        .respond_with(move |request: &Request| {
            let mut repo = repo.lock();

            #[derive(serde::Deserialize)]
            struct Author {
                name: String,
                email: String,
            }

            #[derive(serde::Deserialize)]
            struct Request {
                message: String,
                tree: String,
                author: Author,
            }

            let data: Request = request.body_json().unwrap();

            let original_sha = data.tree.strip_suffix("-tree").expect("not a tree SHA");
            let commit_sha = format!("{original_sha}-reauthored-to-{}", data.author.name);
            repo.create_commit(
                Commit::new(&commit_sha, &data.message).with_author(GitUser {
                    name: data.author.name,
                    email: data.author.email,
                }),
            );

            #[derive(serde::Serialize)]
            struct Response<'a> {
                sha: &'a str,
            }

            ResponseTemplate::new(201).set_body_json(Response { sha: &commit_sha })
        })
        .mount(mock_server)
        .await;
}

async fn mock_workflow_runs(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    #[derive(serde::Serialize)]
    struct WorkflowRunsResponse {
        workflow_runs: Vec<GitHubWorkflowRun>,
    }

    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |req: &Request, []| {
            let repo = repo.lock();
            let head_sha = get_query_param(req, "head_sha");
            let event = get_query_param_opt(req, "event");
            let branch = get_query_param_opt(req, "branch");
            let mut workflow_runs: Vec<WorkflowRun> = repo
                .find_workflows_by_commit_sha(&head_sha)
                .into_iter()
                .filter(|workflow| {
                    event
                        .as_deref()
                        .is_none_or(|event| workflow.event() == event)
                        && branch
                            .as_deref()
                            .is_none_or(|branch| workflow.head_branch() == branch)
                })
                .collect();
            // Default unconfigured PR CI to pass.
            if event.as_deref() == Some("pull_request")
                && workflow_runs.is_empty()
                && repo.default_pr_ci
                && let Some(pr) = repo.pulls().values().find(|pr| {
                    pr.head_sha() == head_sha
                        && branch
                            .as_deref()
                            .is_none_or(|branch| pr.head_branch_copy().name() == branch)
                })
            {
                let branch = pr.head_branch_copy();
                let mut workflow = WorkflowRun::new(RunId(10_000_000 + pr.number().0), &branch);
                workflow.change_status(WorkflowStatus::Success);
                workflow.set_event("pull_request");
                workflow_runs.push(workflow);
            }

            let response = WorkflowRunsResponse {
                workflow_runs: workflow_runs
                    .into_iter()
                    .map(|run| GitHubWorkflowRun::new(&repo, run))
                    .collect(),
            };
            ResponseTemplate::new(200).set_body_json(response)
        },
        "GET",
        format!("^/repos/{repo_name}/actions/runs$"),
    )
    .mount(mock_server)
    .await;
}

async fn mock_repository_activities(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    #[derive(Serialize)]
    struct RepositoryActivity {
        id: u64,
        node_id: String,
        before: String,
        after: String,
        #[serde(rename = "ref")]
        ref_field: String,
        timestamp: DateTime<Utc>,
        activity_type: &'static str,
    }

    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |req: &Request, []| {
            let branch_name = get_query_param(req, "ref");
            let mut repo = repo.lock();
            let activities = repo
                .get_branch_by_name(&branch_name)
                .map(|branch| {
                    vec![RepositoryActivity {
                        id: 1,
                        node_id: "repository-activity-1".to_string(),
                        before: String::new(),
                        after: branch.sha(),
                        ref_field: format!("refs/heads/{branch_name}"),
                        timestamp: Utc::now(),
                        activity_type: "push",
                    }]
                })
                .unwrap_or_default();
            ResponseTemplate::new(200).set_body_json(activities)
        },
        "GET",
        format!("^/repos/{repo_name}/activity$"),
    )
    .mount(mock_server)
    .await;
}

/// Returns (status, conclusion).
fn status_to_gh(status: WorkflowStatus) -> (Status, Option<Conclusion>) {
    let conclusion = match status {
        WorkflowStatus::Success => Some(Conclusion::Success),
        WorkflowStatus::Failure => Some(Conclusion::Failure),
        _ => None,
    };
    let status = match status {
        WorkflowStatus::Pending => Status::Pending,
        WorkflowStatus::Success | WorkflowStatus::Failure => Status::Completed,
    };
    (status, conclusion)
}

async fn mock_workflow_jobs(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |_req: &Request, [run_id]: [&str; 1]| {
            let repo = repo.lock();
            let run_id: RunId = run_id.parse::<u64>().expect("Non-integer run id").into();
            let workflow_run = repo
                .find_workflow(run_id)
                .unwrap_or_else(|| panic!("Workflow run with ID {run_id} not found"));

            let response = GitHubWorkflowJobs {
                total_count: workflow_run.jobs().len() as u64,
                jobs: workflow_run
                    .jobs()
                    .iter()
                    .map(|job| workflow_job_to_gh(job, run_id))
                    .collect(),
            };
            ResponseTemplate::new(200).set_body_json(response)
        },
        "GET",
        format!("^/repos/{repo_name}/actions/runs/(.*)/jobs"),
    )
    .mount(mock_server)
    .await;
}

fn get_query_param(req: &Request, key: &str) -> String {
    get_query_param_opt(req, key)
        .unwrap_or_else(|| panic!("Query parameter {key} not found in {}", req.url))
}

fn get_query_param_opt(req: &Request, key: &str) -> Option<String> {
    req.url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.to_string())
}

async fn mock_contents(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    dynamic_mock_req(
        move |req: &Request, [path]: [&str; 1]| {
            let sha = get_query_param_opt(req, "ref");
            let repo = repo.lock();

            // Request for overridden file content at a specific commit SHA
            if let Some(sha) = sha {
                let file = repo.get_contents_at_sha_prefix(&sha);
                if let Some(file) = file {
                    return match file {
                        Some(content) => ResponseTemplate::new(200)
                            .set_body_json(GitHubContent::new(path, content)),
                        None => ResponseTemplate::new(404),
                    };
                }
            }

            // Request for default config path
            if path == "rust-bors.toml" {
                ResponseTemplate::new(200).set_body_json(GitHubContent::new(path, &repo.config))
            } else {
                ResponseTemplate::new(404)
            }
        },
        "GET",
        format!("^/repos/{repo_name}/contents/(.*)$"),
    )
    .mount(mock_server)
    .await;
}

#[derive(serde::Deserialize)]
struct CheckRunRequestOutput {
    title: String,
    summary: String,
    text: Option<String>,
}

#[derive(serde::Serialize)]
struct CheckRunResponse {
    id: u64,
    node_id: String,
    name: String,
    head_sha: String,
    url: String,
    html_url: String,
    details_url: Option<String>,
    status: String,
    conclusion: Option<String>,
    started_at: String,
    completed_at: Option<String>,
    external_id: String,
    output: CheckRunResponseOutput,
    pull_requests: Vec<serde_json::Value>,
}

#[derive(serde::Serialize)]
struct CheckRunResponseOutput {
    title: String,
    summary: String,
    text: Option<String>,
    annotations_count: u64,
    annotations_url: String,
}

async fn mock_check_runs(repo: Arc<Mutex<Repo>>, mock_server: &MockServer) {
    let repo_name = repo.lock().full_name();
    Mock::given(method("POST"))
        .and(path(format!("/repos/{repo_name}/check-runs")))
        .respond_with({
            let repo = repo.clone();
            let repo_name = repo_name.clone();
            move |request: &Request| {
                #[derive(serde::Deserialize)]
                struct CheckRunRequest {
                    name: String,
                    head_sha: String,
                    status: String,
                    output: CheckRunRequestOutput,
                    external_id: String,
                }

                let data: CheckRunRequest = request.body_json().unwrap();
                let time = Utc::now().to_rfc3339();

                let check_run = CheckRunData {
                    name: data.name.clone(),
                    head_sha: data.head_sha.clone(),
                    status: data.status.clone(),
                    conclusion: None,
                    title: data.output.title.clone(),
                    summary: data.output.summary.clone(),
                    text: data.output.text.clone().unwrap_or_default(),
                    external_id: data.external_id.clone(),
                };

                let mut repo = repo.lock();
                repo.add_check_run(check_run);

                let check_run_id = (repo.check_runs().len() - 1) as u64;

                let response = CheckRunResponse {
                    id: check_run_id,
                    node_id: "1234".to_string(),
                    name: data.name,
                    head_sha: data.head_sha,
                    url: format!(
                        "https://api.github.com/repos/{repo_name}/check-runs/{check_run_id}"
                    ),
                    html_url: format!("https://github.com/{repo_name}/runs/{check_run_id}"),
                    details_url: None,
                    status: data.status,
                    conclusion: None,
                    started_at: time,
                    completed_at: None,
                    external_id: data.external_id,
                    output: CheckRunResponseOutput {
                        title: data.output.title,
                        summary: data.output.summary,
                        text: data.output.text,
                        annotations_count: 0,
                        annotations_url: format!(
                            "https://api.github.com/repos/{repo_name}/check-runs/{check_run_id}/annotations"
                        ),
                    },
                    pull_requests: vec![],
                };

                ResponseTemplate::new(201).set_body_json(response)
            }
        })
        .mount(mock_server)
        .await;

    Mock::given(method("PATCH"))
        .and(wiremock::matchers::path_regex(format!(
            r"/repos/{repo_name}/check-runs/\d+"
        )))
        .respond_with({
            let repo = repo.clone();
            let repo_name = repo_name.clone();
            move |request: &Request| {
                #[derive(serde::Deserialize)]
                struct UpdateCheckRunRequest {
                    status: String,
                    conclusion: Option<String>,
                }

                let path = request.url.path();
                let check_run_id = path
                    .split('/')
                    .next_back()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap();

                let data: UpdateCheckRunRequest = request.body_json().unwrap();
                let time = Utc::now().to_rfc3339();

                let mut repo = repo.lock();
                repo.update_check_run(check_run_id, data.status.clone(), data.conclusion.clone());

                let check_run = &repo.check_runs()[check_run_id as usize];

                let response = CheckRunResponse {
                    id: check_run_id,
                    node_id: "1234".to_string(),
                    name: check_run.name.clone(),
                    head_sha: check_run.head_sha.clone(),
                    url: format!(
                        "https://api.github.com/repos/{repo_name}/check-runs/{check_run_id}"
                    ),
                    html_url: format!("https://github.com/{repo_name}/runs/{check_run_id}"),
                    details_url: None,
                    status: check_run.status.clone(),
                    conclusion: check_run.conclusion.clone(),
                    started_at: time.clone(),
                    completed_at: if check_run.status == "completed" {
                        Some(time)
                    } else {
                        None
                    },
                    external_id: check_run.external_id.clone(),
                    output: CheckRunResponseOutput {
                        title: check_run.title.clone(),
                        summary: check_run.summary.clone(),
                        text: Some(check_run.text.clone()),
                        annotations_count: 0,
                        annotations_url: format!(
                            "https://api.github.com/repos/{repo_name}/check-runs/{check_run_id}/annotations"
                        ),
                    },
                    pull_requests: vec![],
                };

                ResponseTemplate::new(200).set_body_json(response)
            }
        })
        .mount(mock_server)
        .await;
}

/// Represents all repositories for an installation
/// Returns type for the `GET /installation/repositories` endpoint
#[derive(Serialize)]
struct GitHubRepositories {
    total_count: u64,
    repositories: Vec<GitHubRepository>,
}

#[derive(serde::Serialize, Clone)]
pub struct GitHubRepository {
    id: u64,
    name: String,
    url: Url,
    owner: GitHubUser,
}

impl<'a> From<&'a Repo> for GitHubRepository {
    fn from(repo: &'a Repo) -> Self {
        Self {
            id: 1000,
            name: repo.full_name().name().to_owned(),
            owner: repo.owner().clone().into(),
            url: format!("https://github.com/{}", repo.full_name())
                .parse()
                .unwrap(),
        }
    }
}

/// Represents a file in a GitHub repository
/// returns type for the `GET /repos/{owner}/{repo}/contents/{path}` endpoint
#[derive(Serialize)]
struct GitHubContent {
    name: String,
    path: String,
    sha: String,
    encoding: Option<String>,
    content: Option<String>,
    size: i64,
    url: String,
    r#type: String,
    #[serde(rename = "_links")]
    links: GitHubContentLinks,
}

impl GitHubContent {
    fn new(path: &str, content: &str) -> Self {
        let content = base64::prelude::BASE64_STANDARD.encode(content);
        let size = content.len() as i64;
        GitHubContent {
            name: path.to_string(),
            path: path.to_string(),
            sha: "test".to_string(),
            encoding: Some("base64".to_string()),
            content: Some(content),
            size,
            url: "https://test.com".to_string(),
            r#type: "file".to_string(),
            links: GitHubContentLinks {
                _self: "https://test.com".parse().unwrap(),
            },
        }
    }
}

#[derive(Serialize)]
struct GitHubContentLinks {
    #[serde(rename = "self")]
    _self: Url,
}

#[derive(Serialize)]
struct GitHubBranch {
    name: String,
    commit: GitHubCommitObject,
    protected: bool,
}

#[derive(Serialize)]
struct GitHubCommitObject {
    sha: String,
    url: Url,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
struct GitHubRef {
    #[serde(rename = "ref")]
    ref_field: String,
    node_id: String,
    url: Url,
    object: Object,
}

#[derive(Serialize)]
struct GitHubWorkflowJobs {
    total_count: u64,
    jobs: Vec<GitHubWorkflowJob>,
}

#[derive(Serialize)]
struct GitHubWorkflowJob {
    id: JobId,
    run_id: RunId,
    workflow_name: String,
    head_branch: String,
    run_url: Url,
    run_attempt: u32,

    node_id: String,
    head_sha: String,
    url: Url,
    html_url: Url,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    conclusion: Option<Conclusion>,
    created_at: DateTime<Utc>,
    started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    completed_at: Option<DateTime<Utc>>,
    name: String,
    steps: Vec<Step>,
    check_run_url: String,
    labels: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_group_id: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_group_name: Option<String>,
}

fn workflow_job_to_gh(job: &WorkflowJob, run_id: RunId) -> GitHubWorkflowJob {
    let WorkflowJob {
        id,
        name,
        status,
        logs: _,
    } = job;
    let (status, conclusion) = status_to_gh(*status);
    GitHubWorkflowJob {
        id: *id,
        run_id,
        workflow_name: "".to_string(),
        head_branch: "".to_string(),
        run_url: "https://test.com".parse().unwrap(),
        run_attempt: 0,
        node_id: "".to_string(),
        head_sha: "".to_string(),
        url: "https://test.com".parse().unwrap(),
        html_url: format!("https://github.com/job-logs/{id}").parse().unwrap(),
        status,
        conclusion,
        created_at: Default::default(),
        started_at: Default::default(),
        completed_at: None,
        name: name.to_string(),
        steps: vec![],
        check_run_url: "".to_string(),
        labels: vec![],
        runner_id: None,
        runner_name: None,
        runner_group_id: None,
        runner_group_name: None,
    }
}
