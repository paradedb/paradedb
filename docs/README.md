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

## 😎 Publishing Changes

After a stable release updates `main`, the release workflow runs
`Publish ParadeDB (Docs)` on `main` to rebuild the docs in Mintlify.
Release candidates skip this step. You can also run the docs workflow manually.
Check that the features documented on `main` are available before publishing.

After Mintlify successfully deploys production docs from `main`, the workflow triggers a Vercel website rebuild, which downloads the published docs and refreshes `/mcp`.

## Troubleshooting

- Local preview is out of sync with the deployed documentation - Run `mint update`.
- Page loads as a 404 - Make sure you are running in the `docs/` folder that contains `docs.json`.
