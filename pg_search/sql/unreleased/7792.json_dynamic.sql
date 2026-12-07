-- `pdb.json_dynamic`: a JSON field cast whose options are `match`/`match_path` rules typing the field's leaves
-- by key name or path (see pg_search/src/api/tokenizers/definitions.rs).

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:860
-- pg_search::api::tokenizers::definitions::json_dynamic_typmod_in
CREATE  FUNCTION "json_dynamic_typmod_in"(
	"typmod_parts" cstring[] /* Array < '_, & '_ CStr > */
) RETURNS INT /* i32 */
IMMUTABLE STRICT PARALLEL SAFE
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_typmod_in_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
CREATE TYPE pdb.json_dynamic;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_in
-- requires:
--   JsonDynamicDef
CREATE  FUNCTION pdb."json_dynamic_in"(
	"s" cstring /* & std :: ffi :: CStr */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicTextMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_in_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::tokenize_json_dynamic
-- requires:
--   JsonDynamicDef
CREATE  FUNCTION pdb."tokenize_json_dynamic"(
	"s" pdb.json_dynamic /* JsonDynamic */
) RETURNS TEXT[] /* Vec < String > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'tokenize_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::varchar_array_to_json_dynamic
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."varchar_array_to_json_dynamic"(
	"arr" varchar[] /* GenericTypeWrapper < Vec < String > , VarcharArrayMarker > */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicVarcharArrayMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'varchar_array_to_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::jsonb_to_json_dynamic
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."jsonb_to_json_dynamic"(
	"jsonb" jsonb /* GenericTypeWrapper < pgrx :: JsonB, JsonbMarker > */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicJsonbMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'jsonb_to_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::text_array_to_json_dynamic
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."text_array_to_json_dynamic"(
	"arr" text[] /* GenericTypeWrapper < Vec < String > , TextArrayMarker > */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicTextArrayMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'text_array_to_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_to_boost
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."json_dynamic_to_boost"(
	"input" pdb.json_dynamic, /* JsonDynamic */
	"typmod" INT, /* i32 */
	"is_explicit" bool /* bool */
) RETURNS pdb.boost /* boost :: BoostType */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_to_boost_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::uuid_to_json_dynamic
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."uuid_to_json_dynamic"(
	"uuid" uuid /* GenericTypeWrapper < pgrx :: datum :: Uuid, UuidMarker > */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicUuidMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'uuid_to_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_to_json_dynamic
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."json_to_json_dynamic"(
	"json" json /* GenericTypeWrapper < pgrx :: Json, JsonMarker > */
) RETURNS pdb.json_dynamic /* GenericTypeWrapper < JsonDynamic, JsonDynamicJsonMarker > */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_to_json_dynamic_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_out
-- requires:
--   JsonDynamicDef
CREATE  FUNCTION pdb."json_dynamic_out"(
	"s" pdb.json_dynamic /* JsonDynamic */
) RETURNS cstring /* & '_ std :: ffi :: CStr */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_out_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- creates:
--   Type(pg_search::api::tokenizers::definitions::pdb::JsonDynamic)

-- requires:
--   json_dynamic_in
--   json_dynamic_out


            CREATE TYPE pdb.json_dynamic (
                INPUT = pdb.json_dynamic_in,
                OUTPUT = pdb.json_dynamic_out,
                COLLATABLE = true,
                CATEGORY = 't', -- 't' is for tokenizer
                PREFERRED = false,
                INTERNALLENGTH = -1,
                ALIGNMENT = double,
                STORAGE = extended
            );
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition


        CREATE CAST (text AS pdb.json_dynamic) WITH INOUT AS IMPLICIT;
        CREATE CAST (varchar AS pdb.json_dynamic) WITH INOUT AS IMPLICIT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:876
-- requires:
--   json_dynamic_typmod_in
--   generic_typmod_out
--   json_dynamic_definition


        ALTER TYPE pdb.json_dynamic SET (TYPMOD_IN = json_dynamic_typmod_in, TYPMOD_OUT = generic_typmod_out);
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   json_to_json_dynamic
--   jsonb_to_json_dynamic


        CREATE CAST (json AS pdb.json_dynamic) WITH FUNCTION pdb.json_to_json_dynamic AS ASSIGNMENT;
        CREATE CAST (jsonb AS pdb.json_dynamic) WITH FUNCTION pdb.jsonb_to_json_dynamic AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   tokenize_json_dynamic
--   json_dynamic_to_boost


        CREATE CAST (pdb.json_dynamic AS pdb.boost) WITH FUNCTION pdb.json_dynamic_to_boost(pdb.json_dynamic, integer, boolean) AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   text_array_to_json_dynamic
--   varchar_array_to_json_dynamic


        CREATE CAST (text[] AS pdb.json_dynamic) WITH FUNCTION pdb.text_array_to_json_dynamic AS ASSIGNMENT;
        CREATE CAST (varchar[] AS pdb.json_dynamic) WITH FUNCTION pdb.varchar_array_to_json_dynamic AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_to_slop
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."json_dynamic_to_slop"(
	"input" pdb.json_dynamic, /* JsonDynamic */
	"typmod" INT, /* i32 */
	"is_explicit" bool /* bool */
) RETURNS pdb.slop /* slop :: SlopType */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_to_slop_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   tokenize_json_dynamic
--   json_dynamic_to_slop


        CREATE CAST (pdb.json_dynamic AS pdb.slop) WITH FUNCTION pdb.json_dynamic_to_slop(pdb.json_dynamic, integer, boolean) AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_to_fuzzy
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."json_dynamic_to_fuzzy"(
	"input" pdb.json_dynamic, /* JsonDynamic */
	"typmod" INT, /* i32 */
	"is_explicit" bool /* bool */
) RETURNS pdb.fuzzy /* fuzzy :: FuzzyType */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_to_fuzzy_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   tokenize_json_dynamic
--   json_dynamic_to_fuzzy


        CREATE CAST (pdb.json_dynamic AS pdb.fuzzy) WITH FUNCTION pdb.json_dynamic_to_fuzzy(pdb.json_dynamic, integer, boolean) AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- pg_search::api::tokenizers::definitions::pdb::json_dynamic_to_const
-- requires:
--   tokenize_json_dynamic
CREATE  FUNCTION pdb."json_dynamic_to_const"(
	"input" pdb.json_dynamic, /* JsonDynamic */
	"typmod" INT, /* i32 */
	"is_explicit" bool /* bool */
) RETURNS pdb.const /* const_score :: ConstType */
IMMUTABLE STRICT PARALLEL SAFE 
LANGUAGE c /* Rust */
AS 'MODULE_PATHNAME', 'json_dynamic_to_const_wrapper';
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   tokenize_json_dynamic
--   json_dynamic_to_const


        CREATE CAST (pdb.json_dynamic AS pdb.const) WITH FUNCTION pdb.json_dynamic_to_const(pdb.json_dynamic, integer, boolean) AS ASSIGNMENT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   tokenize_json_dynamic

CREATE CAST (pdb.json_dynamic AS TEXT[]) WITH FUNCTION pdb.tokenize_json_dynamic AS IMPLICIT;
/* </end connected objects> */

/* <begin connected objects> */
-- pg_search/src/api/tokenizers/definitions.rs:385
-- requires:
--   json_dynamic_definition
--   uuid_to_json_dynamic

CREATE CAST (uuid AS pdb.json_dynamic) WITH FUNCTION pdb.uuid_to_json_dynamic AS ASSIGNMENT;
/* </end connected objects> */
