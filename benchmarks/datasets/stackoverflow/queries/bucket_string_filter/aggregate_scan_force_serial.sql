-- aggregate custom scan
SET paradedb.mpp_min_rows TO 2147483647; SET paradedb.enable_aggregate_custom_scan TO on; SELECT name, COUNT(*) FROM badges WHERE name ||| 'Question' GROUP BY name;
