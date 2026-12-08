# Stack Overflow embeddings

`stackoverflow_posts` and `comments` have an `embedding vector(1024)` column. `embed.py` computes it for a sampled dataset, and computes the query vectors. The default model is `text-embedding-3-small` at 1,024 dimensions. The Hacker News benchmark uses the same model at 1,536 dimensions.

The script needs Python 3.11+ with `duckdb` and `pyarrow`. It calls any OpenAI-compatible `/embeddings` API. Set `OPENAI_API_KEY`, and `--base-url` for another server. The options go before `corpus` or `queries`.

## Embed a sampled dataset

Run the script once per size. It reads the Parquet files that `sample` wrote and writes a copy with the `embedding` column:

```bash
python3 stackoverflow/embed.py corpus \
  --input s3://paradedb-benchmark/datasets/stackoverflow/v1/sampled/100k/parquet \
  --output s3://paradedb-benchmark/datasets/stackoverflow/v2/sampled/100k/parquet
```

- A post is embedded as its title and its body without the HTML tags. A comment is embedded as its text. A text is cut at 8,000 bytes. A row with no text gets no embedding.
- The output is one file per 100,000 rows, so `load-heap` loads the files in parallel. `users` and `badges` are copied as they are.
- A rerun skips the files that exist. To continue a run that stopped, run the same command again.
- A rate limit slows the run. An account with no credits left stops it.
- `manifest.json` in the output records the model and the row counts.

After the upload, regenerate the heap snapshot of that size with the **Generate Benchmark Snapshots** workflow.

## Query vectors

`datasets/stackoverflow/query_fixtures/vector.toml` maps a name to a query text. This command embeds the texts and writes `query_fixtures/vector.sql`:

```bash
python3 stackoverflow/embed.py queries
```

The fixture creates the `bench_query_vectors` table and the `bench_query_vector(name)` function. `benchmark` runs it before the queries of the `vector` set, with and without `--skip-index`. A query calls the function with a constant name, so the planner folds the call into a vector constant and the query text stays short.

The query vectors and the corpus must come from the same model. After a change of model, run both commands again.
