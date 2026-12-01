import { createApp } from "vue";
import "../../templates/base.css";
import Queue from "../src/Queue.vue";
import data from "./fixtures/queue.json";

createApp(Queue, { data: data as Data }).mount("#queue-app");
