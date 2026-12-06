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
```

## Loading data from production

If you want to test the frontend on data from a production bors instance, without setting up local state in your
Postgres instance, you can `build` (or `watch`) the frontend with the `BORS_DATA_PROD=1` environment variable,
which will load the data for `rust-lang/rust` from the production bors instance.

If you want to load data from a different bors instance (or a different repository), you can instead pass
`BORS_DATA_URL=https://<bors-server>/queue/<repo-name>`.
