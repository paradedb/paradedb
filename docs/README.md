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

## Test the Search Guides

The [docs workflow](../.github/workflows/test-paradedb-docs.yml) runs the product
catalog and feature guides alongside the reference examples. From the repository
root, validate all seven variants and compare each client’s catalog setup SQL
with the SQL example.

```bash
python3 .github/scripts/extract_code_snippets.py
```

To execute the examples, use a **disposable database** with ParadeDB installed.
The runner drops sample tables and creates temporary databases for Getting Started.
Unset `DATABASE_URL` if it points to another database.
Set `PARADEDB_HOST`, `PARADEDB_PORT`, `PARADEDB_DATABASE`, `PARADEDB_USER` and
`PARADEDB_PASSWORD` for a role with those privileges.

```bash
.github/scripts/smoke_test_code_snippets.sh sql django
```

Omit the arguments to run SQL and all six ORMs. The extractor uses the
[product catalog](guides/product-catalog.mdx) to prepare a fresh table, index
and model for each feature example.

The [ORM migration guide](guides/orm-migrations.mdx) assumes an application with
an existing model and migration history. The snippet runner excludes these
examples and those in [Manage Migrations](start/migrations.mdx). To check a change, apply
the migration to a development copy of the table, inspect the index and run
the three feature queries against the sample rows.

## 😎 Publishing Changes

After a stable release updates `main`, the release workflow runs
`Publish ParadeDB (Docs)` on `main` to rebuild the docs in Mintlify.
Release candidates skip this step. You can also run the docs workflow manually.

Keep `paradedb/paradedb` out of the Mintlify GitHub app's repository selection.
Giving the app access publishes docs on pushes to `main`, independently of
the release workflow.

Once Mintlify reports success, the workflow triggers a Vercel rebuild to refresh
`/mcp`. Select `refresh_only` to retry the website rebuild without publishing docs.

## Troubleshooting

- Local preview is out of sync with the deployed documentation - Run `mint update`.
- Page loads as a 404 - Make sure you are running in the `docs/` folder that contains `docs.json`.
