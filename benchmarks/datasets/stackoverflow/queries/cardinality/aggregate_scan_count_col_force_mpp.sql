-- pdb.agg (under the hood) without GROUP BY
SET paradedb.mpp_min_rows TO 0; SET work_mem TO '4GB'; SET paradedb.enable_aggregate_custom_scan TO on; SELECT COUNT(post_type_id) FROM stackoverflow_posts WHERE body ||| 'javascript';
