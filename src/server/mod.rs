use crate::bors::event::BorsEvent;
use crate::bors::{BuildKind, CommandPrefix, RepositoryState, format_help};
use crate::database::QueueStatus;
use crate::ec2::{Ec2Instance, Ec2InstanceStatus, get_aws_credentials, get_ec2_instances};
use crate::github::{GithubRepoName, PullRequestNumber, rollup};
use crate::server::cached::Cached;
use crate::templates::{
    EC2Template, HelpTemplate, HtmlTemplate, NotFoundTemplate, PendingBuild, PendingWorkflow,
    PullRequestStats, QueueData, QueueTemplate, RUSTC_PERF_NOTE, RepositoryView, TreeClosedInfo,
    build_pending_build_views, build_pr_views,
};
use crate::utils::sort_queue::sort_queue_prs;
use crate::{
    AppError, BorsContext, BorsGlobalEvent, BorsRepositoryEvent, OAuthClient, PgDbClient,
    WebhookSecret, bors, database,
};
use axum::extract::{FromRef, Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use axum_embed::ServeEmbed;
use chrono::Utc;
use http::{Method, Request, StatusCode};
use pulldown_cmark::Parser;
use rust_embed::Embed;
use serde::de::Error;
use serde::{Deserialize, Deserializer};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tower::ServiceBuilder;
use tower::limit::ConcurrencyLimitLayer;
use tower_http::CompressionLevel;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::Span;
use webhook::GitHubWebhook;

mod cached;
pub mod webhook;

/// How often to reload EC2 instance list from AWS.
const EC2_INSTANCE_RELOAD_DURATION: Duration = Duration::from_secs(60 * 2);

/// Shared server state for all axum handlers.
pub struct ServerState {
    repository_event_queue: mpsc::Sender<BorsRepositoryEvent>,
    global_event_queue: mpsc::Sender<BorsGlobalEvent>,
    webhook_secret: WebhookSecret,
    oauth: Option<OAuthClient>,
    ctx: Arc<BorsContext>,
    cache: ServerCache,
}

impl ServerState {
    pub fn new(
        repository_event_queue: mpsc::Sender<BorsRepositoryEvent>,
        global_event_queue: mpsc::Sender<BorsGlobalEvent>,
        webhook_secret: WebhookSecret,
        oauth: Option<OAuthClient>,
        ctx: Arc<BorsContext>,
    ) -> Self {
        Self {
            repository_event_queue,
            global_event_queue,
            webhook_secret,
            oauth,
            ctx,
            cache: ServerCache::default(),
        }
    }

    pub fn get_webhook_secret(&self) -> &WebhookSecret {
        &self.webhook_secret
    }

    pub fn get_cmd_prefix(&self) -> &CommandPrefix {
        self.ctx.parser.prefix()
    }

    pub fn get_web_url(&self) -> &str {
        self.ctx.get_web_url()
    }

    pub fn get_repo(&self, repo: &GithubRepoName) -> Option<Arc<RepositoryState>> {
        self.ctx.repositories.get(repo)
    }
}

impl FromRef<ServerStateRef> for Option<OAuthClient> {
    fn from_ref(state: &ServerStateRef) -> Self {
        state.0.oauth.clone()
    }
}

impl FromRef<ServerStateRef> for Arc<PgDbClient> {
    fn from_ref(state: &ServerStateRef) -> Self {
        state.0.ctx.db.clone()
    }
}

#[derive(Clone)]
pub struct ServerStateRef(pub Arc<ServerState>);

struct ServerCache {
    ec2_instances: Cached<Vec<Ec2Instance>>,
}

impl Default for ServerCache {
    fn default() -> Self {
        Self {
            ec2_instances: Cached::new(EC2_INSTANCE_RELOAD_DURATION),
        }
    }
}

#[derive(Embed, Clone)]
#[folder = "web/assets/"]
struct Assets;

impl Assets {
    /// Return the name of the built `queue-*` asset matching `extension`.
    /// When Vite builds the file, it includes a content hash, to break caches when the script
    /// changes.
    fn get_queue_asset(extension: &str) -> Option<String> {
        Self::iter().find_map(|path| {
            let path = std::path::Path::new(path.as_ref());
            let name = path.file_name().and_then(|f| f.to_str())?;
            if name.starts_with("queue-")
                && path.extension().and_then(|e| e.to_str()) == Some(extension)
            {
                Some(name.to_string())
            } else {
                None
            }
        })
    }
}

pub fn create_app(state: ServerState) -> Router {
    let compression_layer = CompressionLayer::new()
        .br(true)
        .gzip(true)
        // The production bors machine is relatively weak, prefer faster compression, rather than
        // minimum file sizes
        .quality(CompressionLevel::Fastest);
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(|request: &Request<_>| {
            tracing::debug_span!("request", "{} {}", request.method(), request.uri().path())
        })
        .on_request(())
        .on_body_chunk(())
        .on_eos(())
        .on_failure(())
        .on_response(
            |response: &http::Response<_>, latency: Duration, _span: &Span| {
                tracing::debug!(
                    "response: {} ({}ms)",
                    response.status().as_u16(),
                    latency.as_millis()
                )
            },
        );

    let serve_assets = ServeEmbed::<Assets>::new();

    // Allow CORS on the queue page so that the frontend can fetch data from the live page
    let cors = CorsLayer::new()
        .allow_methods([Method::GET])
        // Allow requests from any origin
        .allow_origin(tower_http::cors::Any);

    let api = create_api_router();
    Router::new()
        .route("/", get(index_handler))
        .route("/help", get(help_handler))
        .route(
            "/queue/{repo_name}",
            get(queue_handler).layer(
                ServiceBuilder::new()
                    .layer(compression_layer.clone())
                    .layer(cors),
            ),
        )
        .route(
            "/ec2/{repo_owner}/{repo_name}",
            get(ec2_handler).layer(compression_layer),
        )
        .route("/github", post(github_webhook_handler))
        .route("/health", get(health_handler))
        .route("/oauth/callback", get(rollup::oauth_callback_handler))
        .nest("/api", api)
        .nest_service("/assets", serve_assets)
        .layer(ConcurrencyLimitLayer::new(100))
        .layer(CatchPanicLayer::custom(handle_panic))
        .layer(trace_layer)
        .with_state(ServerStateRef(Arc::new(state)))
        .fallback(not_found_handler)
}

fn create_api_router() -> Router<ServerStateRef> {
    let router = Router::new();
    router.route("/queue/{repo_name}", get(api_merge_queue))
}

async fn api_merge_queue(
    Path(repo_name): Path<String>,
    State(db): State<Arc<PgDbClient>>,
) -> Result<impl IntoResponse, AppError> {
    let repo = match db.get_repository_by_name(&repo_name).await? {
        Some(repo) => repo,
        None => {
            return Ok((
                StatusCode::NOT_FOUND,
                Json(format!("Repository {repo_name} not found")),
            )
                .into_response());
        }
    };

    #[derive(serde::Serialize)]
    #[serde(rename_all = "kebab-case")]
    enum PullRequestStatus {
        Closed,
        Draft,
        Merged,
        Open,
    }

    #[derive(serde::Serialize)]
    #[serde(rename_all = "kebab-case")]
    pub enum BuildStatus {
        Pending,
        Success,
        Failure,
        Cancelled,
        Timeouted,
    }

    #[derive(serde::Serialize)]
    struct PullRequest {
        number: u64,
        title: String,
        author: String,
        status: PullRequestStatus,
        head_branch: String,
        base_branch: String,
        priority: Option<u64>,
        approver: Option<String>,
        try_build: Option<BuildStatus>,
        auto_build: Option<BuildStatus>,
    }

    fn convert_status(status: database::BuildStatus) -> BuildStatus {
        match status {
            database::BuildStatus::Pending => BuildStatus::Pending,
            database::BuildStatus::Success => BuildStatus::Success,
            database::BuildStatus::Failure => BuildStatus::Failure,
            database::BuildStatus::Cancelled => BuildStatus::Cancelled,
            database::BuildStatus::Timeouted => BuildStatus::Timeouted,
        }
    }

    let prs = db.get_nonclosed_pull_requests(&repo.name).await?;
    let prs = sort_queue_prs(prs);
    let prs = prs
        .into_iter()
        .map(|pr| {
            let approver = pr.approver().map(str::to_owned);
            PullRequest {
                number: pr.number.0,
                title: pr.title,
                author: pr.author,
                status: match pr.status {
                    bors::PullRequestStatus::Closed => PullRequestStatus::Closed,
                    bors::PullRequestStatus::Draft => PullRequestStatus::Draft,
                    bors::PullRequestStatus::Merged => PullRequestStatus::Merged,
                    bors::PullRequestStatus::Open => PullRequestStatus::Open,
                },
                head_branch: pr.head_branch,
                base_branch: pr.base_branch,
                priority: pr.priority.map(|p| p as u64),
                approver,
                try_build: pr.try_build.map(|b| convert_status(b.status)),
                auto_build: pr.auto_build.map(|b| convert_status(b.status)),
            }
        })
        .collect::<Vec<_>>();
    Ok(Json(prs).into_response())
}

fn handle_panic(_err: Box<dyn Any + Send + 'static>) -> Response {
    tracing::error!("Router panicked");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
}

async fn not_found_handler() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, HtmlTemplate(NotFoundTemplate {}))
}

async fn health_handler() -> impl IntoResponse {
    (StatusCode::OK, "")
}

async fn index_handler(State(ServerStateRef(state)): State<ServerStateRef>) -> impl IntoResponse {
    let repos_with_merge_queue = state
        .ctx
        .repositories
        .repositories()
        .into_iter()
        .filter(|r| r.config.load().merge_queue_enabled)
        .collect::<Vec<_>>();

    // If we manage exactly one repo with a merge queue, redirect to its queue page directly
    if let [repo] = repos_with_merge_queue.as_slice() {
        return Redirect::temporary(&format!("/queue/{}", repo.repository().name()))
            .into_response();
    };
    help_handler(State(ServerStateRef(state)))
        .await
        .into_response()
}

async fn help_handler(State(ServerStateRef(state)): State<ServerStateRef>) -> impl IntoResponse {
    let mut repos = Vec::with_capacity(state.ctx.repositories.repo_count());
    for repo in state.ctx.repositories.repository_names() {
        let Some(repo_db) = state.ctx.db.get_repository(&repo).await.ok().flatten() else {
            continue;
        };
        let Ok(repo) = state.ctx.get_repo(&repo) else {
            continue;
        };
        repos.push(RepositoryView {
            name: repo_db.name.name().to_string(),
            treeclosed: repo_db.tree_state.is_closed(),
            bors_merge_queue_enabled: repo.config.load().merge_queue_enabled,
        });
    }
    repos.sort_by(|a, b| a.name.cmp(&b.name));

    let help_md = format_help();
    let markdown = Parser::new(help_md);

    let mut help_html = String::new();
    pulldown_cmark::html::push_html(&mut help_html, markdown);

    HtmlTemplate(HelpTemplate {
        repos,
        help: help_html,
        cmd_prefix: state.get_cmd_prefix().as_ref().to_string(),
    })
}

#[derive(serde::Deserialize)]
pub struct QueueParams {
    #[serde(rename = "prs")]
    pull_requests: Option<PullRequestList>,
}

pub struct PullRequestList(Vec<u32>);

impl<'de> Deserialize<'de> for PullRequestList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let prs = <&str>::deserialize(deserializer)?;
        let prs = prs
            .split(",")
            .map(|pr| {
                pr.parse::<u32>()
                    .map_err(|e| D::Error::custom(e.to_string()))
            })
            .collect::<Result<Vec<u32>, D::Error>>()?;
        Ok(Self(prs))
    }
}

pub async fn queue_handler(
    Path(repo_name): Path<String>,
    State(db): State<Arc<PgDbClient>>,
    State(ServerStateRef(state)): State<ServerStateRef>,
    State(oauth): State<Option<OAuthClient>>,
    Query(params): Query<QueueParams>,
) -> Result<impl IntoResponse, AppError> {
    let repo = match db.get_repository_by_name(&repo_name).await? {
        Some(repo) => repo,
        None => {
            return Ok((
                StatusCode::NOT_FOUND,
                format!("Repository {repo_name} not found"),
            )
                .into_response());
        }
    };

    // Perform the queries concurrently to save a bit of time
    let (prs, rollups, last_ten_builds) = futures::future::join3(
        db.get_nonclosed_pull_requests(&repo.name),
        db.get_nonclosed_rollups(&repo.name),
        db.get_last_n_successful_auto_builds(&repo.name, 10),
    )
    .await;
    let prs = prs?;
    let rollups = rollups?;
    let last_ten_builds = last_ten_builds?;

    let prs = sort_queue_prs(prs);

    let pending_builds = {
        let builds = prs.iter().filter_map(|pr| match pr.queue_status() {
            QueueStatus::Pending(_, build) => Some((pr.number, build)),
            _ => None,
        });
        let mut pending = HashMap::new();
        for (pr, build_model) in builds {
            let workflow = db
                .get_workflows_for_build(build_model)
                .await?
                .into_iter()
                .next();
            let workflow = workflow.map(|workflow| {
                let jobs = state
                    .ctx
                    .get_job_cache()
                    .get_jobs(&repo.name, workflow.run_id.into());
                PendingWorkflow { workflow, jobs }
            });

            pending.insert(
                pr,
                PendingBuild {
                    build: build_model.clone(),
                    workflow,
                },
            );
        }
        pending
    };

    // We assume that there is at most one of these, so the order doesn't matter
    let pending_auto_workflow = pending_builds
        .values()
        .filter(|build| build.build.kind == BuildKind::Auto)
        .filter_map(|b| b.workflow.as_ref())
        .next();

    let average_build_duration = {
        let total_duration = last_ten_builds
            .iter()
            .filter_map(|build| build.duration)
            .map(|d| d.0)
            .sum::<Duration>();
        let count = last_ten_builds.len() as u32;
        if total_duration.is_zero() {
            // Default guess of 3 hours per build
            Duration::from_secs(3600 * 3)
        } else if count > 1 {
            total_duration / count
        } else {
            total_duration
        }
    };

    let mut in_queue_count = 0;
    let mut failed_count = 0;

    // PR number -> expected remaining duration
    let mut in_queue: HashMap<PullRequestNumber, Duration> = HashMap::new();
    for pr in &prs {
        let status = pr.queue_status();
        let (in_queue_inc, failed_inc) = match &status {
            QueueStatus::Approved(..) => (1, 0),
            QueueStatus::ReadyForMerge(..) => (1, 0),
            QueueStatus::Pending(..) => (1, 0),
            QueueStatus::Failed(..) => (0, 1),
            QueueStatus::TentativelyApproved(_)
            | QueueStatus::NotApproved
            | QueueStatus::NotOpen => (0, 0),
        };
        in_queue_count += in_queue_inc;
        failed_count += failed_inc;

        match &status {
            QueueStatus::Pending(_, _) => {
                // Try to guess already elapsed time of the pending workflow
                let elapsed = if let Some(workflow) = &pending_auto_workflow {
                    (Utc::now() - workflow.workflow.created_at)
                        .to_std()
                        .unwrap_or_default()
                } else {
                    Duration::ZERO
                };
                in_queue.insert(pr.number, average_build_duration.saturating_sub(elapsed));
            }
            // For an approved PR, assume that it will take the average auto build duration
            QueueStatus::Approved(_) => {
                in_queue.insert(pr.number, average_build_duration);
            }
            QueueStatus::Failed(_, _)
            | QueueStatus::ReadyForMerge(_, _)
            | QueueStatus::TentativelyApproved(_)
            | QueueStatus::NotOpen
            | QueueStatus::NotApproved => {}
        }
    }

    let mut expected_remaining_duration: Option<Duration> = None;

    // Rollup members whose rollup is in the queue, and thus its duration will be counted
    let rollup_members: HashSet<PullRequestNumber> = rollups
        .iter()
        .filter(|(rollup, _)| in_queue.contains_key(*rollup))
        .flat_map(|(_, member)| member)
        .copied()
        .collect();

    for (pr, remaining_duration) in in_queue {
        // For a rollup member, we will count its rollup instead
        if rollup_members.contains(&pr) {
            continue;
        }
        expected_remaining_duration =
            Some(expected_remaining_duration.unwrap_or_default() + remaining_duration);
    }

    let ec2_configured = state.ctx.get_ec2_ctx().is_some()
        && state
            .ctx
            .get_repo(&repo.name)
            .map(|r| r.config.load().ec2_runners.is_some())
            .unwrap_or(false);

    let data = QueueData {
        repo_name: repo.name.name().to_string(),
        repo_owner: repo.name.owner().to_string(),
        repo_url: format!("https://github.com/{}", repo.name),
        tree_closed: TreeClosedInfo::from_tree_state(repo.tree_state),
        ec2_configured,
        oauth_client_id: oauth
            .as_ref()
            .map(|client| client.config().client_id().to_string()),
        stats: PullRequestStats {
            total_count: prs.len(),
            in_queue_count,
            failed_count,
        },
        expected_remaining_duration_ms: expected_remaining_duration.map(|d| d.as_millis() as u64),
        average_build_duration_ms: average_build_duration.as_millis() as u64,
        selected_rollup_prs: params.pull_requests.map(|prs| prs.0).unwrap_or_default(),
        prs: build_pr_views(prs, &rollups),
        pending_builds: build_pending_build_views(pending_builds),
        rustc_perf_note: RUSTC_PERF_NOTE,
    };

    Ok(HtmlTemplate(QueueTemplate {
        queue_js_path: Assets::get_queue_asset("js").expect("queue.js file not found"),
        queue_css_path: Assets::get_queue_asset("css").expect("queue.css file not found"),
        data,
    })
    .into_response())
}

pub async fn ec2_handler(
    Path((repo_owner, repo_name)): Path<(String, String)>,
    State(ServerStateRef(state)): State<ServerStateRef>,
) -> Result<impl IntoResponse, AppError> {
    let Some(ec2_context) = state.ctx.get_ec2_ctx() else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            "EC2 context is not configured for this bors instance".to_string(),
        )
            .into_response());
    };

    let gh_repo_name = GithubRepoName::new(&repo_owner, &repo_name);
    let repo = match state.get_repo(&gh_repo_name) {
        Some(repo) => repo,
        None => {
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("Repository {gh_repo_name} not found"),
            )
                .into_response());
        }
    };
    let Some(ec2_config) = &repo.config.load().ec2_runners else {
        return Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Repository {gh_repo_name} does not have EC2 configured"),
        )
            .into_response());
    };

    let load_instances = async || {
        let creds = get_aws_credentials(ec2_context).await?;
        let instances = get_ec2_instances(&gh_repo_name, &creds, ec2_config).await?;
        anyhow::Ok(instances)
    };
    let cached = state.cache.ec2_instances.load(load_instances).await?;
    let mut instances = cached.value;
    instances.sort_by(|a, b| {
        // Sort by status first, then build kind, then started date
        let status = |instance: &Ec2Instance| match instance.status {
            Ec2InstanceStatus::Pending => 0,
            Ec2InstanceStatus::Running => 1,
            Ec2InstanceStatus::Stopping => 2,
            Ec2InstanceStatus::Stopped => 3,
            Ec2InstanceStatus::ShuttingDown => 4,
            Ec2InstanceStatus::Terminated => 5,
            _ => 6,
        };
        let build_kind = |instance: &Ec2Instance| match instance.build_kind {
            BuildKind::Auto => 0,
            BuildKind::Try => 1,
            BuildKind::UnrolledMember => 2,
        };

        status(a)
            .cmp(&status(b))
            .then_with(|| build_kind(a).cmp(&build_kind(b)))
            .then_with(|| a.started_at.cmp(&b.started_at))
    });

    Ok(HtmlTemplate(EC2Template {
        repo_name,
        repo_owner,
        repo_url: format!("https://github.com/{gh_repo_name}"),
        instances,
        loaded_at: cached.loaded_at,
    })
    .into_response())
}

/// Axum handler that receives a webhook and sends it to a webhook channel.
pub async fn github_webhook_handler(
    State(ServerStateRef(state)): State<ServerStateRef>,
    GitHubWebhook(event): GitHubWebhook,
) -> impl IntoResponse {
    match event {
        BorsEvent::Global(e) => match state.global_event_queue.send(e).await {
            Ok(_) => (StatusCode::OK, ""),
            Err(err) => {
                tracing::error!("Could not send webhook global event: {err:?}");
                (StatusCode::INTERNAL_SERVER_ERROR, "")
            }
        },
        BorsEvent::Repository(e) => match state.repository_event_queue.send(e).await {
            Ok(_) => (StatusCode::OK, ""),
            Err(err) => {
                tracing::error!("Could not send webhook repository event: {err:?}");
                (StatusCode::INTERNAL_SERVER_ERROR, "")
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use crate::tests::{ApiRequest, default_repo_name};
    use crate::tests::{BorsTester, run_test};

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn api_queue_page(pool: sqlx::PgPool) {
        run_test(pool, async |ctx: &mut BorsTester| {
            ctx.pr_ci_workflow(());
            ctx.approve(()).await?;
            let response = ctx
                .api_request(ApiRequest::get(&format!("/api/queue/{}", default_repo_name().name())))
                .await?
                .assert_ok()
                .into_body();
            insta::assert_snapshot!(response, @r#"[{"number":1,"title":"Title of PR 1","author":"default-user","status":"open","head_branch":"pr/1","base_branch":"main","priority":null,"approver":"reviewer","try_build":null,"auto_build":null}]"#);
            Ok(())
        })
            .await;
    }
}
