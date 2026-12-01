# Posts Ordered by Vector Distance, Filtered by Badges, Low Selectivity

- Join: `stackoverflow_posts` -> `badges`
- Description: The 10 nearest posts whose owner holds a silver badge. Most posts pass.

## Query Info (statistics from the 20M dataset)

- `badges.class = 2`: 8,488,421 / 29,412,599 badges (28.86%), on 1,042,788 users. The share is above `paradedb.rank_join_unscored_selectivity_threshold` (8%).
- 17,485,657 / 20,020,129 posts (87.34%) pass the join.

## Variants

- `semi.sql`: `IN (SELECT ...)` on the integer key.
