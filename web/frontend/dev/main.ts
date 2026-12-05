import {createApp} from "vue";
import "../../templates/base.css";
import Queue from "../src/Queue.vue";

const borsUrl =
  import.meta.env.VITE_BORS_URL ?? "https://bors-prod.rust-lang.net";

// Reads the data that bors embeds into the server-rendered queue page.
async function fetchLiveData(repo: string): Promise<Data> {
  const url = `${borsUrl}/queue/${encodeURIComponent(repo)}`;
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(
      `${url} returned ${response.status} ${response.statusText}`,
    );
  }
  const html = new DOMParser().parseFromString(
    await response.text(),
    "text/html",
  );
  const json = html.getElementById("queue-data")?.textContent;
  if (!json) {
    throw new Error(`${url} contains no #queue-data element`);
  }
  return JSON.parse(json);
}

const repo = new URLSearchParams(location.search).get("repo") ?? "rust";
const container = document.getElementById("queue-app")!;
try {
  createApp(Queue, {data: await fetchLiveData(repo)}).mount(container);
} catch (error) {
  container.textContent = `Failed to load the queue data: ${error}`;
  throw error;
}
