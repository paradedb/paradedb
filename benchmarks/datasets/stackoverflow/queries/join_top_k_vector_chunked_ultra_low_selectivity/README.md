# Chunked Vector Top K with Ultra Low Selectivity

- Join: `comments` -> `stackoverflow_posts` -> `users`
- Description: Broadest selectivity tier of `join_top_k_vector_chunked_low_selectivity` (`p.score >= 1` with `u.id @@@ pdb.all()`), modeling a >50% survival regime where `RankJoinExec` avoids building and broadcasting a ~10.8M-row join hash table.

## Query Info

- `p.score >= 1` joined to `users`: 556,295 / 1.03M posts (~53.9% on 1M; ~10.8M on 20M).
- Includes `default.sql` alongside forced `lazy_topk.sql`, `two_pass.sql`, and `rank_join.sql` variants.
