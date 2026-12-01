# bors Vue frontend

Vue is currently used on the queue page.

Vite is used to bundle the Vue code into `web/assets/vue`, which is then served by bors as a static page.

## Commands
```bash
npm ci

# Type check and build the frontend
npm run build

# Rebuild on change
# When running bors in the debug profile, it will reload the result from disk on every browser page reload
npm run watch

# Serve the queue page with hot module replacement at http://localhost:5173/
npm run dev:mock
```

## Dev server

`npm run dev:mock` serves the queue page without a running bors instance. It
renders `Queue.vue` with the data in `dev/fixtures/queue.json` and the global
styles from `web/templates/base.css`.

The fixture is a trimmed snapshot of the production queue of `rust-lang/rust`.
It is maintained by hand, so update it when the `Data` type in `src/types.d.ts`
changes. The timestamps of the pending build are fixed, so its elapsed and
remaining durations do not reflect the current time.

To see a closed tree, replace `"tree_closed": null` in the fixture with:

```json
"tree_closed": {
  "priority": 3,
  "comment_source": "https://github.com/rust-lang/rust/pull/1#issuecomment-1",
  "reason": "investigating spurious CI failures"
},
```
