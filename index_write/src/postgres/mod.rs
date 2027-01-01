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

pub use ::storage::postgres::*;

pub mod build;
pub mod build_logging;
pub mod build_parallel;
pub mod build_partitioning;
mod build_status;
pub mod delete;
mod dsm_shuffle;
#[cfg(any(feature = "pg15", feature = "pg16"))]
pub mod fake_aminsertcleanup;
pub mod insert;
pub mod merge;
mod merge_progress;
pub mod mutable_sweep;
mod status_line;
pub mod vacuum;
pub mod vacuum_index_cleanup;

/// Install PostgreSQL's termination handler before a worker unblocks signals.
pub(crate) unsafe fn install_worker_sigterm_handler() {
    use pgrx::pg_sys;

    // Bind the PostgreSQL symbol directly: pg_sys::die is a Rust FFI wrapper, not a
    // C signal callback, and its FFI guard must not run inside a signal handler.
    unsafe extern "C-unwind" {
        #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
        #[link_name = "die"]
        fn worker_sigterm(signal: i32);
        #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
        #[link_name = "die"]
        fn worker_sigterm(signal: i32, info: *const pg_sys::pg_signal_info);
    }
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
    unsafe {
        pg_sys::pqsignal(pg_sys::SIGTERM as i32, Some(worker_sigterm));
    }
    // Not gated on pg18: a future major whose `die` signature changes must fail to build here
    // rather than silently keep PostgreSQL's generic bgworker_die.
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    unsafe {
        pg_sys::pqsignal_be(pg_sys::SIGTERM as i32, Some(worker_sigterm));
    }
}
