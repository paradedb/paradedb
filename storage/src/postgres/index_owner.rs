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
#![allow(clippy::missing_safety_doc, unsafe_op_in_unsafe_fn)]

use crate::postgres::PgSearchRelation;
use pgrx::pg_sys;

/// Run as the index owner until dropped, as PostgreSQL index maintenance does.
/// PostgreSQL keeps the index owner identical to the table owner. Read it
/// from the locked index so we don't need another lock in reverse order.
#[must_use]
pub struct IndexOwnerGuard {
    index: pg_sys::Oid,
    /// `None` when the owner already was the current user.
    caller: Option<Caller>,
}

struct Caller {
    user: pg_sys::Oid,
    context: i32,
    nest_level: i32,
}

impl IndexOwnerGuard {
    /// For maintenance: always switch, even when the owner is already the current user.
    pub unsafe fn enter(index: &PgSearchRelation) -> Self {
        let mut user = pg_sys::InvalidOid;
        let mut context = 0;
        pg_sys::GetUserIdAndSecContext(&mut user, &mut context);
        pg_sys::SetUserIdAndSecContext(
            (*index.rd_rel).relowner,
            context | pg_sys::SECURITY_RESTRICTED_OPERATION as i32,
        );
        let nest_level = pg_sys::NewGUCNestLevel();
        // Otherwise the caller's `search_path` could make the owner run the caller's functions.
        #[cfg(not(any(feature = "pg15", feature = "pg16")))]
        pg_sys::RestrictSearchPath();
        #[cfg(any(feature = "pg15", feature = "pg16"))]
        pg_sys::set_config_option(
            c"search_path".as_ptr(),
            c"pg_catalog, pg_temp".as_ptr(),
            pg_sys::GucContext::PGC_USERSET,
            pg_sys::GucSource::PGC_S_SESSION,
            pg_sys::GucAction::GUC_ACTION_SAVE,
            true,
            0,
            false,
        );
        Self {
            index: index.oid(),
            caller: Some(Caller {
                user,
                context,
                nest_level,
            }),
        }
    }

    /// For a user's session or an index build: switch only when the owner isn't the current user.
    /// An owner gains no rights, so they keep their `search_path`.
    pub unsafe fn enter_if_needed(index: &PgSearchRelation) -> Self {
        if pg_sys::GetUserId() == (*index.rd_rel).relowner {
            Self {
                index: index.oid(),
                caller: None,
            }
        } else {
            Self::enter(index)
        }
    }

    /// The index whose expressions can run under this guard.
    pub fn index(&self) -> pg_sys::Oid {
        self.index
    }
}

crate::impl_safe_drop!(IndexOwnerGuard, |self| {
    // `impl_safe_drop!` skips this while unwinding. The transaction abort restores the state then,
    // or `catch_unwind_as_caller` in an MPP worker, which runs other jobs before the abort.
    if let Some(caller) = &self.caller {
        unsafe {
            pg_sys::AtEOXact_GUC(false, caller.nest_level);
            pg_sys::SetUserIdAndSecContext(caller.user, caller.context);
        }
    }
});

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::postgres::customscan::mpp::{PgTokioRuntime, try_run_on_main_thread_with};
    use pgrx::prelude::*;

    #[pg_test]
    unsafe fn test_index_owner_guard() {
        Spi::run(
            "CREATE ROLE merge_table_owner;
                  CREATE TABLE merge_docs (id int PRIMARY KEY);
                  ALTER TABLE merge_docs OWNER TO merge_table_owner;",
        )
        .unwrap();
        let oid = Spi::get_one::<pg_sys::Oid>("SELECT 'merge_docs_pkey'::regclass::oid")
            .unwrap()
            .unwrap();
        let index = PgSearchRelation::open(oid);
        let user = pg_sys::GetUserId();
        let path = || Spi::get_one::<String>("SHOW search_path").unwrap().unwrap();
        let original_path = path();
        {
            let _owner = IndexOwnerGuard::enter(&index);
            assert!(pg_sys::InSecurityRestrictedOperation());
            assert_eq!(
                Spi::get_one::<String>("SELECT current_user::text")
                    .unwrap()
                    .unwrap(),
                "merge_table_owner"
            );
            assert_eq!(path(), "pg_catalog, pg_temp");
            Spi::run("SET search_path = pg_temp").unwrap();
        }
        assert_eq!(pg_sys::GetUserId(), user);
        assert!(!pg_sys::InSecurityRestrictedOperation());
        assert_eq!(path(), original_path);
    }

    /// Fail `job(oid)` in an MPP worker, check that it left the user and settings alone, and return
    /// the error.
    fn fail_in_mpp_worker(job: fn(pg_sys::Oid), oid: pg_sys::Oid) -> String {
        // No SPI, as only a transaction abort would clean it up after the error.
        let state = || unsafe {
            let path = pg_sys::GetConfigOption(c"search_path".as_ptr(), false, false);
            (
                pg_sys::GetUserId(),
                pg_sys::InSecurityRestrictedOperation(),
                std::ffi::CStr::from_ptr(path).to_owned(),
            )
        };
        let original = state();
        let runtime = PgTokioRuntime::new().unwrap();
        let _worker = runtime.enter_mpp_worker();
        let result = runtime.block_on(runtime.spawn(async move {
            try_run_on_main_thread_with(
                |_| {
                    job(oid);
                    Ok(())
                },
                |message| message,
            )
        }));
        assert_eq!(state(), original);
        result.unwrap().unwrap_err()
    }

    #[pg_test]
    fn test_mpp_worker_restores_user_after_index_function_error() {
        Spi::run(
            "CREATE ROLE job_owner;
                  CREATE TABLE job_docs (id int PRIMARY KEY);
                  ALTER TABLE job_docs OWNER TO job_owner;",
        )
        .unwrap();
        let index = Spi::get_one::<pg_sys::Oid>("SELECT 'job_docs_pkey'::regclass::oid")
            .unwrap()
            .unwrap();
        let error = fail_in_mpp_worker(
            |index| {
                let index = PgSearchRelation::open(index);
                let _owner = unsafe { IndexOwnerGuard::enter(&index) };
                panic!("index function failed");
            },
            index,
        );
        assert!(error.contains("index function failed"), "{error}");
    }

    #[pg_test]
    fn test_mpp_worker_restores_user_after_security_definer_error() {
        Spi::run(
            "CREATE ROLE job_owner;
                  CREATE FUNCTION job_abs(int) RETURNS int LANGUAGE internal STRICT
                      SECURITY DEFINER SET search_path = pg_temp AS 'int4abs';
                  ALTER FUNCTION job_abs(int) OWNER TO job_owner;",
        )
        .unwrap();
        let function = Spi::get_one::<pg_sys::Oid>("SELECT 'job_abs(int)'::regprocedure::oid")
            .unwrap()
            .unwrap();
        let error = fail_in_mpp_worker(
            |function| unsafe {
                pg_sys::OidFunctionCall1Coll(
                    function,
                    pg_sys::InvalidOid,
                    i32::MIN.into_datum().unwrap(),
                );
            },
            function,
        );
        assert!(error.contains("integer out of range"), "{error}");
    }
}
