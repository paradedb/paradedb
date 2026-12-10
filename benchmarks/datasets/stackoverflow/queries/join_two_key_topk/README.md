# Top-K over a Two-Key Partitioned Join

This is designed to show the effect of a distributed dynamic filter that costs more to serialize and parse than it saves in work skipped, if the dynamic filter is used. The GUC changes are necessary to force the plan shape. A much larger dataset would be required to see this effect without forcing the plan shape.

- **Join**: users → badges, on `user_id` and `class` (`badges.class = users.reputation`)
- **Description**: The 20 newest matching badges that join a matching user on two keys. The second key has no meaning in the data; it is there to change the plan. With two join keys, `RankJoinRule` does not rewrite the join into a broadcast join with the sort in the badges scan. The plan stays a `HashJoinExec` with a `SortExec(TopK)` above it, and the hash join's dynamic filter is an `IN` list of `struct(user_id, class)` values. This measures the cost of a large dynamic filter that crosses MPP stages.
- **Variants**:
  - `hash_partitioned.sql`: the planner picks the join mode, which is a broadcast of users at this build size.
  - `hash_partitioned_forced.sql`: `paradedb.hash_join_single_partition_threshold_rows` and `paradedb.hash_join_single_partition_threshold` are 0, so the join is `Partitioned`, and its filter is merged at the coordinator and sent to the badges scan in another stage. `paradedb.mpp_min_rows` is 0 so the query runs on MPP at every dataset size.

## Query Info (statistics from 1m dataset; larger datasets may have different values):

- selectivity:
  - users.about_me ||| 'java': ~13.6k of ~406k rows (~3.3%)
  - badges.name ||| 'student teacher editor supporter scholar commentator': ~1.86m of ~15.9m rows (~11.8%)
  - rows that match both join keys: 75

## Comparison Strategy

Measured locally on the 1m dataset, `hash_partitioned_forced.sql` took about 62 ms without distributed dynamic filters and about 145 ms with them. The merged filter was about 5.5 MB once encoded, and encoding and decoding it took about 40 ms per worker. It reached the badges scans only after they had finished, so it pruned nothing. A regression here means a dynamic filter that crosses stages costs more than it saves.
