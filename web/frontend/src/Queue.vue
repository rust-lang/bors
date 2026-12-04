<script setup lang="ts">
import {computed, onMounted, onUnmounted, ref} from "vue";
import PendingBuildsTable from "./components/PendingBuildsTable.vue";
import QueueTable from "./components/QueueTable.vue";
import RollupModal from "./components/RollupModal.vue";
import {formatDurationMs} from "./time";

const props = defineProps<{
  data: Data;
}>();

const nowMs = ref(Date.now());
let timerId: number | undefined;

const selectedPrNumbers = ref<number[]>([]);
const hoveredBuildPr = ref<number | null>(null);
const rollupModalOpen = ref(false);

const expectedFlushText = computed(() => {
  if (props.data.expected_remaining_duration_ms === null) {
    return null;
  }
  return formatDurationMs(props.data.expected_remaining_duration_ms);
});

const flushTitle = computed(() => {
  const avg = formatDurationMs(props.data.average_build_duration_ms);
  return (
    "Estimated duration to merge all current PRs in the queue, assuming that there are no build failures.\n\n" +
    `Average duration of recent auto builds: ${avg}`
  );
});

function openRollupModal() {
  if (props.data.oauth_client_id === null) {
    alert("Both CLIENT_ID and CLIENT_SECRET must be set to enabled OAuth.");
    return;
  }
  rollupModalOpen.value = true;
}

onMounted(() => {
  if (props.data.pending_builds.length > 0) {
    timerId = window.setInterval(() => {
      nowMs.value = Date.now();
    }, 1000);
  }
});

onUnmounted(() => {
  if (timerId !== undefined) {
    window.clearInterval(timerId);
  }
});
</script>

<template>
  <nav>
    <h1 class="queue-title">
      Bors queue -
      <a :href="data.repo_url" target="_blank">{{ data.repo_name }}</a>
    </h1>
    <div>
      <template v-if="data.ec2_configured">
        <a :href="`/ec2/${data.repo_owner}/${data.repo_name}`">EC2 instances</a>
        |
      </template>
      <a href="/help">Help</a>
    </div>
  </nav>

  <div v-if="data.tree_closed" class="tree-closed-banner" role="status">
    <!-- Icon from https://lucide.dev/icons/lock -->
    <svg
      class="tree-closed-icon"
      xmlns="http://www.w3.org/2000/svg"
      width="18"
      height="18"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <rect
        width="18"
        height="11"
        x="3"
        y="11"
        rx="2"
        ry="2"
        fill="currentColor"
      />
      <path d="M7 11V7a5 5 0 0 1 10 0v4" />
    </svg>
    <div class="tree-closed-text">
      <strong>
        <a :href="data.tree_closed.comment_source">Tree closed</a>
      </strong>
      for PRs below priority
      <strong>{{ data.tree_closed.priority }}</strong><template
        v-if="data.tree_closed.reason"
      >
        ({{ data.tree_closed.reason }})</template
      >.
    </div>
  </div>

  <div class="queue-summary">
    <button type="button" @click="openRollupModal">Create rollup</button>
    <p class="queue-stats">
      {{ data.stats.total_count }} total, {{ data.stats.in_queue_count }} in
      queue, {{ data.stats.failed_count }} failed
    </p>
    <template v-if="expectedFlushText !== null">
      <div class="separator">|</div>
      <p class="queue-flush" :title="flushTitle">
        Estimated time to flush queue: {{ expectedFlushText }}
      </p>
    </template>
  </div>

  <PendingBuildsTable
    :builds="data.pending_builds"
    :repo-url="data.repo_url"
    :average-build-duration-ms="data.average_build_duration_ms"
    :now-ms="nowMs"
    @hover-pr="hoveredBuildPr = $event"
  />

  <QueueTable
    :prs="data.prs"
    :pending-builds="data.pending_builds"
    :initial-selected-prs="data.selected_rollup_prs"
    :repo-url="data.repo_url"
    :tree-closed="data.tree_closed"
    :average-build-duration-ms="data.average_build_duration_ms"
    :now-ms="nowMs"
    :hovered-build-pr="hoveredBuildPr"
    :rustc-perf-note="data.rustc_perf_note"
    @selected-change="selectedPrNumbers = $event"
  />

  <RollupModal
    :open="rollupModalOpen"
    :selected-pr-numbers="selectedPrNumbers"
    :repo-name="data.repo_name"
    :repo-owner="data.repo_owner"
    :oauth-client-id="data.oauth_client_id"
    @close="rollupModalOpen = false"
  />
</template>

<style scoped>
nav {
  margin-bottom: 10px;
  display: flex;
  flex-direction: row;
  justify-content: space-between;
  align-items: center;
}

.queue-title {
  margin-bottom: 0;
}

.tree-closed-banner {
  position: sticky;
  top: 0;
  z-index: 10;
  display: flex;
  align-items: center;
  gap: 0.6rem;
  margin-bottom: 1rem;
  padding: 0.6rem 0.85rem;
  background-color: var(--color-treeclosed-bg);
  color: var(--color-treeclosed-fg);
  border: 1px solid var(--color-treeclosed-border);
  border-left: 4px solid var(--color-treeclosed-border);
  border-radius: var(--radius-sm);
  box-shadow: 0 2px 6px rgba(0, 0, 0, 0.08);
}

.tree-closed-icon {
  flex-shrink: 0;
}

.tree-closed-banner a {
  color: inherit;
  text-decoration: underline;
}

.queue-summary {
  margin-bottom: 1rem;
  display: flex;
  align-items: center;
}

.queue-stats {
  margin-left: 10px;
  margin-bottom: 0;
}

.separator {
  margin: 0 5px;
}

.queue-flush {
  margin-bottom: 0;
}
</style>
