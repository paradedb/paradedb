// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::fs;

#[test]
fn private_socket() {
    let db = Cluster::new();
    assert_eq!(
        fs::canonicalize(db.sql("SHOW data_directory")).unwrap(),
        db.data.canonicalize().unwrap()
    );
    assert_eq!(db.sql("SELECT inet_server_addr() IS NULL"), "t");
}

#[test]
fn local_control() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    assert_eq!(db.count(), ROWS);
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    assert_eq!(db.count(), ROWS - 1);
    assert!(db.bucket().requests.is_empty());
}

#[test]
fn remote_query_stops_before_downloading() {
    let db = Cluster::new();
    db.create(1, true, 0);
    assert_eq!(db.objects().len(), 1);
    db.bucket().clear();
    for query in [
        COUNT,
        r#"SELECT pdb.agg('{"value_count":{"field":"ctid"}}'::jsonb, 'raw') FROM docs WHERE id @@@ pdb.all()"#,
    ] {
        let error = db.error(query);
        assert!(error.contains("query S3-backed segments"), "{error}");
    }
    assert!(db.gets().is_empty());
}

#[test]
fn profile_alter_search_path() {
    let db = Cluster::new();
    db.create(0, false, 0);
    db.sql(
        "CREATE SCHEMA other;
            CREATE UNLOGGED TABLE other.docs (id bigint PRIMARY KEY, body text);
            CREATE INDEX idx ON other.docs USING paradedb(id,body);
            CREATE FUNCTION move_path() RETURNS event_trigger LANGUAGE plpgsql AS $$
            BEGIN
                PERFORM set_config('search_path', 'other,public', true);
            END
            $$;
            CREATE EVENT TRIGGER move_path ON ddl_command_start WHEN TAG IN ('ALTER INDEX')
                EXECUTE FUNCTION move_path();
            ALTER INDEX idx SET(s3_profile='test')",
    );
    for (schema, enabled) in [("public", "t"), ("other", "f")] {
        assert_eq!(
            db.sql(&format!(
                "SELECT coalesce('s3_profile=test'=ANY(reloptions),false)
                FROM pg_class WHERE oid='{schema}.idx'::regclass"
            )),
            enabled
        );
    }
}

#[test]
fn rollback_opt_in_with_insert() {
    let db = Cluster::new();
    db.create(ROWS, false, 0);
    db.sql(&format!(
        "BEGIN; {OPT_IN}; INSERT INTO docs VALUES (0,'match','shoe'); ROLLBACK"
    ));
    db.offline();
    assert_eq!(db.count(), ROWS);
    assert!(db.bucket().requests.is_empty());
}
