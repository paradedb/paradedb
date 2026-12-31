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

## Writing Guidelines

- Keep user-facing docs and [changelog fragments](../CONTRIBUTING.md#changelog-fragments) concise, end-user-focused, and free of internal implementation jargon (such as internal executor or hook names).
- Match the tone and detail level of surrounding pages, avoid LaTeX syntax (use backticked symbols), and never include customer or company names.
- Update `docs/docs.json` for navigation changes and run `mint broken-links` from `docs/` after changing links.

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
