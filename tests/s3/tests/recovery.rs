// Copyright (c) 2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0

use s3_tests::*;
use std::collections::HashSet;
use std::fs::File;
use std::process::Command;
use std::thread;

const VECTOR_RANK: &str =
    "SELECT id FROM docs WHERE id @@@ pdb.all() ORDER BY v <-> '[0,1,0]',id LIMIT 4";
const BEFORE: &str = "1\n2\n3\n4";
const AFTER: &str = "2\n3\n4\n5";

fn corpus(db: &Cluster, vector: bool) -> (&'static str, &'static str) {
    if !vector {
        db.create(ROWS, true, 0);
        return (QUERY, "INSERT INTO docs VALUES(0,'match','shoe')");
    }
    db.sql(&format!("CREATE EXTENSION vector;
        CREATE TABLE docs(id bigint PRIMARY KEY,v vector(3));
        INSERT INTO docs SELECT i,ARRAY[i,1,0]::vector FROM generate_series(1,{ROWS}) i;
        CREATE INDEX idx ON docs USING paradedb(id,v vector_l2_ops)
        WITH(s3_profile='test',s3_min_segment_size=0,target_segment_count=1,mutable_segment_rows=0,layer_sizes='0',background_layer_sizes='0')"));
    (VECTOR_RANK, "INSERT INTO docs VALUES(0,'[0,1,0]')")
}

fn crash(vector: bool) {
    let db = Cluster::new();
    let (query, insert) = corpus(&db, vector);
    db.sql("CHECKPOINT");
    db.store.verify.pause();
    thread::scope(|scope| {
        let writer = scope.spawn(|| db.error(insert));
        db.store.verify.wait();
        assert!(!writer.is_finished());
        db.ctl("crash");
        db.store.verify.release();
        writer.join().unwrap();
    });
    db.offline();
    db.ctl("start");
    assert_eq!(db.number("SELECT count(*) FROM docs"), ROWS);
    assert!(db.bucket().requests.is_empty());
    db.bucket().offline = false;
    assert_eq!(db.sql(query), BEFORE);
    assert!(db.number("SELECT unreferenced_bytes FROM pdb.s3_storage('test')") > 0);
}

#[test]
fn crash_before_publication() {
    crash(false);
}

#[test]
fn vector_crash_before_publication() {
    crash(true);
}

fn restore(vector: bool) {
    let mut db = Cluster::new();
    let (query, _) = corpus(&db, vector);
    let backup = db.root().join("base");
    db.run(
        "pg_basebackup",
        &[
            "-D",
            backup.to_str().unwrap(),
            "-X",
            "stream",
            "--checkpoint=fast",
        ],
    );
    db.sql("SELECT pg_create_restore_point('before_mask')");
    if vector {
        db.sql("UPDATE docs SET v='[9999,1,0]' WHERE id=6");
    }
    db.sql("DELETE FROM docs WHERE id=1");
    db.sql(VACUUM);
    db.sql("SELECT pg_create_restore_point('after_mask')");
    db.sql("SELECT pg_switch_wal()");
    let archive = db.root().join("archive");
    assert!(
        Command::new("cp")
            .arg("-R")
            .arg(db.data.join("pg_wal"))
            .arg(&archive)
            .status()
            .unwrap()
            .success()
    );
    let known = db.objects();
    db.ctl("stop");
    for (point, expected) in [("before_mask", BEFORE), ("after_mask", AFTER)] {
        db.data = db.root().join(point);
        assert!(
            Command::new("cp")
                .arg("-R")
                .arg(&backup)
                .arg(&db.data)
                .status()
                .unwrap()
                .success()
        );
        db.configure(&format!(
            "hot_standby=off
restore_command='cp {}/%f %p'
recovery_target_name='{point}'
recovery_target_action='promote'",
            archive.display()
        ));
        File::create(db.data.join("recovery.signal")).unwrap();
        db.offline();
        db.ctl("start");
        db.wait_ready();
        assert_eq!(db.sql("SELECT pg_is_in_recovery()"), "f");
        assert!(db.bucket().requests.is_empty());
        db.bucket().offline = false;
        assert_eq!(db.sql(query), expected);
        let before = point == "before_mask";
        let versions: HashSet<_> = known
            .iter()
            .take(if before { 1 } else { known.len() })
            .map(|o| (o.key.clone(), o.version.clone()))
            .collect();
        assert_eq!(
            db.gets()
                .into_iter()
                .map(|r| (r.key, r.version.unwrap()))
                .collect::<HashSet<_>>(),
            versions
        );
        assert_eq!(
            db.number("SELECT sum(num_deleted) FROM pdb.index_info('idx')"),
            if before {
                0
            } else if vector {
                2
            } else {
                1
            }
        );
        if vector {
            db.sql("INSERT INTO docs VALUES(0,'[0,1,0]')");
        } else {
            db.insert(ROWS + 1, ROWS + 2);
        }
        assert!(db.objects().starts_with(&known));
        db.ctl("stop");
    }
}

#[test]
fn restore_history() {
    restore(false);
}

#[test]
fn vector_restore_history() {
    restore(true);
}
