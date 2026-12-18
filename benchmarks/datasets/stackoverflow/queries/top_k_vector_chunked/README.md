# Chunked Vector Top K

Each embedded comment serves as a chunk of its parent post. Both variants rank up to 100 posts by their closest embedded comment, break ties by post ID, and use the same query vector as the hybrid benchmarks.

- `default.sql` pushes grouping by post into the vector scan.
- `overfetch.sql` retrieves the 500 nearest comment chunks, then groups them by post and ranks posts by their closest retrieved chunk. It can return fewer results if the candidate chunks cover fewer than 100 distinct posts.

The fixed-recall benchmark measures both variants against the same exact top-100-post fixture.
