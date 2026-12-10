// Copyright (c) 2023-2026 ParadeDB, Inc.
//
// This file is part of ParadeDB - Postgres for Search and Analytics
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program. If not, see <http://www.gnu.org/licenses/>.

//! Native vector type, pgvector compatibility, and SQL diagnostics.

#![allow(unsafe_op_in_unsafe_fn)]

use crate::index::reader::index::SearchIndexReader;
use crate::index::reader::open_vector_field;
use crate::postgres::access::IndexOid;
#[cfg(feature = "pg_test")]
use crate::postgres::catalog::OidExt;
use crate::postgres::catalog::is_vector_oid;
use crate::postgres::catalog::lookup_internal_function;
#[cfg(feature = "pg_test")]
use crate::postgres::rel::PgSearchRelation;
use crate::vector::{MAX_VECTOR_DIMENSIONS, PgVector, PgVectorRef, distance, invalid_vector};
use anyhow::{Context, Result, ensure};
#[cfg(feature = "pg_test")]
use pgrx::JsonB;
#[cfg(feature = "pg_test")]
use pgrx::PgRelation;
use pgrx::prelude::*;
use pgrx::{AnyArray, Internal, PgList, Spi, direct_function_call, pg_sys};
use std::cmp::Ordering;
use std::ffi::{CStr, CString};
use std::mem::size_of_val;
#[cfg(feature = "pg_test")]
use tantivy::vector::diagnostics::{
    VectorAuditMoments, VectorErrorAuditMeasurements, VectorErrorConeAuditMeasurements,
};
use tantivy::vector::diagnostics::{
    VectorEstimatorMeasurements, VectorEstimatorQuery, VectorEstimatorSource,
};

extension_sql!(
    "CREATE SCHEMA IF NOT EXISTS pdb; CREATE TYPE pdb.vector;",
    name = "pdb_vector_shell"
);

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_in(input: &CStr, _typoid: pg_sys::Oid, typmod: i32) -> PgVector {
    let input = input.to_str().expect("vector input must be UTF-8").trim();
    let elements = input
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or_else(|| invalid_vector("vector must start with '[' and end with ']'"));
    let mut values = Vec::new();
    for element in elements.split(',') {
        if values.len() >= MAX_VECTOR_DIMENSIONS {
            invalid_vector(format!(
                "vector cannot have more than {MAX_VECTOR_DIMENSIONS} dimensions"
            ));
        }
        let element = CString::new(element.trim()).expect("vector element must not contain NUL");
        let value =
            unsafe { direct_function_call::<f32>(pg_sys::float4in, &[element.into_datum()]) }
                .expect("vector element must not be NULL");
        values.push(value);
    }
    let vector = PgVector(values);
    vector.validate(typmod);
    vector
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_out(input: PgVectorRef<'_>) -> CString {
    CString::new(format!(
        "[{}]",
        input
            .as_slice()
            .iter()
            .map(f32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    ))
    .expect("vector output must not contain NUL")
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_typmod_in(parts: Array<&CStr>) -> i32 {
    if parts.len() != 1 {
        invalid_vector("vector requires exactly one dimension modifier");
    }
    let dimensions = parts
        .get(0)
        .flatten()
        .and_then(|part| part.to_str().ok())
        .and_then(|part| part.parse::<usize>().ok())
        .filter(|&dimensions| (1..=MAX_VECTOR_DIMENSIONS).contains(&dimensions))
        .unwrap_or_else(|| {
            invalid_vector(format!(
                "vector dimensions must be between 1 and {MAX_VECTOR_DIMENSIONS}"
            ))
        });
    dimensions as i32
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_typmod_out(typmod: i32) -> CString {
    CString::new(if typmod < 0 {
        String::new()
    } else {
        format!("({typmod})")
    })
    .unwrap()
}

#[pg_extern(schema = "pdb", immutable, strict, parallel_safe)]
unsafe fn vector_recv(mut input: Internal, _typoid: pg_sys::Oid, typmod: i32) -> PgVector {
    let input = input
        .get_mut::<pg_sys::StringInfoData>()
        .expect("vector input must not be NULL");
    let dimensions = pg_sys::pq_getmsgint(input, size_of::<i16>() as _) as usize;
    let reserved = pg_sys::pq_getmsgint(input, size_of::<i16>() as _);
    if !(1..=MAX_VECTOR_DIMENSIONS).contains(&dimensions) || reserved != 0 {
        invalid_vector("invalid binary vector header");
    }
    let vector = PgVector(
        (0..dimensions)
            .map(|_| pg_sys::pq_getmsgfloat4(input))
            .collect(),
    );
    pg_sys::pq_getmsgend(input);
    vector.validate(typmod);
    vector
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_send(input: PgVectorRef<'_>) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 * size_of::<i16>() + size_of_val(input.as_slice()));
    bytes.extend_from_slice(&(input.as_slice().len() as i16).to_be_bytes());
    bytes.extend_from_slice(&0_i16.to_be_bytes());
    for value in input.as_slice() {
        bytes.extend_from_slice(&value.to_be_bytes());
    }
    bytes
}

extension_sql!(
    r#"
CREATE TYPE pdb.vector (
    INPUT = pdb.vector_in,
    OUTPUT = pdb.vector_out,
    RECEIVE = pdb.vector_recv,
    SEND = pdb.vector_send,
    TYPMOD_IN = pdb.vector_typmod_in,
    TYPMOD_OUT = pdb.vector_typmod_out,
    INTERNALLENGTH = VARIABLE,
    ALIGNMENT = int4,
    STORAGE = external
);
"#,
    name = "pdb_vector_type",
    creates = [Type(PgVector)],
    requires = [
        "pdb_vector_shell",
        vector_in,
        vector_out,
        vector_recv,
        vector_send,
        vector_typmod_in,
        vector_typmod_out
    ]
);

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_coerce(input: PgVector, typmod: i32, _explicit: bool) -> PgVector {
    input.validate(typmod);
    input
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn float4_array_to_vector(input: Array<f32>, typmod: i32, _explicit: bool) -> PgVector {
    let vector = PgVector(
        input
            .iter()
            .map(|value| {
                value.unwrap_or_else(|| invalid_vector("vector elements must not be NULL"))
            })
            .collect(),
    );
    if unsafe { (*input.into_array_type()).ndim } != 1 {
        invalid_vector("vector array must be one-dimensional");
    }
    vector.validate(typmod);
    vector
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn float8_array_to_vector(input: Array<f64>, typmod: i32, _explicit: bool) -> PgVector {
    let vector = PgVector(
        input
            .iter()
            .map(|value| {
                value.unwrap_or_else(|| invalid_vector("vector elements must not be NULL")) as f32
            })
            .collect(),
    );
    if unsafe { (*input.into_array_type()).ndim } != 1 {
        invalid_vector("vector array must be one-dimensional");
    }
    vector.validate(typmod);
    vector
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_to_float4_array(input: PgVectorRef<'_>) -> Vec<f32> {
    input.as_slice().to_vec()
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_dims(input: PgVectorRef<'_>) -> i32 {
    input.as_slice().len() as i32
}

fn matching_dimensions(left: &PgVectorRef<'_>, right: &PgVectorRef<'_>) {
    if left.as_slice().len() != right.as_slice().len() {
        invalid_vector(format!(
            "vector dimensions differ: {} and {}",
            left.as_slice().len(),
            right.as_slice().len()
        ));
    }
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_l2_distance(left: PgVectorRef<'_>, right: PgVectorRef<'_>) -> f64 {
    matching_dimensions(&left, &right);
    distance::l2(left.as_slice(), right.as_slice())
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_negative_inner_product(left: PgVectorRef<'_>, right: PgVectorRef<'_>) -> f64 {
    matching_dimensions(&left, &right);
    distance::negative_inner_product(left.as_slice(), right.as_slice())
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_cosine_distance(left: PgVectorRef<'_>, right: PgVectorRef<'_>) -> f64 {
    matching_dimensions(&left, &right);
    distance::cosine(left.as_slice(), right.as_slice())
}

fn compare(left: &PgVectorRef<'_>, right: &PgVectorRef<'_>) -> Ordering {
    left.as_slice()
        .iter()
        .zip(right.as_slice())
        .map(|(a, b)| a.partial_cmp(b).expect("vector elements must be finite"))
        .find(|&ordering| ordering != Ordering::Equal)
        .unwrap_or_else(|| left.as_slice().len().cmp(&right.as_slice().len()))
}

#[pg_extern(schema = "pdb", immutable, parallel_safe)]
fn vector_cmp(left: PgVectorRef<'_>, right: PgVectorRef<'_>) -> i32 {
    match compare(&left, &right) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

macro_rules! comparison {
    ($name:ident, $test:expr) => {
        #[pg_extern(schema = "pdb", immutable, parallel_safe)]
        fn $name(left: PgVectorRef<'_>, right: PgVectorRef<'_>) -> bool {
            ($test)(compare(&left, &right))
        }
    };
}
comparison!(vector_lt, |order: Ordering| order.is_lt());
comparison!(vector_le, |order: Ordering| order.is_le());
comparison!(vector_eq, |order: Ordering| order.is_eq());
comparison!(vector_ne, |order: Ordering| order.is_ne());
comparison!(vector_ge, |order: Ordering| order.is_ge());
comparison!(vector_gt, |order: Ordering| order.is_gt());

extension_sql!(
    r#"
CREATE CAST (pdb.vector AS pdb.vector)
    WITH FUNCTION pdb.vector_coerce(pdb.vector, integer, boolean) AS IMPLICIT;
CREATE CAST (real[] AS pdb.vector)
    WITH FUNCTION pdb.float4_array_to_vector(real[], integer, boolean) AS ASSIGNMENT;
CREATE CAST (double precision[] AS pdb.vector)
    WITH FUNCTION pdb.float8_array_to_vector(double precision[], integer, boolean) AS ASSIGNMENT;
CREATE CAST (pdb.vector AS real[])
    WITH FUNCTION pdb.vector_to_float4_array(pdb.vector);
CREATE OPERATOR pg_catalog.<-> (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_l2_distance, COMMUTATOR = OPERATOR(pg_catalog.<->));
CREATE OPERATOR pg_catalog.<#> (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_negative_inner_product, COMMUTATOR = OPERATOR(pg_catalog.<#>));
CREATE OPERATOR pg_catalog.<=> (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_cosine_distance, COMMUTATOR = OPERATOR(pg_catalog.<=>));
CREATE OPERATOR pg_catalog.< (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_lt, COMMUTATOR = OPERATOR(pg_catalog.>), NEGATOR = OPERATOR(pg_catalog.>=));
CREATE OPERATOR pg_catalog.<= (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_le, COMMUTATOR = OPERATOR(pg_catalog.>=), NEGATOR = OPERATOR(pg_catalog.>));
CREATE OPERATOR pg_catalog.= (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_eq, COMMUTATOR = OPERATOR(pg_catalog.=), NEGATOR = OPERATOR(pg_catalog.<>), MERGES);
CREATE OPERATOR pg_catalog.<> (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_ne, COMMUTATOR = OPERATOR(pg_catalog.<>), NEGATOR = OPERATOR(pg_catalog.=));
CREATE OPERATOR pg_catalog.>= (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_ge, COMMUTATOR = OPERATOR(pg_catalog.<=), NEGATOR = OPERATOR(pg_catalog.<));
CREATE OPERATOR pg_catalog.> (LEFTARG = pdb.vector, RIGHTARG = pdb.vector,
    FUNCTION = pdb.vector_gt, COMMUTATOR = OPERATOR(pg_catalog.<), NEGATOR = OPERATOR(pg_catalog.<=));
CREATE OPERATOR CLASS pdb.vector_ops DEFAULT FOR TYPE pdb.vector USING btree AS
    OPERATOR 1 pg_catalog.<, OPERATOR 2 pg_catalog.<=, OPERATOR 3 pg_catalog.=, OPERATOR 4 pg_catalog.>=, OPERATOR 5 pg_catalog.>,
    FUNCTION 1 pdb.vector_cmp(pdb.vector, pdb.vector);
"#,
    name = "pdb_vector_operators",
    requires = [
        "pdb_vector_type",
        vector_coerce,
        float4_array_to_vector,
        float8_array_to_vector,
        vector_to_float4_array,
        vector_l2_distance,
        vector_negative_inner_product,
        vector_cosine_distance,
        vector_cmp,
        vector_lt,
        vector_le,
        vector_eq,
        vector_ne,
        vector_ge,
        vector_gt
    ]
);

extension_sql!(
    r#"
CREATE OPERATOR CLASS pdb.vector_l2_ops DEFAULT FOR TYPE pdb.vector USING bm25 AS STORAGE pdb.vector;
CREATE OPERATOR CLASS pdb.vector_cosine_ops FOR TYPE pdb.vector USING bm25 AS STORAGE pdb.vector;
CREATE OPERATOR CLASS pdb.vector_ip_ops FOR TYPE pdb.vector USING bm25 AS STORAGE pdb.vector;
CREATE OPERATOR CLASS pdb.vector_l2_ops DEFAULT FOR TYPE pdb.vector USING paradedb AS STORAGE pdb.vector;
CREATE OPERATOR CLASS pdb.vector_cosine_ops FOR TYPE pdb.vector USING paradedb AS STORAGE pdb.vector;
CREATE OPERATOR CLASS pdb.vector_ip_ops FOR TYPE pdb.vector USING paradedb AS STORAGE pdb.vector;
"#,
    name = "pdb_vector_opclasses",
    requires = ["pdb_vector_type", "bm25_ops_anyelement_operator"]
);

fn pgvector_compatibility_schema() -> &'static str {
    lookup_internal_function("_pgvector_compatibility(boolean, text[])")
        .expect("the `pdb._pgvector_compatibility(boolean, text[])` function should exist")
        .0
}

#[pg_extern(sql = "
CREATE FUNCTION pdb._pgvector_extension_event() RETURNS event_trigger
LANGUAGE c SECURITY DEFINER SET search_path = pg_catalog, pg_temp
AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
REVOKE ALL ON FUNCTION pdb._pgvector_extension_event() FROM PUBLIC;
")]
unsafe fn pgvector_extension_event(fcinfo: pg_sys::FunctionCallInfo) {
    let context = (*fcinfo).context;
    if context.is_null() || (*context).type_ != pg_sys::NodeTag::T_EventTriggerData {
        pgrx::error!("must be called as an event trigger");
    }
    let event = &*context.cast::<pg_sys::EventTriggerData>();
    let node = event.parsetree;
    let attach = match (*node).type_ {
        pg_sys::NodeTag::T_CreateExtensionStmt => {
            let statement = &*node.cast::<pg_sys::CreateExtensionStmt>();
            if CStr::from_ptr(statement.extname).to_bytes() != b"vector" {
                return;
            }
            true
        }
        pg_sys::NodeTag::T_AlterExtensionStmt => {
            let statement = &*node.cast::<pg_sys::AlterExtensionStmt>();
            if CStr::from_ptr(statement.extname).to_bytes() != b"vector" {
                return;
            }
            true
        }
        pg_sys::NodeTag::T_AlterObjectSchemaStmt => {
            let statement = &*node.cast::<pg_sys::AlterObjectSchemaStmt>();
            if statement.objectType != pg_sys::ObjectType::OBJECT_EXTENSION
                || CStr::from_ptr((*statement.object.cast::<pg_sys::String>()).sval).to_bytes()
                    != b"vector"
            {
                return;
            }
            true
        }
        pg_sys::NodeTag::T_DropStmt => {
            let statement = &*node.cast::<pg_sys::DropStmt>();
            let target = match statement.removeType {
                pg_sys::ObjectType::OBJECT_EXTENSION => "vector",
                pg_sys::ObjectType::OBJECT_SCHEMA => {
                    let schemas = PgList::<pg_sys::String>::from_pg(statement.objects)
                        .iter_ptr()
                        .map(|name| CStr::from_ptr((*name).sval).to_string_lossy().into_owned())
                        .collect::<Vec<_>>();
                    Spi::run_with_args(
                        &format!(
                            "SELECT {}._pgvector_compatibility(false, $1)",
                            pgvector_compatibility_schema()
                        ),
                        &[schemas.into()],
                    )
                    .expect("could not detach pgvector compatibility from dropped schemas");
                    return;
                }
                _ => return,
            };
            if !PgList::<pg_sys::String>::from_pg(statement.objects)
                .iter_ptr()
                .any(|name| CStr::from_ptr((*name).sval).to_bytes() == target.as_bytes())
            {
                return;
            }
            false
        }
        pg_sys::NodeTag::T_DropOwnedStmt => {
            let statement = &*node.cast::<pg_sys::DropOwnedStmt>();
            let Some(owner) = Spi::get_one::<pg_sys::Oid>(
                "SELECT extowner FROM pg_extension WHERE extname = 'vector'",
            )
            .expect("could not look up pgvector owner") else {
                return;
            };
            if !PgList::<pg_sys::RoleSpec>::from_pg(statement.roles)
                .iter_ptr()
                .any(|role| {
                    let role_oid = match (*role).roletype {
                        pg_sys::RoleSpecType::ROLESPEC_CURRENT_ROLE
                        | pg_sys::RoleSpecType::ROLESPEC_CURRENT_USER => pg_sys::GetOuterUserId(),
                        _ => pg_sys::get_rolespec_oid(role, false),
                    };
                    role_oid == owner
                })
            {
                return;
            }
            false
        }
        _ => return,
    };
    // Extension membership keeps these objects out of dumps. Detach before dropping
    // pgvector so its optional objects cannot cascade to the native extension.
    Spi::run(&format!(
        "SELECT {}._pgvector_compatibility({attach})",
        pgvector_compatibility_schema()
    ))
    .expect("could not update pgvector compatibility");
}

extension_sql!(
    r#"
CREATE FUNCTION pdb._pgvector_compatibility(attach boolean, detach_schemas text[] DEFAULT NULL) RETURNS void
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $compat$
DECLARE
    vector_schema text;
    vector_type oid;
    native_type oid := 'pdb.vector'::regtype;
    search_extension oid := (SELECT oid FROM pg_catalog.pg_extension WHERE extname = 'pg_search');
    cast_row record;
    existing_cast record;
    class_schema text;
    metric text;
    method text;
    object_row record;
    is_member boolean;
BEGIN
    SELECT n.nspname INTO vector_schema
    FROM pg_catalog.pg_extension e
    JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
    WHERE e.extname = 'vector';
    IF vector_schema IS NULL THEN
        RETURN;
    END IF;
    IF vector_schema = ANY(detach_schemas) THEN
        detach_schemas := NULL;
    END IF;
    vector_type := pg_catalog.format('%I.vector', vector_schema)::regtype;
    IF attach THEN
        FOR cast_row IN SELECT * FROM (VALUES
            (vector_type, native_type, 'i', 'IMPLICIT'),
            (native_type, vector_type, 'a', 'ASSIGNMENT')
        ) AS casts(source_type, target_type, context, keyword)
        LOOP
            SELECT castmethod, castcontext INTO existing_cast
            FROM pg_catalog.pg_cast
            WHERE castsource = cast_row.source_type AND casttarget = cast_row.target_type;
            IF FOUND THEN
                IF existing_cast.castmethod <> 'b' OR existing_cast.castcontext <> cast_row.context THEN
                    RAISE EXCEPTION 'incompatible existing cast between % and %',
                        cast_row.source_type::regtype, cast_row.target_type::regtype;
                END IF;
            ELSE
                EXECUTE pg_catalog.format('CREATE CAST (%s AS %s) WITHOUT FUNCTION AS %s',
                    cast_row.source_type::regtype, cast_row.target_type::regtype, cast_row.keyword);
            END IF;
        END LOOP;
        FOR class_schema IN
            SELECT vector_schema
            UNION ALL SELECT 'public' WHERE vector_schema <> 'public' AND to_regnamespace('public') IS NOT NULL
        LOOP
            FOREACH method IN ARRAY ARRAY['bm25', 'paradedb'] LOOP
                FOREACH metric IN ARRAY ARRAY['l2', 'cosine', 'ip'] LOOP
                    IF NOT EXISTS (
                        SELECT FROM pg_catalog.pg_opclass c
                        JOIN pg_catalog.pg_am a ON a.oid = c.opcmethod
                        WHERE c.opcintype = vector_type AND c.opcname = 'vector_' || metric || '_ops'
                            AND c.opcnamespace = class_schema::regnamespace AND a.amname = method
                    ) THEN
                        EXECUTE pg_catalog.format(
                            'CREATE OPERATOR CLASS %I.%I %s FOR TYPE %I.vector USING %I AS STORAGE %I.vector',
                            class_schema, 'vector_' || metric || '_ops',
                            CASE WHEN metric = 'l2' AND NOT EXISTS (
                                SELECT FROM pg_catalog.pg_opclass c
                                JOIN pg_catalog.pg_am a ON a.oid = c.opcmethod
                                WHERE c.opcintype = vector_type AND c.opcdefault AND a.amname = method
                            ) THEN 'DEFAULT' ELSE '' END,
                            vector_schema, method, vector_schema);
                    END IF;
                END LOOP;
            END LOOP;
        END LOOP;
    END IF;
    FOR object_row IN
        SELECT 'pg_catalog.pg_cast'::regclass AS classid, c.oid AS objid,
            pg_catalog.format('CAST (%s AS %s)', c.castsource::regtype, c.casttarget::regtype) AS identity
        FROM pg_catalog.pg_cast c
        WHERE detach_schemas IS NULL
          AND ((c.castsource = vector_type AND c.casttarget = native_type)
            OR (c.castsource = native_type AND c.casttarget = vector_type))
        UNION ALL
        SELECT 'pg_catalog.pg_opclass'::regclass, c.oid,
            pg_catalog.format('OPERATOR CLASS %I.%I USING %I', n.nspname, c.opcname, a.amname)
        FROM pg_catalog.pg_opclass c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.opcnamespace
        JOIN pg_catalog.pg_am a ON a.oid = c.opcmethod
        WHERE c.opcintype = vector_type AND a.amname IN ('bm25', 'paradedb')
            AND c.opcname IN ('vector_l2_ops', 'vector_cosine_ops', 'vector_ip_ops')
            AND (detach_schemas IS NULL OR n.nspname = ANY(detach_schemas))
        UNION
        SELECT 'pg_catalog.pg_opfamily'::regclass, f.oid,
            pg_catalog.format('OPERATOR FAMILY %I.%I USING %I', n.nspname, f.opfname, a.amname)
        FROM pg_catalog.pg_opfamily f
        JOIN pg_catalog.pg_namespace n ON n.oid = f.opfnamespace
        JOIN pg_catalog.pg_am a ON a.oid = f.opfmethod
        JOIN pg_catalog.pg_opclass c ON c.opcfamily = f.oid
        WHERE c.opcintype = vector_type AND a.amname IN ('bm25', 'paradedb')
            AND c.opcname IN ('vector_l2_ops', 'vector_cosine_ops', 'vector_ip_ops')
            AND (detach_schemas IS NULL OR n.nspname = ANY(detach_schemas))
    LOOP
        SELECT EXISTS (
            SELECT FROM pg_catalog.pg_depend d
            WHERE d.classid = object_row.classid AND d.objid = object_row.objid
                AND d.deptype = 'e' AND d.refobjid = search_extension
        ) INTO is_member;
        IF attach <> is_member THEN
            EXECUTE pg_catalog.format('ALTER EXTENSION pg_search %s %s',
                CASE WHEN attach THEN 'ADD' ELSE 'DROP' END, object_row.identity);
        END IF;
    END LOOP;
END;
$compat$;
REVOKE ALL ON FUNCTION pdb._pgvector_compatibility(boolean, text[]) FROM PUBLIC;

CREATE EVENT TRIGGER pdb_pgvector_install
    ON ddl_command_end WHEN TAG IN ('CREATE EXTENSION', 'ALTER EXTENSION')
    EXECUTE FUNCTION pdb._pgvector_extension_event();
CREATE EVENT TRIGGER pdb_pgvector_drop
    ON ddl_command_start WHEN TAG IN ('DROP EXTENSION', 'DROP SCHEMA', 'DROP OWNED')
    EXECUTE FUNCTION pdb._pgvector_extension_event();
DO $compat$ BEGIN PERFORM pdb._pgvector_compatibility(true); END $compat$;
"#,
    name = "pdb_vector_pgvector_compat",
    requires = [
        "pdb_vector_opclasses",
        "pdb_vector_operators",
        pgvector_extension_event
    ]
);

const MAX_ESTIMATOR_QUERIES: usize = 256;
const ESTIMATOR_SAMPLE_ROWS: usize = 1_000;
const HELD_OUT_ESTIMATOR_QUERIES: usize = 100;
#[cfg(feature = "pg_test")]
const EXACT_E_AUDIT_QUERY_COUNT: usize = 100;
#[cfg(feature = "pg_test")]
const EXACT_E_AUDIT_SAMPLE_ROWS: usize = 1_000;
#[cfg(feature = "pg_test")]
const REAL_QUERY_EXACT_E_PROTOCOL: &str = "REAL_QUERY_EXACT_E_BQ4";
#[cfg(feature = "pg_test")]
const HELD_OUT_EXACT_E_PROTOCOL: &str = "HELD_OUT_EXACT_E_BQ4";
#[cfg(feature = "pg_test")]
const EXACT_E_CONE_PROTOCOL: &str = "ALL_CLUSTERS_EXACT_E_CONE_K10_KAPPA2";

#[cfg(feature = "pg_test")]
type ExactEAuditRow = (
    name!(source, String),
    name!(protocol, String),
    name!(depth, i32),
    name!(bias, f32),
    name!(spread, f32),
    name!(sample_count, i32),
    name!(residual_norm_squared_sample_count, i64),
    name!(residual_norm_squared_mean, f64),
    name!(residual_norm_squared_spread, f64),
    name!(residual_norm_squared_p95, f64),
    name!(residual_norm_squared_p99, f64),
    name!(residual_norm_squared_max, f64),
    name!(gamma_sample_count, i64),
    name!(gamma_mean, f64),
    name!(gamma_spread, f64),
    name!(gamma_p95, f64),
    name!(gamma_p99, f64),
    name!(gamma_max, f64),
    name!(corrected_error_ratio_sample_count, i64),
    name!(corrected_error_ratio_mean, f64),
    name!(corrected_error_ratio_spread, f64),
    name!(corrected_error_ratio_p95, f64),
    name!(corrected_error_ratio_p99, f64),
    name!(corrected_error_ratio_max, f64),
    name!(sigma_sample_count, i64),
    name!(sigma_mean, f64),
    name!(sigma_spread, f64),
    name!(sigma_p95, f64),
    name!(sigma_p99, f64),
    name!(sigma_max, f64),
    name!(gamma_diagnostics, JsonB),
);

#[cfg(feature = "pg_test")]
type ExactEConeAuditRow = (
    name!(protocol, String),
    name!(depth, i32),
    name!(kappa, f32),
    name!(query_count, i32),
    name!(top_k, i32),
    name!(mean_scored_rows, f64),
    name!(mean_survivor_rows, f64),
    name!(mean_survivor_docs, f64),
    name!(mean_survivor_fraction, f64),
    name!(mean_candidate_recall, f64),
    name!(min_candidate_recall, f64),
    name!(queries_with_miss, i32),
    name!(final_depth, bool),
);

/// Measures normalized quantized-estimator errors without running a search.
///
/// The work is approximately 1,000 sampled rows times the query count per depth. It takes seconds
/// on a warm index and is not intended for per-request use.
///
/// # Errors
///
/// Returns an error for invalid input, a partitioned parent, or unavailable quantized storage.
#[allow(clippy::type_complexity)]
#[pg_extern(
    name = "vector_estimator_info",
    sql = r#"
CREATE FUNCTION pdb.vector_estimator_info(
    index regclass,
    field text,
    queries pdb.vector[] DEFAULT NULL
) RETURNS TABLE(
    depth integer,
    bias real,
    spread real,
    sample_rows integer,
    query_count integer,
    query_source text
)
STABLE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_estimator_info_internal_wrapper';
"#,
    requires = ["pdb_vector_type"]
)]
fn vector_estimator_info_internal(
    index: Option<IndexOid>,
    field: Option<String>,
    queries: Option<AnyArray>,
) -> Result<
    TableIterator<
        'static,
        (
            name!(depth, i32),
            name!(bias, f32),
            name!(spread, f32),
            name!(sample_rows, i32),
            name!(query_count, i32),
            name!(query_source, String),
        ),
    >,
> {
    let index = index.context("index must not be NULL")?;
    let field = field.context("field must not be NULL")?;
    // Preserve the catalog-only parent diagnostic before opening index data.
    reject_partitioned_index(index.oid(), PartitionedIndexOperation::EstimatorInfo)?;
    let index = index.read();
    ensure!(index.is_usable(), "index is not valid, ready, and live");

    let (search_reader, vector_field, vector_options) = open_vector_field(&index, &field)?;
    let expected_dim = vector_options.dim();
    ensure_quantized_segments(&search_reader, vector_field, &field)?;

    let membership_rows = search_reader
        .segment_readers()
        .iter()
        .map(|segment_reader| -> Result<u64> {
            if !is_quantized(segment_reader, vector_field)? {
                return Ok(0);
            }
            let vector_index = segment_reader.vector_index(vector_field)?;
            u64::try_from(vector_index.live_posting_row_count(segment_reader.alive_bitset())?)
                .context("live posting-membership row count exceeds u64")
        })
        .collect::<Result<Vec<_>>>()?;
    let sample_rows = allocate_sample_rows(&membership_rows, ESTIMATOR_SAMPLE_ROWS);
    ensure!(
        sample_rows.iter().sum::<usize>() != 0,
        "field {field:?} has no visible IVF posting-membership rows to diagnose"
    );

    let (queries, query_source) = match queries {
        Some(queries) => {
            let queries = decode_estimator_queries(&queries, expected_dim)?
                .into_iter()
                .map(|values| VectorEstimatorQuery {
                    values,
                    excluded_doc_id: None,
                })
                .map(|query| (None, query))
                .collect();
            (queries, "provided")
        }
        None => (
            sample_held_out_queries(&search_reader, vector_field)?,
            "held_out",
        ),
    };
    let estimator_source = match query_source {
        "provided" => VectorEstimatorSource::Provided,
        "held_out" => VectorEstimatorSource::HeldOut,
        _ => unreachable!("query source is selected above"),
    };

    let mut measurements: Option<VectorEstimatorMeasurements> = None;
    for (target_segment, (segment_reader, &segment_sample_rows)) in search_reader
        .segment_readers()
        .iter()
        .zip(&sample_rows)
        .enumerate()
    {
        if segment_sample_rows == 0 {
            continue;
        }
        let vector_index = segment_reader.vector_index(vector_field)?;
        let target_queries = queries
            .iter()
            .map(|(origin_segment, query)| VectorEstimatorQuery {
                values: query.values.clone(),
                excluded_doc_id: (*origin_segment == Some(target_segment))
                    .then_some(query.excluded_doc_id)
                    .flatten(),
            })
            .collect::<Vec<_>>();
        let segment_measurements = vector_index
            .measure_estimator_queries(
                estimator_source,
                &target_queries,
                segment_sample_rows,
                segment_reader.alive_bitset(),
            )?
            .with_context(|| {
                format!(
                    "visible segment {} has sampled rows but no quantized storage for field {field:?}",
                    segment_reader.segment_id().short_uuid_string()
                )
            })?;
        merge_estimator_measurements(&mut measurements, segment_measurements)?;
    }

    let measurements =
        measurements.context("no visible quantized segment supplied estimator measurements")?;
    ensure!(
        measurements.source() == estimator_source,
        "estimator measurement source does not match the requested query source"
    );
    let sample_rows = i32::try_from(measurements.sample_rows())
        .context("estimator sample-row count exceeds SQL integer range")?;
    let query_count = i32::try_from(measurements.query_count())
        .context("estimator query count exceeds SQL integer range")?;
    let rows = measurements
        .aggregate()
        .iter()
        .enumerate()
        .map(|(depth, moments)| {
            Ok((
                i32::try_from(depth + 1).context("quantization depth exceeds SQL integer range")?,
                measurement_to_real(
                    moments
                        .bias()
                        .context("estimator depth has no finite bias measurements")?,
                    "estimator bias",
                )?,
                measurement_to_real(
                    moments
                        .spread()
                        .context("estimator depth has no finite spread measurements")?,
                    "estimator spread",
                )?,
                sample_rows,
                query_count,
                query_source.to_string(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(TableIterator::new(rows))
}

/// Measures exact-error estimator diagnostics without changing index settings.
///
/// # Errors
///
/// Returns an error for invalid input or unavailable quantized storage.
#[cfg(feature = "pg_test")]
#[pg_extern(
    name = "vector_error_audit",
    sql = r#"
CREATE FUNCTION paradedb.vector_error_audit(
    index regclass,
    field text,
    queries pdb.vector[]
) RETURNS TABLE(
    source text,
    protocol text,
    depth integer,
    bias real,
    spread real,
    sample_count integer,
    residual_norm_squared_sample_count bigint,
    residual_norm_squared_mean double precision,
    residual_norm_squared_spread double precision,
    residual_norm_squared_p95 double precision,
    residual_norm_squared_p99 double precision,
    residual_norm_squared_max double precision,
    gamma_sample_count bigint,
    gamma_mean double precision,
    gamma_spread double precision,
    gamma_p95 double precision,
    gamma_p99 double precision,
    gamma_max double precision,
    corrected_error_ratio_sample_count bigint,
    corrected_error_ratio_mean double precision,
    corrected_error_ratio_spread double precision,
    corrected_error_ratio_p95 double precision,
    corrected_error_ratio_p99 double precision,
    corrected_error_ratio_max double precision,
    sigma_sample_count bigint,
    sigma_mean double precision,
    sigma_spread double precision,
    sigma_p95 double precision,
    sigma_p99 double precision,
    sigma_max double precision,
    gamma_diagnostics jsonb
)
STABLE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_error_audit_internal_wrapper';
"#,
    requires = ["pdb_vector_type"]
)]
fn vector_error_audit_internal(
    index: Option<PgRelation>,
    field: Option<String>,
    queries: Option<AnyArray>,
) -> Result<
    TableIterator<
        'static,
        (
            name!(source, String),
            name!(protocol, String),
            name!(depth, i32),
            name!(bias, f32),
            name!(spread, f32),
            name!(sample_count, i32),
            name!(residual_norm_squared_sample_count, i64),
            name!(residual_norm_squared_mean, f64),
            name!(residual_norm_squared_spread, f64),
            name!(residual_norm_squared_p95, f64),
            name!(residual_norm_squared_p99, f64),
            name!(residual_norm_squared_max, f64),
            name!(gamma_sample_count, i64),
            name!(gamma_mean, f64),
            name!(gamma_spread, f64),
            name!(gamma_p95, f64),
            name!(gamma_p99, f64),
            name!(gamma_max, f64),
            name!(corrected_error_ratio_sample_count, i64),
            name!(corrected_error_ratio_mean, f64),
            name!(corrected_error_ratio_spread, f64),
            name!(corrected_error_ratio_p95, f64),
            name!(corrected_error_ratio_p99, f64),
            name!(corrected_error_ratio_max, f64),
            name!(sigma_sample_count, i64),
            name!(sigma_mean, f64),
            name!(sigma_spread, f64),
            name!(sigma_p95, f64),
            name!(sigma_p99, f64),
            name!(sigma_max, f64),
            name!(gamma_diagnostics, JsonB),
        ),
    >,
> {
    let index = index.context("index must not be NULL")?;
    let field = field.context("field must not be NULL")?;
    let queries = queries.context("queries must not be NULL")?;
    let index_oid = index.oid();
    reject_partitioned_index(index_oid, PartitionedIndexOperation::ErrorAudit)?;
    drop(index);

    let index = PgSearchRelation::with_lock(index_oid, pg_sys::AccessShareLock as _);
    ensure!(
        unsafe { pg_sys::get_rel_relkind(index.oid()) as u8 } == pg_sys::RELKIND_INDEX,
        "vector error audit requires a physical index"
    );
    ensure!(
        unsafe { (*index.rd_rel).relam.is_paradedb_am() },
        "vector error audit requires a ParadeDB index"
    );
    ensure!(index.is_usable(), "index is not valid, ready, and live");

    let (search_reader, vector_field, vector_options) = open_vector_field(&index, &field)?;
    let expected_dim = vector_options.dim();
    ensure_quantized_segments(&search_reader, vector_field, &field)?;
    let (external_queries, input_query_count) = decode_queries_capped(
        &queries,
        expected_dim,
        EXACT_E_AUDIT_QUERY_COUNT,
        "error audit",
    )?;
    ensure!(
        input_query_count >= EXACT_E_AUDIT_QUERY_COUNT,
        "vector error audit requires at least {EXACT_E_AUDIT_QUERY_COUNT} queries; received {input_query_count}"
    );
    debug_assert_eq!(external_queries.len(), EXACT_E_AUDIT_QUERY_COUNT);
    let external_queries = external_queries
        .into_iter()
        .map(|values| VectorEstimatorQuery {
            values,
            excluded_doc_id: None,
        })
        .collect::<Vec<_>>();

    let membership_rows = search_reader
        .segment_readers()
        .iter()
        .map(|segment_reader| -> Result<u64> {
            if !is_quantized(segment_reader, vector_field)? {
                return Ok(0);
            }
            let vector_index = segment_reader.vector_index(vector_field)?;
            u64::try_from(vector_index.live_posting_row_count(segment_reader.alive_bitset())?)
                .context("live posting-membership row count exceeds u64")
        })
        .collect::<Result<Vec<_>>>()?;
    let sample_rows = allocate_sample_rows(&membership_rows, EXACT_E_AUDIT_SAMPLE_ROWS);
    ensure!(
        sample_rows.iter().sum::<usize>() != 0,
        "field {field:?} has no visible IVF posting-membership rows to audit"
    );

    let distinct_rows = search_reader
        .segment_readers()
        .iter()
        .map(|segment_reader| -> Result<u64> {
            if !is_quantized(segment_reader, vector_field)? {
                return Ok(0);
            }
            let vector_index = segment_reader.vector_index(vector_field)?;
            u64::try_from(vector_index.live_distinct_vector_count(segment_reader.alive_bitset())?)
                .context("live distinct-vector count exceeds u64")
        })
        .collect::<Result<Vec<_>>>()?;
    let held_out_allocations = allocate_sample_rows(&distinct_rows, EXACT_E_AUDIT_QUERY_COUNT);
    ensure!(
        held_out_allocations.iter().sum::<usize>() == EXACT_E_AUDIT_QUERY_COUNT,
        "vector error audit requires at least {EXACT_E_AUDIT_QUERY_COUNT} visible stored vectors; found {}",
        distinct_rows.iter().sum::<u64>()
    );

    let mut held_out_queries = Vec::with_capacity(EXACT_E_AUDIT_QUERY_COUNT);
    for (origin_segment, (segment_reader, &segment_query_count)) in search_reader
        .segment_readers()
        .iter()
        .zip(&held_out_allocations)
        .enumerate()
    {
        if segment_query_count == 0 {
            continue;
        }
        let vector_index = segment_reader.vector_index(vector_field)?;
        let segment_queries = vector_index
            .sample_estimator_pseudo_queries(segment_query_count, segment_reader.alive_bitset())?
            .with_context(|| {
                format!(
                    "visible segment {} has vectors but no quantized storage for field {field:?}",
                    segment_reader.segment_id().short_uuid_string()
                )
            })?;
        ensure!(
            segment_queries.len() == segment_query_count,
            "segment {} returned {} held-out exact-E queries; expected {segment_query_count}",
            segment_reader.segment_id().short_uuid_string(),
            segment_queries.len()
        );
        ensure!(
            segment_queries
                .iter()
                .all(|query| query.excluded_doc_id.is_some()),
            "held-out exact-E queries from their origin segment must carry a document id"
        );
        held_out_queries.extend(
            segment_queries
                .into_iter()
                .map(|query| (origin_segment, query)),
        );
    }
    debug_assert_eq!(held_out_queries.len(), EXACT_E_AUDIT_QUERY_COUNT);

    let mut real_measurements: Option<VectorErrorAuditMeasurements> = None;
    let mut held_out_measurements: Option<VectorErrorAuditMeasurements> = None;
    for (target_segment, (segment_reader, &segment_sample_rows)) in search_reader
        .segment_readers()
        .iter()
        .zip(&sample_rows)
        .enumerate()
    {
        if segment_sample_rows == 0 {
            continue;
        }
        let vector_index = segment_reader.vector_index(vector_field)?;
        let segment_real = vector_index
            .audit_error_queries(
                VectorEstimatorSource::Provided,
                &external_queries,
                segment_sample_rows,
                segment_reader.alive_bitset(),
            )?
            .with_context(|| {
                format!(
                    "visible segment {} has sampled rows but no quantized storage for field {field:?}",
                    segment_reader.segment_id().short_uuid_string()
                )
            })?;
        merge_exact_e_measurements(&mut real_measurements, segment_real)?;

        let segment_held_out_queries = held_out_queries
            .iter()
            .map(|(origin_segment, query)| VectorEstimatorQuery {
                values: query.values.clone(),
                excluded_doc_id: if *origin_segment == target_segment {
                    query.excluded_doc_id
                } else {
                    None
                },
            })
            .collect::<Vec<_>>();
        let segment_held_out = vector_index
            .audit_error_queries(
                VectorEstimatorSource::HeldOut,
                &segment_held_out_queries,
                segment_sample_rows,
                segment_reader.alive_bitset(),
            )?
            .with_context(|| {
                format!(
                    "visible segment {} has sampled rows but no quantized storage for field {field:?}",
                    segment_reader.segment_id().short_uuid_string()
                )
            })?;
        merge_exact_e_measurements(&mut held_out_measurements, segment_held_out)?;
    }

    let held_out_measurements = held_out_measurements
        .context("no visible quantized segment supplied held-out exact-E measurements")?;
    let real_measurements = real_measurements
        .context("no visible quantized segment supplied real-query exact-E measurements")?;
    let mut rows = exact_e_audit_rows(&held_out_measurements)?;
    rows.extend(exact_e_audit_rows(&real_measurements)?);
    Ok(TableIterator::new(rows))
}

/// Measures confidence-band survivor behavior across all clusters.
///
/// # Errors
///
/// Returns an error for invalid input or unavailable quantized storage.
#[cfg(feature = "pg_test")]
#[pg_extern(
    name = "vector_error_cone_audit",
    sql = r#"
CREATE FUNCTION paradedb.vector_error_cone_audit(
    index regclass,
    field text,
    queries pdb.vector[]
) RETURNS TABLE(
    protocol text,
    depth integer,
    kappa real,
    query_count integer,
    top_k integer,
    mean_scored_rows double precision,
    mean_survivor_rows double precision,
    mean_survivor_docs double precision,
    mean_survivor_fraction double precision,
    mean_candidate_recall double precision,
    min_candidate_recall double precision,
    queries_with_miss integer,
    final_depth boolean
)
STABLE PARALLEL UNSAFE
LANGUAGE c
AS 'MODULE_PATHNAME', 'vector_error_cone_audit_internal_wrapper';
"#,
    requires = ["pdb_vector_type"]
)]
fn vector_error_cone_audit_internal(
    index: Option<PgRelation>,
    field: Option<String>,
    queries: Option<AnyArray>,
) -> Result<
    TableIterator<
        'static,
        (
            name!(protocol, String),
            name!(depth, i32),
            name!(kappa, f32),
            name!(query_count, i32),
            name!(top_k, i32),
            name!(mean_scored_rows, f64),
            name!(mean_survivor_rows, f64),
            name!(mean_survivor_docs, f64),
            name!(mean_survivor_fraction, f64),
            name!(mean_candidate_recall, f64),
            name!(min_candidate_recall, f64),
            name!(queries_with_miss, i32),
            name!(final_depth, bool),
        ),
    >,
> {
    let index = index.context("index must not be NULL")?;
    let field = field.context("field must not be NULL")?;
    let queries = queries.context("queries must not be NULL")?;
    let index_oid = index.oid();
    reject_partitioned_index(index_oid, PartitionedIndexOperation::ErrorConeAudit)?;
    drop(index);

    let index = PgSearchRelation::with_lock(index_oid, pg_sys::AccessShareLock as _);
    ensure!(
        unsafe { pg_sys::get_rel_relkind(index.oid()) as u8 } == pg_sys::RELKIND_INDEX,
        "vector error cone audit requires a physical index"
    );
    ensure!(
        unsafe { (*index.rd_rel).relam.is_paradedb_am() },
        "vector error cone audit requires a ParadeDB index"
    );
    ensure!(index.is_usable(), "index is not valid, ready, and live");

    let (search_reader, vector_field, vector_options) = open_vector_field(&index, &field)?;
    let expected_dim = vector_options.dim();
    ensure_quantized_segments(&search_reader, vector_field, &field)?;
    let (external_queries, input_query_count) = decode_queries_capped(
        &queries,
        expected_dim,
        EXACT_E_AUDIT_QUERY_COUNT,
        "error cone audit",
    )?;
    ensure!(
        input_query_count == EXACT_E_AUDIT_QUERY_COUNT,
        "vector error cone audit requires exactly {EXACT_E_AUDIT_QUERY_COUNT} queries; received {input_query_count}"
    );
    let external_queries = external_queries
        .into_iter()
        .map(|values| VectorEstimatorQuery {
            values,
            excluded_doc_id: None,
        })
        .collect::<Vec<_>>();

    let mut vector_segments = Vec::new();
    for segment_reader in search_reader.segment_readers() {
        if is_quantized(segment_reader, vector_field)? {
            let vector_index = segment_reader.vector_index(vector_field)?;
            if vector_index.num_vectors() != 0 {
                vector_segments.push((segment_reader, vector_index));
            }
        }
    }
    ensure!(
        vector_segments.len() == 1,
        "vector error cone audit requires exactly one non-empty vector segment; found {}",
        vector_segments.len()
    );
    let (segment_reader, vector_index) = vector_segments.into_iter().next().unwrap();
    let measurements = vector_index
        .audit_error_cone(&external_queries, segment_reader.alive_bitset())?
        .with_context(|| {
            format!(
                "segment {} has no quantized IVF storage for field {field:?}",
                segment_reader.segment_id().short_uuid_string()
            )
        })?;
    Ok(TableIterator::new(exact_e_cone_audit_rows(&measurements)?))
}

/// Whether the segment stores the field's vectors quantized.
fn is_quantized(segment: &tantivy::SegmentReader, field: tantivy::schema::Field) -> Result<bool> {
    Ok(segment
        .vector_index(field)?
        .info()?
        .is_some_and(|info| info.quantized_layers.is_some()))
}

/// Requires a visible quantized segment and identifies Plain segments excluded from diagnostics.
fn ensure_quantized_segments(
    reader: &SearchIndexReader,
    field: tantivy::schema::Field,
    name: &str,
) -> Result<()> {
    let mut quantized = false;
    let mut skipped = 0;
    for segment in reader.segment_readers() {
        match segment.vector_index(field)?.info()? {
            Some(info) if info.quantized_layers.is_some() => quantized = true,
            Some(_) => skipped += 1,
            None => {}
        }
    }
    if skipped > 0 {
        pgrx::notice!("skipped {skipped} unquantized segment(s) for vector field {name:?}");
    }
    ensure!(
        quantized,
        "field {name:?} has no visible quantized segment; nothing to diagnose"
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum PartitionedIndexOperation {
    EstimatorInfo,
    #[cfg(feature = "pg_test")]
    ErrorAudit,
    #[cfg(feature = "pg_test")]
    ErrorConeAudit,
}

fn reject_partitioned_index(
    index_oid: pg_sys::Oid,
    operation: PartitionedIndexOperation,
) -> Result<()> {
    let relkind = unsafe { pg_sys::get_rel_relkind(index_oid) as u8 };
    if relkind != pg_sys::RELKIND_PARTITIONED_INDEX {
        return Ok(());
    }

    let children = Spi::get_one_with_args::<Vec<String>>(
        "SELECT ARRAY_AGG(c.oid::regclass::text ORDER BY c.oid::regclass::text) \
         FROM pg_inherits i \
         JOIN pg_class c ON c.oid = i.inhrelid \
         WHERE i.inhparent = $1",
        &[index_oid.into()],
    )?
    .unwrap_or_default();
    let children = if children.is_empty() {
        "<none>".to_string()
    } else {
        children.join(", ")
    };
    let (message, hint) = match operation {
        PartitionedIndexOperation::EstimatorInfo => (
            format!(
                "cannot diagnose a partitioned index parent; child indexes: {children}; run vector_estimator_info for each child index"
            ),
            "run pdb.vector_estimator_info for each child index individually".to_string(),
        ),
        #[cfg(feature = "pg_test")]
        PartitionedIndexOperation::ErrorAudit => (
            format!(
                "cannot audit exact-E on a partitioned index parent; child indexes: {children}; audit each child index individually with paradedb.vector_error_audit"
            ),
            "call paradedb.vector_error_audit for each child index individually".to_string(),
        ),
        #[cfg(feature = "pg_test")]
        PartitionedIndexOperation::ErrorConeAudit => (
            format!(
                "cannot audit an exact-E cone on a partitioned index parent; child indexes: {children}; audit each child index individually with paradedb.vector_error_cone_audit"
            ),
            "call paradedb.vector_error_cone_audit for each child index individually".to_string(),
        ),
    };
    pgrx::pg_sys::panic::ErrorReport::new(
        pgrx::PgSqlErrorCode::ERRCODE_WRONG_OBJECT_TYPE,
        message,
        pgrx::function_name!(),
    )
    .set_hint(hint)
    .report(pgrx::PgLogLevel::ERROR);
    Ok(())
}

fn decode_estimator_queries(queries: &AnyArray, expected_dim: usize) -> Result<Vec<Vec<f32>>> {
    let (queries, input_count) =
        decode_queries_capped(queries, expected_dim, MAX_ESTIMATOR_QUERIES, "estimator")?;
    ensure!(
        input_count <= MAX_ESTIMATOR_QUERIES,
        "vector_estimator_info accepts at most {MAX_ESTIMATOR_QUERIES} queries; received {input_count}"
    );
    Ok(queries)
}

fn decode_queries_capped(
    queries: &AnyArray,
    expected_dim: usize,
    max_queries: usize,
    query_kind: &str,
) -> Result<(Vec<Vec<f32>>, usize)> {
    let element_oid = unsafe { pg_sys::get_element_type(queries.oid()) };
    ensure!(
        is_vector_oid(element_oid),
        "queries must have type pdb.vector[] or pgvector vector[]"
    );

    let array = queries
        .value::<pgrx::Array<pg_sys::Datum>>()?
        .context("could not decode queries pdb.vector[]")?;
    let mut decoded = Vec::new();
    let mut input_count = 0usize;
    for (query_idx, datum) in array.iter().enumerate() {
        let datum =
            datum.with_context(|| format!("{query_kind} query {} is NULL", query_idx + 1))?;
        // SAFETY: `element_oid` is a supported vector type and `datum` is non-null.
        let query = unsafe { PgVector::from_polymorphic_datum(datum, false, element_oid) }
            .with_context(|| format!("could not decode {query_kind} query {}", query_idx + 1))?;
        ensure!(
            query.0.len() == expected_dim,
            "{query_kind} query {} has dimension {}; expected {expected_dim}",
            query_idx + 1,
            query.0.len()
        );
        input_count += 1;
        if decoded.len() < max_queries {
            decoded.push(query.0);
        }
    }
    ensure!(input_count != 0, "queries must not be empty");
    Ok((decoded, input_count))
}

fn allocate_sample_rows(membership_rows: &[u64], requested: usize) -> Vec<usize> {
    let total = membership_rows
        .iter()
        .copied()
        .map(u128::from)
        .sum::<u128>();
    if total == 0 || requested == 0 {
        return vec![0; membership_rows.len()];
    }
    let target = total.min(requested as u128) as usize;
    let mut allocations = Vec::with_capacity(membership_rows.len());
    let mut remainders = Vec::with_capacity(membership_rows.len());
    let mut allocated = 0usize;
    for (segment, &rows) in membership_rows.iter().enumerate() {
        let numerator = u128::from(rows) * target as u128;
        let floor = (numerator / total) as usize;
        allocations.push(floor);
        remainders.push((numerator % total, segment));
        allocated += floor;
    }

    remainders.sort_unstable_by(
        |(left_remainder, left_segment), (right_remainder, right_segment)| {
            right_remainder
                .cmp(left_remainder)
                .then_with(|| left_segment.cmp(right_segment))
        },
    );
    for &(_, segment) in remainders.iter().take(target - allocated) {
        allocations[segment] += 1;
    }
    allocations
}

fn sample_held_out_queries(
    search_reader: &SearchIndexReader,
    vector_field: tantivy::schema::Field,
) -> Result<Vec<(Option<usize>, VectorEstimatorQuery)>> {
    let distinct_rows = search_reader
        .segment_readers()
        .iter()
        .map(|segment_reader| -> Result<u64> {
            if !is_quantized(segment_reader, vector_field)? {
                return Ok(0);
            }
            let vector_index = segment_reader.vector_index(vector_field)?;
            u64::try_from(vector_index.live_distinct_vector_count(segment_reader.alive_bitset())?)
                .context("live distinct-vector count exceeds u64")
        })
        .collect::<Result<Vec<_>>>()?;
    let allocations = allocate_sample_rows(&distinct_rows, HELD_OUT_ESTIMATOR_QUERIES);
    let total_distinct = distinct_rows.iter().sum::<u64>();
    ensure!(
        allocations.iter().sum::<usize>() == HELD_OUT_ESTIMATOR_QUERIES,
        "vector_estimator_info held-out mode requires at least {HELD_OUT_ESTIMATOR_QUERIES} visible stored vectors; found {total_distinct}"
    );

    let mut queries = Vec::with_capacity(HELD_OUT_ESTIMATOR_QUERIES);
    for (origin_segment, (segment_reader, &query_count)) in search_reader
        .segment_readers()
        .iter()
        .zip(&allocations)
        .enumerate()
    {
        if query_count == 0 {
            continue;
        }
        let vector_index = segment_reader.vector_index(vector_field)?;
        let segment_queries = vector_index
            .sample_estimator_pseudo_queries(query_count, segment_reader.alive_bitset())?
            .with_context(|| {
                format!(
                    "visible segment {} has vectors but no quantized storage",
                    segment_reader.segment_id().short_uuid_string()
                )
            })?;
        ensure!(
            segment_queries.len() == query_count,
            "segment {} returned {} held-out estimator queries; expected {query_count}",
            segment_reader.segment_id().short_uuid_string(),
            segment_queries.len()
        );
        ensure!(
            segment_queries
                .iter()
                .all(|query| query.excluded_doc_id.is_some()),
            "held-out estimator queries must carry their source document id"
        );
        queries.extend(
            segment_queries
                .into_iter()
                .map(|query| (Some(origin_segment), query)),
        );
    }
    ensure!(
        queries.len() == HELD_OUT_ESTIMATOR_QUERIES,
        "held-out estimator query count does not match its deterministic allocation"
    );
    Ok(queries)
}

fn merge_estimator_measurements(
    aggregate: &mut Option<VectorEstimatorMeasurements>,
    segment: VectorEstimatorMeasurements,
) -> Result<()> {
    if let Some(aggregate) = aggregate {
        aggregate.merge(&segment)?;
    } else {
        *aggregate = Some(segment);
    }
    Ok(())
}

fn measurement_to_real(value: f64, label: &str) -> Result<f32> {
    ensure!(
        value.is_finite() && value.abs() <= f64::from(f32::MAX),
        "{label} is outside the SQL real range"
    );
    Ok(value as f32)
}

#[cfg(feature = "pg_test")]
fn calibration_source_label(source: VectorEstimatorSource) -> &'static str {
    match source {
        VectorEstimatorSource::HeldOut => "held_out",
        VectorEstimatorSource::Provided => "real_query",
    }
}

#[cfg(feature = "pg_test")]
fn exact_e_protocol(source: VectorEstimatorSource) -> &'static str {
    match source {
        VectorEstimatorSource::HeldOut => HELD_OUT_EXACT_E_PROTOCOL,
        VectorEstimatorSource::Provided => REAL_QUERY_EXACT_E_PROTOCOL,
    }
}

#[cfg(feature = "pg_test")]
fn merge_exact_e_measurements(
    aggregate: &mut Option<VectorErrorAuditMeasurements>,
    segment: VectorErrorAuditMeasurements,
) -> Result<()> {
    if let Some(aggregate) = aggregate {
        aggregate.merge(&segment)?;
    } else {
        *aggregate = Some(segment);
    }
    Ok(())
}

#[cfg(feature = "pg_test")]
#[derive(Clone, Copy)]
struct DistributionSummary {
    sample_count: i64,
    mean: f64,
    spread: f64,
    min: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

#[cfg(feature = "pg_test")]
fn moment_count(moments: &VectorAuditMoments, label: &str) -> Result<i64> {
    i64::try_from(moments.sample_count)
        .with_context(|| format!("{label} sample count exceeds SQL bigint range"))
}

#[cfg(feature = "pg_test")]
fn distribution_summary(moments: &VectorAuditMoments, label: &str) -> Result<DistributionSummary> {
    Ok(DistributionSummary {
        sample_count: moment_count(moments, label)?,
        mean: moments
            .mean()
            .with_context(|| format!("{label} has no finite measurements"))?,
        spread: moments
            .spread()
            .with_context(|| format!("{label} has no finite measurements"))?,
        min: (moments.sample_count != 0)
            .then_some(moments.min)
            .with_context(|| format!("{label} has no finite measurements"))?,
        p50: moments
            .p50()
            .with_context(|| format!("{label} has no finite measurements"))?,
        p95: moments
            .p95()
            .with_context(|| format!("{label} has no finite measurements"))?,
        p99: moments
            .p99()
            .with_context(|| format!("{label} has no finite measurements"))?,
        max: (moments.sample_count != 0)
            .then_some(moments.max)
            .with_context(|| format!("{label} has no finite measurements"))?,
    })
}

#[cfg(feature = "pg_test")]
fn gamma_diagnostics_json(
    diagnostics: &tantivy::vector::diagnostics::VectorErrorDepthMeasurements,
) -> Result<JsonB> {
    let stored = distribution_summary(&diagnostics.stored_gamma, "stored gamma")?;
    let raw = distribution_summary(&diagnostics.raw_gamma, "raw gamma")?;
    let round_trip = &diagnostics.gamma_round_trip_band_error;
    Ok(JsonB(serde_json::json!({
        "stored": {
            "sample_count": stored.sample_count,
            "mean": stored.mean,
            "spread": stored.spread,
            "min": stored.min,
            "p50": stored.p50,
            "p95": stored.p95,
            "p99": stored.p99,
            "max": stored.max,
        },
        "raw": {
            "sample_count": raw.sample_count,
            "mean": raw.mean,
            "spread": raw.spread,
            "min": raw.min,
            "p50": raw.p50,
            "p95": raw.p95,
            "p99": raw.p99,
            "max": raw.max,
        },
        "zero_scale_count": diagnostics.zero_scale_count,
        "lower_clamp_count": diagnostics.gamma_lower_clamp_count,
        "upper_clamp_count": diagnostics.gamma_upper_clamp_count,
        "round_trip_band_error": {
            "sample_count": moment_count(round_trip, "gamma round-trip band error")?,
            "p99_abs": round_trip
                .p99_abs()
                .context("gamma round-trip band error has no finite measurements")?,
            "max_abs": round_trip
                .max_abs()
                .context("gamma round-trip band error has no finite measurements")?,
        },
    })))
}

#[cfg(feature = "pg_test")]
fn exact_e_audit_rows(measurements: &VectorErrorAuditMeasurements) -> Result<Vec<ExactEAuditRow>> {
    let protocol = exact_e_protocol(measurements.source);
    ensure!(
        measurements.estimator.aggregate().len() == measurements.depths.len(),
        "exact-E audit estimator and diagnostic depth counts differ"
    );
    let source = calibration_source_label(measurements.source);
    measurements
        .depths
        .iter()
        .zip(measurements.estimator.aggregate())
        .enumerate()
        .map(|(depth, (diagnostics, estimator))| {
            let residual_norm_squared =
                distribution_summary(&diagnostics.residual_norm_squared, "residual squared norm")?;
            let gamma = distribution_summary(&diagnostics.stored_gamma, "stored gamma")?;
            let corrected_error_ratio =
                distribution_summary(&diagnostics.corrected_error_ratio, "corrected error ratio")?;
            let sigma = distribution_summary(&diagnostics.sigma, "production sigma")?;
            Ok((
                source.to_string(),
                protocol.to_string(),
                i32::try_from(depth + 1).context("quantization depth exceeds SQL integer range")?,
                measurement_to_real(
                    estimator
                        .bias()
                        .context("exact-E audit depth has no bias measurements")?,
                    "exact-E audit bias",
                )?,
                measurement_to_real(
                    estimator
                        .spread()
                        .context("exact-E audit depth has no spread measurements")?,
                    "exact-E audit spread",
                )?,
                i32::try_from(estimator.sample_count)
                    .context("exact-E audit sample count exceeds SQL integer range")?,
                residual_norm_squared.sample_count,
                residual_norm_squared.mean,
                residual_norm_squared.spread,
                residual_norm_squared.p95,
                residual_norm_squared.p99,
                residual_norm_squared.max,
                gamma.sample_count,
                gamma.mean,
                gamma.spread,
                gamma.p95,
                gamma.p99,
                gamma.max,
                corrected_error_ratio.sample_count,
                corrected_error_ratio.mean,
                corrected_error_ratio.spread,
                corrected_error_ratio.p95,
                corrected_error_ratio.p99,
                corrected_error_ratio.max,
                sigma.sample_count,
                sigma.mean,
                sigma.spread,
                sigma.p95,
                sigma.p99,
                sigma.max,
                gamma_diagnostics_json(diagnostics)?,
            ))
        })
        .collect()
}

#[cfg(feature = "pg_test")]
fn exact_e_cone_audit_rows(
    measurements: &VectorErrorConeAuditMeasurements,
) -> Result<Vec<ExactEConeAuditRow>> {
    ensure!(
        measurements.query_count != 0 && measurements.top_k != 0,
        "exact-E cone audit returned an empty query or top-k protocol"
    );
    let depth_count = measurements.depths.len();
    measurements
        .depths
        .iter()
        .enumerate()
        .map(|(depth, measurement)| {
            let mean = |moments: &VectorAuditMoments, label: &str| {
                moments
                    .mean()
                    .with_context(|| format!("exact-E cone {label} has no measurements"))
            };
            ensure!(
                measurement.candidate_recall.sample_count == u64::from(measurements.query_count),
                "exact-E cone depth {} measured {} queries; expected {}",
                depth + 1,
                measurement.candidate_recall.sample_count,
                measurements.query_count
            );
            Ok((
                EXACT_E_CONE_PROTOCOL.to_string(),
                i32::try_from(depth + 1).context("exact-E cone depth exceeds SQL integer range")?,
                measurement.kappa,
                i32::try_from(measurements.query_count)
                    .context("exact-E cone query count exceeds SQL integer range")?,
                i32::try_from(measurements.top_k)
                    .context("exact-E cone top-k exceeds SQL integer range")?,
                mean(&measurement.scored_rows, "scored rows")?,
                mean(&measurement.survivor_rows, "survivor rows")?,
                mean(&measurement.survivor_docs, "survivor docs")?,
                mean(&measurement.survivor_fraction, "survivor fraction")?,
                mean(&measurement.candidate_recall, "candidate recall")?,
                measurement.candidate_recall.min,
                i32::try_from(measurement.queries_with_miss)
                    .context("exact-E cone miss count exceeds SQL integer range")?,
                depth + 1 == depth_count,
            ))
        })
        .collect()
}

#[cfg(test)]
mod unit_tests {
    use super::allocate_sample_rows;

    #[test]
    fn sample_row_allocation_handles_empty_inputs() {
        assert_eq!(allocate_sample_rows(&[], 1_000), Vec::<usize>::new());
        assert_eq!(allocate_sample_rows(&[0, 0], 1_000), vec![0, 0]);
        assert_eq!(allocate_sample_rows(&[10, 20], 0), vec![0, 0]);
    }

    #[test]
    fn sample_row_allocation_uses_every_row_below_the_cap() {
        assert_eq!(allocate_sample_rows(&[2, 0, 3], 1_000), vec![2, 0, 3]);
    }

    #[test]
    fn sample_row_allocation_breaks_equal_remainders_by_segment_order() {
        assert_eq!(
            allocate_sample_rows(&[1_000, 1_000, 1_000], 1_000),
            vec![334, 333, 333]
        );
    }

    #[test]
    fn sample_row_allocation_is_proportional_and_exact() {
        let allocations = allocate_sample_rows(&[1, 2, 7, 0], 6);
        assert_eq!(allocations, vec![1, 1, 4, 0]);
        assert_eq!(allocations.iter().sum::<usize>(), 6);
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use super::*;
    use crate::api::vector_test_support::*;
    use std::sync::Arc;

    #[pg_test]
    fn vector_header_validation_is_cached() {
        let index = vector_metadata_fixture();
        let trace = crate::index::reader::io_stats::Trace::default();
        let reader = SearchIndexReader::open_with_context(
            &index,
            Arc::new(crate::query::SearchQueryInput::Empty),
            false,
            crate::index::mvcc::MvccSatisfies::Snapshot,
            None,
            None,
            false,
            Some(trace),
        )
        .unwrap();
        let before = crate::index::reader::io_stats::vector_buffer_reads();
        reader.validate_vector_segments().unwrap();
        let after = crate::index::reader::io_stats::vector_buffer_reads();
        assert!(after > before);
        reader.validate_vector_segments().unwrap();
        reader.clone().validate_vector_segments().unwrap();
        assert_eq!(crate::index::reader::io_stats::vector_buffer_reads(), after);
    }

    // Stored segment layers are independent of the field build target.
    #[pg_test]
    fn vector_metadata_is_independent_of_build_target() {
        const SINGLE_LAYER_BYTES_PER_ROW: i64 = 32;
        const STORED_LAYERS_BYTES_PER_ROW: i64 = 108;

        let indexrel = vector_metadata_fixture();
        set_single_layer_target(&indexrel);
        assert_eq!(
            Spi::get_one::<bool>(&format!(
                "SELECT layers=ARRAY[1] AND bytes_per_row={SINGLE_LAYER_BYTES_PER_ROW} AND settings_version=3
            FROM pdb.vector_config('metadata_vectors_idx','vec')"
            ))
            .unwrap(),
            Some(true)
        );
        assert_eq!(
            Spi::get_one::<bool>(&format!(
                "SELECT bool_and(layers=ARRAY[1,4] AND bytes_per_row={STORED_LAYERS_BYTES_PER_ROW})
            FROM pdb.vector_info('metadata_vectors_idx','vec')"
            ))
            .unwrap(),
            Some(true)
        );
        Spi::run(&vector_query()).unwrap();
        assert_eq!(
            Spi::get_one::<i64>(
                "SELECT count(*) FROM pdb.vector_estimator_info('metadata_vectors_idx','vec')"
            )
            .unwrap(),
            Some(2)
        );
    }

    #[pg_test]
    fn unsupported_vector_storage_names_index_and_reindex() {
        let indexrel = vector_metadata_fixture();
        Spi::run("SET max_parallel_workers_per_gather=0; SET enable_seqscan=off;").unwrap();
        for version in [5, 3, 99] {
            replace_vector_version(&indexrel, version);
            let before = crate::index::reader::io_stats::vector_buffer_reads();
            let plan = Spi::get_one::<pgrx::Json>(
                "EXPLAIN (ANALYZE, VERBOSE, BUFFERS, FORMAT JSON) SELECT count(*) FROM metadata_vectors WHERE id @@@ pdb.all()"
            ).unwrap().unwrap();
            assert_eq!(
                crate::index::reader::io_stats::vector_buffer_reads(),
                before,
                "BM25 query read vector pages"
            );
            assert!(
                !plan.0.to_string().contains("\"Vectors\""),
                "BM25 query read vector pages: {}",
                plan.0
            );
            assert_eq!(
                Spi::get_one::<i64>("SELECT count(*) FROM metadata_vectors WHERE id @@@ pdb.all()")
                    .unwrap(),
                Some(VECTOR_METADATA_ROWS)
            );
            Spi::run("SELECT * FROM pdb.vector_config('metadata_vectors_idx','vec')").unwrap();
            if version != 5 {
                expect_reindex(&vector_query());
                expect_reindex("SELECT * FROM pdb.vector_info('metadata_vectors_idx','vec')");
            }
        }
    }
}
