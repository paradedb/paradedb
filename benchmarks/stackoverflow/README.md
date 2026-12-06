# Stack Overflow embeddings

In the `stackoverflow_vector` dataset, `stackoverflow_posts` and `comments` have an `embedding pdb.vector(1024)` column. `embed.py` computes it for a sampled dataset, and it writes the query vectors that its queries order by. The default model is `text-embedding-3-small` at 1,024 dimensions, the model of the Hacker News benchmark with fewer dimensions.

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
- A rate limit slows the run and does not stop it. An account with no credits left stops it.
- `manifest.json` in the output records the model and the row counts.

After the upload, regenerate the `stackoverflow_vector` heap snapshot of that size with the **Generate Benchmark Snapshots** workflow.

## Query vectors

`datasets/stackoverflow_vector/query_vectors.toml` maps a name to a query text. This command embeds the texts and writes `query_fixtures.sql` next to it:

```bash
python3 stackoverflow/embed.py queries
```

The fixture creates the `bench_query_vectors` table and the `bench_query_vector(name)` function. `benchmark` runs it before the queries, with and without `--skip-index`. A query calls the function with a constant name, so the planner folds the call into a vector constant and the query text stays short.

The query vectors and the corpus must come from the same model. After a change of model, run both commands again.

## Measure how hard a query is

The selectivity of a filter does not say how hard a filtered vector query is, and neither does the correlation of the filter with the query vector. The over-fetch factor does: the number of rows that a scan in distance order reads before it has `LIMIT` rows that pass the filter ([Lim et al., VLDB 2026](https://arxiv.org/abs/2606.14193)). A scan that ranks first and filters after reads that many rows. A scan that filters first does not, so a large factor favors it.

A filter that is independent of the query vector has a factor of `LIMIT` divided by its selectivity. A larger factor means that the rows that pass are far from the query vector.

This query measures both numbers for the semantic side of `vector_join_comments_posts_hybrid_rrf/narrow.sql`, with exact scans:

```sql
SET paradedb.enable_custom_scan TO off;
SET paradedb.enable_join_custom_scan TO off;

WITH result AS MATERIALIZED (
    SELECT c.embedding <=> bench_query_vector('python_pandas_merge') AS distance
    FROM comments c
    JOIN stackoverflow_posts p ON p.id = c.post_id
    WHERE p.score >= 10
    ORDER BY distance
    LIMIT 400
)
SELECT
    (SELECT count(*) FROM comments
     WHERE embedding <=> bench_query_vector('python_pandas_merge')
           <= (SELECT max(distance) FROM result)) AS over_fetch,
    round(400 / (SELECT avg((p.score >= 10)::int)
                 FROM comments c JOIN stackoverflow_posts p ON p.id = c.post_id)) AS independent_over_fetch;
```

Record both numbers in the `README.md` of the query. Two variants of one filter are worth keeping only when their over-fetch factors differ.
