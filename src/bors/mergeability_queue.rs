//! # Mergeability checking
//! Having up-to-date information about mergeability is tricky. We want to balance several needs:
//! - Avoid ignoring a PR that seems to be unmergeable, but in reality could be merged.
//! - Recover from missed webhooks and bors being offline, so that we do not remember a PR in a
//!   certain mergeability state that is stale, without ever updating it again.
//! - Avoid race conditions that could send multiple "PR is unmergeable" comments per one switch
//!   from mergeable to unmergeable.
//! - Report PRs becoming unmergeable as quickly as possible, ideally with the precise PR that
//!   caused the merge conflict.
//! - Do not report PRs becoming unmergeable in case a user action on the PR has happened in-between
//!   the event that caused the unmergeability and the unmergeability notification being posted.
//! - Do all of the above without making too many unnecessary GitHub API calls.
//!
//! ## Desired properties
//! There are some desires properties and general rules that we want to uphold. Those are documented
//! below.
//!
//! ### Avoiding stale mergeability status
//! We want to ensure that if the mergeability of a PR becomes stale (which happens after a
//! commit being pushed to the PR or its base branch), we will eventually resolve its mergeability
//! from GH in the future. This should happen even if bors stops executing, misses some webhooks
//! or if GitHub has transient issues and it cannot return accurate mergeability even after N
//! attempts. Even if all else fails, the status should be updated at least if you send any bors
//! comment on the pull request. We explicitly do not want to force users to have to do something
//! like `@bors sync` or similar.
//!
//! ### Unapproving
//! We want to ensure that when we learn about a PR that **becomes** unmergeable, we will
//! unapprove it. Even though it could become mergeable again in the future even without a push to
//! that PR, that is quite rare, and unapproving the PR outright is a safer solution.
//!
//! ### Unmergeable PR notification
//! In some cases, when a PR becomes unmergeable, we want to notify its author by sending a comment
//! to the PR. We want to avoid notifying the same PR multiple times if it didn't become mergeable
//! since the last notification, and ideally we would like to also specify the PR which caused the
//! merge conflict (the "conflict source").
//!
//! We do not want to send these comments in response to user actions (e.g. a PR being pushed to),
//! but we still want to update the mergeability status in that case, if we know it from GitHub.
//!
//! ## Design
//! With all the important properties described, let's talk about how mergeability checking works
//! in bors.
//!
//! ### Mergeability queue
//! To reload the mergeability of PRs, we use a mergeability queue, which is implemented in this
//! module. Sadly, the mergeability status cannot be determined directly from GitHub, because it is
//! computed by a background job (see <https://docs.github.com/en/rest/guides/using-the-rest-api-to-interact-with-your-git-database>).
//! Instead, we have to poll GitHub repeatedly, which is what the queue does.
//!
//! When you add a PR to the mergeability queue, it will then immediately contact the GH API
//! (by GETing the PR from GitHub), which should start the GitHub background job. After that, the
//! PR will be checked in increasing intervals (after 5s, then after 10s, then after 15s, etc.),
//! until we either get a known mergeability status from GH or until we run out of retries.
//!
//! A PR can be added to the queue multiple times. If it was previously in the queue, nothing will
//! happen (even if you add it there e.g. with a different conflict source).
//!
//! ### Learning about mergeability changes
//! There are three main sources of events that can make bors realize that mergeability might
//! have changed:
//! A) When a commit is pushed to the base branch of a PR, we know that its mergeability status
//!    becomes stale. At this point, we also know the most recently merged PR, and we can provide
//!    precise information about it in the unmergeability notifications. When this happens, we
//!    put all non-closed PRs into the mergeability queue.
//! B) When the merge queue tries to merge a PR, it can receive an actual merge conflict when
//!    performing a merge or it can learn from the GitHub API that the PR is currently unmergeable.
//! C) When we receive a PR-related webhook (PR edited, assignees changed, commit pushed to a PR,
//!    comment sent to a PR) based on user action, the webhook contains information about the
//!    current mergeability status of the PR. In this case we try to update the mergeability status
//!    in the DB, but we do not send the notification, because it could lead to unnecessary spam
//!    (as the user is already doing something with the PR!).
//!
//! There is a particular set of notable race conditions that we document:
//! - **A1 followed by A2 before A1 ends**. In this case, the conflict source could be imprecise,
//!   because the mergeability queue might not correctly select the source between A1 and A2.
//!   This could probably be fixed by having a separate DB table that could remember multiple
//!   conflict sources per PR, but that seems overkill.
//!   So we explicitly do not care about this race condition. Two base branch pushes on
//!   rust-lang/rust happen very infrequently (usually not more often than once every 3 hours),
//!   while we expect the full mergeability check to finish within 5-10 minutes. Thus this should
//!   not occur ~ever.
//! - **A followed by a bors redeploy**. In this case, the conflict source could be forgotten, and
//!   we can only display a generic unmergeability message. It could be solved by the same approach
//!   as hinted above, but same as above, we do not care about this. If it happens, the notification
//!   will just not contain the conflict source.
//! - **A followed by C before A ends**. Assume that a commit is pushed to `main`, which triggers
//!   enqueuing of PR #1 into the mergeability queue. It can take several minutes before A finishes.
//!   If during that time PR #1 receives a webhook (it gets edited or receives a bors comment),
//!   we can do two things:
//!   1. Immediately send the conflict notification, if needed.
//!   2. Just update the mergeability status in the DB, but do not post the notification.
//!
//!   We do 2., with the assumption that if the user does something with the PR, they are already
//!   observing it, and they do not need to receive an additional notification. In particular,
//!   if we get a push to a base branch followed by A, and then a push to the PR, which causes a
//!   conflict, which happens before A finishes, then we do not want to spam the user with a
//!   notification.
//! - **A followed by B before A ends**. If the merge queue attempts to start an auto build for a
//!   pull request that is still being checked in the mergeability queue, the mergeability check
//!   could race. If the GitHub mergeability status is unknown, the merge queue will wait until the
//!   mergeability check finishes. If the mergeability status is known (and unmergeable), the merge
//!   queue will immediately unapprove the PR to remove it from the merge queue, and it will send
//!   the notification at the same time. If the PR was already enqueued in the mergeability check
//!   with a conflict source at the same time, it will take the conflict source from the
//!   mergeability queue, to avoid losing the conflict source.
//! - **B running before A**. Similar to the previous race condition. In this case, we will post the
//!   lower quality conflict notification, without the conflict source, as it has not been
//!   determined yet. We could fix this by enqueuing all PRs targeting the given base branch
//!   immediately after a PR being merged (as we expect bors to do all merges on the repository).
//!   However, it seems a bit dangerous, because if we start asking GitHub for mergeability
//!   "too soon", it could return stale data (in theory, this is untested!). If we only start
//!   checking after we receive the "base branch pushed" webhook, it seems to work fine so far.
//!
//! Some additional comments based on the above:
//! - We do not persist the conflict source in the DB, so it is best-effort. If bors is redeployed,
//!   any conflict sources in the mergeability queue are lost.
//! - We persist the "staleness" of mergeability, so that we can reload it in the future even after
//!   bors redeploys.
//! - If we cannot reload the mergeability for some reason, we will still update it after a PR
//!   webhook comes in, to have a way of staying up to date.
//!
//! All of that leads to the above design:
//! The mergeability state of a PR is stored in the DB in the following two columns:
//! - The `mergeable_state` column contains the last mergeability status known from GitHub
//!   (`mergeable`/`has_conflicts`/`unknown`).
//!   - The `unknown` variant is set for newly opened PRs, PRs receiving a push, etc.
//! - The `mergeable_state_is_stale` column is a boolean that specifies that `mergeable_state`
//!   might be out of date, and we should attempt to reload the mergeability status for the PR
//!   from GitHub.
//!   - In a previous design, we used to only remember `mergeable_state`. However, this meant that
//!     to mark a PR as being stale, we had to overwrite its last known mergeability status. This
//!     was causing race conditions when creating unmergeability comments, because we didn't store
//!     the previously known status in the DB, but only in memory. By storing the status in the DB
//!     separately from the staleness information, we can atomically read the previous mergeability
//!     state and replace it with a new one, and then send a notification only if the old state was
//!     `mergeable`.
//!
//! We say that a PR has *stale mergeability* if its `mergeable_state` column is `unknown` OR its
//! `mergeable_state_is_stale` column is `true`.
//!
//! ### Updating mergeability status
//! When we update the mergeable state in the merge/mergeability queue, we atomically swap the new
//! state with the old in the DB, and clear the stale flag. Then, if the new state is unmergeable,
//! and the old was mergeable, we send the notification. This ensures that we do not send the
//! notification twice without the state switching to the mergeable state in the meantime.
//!
//! When we update the mergeable state in response to user actions (PR pushed to, PR comment, etc.),
//! we update `mergeable_state` directly, to avoid posting a notification.
//!
//! ### Reloading mergeability
//! When bors starts, and periodically every N minutes, it will try to reload the mergeability of
//! PRs that have stale mergeability, and just to be sure also of all approved PRs, as the
//! mergeability status is important for merge queue sorting.
//!
//! ### Unapproving
//! Whenever we can, we mark PRs that become unmergeable as unapproved. However, we might not always
//! observe all switches to the unmergeable status. So the merge queue also has to assume the rare
//! possibility of an approved PR that is unmergeable.

use super::{BorsContext, PullRequestStatus, RepositoryState};
use crate::PgDbClient;
use crate::bors::comment::merge_conflict_comment;
use crate::bors::handlers::unapprove_pr;
use crate::bors::labels::handle_label_trigger;
use crate::database::{MergeableState, OctocrabMergeableState, PullRequestModel};
use crate::github::{
    GithubRepoName, LabelTrigger, PullRequest, PullRequestInfo, PullRequestNumber,
};
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing::{Instrument, debug_span};

/// Base delay before two mergeability check attempts.
#[cfg(not(test))]
const BASE_DELAY: Duration = Duration::from_secs(5);

#[cfg(test)]
const BASE_DELAY: Duration = Duration::from_millis(500);

/// Max number of single PR mergeable check retries before giving up.
const MAX_RETRIES: u32 = 5;

/// Max number of batched mergeable check retries before giving up.
const BATCH_MAX_RETRIES: u32 = 10;

#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct MergeabilityCheckPriority(u32);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PullRequestData {
    repo: GithubRepoName,
    pr_number: PullRequestNumber,
}

impl std::fmt::Display for PullRequestData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/#{}", self.repo, self.pr_number)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PullRequestToCheck {
    pull_request: PullRequestData,
    /// Which attempt to check mergeability are we processing?
    attempt: u32,
    /// Priority of the item. Higher priority items are handled before lower priority items.
    /// Notably, even if a higher priority item has an expiration set, and a lower priority item
    /// doesn't, the higher priority item will be handled first, if it's expiration has elapsed.
    priority: MergeabilityCheckPriority,
    /// Merged pull request that *might* have caused a merge conflict for this PR.
    conflict_source: Option<PullRequestNumber>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRequestBatchToCheck {
    repo: GithubRepoName,
    base_branch: String,
    /// Which attempt to check mergeability are we processing?
    attempt: u32,
    /// Merged pull request that *might* have caused a merge conflict for this PR.
    conflict_source: Option<PullRequestNumber>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeabilityCheckEntry {
    Single(PullRequestToCheck),
    Batch(PullRequestBatchToCheck),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueueItem {
    entry: MergeabilityCheckEntry,
    /// When to process item (None = immediate is ordered before Some).
    expiration: Option<Instant>,
}

impl PartialOrd for QueueItem {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueueItem {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Order shutdowns after all other kinds of messages
        let (
            QueueItem {
                entry: entry1,
                expiration: expire1,
            },
            QueueItem {
                entry: entry2,
                expiration: expire2,
            },
        ) = (self, other);
        {
            // Note: we don't order by priority, because items with a different priority should
            // be in different queues altogether. Let's check that here
            // TODO: uncomment this
            // assert_eq!(entry1.priority, entry2.priority);

            // Order by expiration => None before Some
            expire1.cmp(expire2).then_with(|| match (entry1, entry2) {
                // Prioritize batches
                (MergeabilityCheckEntry::Batch(_), MergeabilityCheckEntry::Single(_)) => {
                    Ordering::Less
                }
                (MergeabilityCheckEntry::Single(_), MergeabilityCheckEntry::Batch(_)) => {
                    Ordering::Greater
                }
                // For batches...
                (MergeabilityCheckEntry::Batch(batch1), MergeabilityCheckEntry::Batch(batch2)) =>
                // Order by base branch
                {
                    batch1.base_branch.cmp(&batch2.base_branch)
                }
                // For single PRs...
                (MergeabilityCheckEntry::Single(pr1), MergeabilityCheckEntry::Single(pr2)) =>
                // Order by PR number
                {
                    pr1.pull_request
                        .cmp(&pr2.pull_request)
                        // And finally by attempt
                        .then_with(|| pr1.attempt.cmp(&pr2.attempt))
                }
            })
        }
    }
}

struct SharedInner {
    /// List of queues ordered by priority.
    /// Reversed is used to create a min-heap (return items that expire the soonest).
    queues: Mutex<BTreeMap<MergeabilityCheckPriority, BinaryHeap<Reverse<QueueItem>>>>,
    notify: Notify,
    shutdown_requested: AtomicBool,
}

#[derive(Clone)]
pub struct MergeabilityQueueSender {
    inner: Arc<SharedInner>,
}

pub struct MergeabilityQueueReceiver {
    inner: Arc<SharedInner>,
}

pub fn create_mergeability_queue() -> (MergeabilityQueueSender, MergeabilityQueueReceiver) {
    let shared = Arc::new(SharedInner {
        queues: Mutex::new(BTreeMap::new()),
        notify: Notify::new(),
        shutdown_requested: AtomicBool::new(false),
    });

    (
        MergeabilityQueueSender {
            inner: shared.clone(),
        },
        MergeabilityQueueReceiver { inner: shared },
    )
}

impl MergeabilityQueueSender {
    /// Return the size of the mergeability queue.
    #[cfg(test)]
    pub fn queue_size(&self) -> usize {
        self.inner
            .queues
            .lock()
            .unwrap()
            .values()
            .map(|q| q.len())
            .sum::<usize>()
    }

    /// Return the PRs currently in the mergeability queue.
    #[cfg(test)]
    pub fn get_queue_entries(&self) -> Vec<MergeabilityCheckEntry> {
        self.inner
            .queues
            .lock()
            .unwrap()
            .values()
            .flat_map(|q| {
                let mut queue = q.clone();
                let mut items = vec![];
                while let Some(item) = queue.pop() {
                    items.push(item.0.entry);
                }
                items
            })
            .collect()
    }

    /// Shutdown the mergeability queue.
    #[cfg(test)]
    pub fn shutdown(&self) {
        // Store shutdown flag
        self.inner
            .shutdown_requested
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // and wake the receiver for immediate processing.
        self.inner.notify.notify_one();
    }

    /// Enqueues the given PR for a mergeability check.
    /// It will be repeatedly fetched in the background from the GH API, until we can figure out
    /// its mergeability status.
    ///
    /// If the PR is already in the queue, it will stay there.
    /// Notably, its conflict source will *not* get overridden by `None` if it was set before.
    pub fn enqueue_pr(&self, model: &PullRequestModel, conflict_source: Option<PullRequestNumber>) {
        // Prioritize approved PRs, so that they are checked first.
        // Those are the most important to check, because after a merge of some other PR, they
        // might be kicked out of the merge queue if they are no longer mergeable.
        let priority = if model.is_fully_approved() { 1 } else { 0 };
        self.enqueue(
            &model.repository,
            model.number,
            MergeabilityCheckPriority(priority),
            conflict_source,
        );
    }

    /// Enqueues a batch for mergeability checking of PRs based on the given base branch.
    /// The PRs will be repeatedly fetched in the background from the GH API, until we can figure out
    /// every PR's mergeability status.
    ///
    /// If a batch for the given base branch already exists, it will stay there.
    /// Notably, its conflict source will *not* get overridden by `None` if it was set before.
    pub fn enqueue_batch(
        &self,
        repo: &GithubRepoName,
        base_branch: &str,
        conflict_source: Option<PullRequestNumber>,
    ) {
        self.insert_pr_item(
            MergeabilityCheckEntry::Batch(PullRequestBatchToCheck {
                repo: repo.clone(),
                base_branch: base_branch.to_owned(),
                attempt: 1,
                conflict_source,
            }),
            None,
        );
    }

    /// Try to return an existing conflict source for the given PR.
    pub fn get_conflict_source(&self, model: &PullRequestModel) -> Option<PullRequestNumber> {
        let pr_data = PullRequestData {
            repo: model.repository.clone(),
            pr_number: model.number,
        };
        let queues = self.inner.queues.lock().unwrap();
        queues
            .values()
            .flat_map(|queue| queue.iter())
            .find_map(|entry| match &entry.0.entry {
                MergeabilityCheckEntry::Single(pr) => {
                    (pr.pull_request == pr_data).then_some(pr.conflict_source)
                }
                MergeabilityCheckEntry::Batch(batch) => (batch.repo == pr_data.repo
                    && batch.base_branch == model.base_branch)
                    .then_some(batch.conflict_source),
            })
            .flatten()
    }

    pub fn enqueue(
        &self,
        repo: &GithubRepoName,
        number: PullRequestNumber,
        priority: MergeabilityCheckPriority,
        conflict_source: Option<PullRequestNumber>,
    ) {
        self.insert_pr_item(
            MergeabilityCheckEntry::Single(PullRequestToCheck {
                pull_request: PullRequestData {
                    pr_number: number,
                    repo: repo.clone(),
                },
                attempt: 1,
                priority,
                conflict_source,
            }),
            None,
        );
    }

    fn enqueue_retry(&self, pr_item: MergeabilityCheckEntry) {
        let attempt = match pr_item {
            MergeabilityCheckEntry::Single(PullRequestToCheck { attempt, .. }) => attempt,
            MergeabilityCheckEntry::Batch(PullRequestBatchToCheck { attempt, .. }) => attempt,
        };

        // First attempt = BASE_DELAY
        // Second attempt = BASE_DELAY * 2
        // Third attempt = BASE_DELAY * 3
        // etc.
        let delay = BASE_DELAY * attempt;
        let expiration = Some(Instant::now() + delay);
        let next_attempt = attempt + 1;

        let updated_item = match pr_item {
            MergeabilityCheckEntry::Single(pr) => {
                MergeabilityCheckEntry::Single(PullRequestToCheck {
                    attempt: next_attempt,
                    ..pr
                })
            }
            MergeabilityCheckEntry::Batch(batch) => {
                MergeabilityCheckEntry::Batch(PullRequestBatchToCheck {
                    attempt: next_attempt,
                    ..batch
                })
            }
        };

        self.insert_pr_item(updated_item, expiration)
    }

    fn insert_pr_item(&self, item: MergeabilityCheckEntry, expiration: Option<Instant>) {
        let mut queues = self.inner.queues.lock().unwrap();

        // Make sure that we don't ever put the same entry twice into the queues
        // This might seem a bit inefficient, but linearly iterating through e.g. 1000 PRs should
        // be fine.
        // We could maybe reset the attempt counter of the entry if it's "refreshed" from the outside,
        // but that would require using e.g. Cell to mutate the attempt counter through &, which
        // doesn't seem necessary at the moment.
        if queues.values().flat_map(|queue| queue.iter()).any(|entry| {
            match (&entry.0.entry, &item) {
                (
                    MergeabilityCheckEntry::Single(entry_pr),
                    MergeabilityCheckEntry::Single(item_pr),
                ) => entry_pr.pull_request == item_pr.pull_request,
                (
                    MergeabilityCheckEntry::Batch(entry_batch),
                    MergeabilityCheckEntry::Batch(item_batch),
                ) => {
                    entry_batch.repo == item_batch.repo
                        && entry_batch.base_branch == item_batch.base_branch
                }
                _ => false,
            }
        }) {
            return;
        }

        let queue = queues
            .entry(match &item {
                MergeabilityCheckEntry::Batch(_) => MergeabilityCheckPriority(0),
                MergeabilityCheckEntry::Single(pr) => pr.priority,
            })
            .or_default();

        // Notify when:
        // 1. The current item expires sooner than the head of the queue or has higher
        // priority than it.
        let has_earlier_expiration =
            queue
                .peek()
                .is_some_and(|head| match (expiration, head.0.expiration) {
                    (Some(new_exp), Some(head_exp)) => new_exp < head_exp,
                    _ => false,
                });
        // 2. The queue was empty before insertion (reader might be waiting)
        let should_notify = queue.is_empty() || expiration.is_none() || has_earlier_expiration;

        queue.push(Reverse(QueueItem {
            expiration,
            entry: item,
        }));

        if should_notify {
            self.inner.notify.notify_one();
        }
    }
}

impl MergeabilityQueueReceiver {
    /// Get the next item from the queue.
    pub async fn dequeue(&self) -> Option<(MergeabilityCheckEntry, MergeabilityQueueSender)> {
        loop {
            match self.peek_inner() {
                // Shutdown signal
                Ok(None) => break None,
                // Item is ready.
                Ok(Some(QueueItem {
                    entry,
                    expiration: _,
                })) => {
                    break Some((
                        entry,
                        MergeabilityQueueSender {
                            inner: self.inner.clone(),
                        },
                    ));
                }
                // Item exists but is not ready, wait until then or until notified of a higher
                // priority item.
                Err(Some(duration)) => {
                    let _ = timeout(duration, self.inner.notify.notified()).await;
                }
                // Queue is empty, wait until notified of a new item.
                Err(None) => {
                    self.inner.notify.notified().await;
                }
            }
        }
    }

    /// Try to remove an item from the mergeability queue that should be processed next.
    /// If no item should be processed at this time, returns an optional duration before the next
    /// item should be available.
    /// This duration is not known if the queue is empty.
    fn peek_inner(&self) -> Result<Option<QueueItem>, Option<Duration>> {
        let now = Instant::now();
        let mut queues = self.inner.queues.lock().unwrap();

        // Shutdown requested, report end if we have no more items to process
        if self
            .inner
            .shutdown_requested
            .load(std::sync::atomic::Ordering::SeqCst)
            && queues.iter().all(|(_, q)| q.is_empty())
        {
            return Ok(None);
        }

        let mut sleep_time = None;

        // Iterate queues from highest priority to lowest, trying to find an item to be dequeued
        for (_, queue) in queues.iter_mut().rev() {
            match queue.peek() {
                // Immediate item, ready for processing.
                Some(Reverse(QueueItem {
                    expiration: None,
                    entry: _,
                })) => {
                    let item = queue.pop().unwrap().0;
                    return Ok(Some(item));
                }
                // Expiration has passed, ready for processing.
                Some(Reverse(QueueItem {
                    expiration: Some(expiration),
                    ..
                })) if *expiration <= now => {
                    let item = queue.pop().unwrap().0;
                    return Ok(Some(item));
                }
                // Scheduled for the future, wait until it's ready.
                Some(Reverse(QueueItem {
                    expiration: Some(expiration),
                    ..
                })) => {
                    let wait_time = *expiration - now;
                    sleep_time = match sleep_time {
                        None => Some(wait_time),
                        Some(t) => Some(t.min(wait_time)),
                    };
                }
                // Empty queue, move on to the next one.
                None => {}
            }
        }
        match sleep_time {
            Some(time) => {
                // Some queues are waiting, report sleep time
                Err(Some(time))
            }
            None => {
                // All queues are empty
                Err(None)
            }
        }
    }
}

pub async fn check_mergeability(
    ctx: Arc<BorsContext>,
    mq_tx: MergeabilityQueueSender,
    mq_item: MergeabilityCheckEntry,
) -> anyhow::Result<()> {
    match mq_item {
        MergeabilityCheckEntry::Single(PullRequestToCheck {
            ref pull_request,
            ref attempt,
            conflict_source,
            ..
        }) => {
            if *attempt >= MAX_RETRIES {
                tracing::warn!("Exceeded max mergeable state attempts for PR: {pull_request}");
                return Ok(());
            }

            let repo_state = ctx.get_repo(&pull_request.repo)?;

            // Load the PR from GitHub.
            // - If the PR's mergeability is unknown, and the GH background job hasn't been started yet,
            //   this PR fetch will trigger its start.
            // - If the PR mergeability is known, we will be able to read it and update it in the DB.
            let fetched_pr = repo_state
                .client
                .get_pull_request(pull_request.pr_number)
                .await?;

            // We don't know the mergeability state yet. Retry the PR after some delay
            if fetched_pr.mergeable_state == OctocrabMergeableState::Unknown {
                match &fetched_pr.status {
                    PullRequestStatus::Open | PullRequestStatus::Draft => {
                        tracing::info!(
                            "Mergeability status of #{} is unknown, scheduling retry.",
                            fetched_pr.number
                        );
                        mq_tx.enqueue_retry(mq_item);
                    }
                    PullRequestStatus::Closed | PullRequestStatus::Merged => {
                        tracing::info!(
                            "Mergeability status of #{} is unknown, but pull request is no longer open.",
                            fetched_pr.number
                        );
                    }
                }

                return Ok(());
            } else if let Some(db_pr) = ctx
                .db
                .get_pull_request(repo_state.repository(), fetched_pr.number)
                .await?
            {
                update_pr_with_known_mergeability(
                    &repo_state,
                    &ctx.db,
                    &fetched_pr.into(),
                    &db_pr,
                    conflict_source,
                )
                .await?;
            } else {
                tracing::warn!("Cannot find DB pull request for {fetched_pr:?}");
            }

            Ok(())
        }
        MergeabilityCheckEntry::Batch(PullRequestBatchToCheck {
            ref repo,
            ref base_branch,
            attempt,
            conflict_source,
        }) => {
            let start = Instant::now();
            tracing::info!(
                "Starting mergeability check for batch in repo {repo} with base branch: {base_branch}"
            );

            if attempt >= BATCH_MAX_RETRIES {
                tracing::warn!(
                    "Exceeded max mergeable state attempts for batch in repo {repo} with base branch: {base_branch}"
                );
                return Ok(());
            }

            let repo_state = ctx.get_repo(repo)?;

            let fetched_prs = repo_state
                .client
                .get_pull_requests_by_base_branch(base_branch)
                .await?;
            let mut unknown_prs = Vec::new();

            for pr in &fetched_prs {
                if pr.mergeable_state == OctocrabMergeableState::Unknown {
                    match pr.status {
                        PullRequestStatus::Open | PullRequestStatus::Draft => {
                            tracing::info!("Mergeability status of #{} is unknown.", pr.number);
                            unknown_prs.push(pr);
                        }
                        PullRequestStatus::Closed | PullRequestStatus::Merged => {
                            tracing::info!(
                                "Mergeability status of #{} is unknown, but pull request is no longer open.",
                                pr.number
                            );
                        }
                    }
                } else if let Some(db_pr) = ctx
                    .db
                    .get_pull_request(repo_state.repository(), pr.number)
                    .await?
                {
                    let span = debug_span!(
                        "Update PR with known mergeability",
                        "{}#{}",
                        repo,
                        pr.number,
                    );
                    update_pr_with_known_mergeability(
                        &repo_state,
                        &ctx.db,
                        pr,
                        &db_pr,
                        conflict_source,
                    )
                    .instrument(span)
                    .await?;
                } else {
                    let pr_number = pr.number;
                    tracing::warn!("Cannot find DB pull request for {repo}#{pr_number}");
                }
            }

            // With the GraphQL endpoint, we cannot easily load only the unknown PRs.
            // If there is only a few PRs left, just load them one by one.
            // Otherwise reload all PRs next time.
            if unknown_prs.len() > 20 {
                mq_tx.enqueue_retry(mq_item.clone());
            } else {
                for pr in unknown_prs {
                    mq_tx.enqueue_retry(MergeabilityCheckEntry::Single(PullRequestToCheck {
                        pull_request: PullRequestData {
                            repo: repo.clone(),
                            pr_number: pr.number,
                        },
                        priority: MergeabilityCheckPriority(0),
                        attempt,
                        conflict_source,
                    }));
                }
            }

            tracing::info!(
                "Finished mergeability check for batch in repo {repo} with base branch: {base_branch} in {:.3}s",
                start.elapsed().as_secs_f64()
            );

            Ok(())
        }
    }
}

/// This method should be called once we learn about the mergeability status of a PR from GitHub
/// (or through other means).
///
/// If needed, it will update the mergeability status in the DB and unapprove the PR and send a
/// PR comment if the PR became unmergeable.
///
/// Should ONLY be called when the mergeability status from GitHub is known.
#[tracing::instrument(skip_all)]
pub async fn update_pr_with_known_mergeability(
    repo: &RepositoryState,
    db: &PgDbClient,
    gh_pr: &PullRequestInfo,
    db_pr: &PullRequestModel,
    conflict_source: Option<PullRequestNumber>,
) -> anyhow::Result<()> {
    let new_mergeable_state = MergeableState::from(gh_pr.mergeable_state.clone());
    assert_ne!(new_mergeable_state, MergeableState::Unknown);

    tracing::debug!(
        "Updating mergeability of {}#{} (DB: {:?}, GH: {new_mergeable_state:?})",
        repo.repository(),
        gh_pr.number,
        db_pr.mergeable_status(),
    );

    // Unapprove PR if needed
    let unapproved_sha = if let MergeableState::HasConflicts = new_mergeable_state
        && let Some(sha) = db_pr.approved_sha()
    {
        unapprove_pr(repo, db, db_pr, gh_pr).await?;
        Some(sha)
    } else {
        None
    };

    // We update what is in the DB.
    // Note that we do this even if the DB state already matched what comes from GitHub, to
    // possibly clear the "mergeable_is_stale" flag.
    let previous_mergeable_state = db
        .set_pr_mergeable_state(repo.repository(), db_pr.number, new_mergeable_state.clone())
        .await?;

    if !repo.config.load().report_merge_conflicts {
        tracing::debug!("Reporting merge conflicts is disabled, not doing anything further");
        return Ok(());
    }
    tracing::debug!(
        "Previous mergeability status: {previous_mergeable_state:?}, new status: {new_mergeable_state:?}"
    );

    if new_mergeable_state == MergeableState::HasConflicts
        && previous_mergeable_state == MergeableState::Mergeable
    {
        handle_label_trigger(repo, gh_pr, LabelTrigger::Conflict).await?;
        repo.client
            .post_comment(
                db_pr.number,
                merge_conflict_comment(db_pr, &gh_pr.base_sha, conflict_source, unapproved_sha),
                db,
            )
            .await?;
    }

    Ok(())
}

/// This function should be called when we receive a webhook event **based on user action**, which
/// contains the latest GitHub PR information.
/// Since the webhook reacts to user action, we should not enqueue the PR
pub async fn set_pr_mergeability_based_on_user_action(
    db: &PgDbClient,
    gh_pr: &PullRequest,
    db_pr: &PullRequestModel,
    sender: &MergeabilityQueueSender,
) -> anyhow::Result<()> {
    let mergeable_state = MergeableState::from(gh_pr.mergeable_state.clone());

    let span = tracing::debug_span!(
        "mergeability_user_action",
        "{}#{}",
        db_pr.repository,
        db_pr.number
    );

    // If the status is unknown or it is different than what is in the DB, we enqueue the PR
    if mergeable_state == MergeableState::Unknown {
        // Eagerly update the last known state in the DB. This will essentially avoid posting the
        // conflict notification, because the last state will be unknown.
        db.set_pr_mergeable_state(&db_pr.repository, db_pr.number, mergeable_state)
            .instrument(span)
            .await?;
        sender.enqueue_pr(db_pr, None);
    } else if mergeable_state != db_pr.mergeable_status() {
        span.in_scope(|| {
            tracing::debug!(
            "Encountered mergeability status staleness in response to user action. New state: {mergeable_state:?}, old state: {:?}, approved: {}",
                db_pr.mergeable_status(),
                db_pr.is_fully_approved()
            );
        });

        // If the status is unknown, we assume that the PR will be refreshed soon by some other
        // means, and we do not do anything here
        if db_pr.mergeable_status() != MergeableState::Unknown {
            // If it is not unknown, we assume that for some reason this PR has not been updated
            // properly in the DB. We will thus force update the state here, without sending a
            // notification, and without unapproving the PR.
            db.set_pr_mergeable_state(&db_pr.repository, db_pr.number, mergeable_state)
                .instrument(span)
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::bors::mergeability_queue::{
        BASE_DELAY, MergeabilityCheckEntry, MergeabilityCheckPriority, MergeabilityQueueSender,
        PullRequestData, PullRequestToCheck, create_mergeability_queue,
    };
    use crate::github::{GithubRepoName, PullRequestNumber};
    use crate::tests::default_repo_name;

    #[tokio::test]
    async fn order_by_pr_number() {
        let (tx, rx) = create_mergeability_queue();
        item(3).enqueue(&tx);
        item(1).enqueue(&tx);
        item(2).enqueue(&tx);

        for expected in [1, 2, 3] {
            let MergeabilityCheckEntry::Single(pr) = rx.dequeue().await.unwrap().0 else {
                unreachable!()
            };
            assert_eq!(pr.pull_request.pr_number.0, expected);
        }
    }

    #[tokio::test]
    async fn immediate_before_delayed() {
        let (tx, rx) = create_mergeability_queue();
        item(10).enqueue_retry(&tx, 1);
        item(2).enqueue(&tx);

        for expected in [2, 10] {
            let MergeabilityCheckEntry::Single(pr) = rx.dequeue().await.unwrap().0 else {
                unreachable!()
            };
            assert_eq!(pr.pull_request.pr_number.0, expected);
        }
    }

    #[tokio::test]
    async fn deduplicate_duplicated_pr() {
        let (tx, rx) = create_mergeability_queue();
        // Make sure that we don't handle the same PR multiple times
        item(5).enqueue(&tx);
        item(5).enqueue(&tx);
        item(5).enqueue_retry(&tx, 1);

        rx.dequeue().await.unwrap();
        let res = tokio::time::timeout(BASE_DELAY * 2, rx.dequeue()).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn deduplicate_duplicated_pr_across_priorities() {
        let (tx, rx) = create_mergeability_queue();
        // Make sure that we don't handle the same PR multiple times
        item(5).enqueue(&tx);
        item(5).priority(2).enqueue(&tx);
        item(5).enqueue_retry(&tx, 1);

        rx.dequeue().await.unwrap();
        let res = tokio::time::timeout(BASE_DELAY * 2, rx.dequeue()).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn order_by_priority() {
        let (tx, rx) = create_mergeability_queue();
        item(3).priority(1).enqueue(&tx);
        item(1).enqueue(&tx);

        for expected in [3, 1] {
            let MergeabilityCheckEntry::Single(pr) = rx.dequeue().await.unwrap().0 else {
                unreachable!()
            };
            assert_eq!(pr.pull_request.pr_number.0, expected);
        }
    }

    #[tokio::test]
    async fn order_by_priority_expiration() {
        let (tx, rx) = create_mergeability_queue();
        item(3).priority(1).enqueue_retry(&tx, 1);
        item(1).enqueue(&tx);
        item(2).enqueue(&tx);

        let MergeabilityCheckEntry::Single(pr) = rx.dequeue().await.unwrap().0 else {
            unreachable!()
        };
        assert_eq!(pr.pull_request.pr_number.0, 1);

        // Wait for the higher priority item to have expiration set
        tokio::time::sleep(BASE_DELAY * 2).await;

        // And check that it is returned before the immediate item with lower priority
        for expected in [3, 2] {
            let MergeabilityCheckEntry::Single(pr) = rx.dequeue().await.unwrap().0 else {
                unreachable!()
            };
            assert_eq!(pr.pull_request.pr_number.0, expected);
        }
    }

    fn item(pr: u64) -> ItemToCheck {
        ItemToCheck::default().pr(pr)
    }

    struct ItemToCheck {
        repo: GithubRepoName,
        number: PullRequestNumber,
        priority: MergeabilityCheckPriority,
    }

    impl ItemToCheck {
        fn pr(mut self, number: u64) -> Self {
            self.number = PullRequestNumber(number);
            self
        }
        fn priority(mut self, priority: u32) -> Self {
            self.priority = MergeabilityCheckPriority(priority);
            self
        }

        fn enqueue(&self, tx: &MergeabilityQueueSender) {
            tx.enqueue(&self.repo, self.number, self.priority, None);
        }

        fn enqueue_retry(&self, tx: &MergeabilityQueueSender, attempt: u32) {
            tx.enqueue_retry(MergeabilityCheckEntry::Single(PullRequestToCheck {
                pull_request: PullRequestData {
                    repo: self.repo.clone(),
                    pr_number: self.number,
                },
                attempt,
                priority: self.priority,
                conflict_source: None,
            }));
        }
    }

    impl Default for ItemToCheck {
        fn default() -> Self {
            Self {
                repo: default_repo_name(),
                number: PullRequestNumber(1),
                priority: MergeabilityCheckPriority::default(),
            }
        }
    }
}
