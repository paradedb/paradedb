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

Regenerate the docs index from the repository root after changing navigation or page metadata:

```bash
python3 .github/scripts/generate_docs_llms.py
```

## 😎 Publishing Changes

Production documentation updates are deployed manually through the
`Publish ParadeDB (Docs)` GitHub Actions workflow. The workflow asks Mintlify to
rebuild the configured production branch.

After Mintlify successfully deploys production docs from `main`, the workflow triggers a Vercel website rebuild, which downloads the published docs and refreshes `/mcp`.

## Troubleshooting

- Local preview is out of sync with the deployed documentation - Run `mint update`.
- Page loads as a 404 - Make sure you are running in the `docs/` folder that contains `docs.json`.
