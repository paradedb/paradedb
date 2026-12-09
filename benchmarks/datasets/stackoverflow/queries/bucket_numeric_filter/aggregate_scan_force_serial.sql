-- aggregate custom scan
SET paradedb.mpp_min_rows TO 2147483647; SET paradedb.enable_aggregate_custom_scan TO on; SELECT post_type_id, COUNT(*) FROM stackoverflow_posts WHERE body ||| 'javascript' GROUP BY post_type_id;
