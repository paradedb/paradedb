# ParadeDB Documentation

ParadeDB [documentation](https://www.paradedb.com/docs/start/introduction) is built using [Mintlify](https://www.mintlify.com/docs/quickstart).

## 👩‍💻 Development

Install the [Mintlify CLI](https://www.mintlify.com/docs/cli/install) to preview
documentation changes locally. The CLI requires Node.js 20.17 or later.

```bash
npm i -g mint
```

Run the following command from `docs/`, where `docs.json` is located:

```bash
mint dev
```

## Test the ORM Guides

The [docs workflow](../.github/workflows/test-paradedb-docs.yml) runs the Start
tutorial and each ORM’s tabs in all four guides. To reproduce it locally, use a
disposable PostgreSQL instance with the extension built from this checkout.
Set `PGHOST`, `PGPORT`, `PGUSER`, and `PGPASSWORD` for a role that can create
databases and enable `pg_search`. Install the runtimes for the frameworks you
want to test. From the repository root, run

```bash
python3 .github/scripts/extract_code_snippets.py
python3 .github/scripts/smoke_test_getting_started.py django drizzle efcore rails sqlalchemy
```

Pass a single framework name to run just that application. The runner creates
a temporary project and database per framework, applies the migrations, checks
the ParadeDB index, and compares the results against the same five products.
Keep the sample insert outside the framework tabs in `guides/orm-migrations.mdx`
so every framework runs the same SQL.

## 😎 Publishing Changes

The `Publish ParadeDB (Docs)` workflow asks Mintlify to rebuild `docs/` from
`main` when we push a release tag, excluding release candidates. You can also
run the workflow manually. Check that the features documented on `main` are
available before publishing.

Keep `paradedb/paradedb` out of the Mintlify GitHub app's repository selection.
Giving the app access publishes docs on pushes to `main`, independently of
the release workflow.

Once Mintlify reports success, the workflow triggers a Vercel rebuild to refresh
`/mcp`. Select `refresh_only` to retry the website rebuild without publishing docs.

## Troubleshooting

- Local preview is out of sync with the deployed documentation - Run `mint update`.
- Page loads as a 404 - Make sure you are running in the `docs/` folder that contains `docs.json`.
