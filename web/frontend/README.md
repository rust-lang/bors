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
# using fixture data
npm run dev:mock
# using the data of a running bors instance
npm run dev:live
```

## Dev server

The dev server renders `Queue.vue` with the global styles from
`web/templates/base.css`. It has two modes that differ in where the queue data
comes from.

### Mock mode

`npm run dev:mock` uses the data in `dev/fixtures/queue.json` and works without
a running bors instance.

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

### Live mode

`npm run dev:live` proxies `/queue/` to a bors instance and reads the data that
it embeds into the queue page. The instance defaults to the production
deployment and can be changed with the `BORS_URL` environment variable:

```bash
BORS_URL=http://localhost:8080 npm run dev:live
```

The `repo` query parameter selects the repository and defaults to `rust`, for
example `http://localhost:5173/?repo=miri`. The data comes from
the version of bors that the instance runs, so use mock mode when changing the
`Data` type.
