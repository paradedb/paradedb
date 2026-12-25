// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cc::Build;
use diffy::{Patch, apply};
use hex::encode;
use pgrx_bindgen::detect_pg_config;
use sha2::{Digest, Sha256};
use ureq::get;

const HEAPAM_URL: &str = "https://raw.githubusercontent.com/postgres/postgres/f5c41f6681c910b3f69951bf6fb97c6d74605d25/src/backend/access/heap/heapam_handler.c";
const HEAPAM_SHA256: &str = "fd60a1f8d5530ce5c33fda6b74123c3c22e8c3b9ca6455a0e5d47aa392797a1e";
const FIRST_SCAN_LINE: usize = 1171;
const LAST_SCAN_LINE: usize = 2024;
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

fn heapam_source(out: &Path) -> String {
    println!("cargo:rerun-if-env-changed=PG_SEARCH_HEAPAM_SOURCE");
    println!("cargo:rerun-if-env-changed=CARGO_NET_OFFLINE");
    let cache = out.join(format!("heapam_handler-{HEAPAM_SHA256}.c"));
    let local = env::var_os("PG_SEARCH_HEAPAM_SOURCE").map(PathBuf::from);
    let path = local.as_deref().unwrap_or(&cache);
    let download = local.is_none() && !cache.exists();
    let source = if download {
        assert!(
            env::var("CARGO_NET_OFFLINE").as_deref() != Ok("true"),
            "missing cached {HEAPAM_URL}. Set PG_SEARCH_HEAPAM_SOURCE to a local copy"
        );
        get(HEAPAM_URL)
            .config()
            .timeout_global(Some(DOWNLOAD_TIMEOUT))
            .build()
            .call()
            .unwrap_or_else(|err| {
                panic!("failed to fetch {HEAPAM_URL}: {err}. Set PG_SEARCH_HEAPAM_SOURCE to a local copy")
            })
            .body_mut()
            .read_to_string()
            .expect("cannot read heapam_handler.c response")
    } else {
        fs::read_to_string(path)
            .unwrap_or_else(|err| panic!("cannot read {}: {err}", path.display()))
    };
    assert_eq!(
        encode(Sha256::digest(&source)),
        HEAPAM_SHA256,
        "unexpected checksum for {}",
        path.display()
    );
    if download {
        let temp = cache.with_extension("tmp");
        fs::write(&temp, &source).expect("cannot write heapam_handler.c");
        fs::rename(temp, &cache).expect("cannot cache heapam_handler.c");
    }
    println!("cargo:rerun-if-changed={}", path.display());
    source
}

fn main() {
    let sources = ["src/postgres/heapam.c", "src/postgres/tableam/dispatch.c"];
    for source in sources {
        println!("cargo:rerun-if-changed={source}");
    }
    println!("cargo:rerun-if-env-changed=PGRX_PG_CONFIG_PATH");
    println!("cargo:rerun-if-env-changed=PGRX_PG_CONFIG_AS_ENV");
    println!("cargo:rerun-if-env-changed=PGRX_PG_CONFIG_INCLUDEDIR_SERVER");
    let configs = detect_pg_config().expect("failed to select PostgreSQL installation");
    let [(_, pg)] = configs.as_slice() else {
        panic!("expected a single PostgreSQL version");
    };
    let headers = pg
        .includedir_server()
        .expect("missing PostgreSQL server headers");
    println!("cargo:rerun-if-changed={}", headers.display());

    let out = PathBuf::from(env::var_os("OUT_DIR").expect("missing OUT_DIR"));
    let source = heapam_source(&out);
    let upstream: String = source
        .split_inclusive('\n')
        .take(LAST_SCAN_LINE)
        .skip(FIRST_SCAN_LINE - 1)
        .collect();
    let patch =
        Patch::from_str(include_str!("src/postgres/heapam.patch")).expect("invalid heapam.patch");
    let scans =
        apply(&upstream, &patch).expect("heapam.patch no longer applies to heapam_handler.c");
    fs::write(out.join("paradedb_heap_scans.inc"), scans).expect("failed to write heap scans");

    Build::new()
        .include(out)
        .include(headers)
        .flag_if_supported("-fno-strict-aliasing")
        .flag_if_supported("-fwrapv")
        .flag_if_supported("-Werror=incompatible-pointer-types")
        .files(sources)
        .compile("paradedb_heap");
}
