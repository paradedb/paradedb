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
use std::path::PathBuf;

use cc::Build;
use diffy::{Patch, apply};
use pgrx_bindgen::detect_pg_config;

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
    let upstream = include_str!("src/postgres/upstream/heapam_handler.c");
    let patch =
        Patch::from_str(include_str!("src/postgres/heapam.patch")).expect("invalid heapam.patch");
    let scans =
        apply(upstream, &patch).expect("heapam.patch no longer applies to heapam_handler.c");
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
