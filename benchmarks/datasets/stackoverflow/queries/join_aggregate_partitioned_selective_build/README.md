# Grouped Count over a Partitioned Join with a Selective Build Side

This is designed to show the effect of a distributed dynamic filter when a lot of work is left on its destination stage. The GUC changes are necessary to force the plan shape. A much larger dataset would be required to see this effect without forcing the plan shape.

- **Join**: users → badges
- **Description**: Counts the matching badges of each matching user and keeps the 20 users with the most. The users side is small and selective, and the badges side is large. This measures a dynamic filter that crosses MPP stages: the build side of the hash join builds the filter, and the badges scan in another stage applies it before the shuffle.
- **Variants**:
  - `hash_partitioned.sql`: the planner picks the join mode. With a build side this small it broadcasts users, so the filter stays in the stage of the badges scan and is pushed into the Tantivy query.
  - `hash_partitioned_forced.sql`: `paradedb.hash_join_single_partition_threshold_rows` and `paradedb.hash_join_single_partition_threshold` are 0, so the join is `Partitioned` and the filter has to reach the badges scan from another stage. `paradedb.mpp_min_rows` is 0 so the query runs on MPP at every dataset size. Without distributed dynamic filters the badges scan sends every match through the shuffle.

## Query Info (statistics from 1m dataset; larger datasets may have different values):

- selectivity:
  - users.about_me ||| 'java': ~13.6k of ~406k rows (~3.3%)
  - badges.name ||| 'student teacher editor supporter scholar commentator': ~1.86m of ~15.9m rows (~11.8%)

## Comparison Strategy

The two variants run the same query, so the gap between them is the cost of the partitioned plan. A dynamic filter that reaches the badges scan early closes most of that gap. Measured locally on the 1m dataset, `hash_partitioned_forced.sql` took about 650 ms without distributed dynamic filters and about 110 ms with them, against about 97 ms for `hash_partitioned.sql`.
