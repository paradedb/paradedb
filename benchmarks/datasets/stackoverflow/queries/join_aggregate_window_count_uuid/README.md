# Window Value Count and Top-K on JOIN (DataFusion, UUID Join Key)

- Join: `stackoverflow_posts -> users` over unpartitioned full-entropy `UUID` keys (`users.user_uuid = stackoverflow_posts.owner_user_uuid`)
- Description: A page of answers (each with its question, score and dates) with a global `pdb.agg('{"value_count": {"field": "p.body"}}', true) OVER ()` window count and a compound `ORDER BY p.creation_date DESC, p.body DESC LIMIT 26`. Exercises `topk_as_agg` + `pdb_agg(value_count)` over a broadcast UUID hash join with deferred heap fetch, `InList` dynamic filter pushdown, and keeping a high-cardinality dictionary-backed tiebreaker / counted column (`p.body`) deferred until after Top-K pruning.

## Query Info (statistics from 20m dataset):

- `users.reputation >= 100000`: 1,113 matching users (~0.05% of `users`), broadcast to Stage 2.
  - `users.user_uuid` has no unique constraint in Postgres (so the planner treats the join as potentially fanning out, while runtime `avg_fanout` remains 100%, 1:1 with `users.id`), making late decoding above partial aggregation important to avoid eagerly decoding `p.body` for every scanned row.
  - Density per segment is `1,113 / ~625K ≈ 0.0018`, comfortably below `paradedb.term_set_bitset_max_density_multi` (`0.005`), keeping the dynamic filter on `bitset_from_postings`.
- `stackoverflow_posts` (`post_type_id = 2 AND owner_display_name IS NULL`): ~1.52M matching answers scanned across 32 segments after dynamic filter pushdown.
- `p.body` stands in for a unique dictionary-backed tiebreaker (such as a `UUID` primary key): ~99.96% non-null and unique, though wider (~914B avg) than a 36B `UUID`.

## Variant Omissions

- `range_partitioned.sql` is omitted because the BM25 indexes are not range-partitioned on the UUID columns.
- Native PostgreSQL (`postgres.sql`) and Base Scan (`basescan.sql`) are omitted because `pdb.agg(...) OVER ()` over a join is only supported by ParadeDB's Join Scan.
