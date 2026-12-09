-- datafusion aggregate custom scan, NUMERIC(15,2) scaled-i64 storage
SET paradedb.mpp_min_rows TO 2147483647; SET paradedb.enable_aggregate_custom_scan TO on; SELECT SUM(amount15) FROM stackoverflow_posts WHERE body ||| 'error';
