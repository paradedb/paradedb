-- aggregate custom scan
SET paradedb.mpp_min_rows TO 0; SET paradedb.enable_aggregate_custom_scan TO on; SELECT post_type_id, COUNT(*) FROM stackoverflow_posts WHERE id @@@ pdb.all() GROUP BY post_type_id;
