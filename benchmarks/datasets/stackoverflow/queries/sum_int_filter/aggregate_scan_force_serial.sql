-- tantivy aggregate custom scan (reference for the NUMERIC variants)
SET paradedb.mpp_min_rows TO 2147483647; SET paradedb.enable_aggregate_custom_scan TO on; SELECT SUM(view_count) FROM stackoverflow_posts WHERE body ||| 'error';
