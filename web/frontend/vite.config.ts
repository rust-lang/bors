import { defineConfig, loadEnv } from "vite";
import vue from "@vitejs/plugin-vue";

// `vite build` writes the bundle into `web/assets/vue`, which is embedded into
// the bors binary and served under `/assets/vue`. The dev server serves the
// standalone page from `index.html` at `/` instead.
// File names contain a content hash (e.g. `queue-<hash>.js`) for cache busting.
// The backend finds the current file by its `queue-` prefix and `.js` suffix
// (see `Assets::get_queue_asset` in `src/server/mod.rs`).
export default defineConfig(({ command, mode }) => ({
  plugins: [vue()],
  ...(command === "build" && { base: "/assets/vue/" }),
  ...(mode === "live" && {
    server: {
      proxy: {
        "/queue/": {
          target: loadEnv(mode, false, "BORS_").BORS_URL ?? "https://bors-prod.rust-lang.net",
          changeOrigin: true,
        },
      },
    },
  }),
  build: {
    outDir: "../assets/vue",
    emptyOutDir: true,
    rollupOptions: {
      input: {
        queue: "src/queue.ts",
      },
      output: {
        entryFileNames: "[name]-[hash].js",
        chunkFileNames: "[name]-[hash].js",
        assetFileNames: "[name]-[hash].[ext]",
      },
    },
  },
}));
