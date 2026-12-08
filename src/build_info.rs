use crate::github::CommitSha;
use chrono::{DateTime, Utc};

pub struct BuildInfo {
    pub repository: String,
    pub commit_sha: CommitSha,
    pub build_time: DateTime<Utc>,
}

impl BuildInfo {
    pub fn get() -> Option<BuildInfo> {
        let repo = REPOSITORY?;
        let commit_sha = COMMIT_SHA?;
        let build_time = BUILD_TIME?;
        Some(Self {
            repository: repo.to_owned(),
            commit_sha: CommitSha(commit_sha.to_string()),
            build_time: DateTime::parse_from_rfc3339(build_time).ok()?.to_utc(),
        })
    }

    pub fn commit_url(&self) -> String {
        format!(
            "https://github.com/{}/commit/{}",
            self.repository, self.commit_sha
        )
    }
}

/// GitHub repository name where bors was built, such as `rust-lang/bors`.
const REPOSITORY: Option<&str> = option_env!("BORS_REPOSITORY");

/// Commit SHA under which bors was built.
const COMMIT_SHA: Option<&str> = option_env!("BORS_COMMIT_SHA");

/// Time at which bors was built.
const BUILD_TIME: Option<&str> = option_env!("BORS_BUILD_TIME");
