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

use cc::Build;
use pgrx_bindgen::detect_pg_config;

fn main() {
    const HEAP_SCANS: &str = "src/postgres/heapam.c";
    const HEAP_MUTATIONS: &str = "src/postgres/heap_mutations.c";
    println!("cargo:rerun-if-changed={HEAP_SCANS}");
    println!("cargo:rerun-if-changed={HEAP_MUTATIONS}");
    println!("cargo:rerun-if-changed=src/postgres/heap_mutations.h");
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

    Build::new()
        .include(headers)
        .flag_if_supported("-fno-strict-aliasing")
        .flag_if_supported("-fwrapv")
        .flag_if_supported("-Werror=incompatible-pointer-types")
        .files([HEAP_SCANS, HEAP_MUTATIONS])
        .compile("paradedb_heap");
}
