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

pub use ::joinscan::postgres::customscan::{aggregatescan, joinscan, mpp};
pub use basescan::postgres::customscan::basescan;
pub use planner::postgres::customscan::{
    CreateUpperPathsHookArgs, CustomScan, RelPathlistHookArgs, builders, opexpr, orderby,
    qual_inspect,
};

mod hook;
pub(crate) mod maxsim;
pub use hook::{
    register_planner_hook, register_rel_pathlist, register_subplan_join_pathlist,
    register_upper_path,
};
