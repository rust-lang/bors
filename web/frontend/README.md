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
npm run dev
```

## Dev server

The dev server renders `Queue.vue` with the global styles from
`web/templates/base.css` and the data of a running bors instance. It fetches
the queue page of that instance and reads the data that it embeds into the
page. The instance defaults to the production deployment and can be changed
with the `VITE_BORS_URL` environment variable:

```bash
VITE_BORS_URL=http://localhost:8080 npm run dev
```

The `repo` query parameter selects the repository and defaults to `rust`, for
example `http://localhost:5173/?repo=miri`. The data comes from the version of
bors that the instance runs, so point `BORS_URL` at a local instance when
changing the `Data` type.
