-- pdb.agg (under the hood) with GROUP BY
SET paradedb.mpp_min_rows TO 0; SET paradedb.enable_aggregate_custom_scan TO on; SELECT name, COUNT(name) FROM badges WHERE name ||| 'Question' GROUP BY name;
