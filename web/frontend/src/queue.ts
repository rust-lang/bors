import {createApp} from "vue";
import Queue from "./Queue.vue";

const DATA_ID = "queue-data";
const APP_SELECTOR = "#queue-app";

// The following two environment variables are read at bundle build time.

// Should we load data from the production bors instance for rust-lang/rust?
const productionData = import.meta.env.BORS_DATA_PROD;

// Should we load data from the specified URL?
// Has priority over BORS_DATA_PROD.
const borsUrl =
  import.meta.env.BORS_DATA_URL ??
  (productionData !== undefined
    ? "https://bors.rust-lang.org/queue/rust"
    : undefined);

async function fetchLiveData(url: string): Promise<Data> {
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
  const json = html.getElementById(DATA_ID)?.textContent;
  if (!json) {
    throw new Error(`${url} contains no #queue-data element`);
  }
  return JSON.parse(json);
}

document.addEventListener("DOMContentLoaded", (_event) => {
  if (borsUrl !== undefined) {
    fetchLiveData(borsUrl).then((data) => {
      createApp(Queue, {data}).mount(APP_SELECTOR);
    });
  } else {
    const data: Data = JSON.parse(
      document.getElementById(DATA_ID)!.textContent,
    );
    createApp(Queue, {data}).mount(APP_SELECTOR);
  }
});
