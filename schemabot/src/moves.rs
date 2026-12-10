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

use crate::sql::ParsedStatement;
use pg_query::{NodeEnum, protobuf as pb};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

type Name = Vec<String>;

// The install and update scripts run with `search_path` set to the schema in
// `pg_search.control`, so an unqualified name in them means this schema.
const EXTENSION_SCHEMA: &str = "paradedb";

/// Renames each name that an `ALTER ... SET SCHEMA` in the fragments moves, wherever the
/// base uses it. A move keeps the object's OID, so the objects that use it need no statement
/// in the fragment.
pub fn apply(base: &mut [ParsedStatement], fragments: &[String]) {
    let mut moves = HashMap::new();
    // The fragment check reports the parse errors.
    for statement in fragments
        .iter()
        .filter_map(|fragment| crate::sql::parse(fragment).ok())
        .flatten()
    {
        if let Some(NodeEnum::AlterObjectSchemaStmt(alter)) = &statement.node.node
            && let Some(name) = moved_name(alter)
        {
            moves.insert(name, alter.newschema.clone());
        }
    }
    let mut trees: Vec<Value> = base
        .iter()
        .map(|statement| serde_json::from_str(&statement.comparison).expect("JSON comparison"))
        .collect();
    let mut used = HashSet::new();
    for tree in &mut trees {
        names(tree, &mut |name, _| {
            used.insert(name);
        });
    }
    // CI checks a merged fragment until the release, so a later base already has the result.
    moves.retain(|name, schema| !used.contains(&relocated(schema, name)));
    for (statement, tree) in base.iter_mut().zip(&mut trees) {
        let mut renamed = false;
        names(tree, &mut |name, items| {
            if let Some(schema) = moves.get(&name) {
                *items = relocated(schema, &name)
                    .into_iter()
                    .map(|part| json!({ "node": { "String": { "sval": part } } }))
                    .collect();
                renamed = true;
            }
        });
        if renamed {
            statement.comparison = tree.to_string();
        }
    }
}

fn moved_name(alter: &pb::AlterObjectSchemaStmt) -> Option<Name> {
    // `CREATE OPERATOR CLASS` creates its family implicitly, so the schema never names it.
    if alter.object_type == pb::ObjectType::ObjectOpfamily as i32 {
        return None;
    }
    let names = match alter.object.as_ref()?.node.as_ref()? {
        NodeEnum::ObjectWithArgs(routine) => &routine.objname,
        NodeEnum::List(list) => &list.items,
        _ => return None,
    };
    let mut name: Name = names
        .iter()
        .map(|part| match &part.node {
            Some(NodeEnum::String(part)) => Some(part.sval.clone()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    // The name of an operator class starts with its access method.
    if alter.object_type == pb::ObjectType::ObjectOpclass as i32 && !name.is_empty() {
        name.remove(0);
    }
    canonical(name)
}

fn canonical(name: Name) -> Option<Name> {
    match name.as_slice() {
        [] => None,
        [single] => Some(vec![EXTENSION_SCHEMA.to_owned(), single.clone()]),
        _ => Some(name),
    }
}

fn relocated(schema: &str, name: &[String]) -> Name {
    vec![schema.to_owned(), name.last().cloned().unwrap_or_default()]
}

// The JSON of a parse tree holds each qualified name as an array of `String` nodes.
fn names(value: &mut Value, visit: &mut impl FnMut(Name, &mut Vec<Value>)) {
    match value {
        Value::Array(items) => {
            let name = items
                .iter()
                .map(|item| Some(item.pointer("/node/String/sval")?.as_str()?.to_owned()))
                .collect::<Option<Name>>()
                .and_then(canonical);
            match name {
                Some(name) => visit(name, items),
                None => items.iter_mut().for_each(|item| names(item, visit)),
            }
        }
        Value::Object(fields) => fields.values_mut().for_each(|field| names(field, visit)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(base: &str, head: &str, fragment: &str) -> Result<(), String> {
        let mut before = crate::sql::parse(base)?;
        let fragments = [fragment.to_owned()];
        apply(&mut before, &fragments);
        let diff = crate::schema::diff(&before, &crate::sql::parse(head)?)?;
        crate::migration::check(&diff.sql, &fragments)?;
        crate::migration::check_manual(&diff.manual_objects, &fragments)
    }

    const BASE: &str = r#"
        CREATE FUNCTION "f"("_field" anyelement, "term" TEXT) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_wrapper';
        CREATE OPERATOR pg_catalog.=== (PROCEDURE="f", LEFTARG=anyelement, RIGHTARG=TEXT);
        CREATE FUNCTION "f_support"("arg" internal) RETURNS internal LANGUAGE c AS 'MODULE_PATHNAME', 'f_support_wrapper';
        ALTER FUNCTION paradedb.f SUPPORT paradedb.f_support;
        REVOKE ALL ON FUNCTION paradedb.f(anyelement, text) FROM PUBLIC;
        CREATE TYPE TantivyValue;
        CREATE FUNCTION "tantivyvalue_in"("input" cstring) RETURNS TantivyValue LANGUAGE c AS 'MODULE_PATHNAME', 'tantivyvalue_in_wrapper';
        CREATE FUNCTION "tantivyvalue_out"("input" TantivyValue) RETURNS cstring LANGUAGE c AS 'MODULE_PATHNAME', 'tantivyvalue_out_wrapper';
        CREATE TYPE TantivyValue (INTERNALLENGTH = variable, INPUT = tantivyvalue_in, OUTPUT = tantivyvalue_out);
        CREATE CAST (TEXT AS TantivyValue) WITH FUNCTION "tantivyvalue_in";
        CREATE OPERATOR CLASS anyelement_bm25_ops DEFAULT FOR TYPE anyelement USING bm25 AS OPERATOR 1 pg_catalog.===(anyelement, text);
    "#;
    const HEAD: &str = r#"
        CREATE FUNCTION pdb."f"("_field" anyelement, "term" TEXT) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_wrapper';
        CREATE OPERATOR pg_catalog.=== (PROCEDURE=pdb."f", LEFTARG=anyelement, RIGHTARG=TEXT);
        CREATE FUNCTION pdb."f_support"("arg" internal) RETURNS internal LANGUAGE c AS 'MODULE_PATHNAME', 'f_support_wrapper';
        ALTER FUNCTION pdb.f SUPPORT pdb.f_support;
        REVOKE ALL ON FUNCTION pdb.f(anyelement, text) FROM PUBLIC;
        CREATE TYPE pdb.TantivyValue;
        CREATE FUNCTION pdb."tantivyvalue_in"("input" cstring) RETURNS pdb.TantivyValue LANGUAGE c AS 'MODULE_PATHNAME', 'tantivyvalue_in_wrapper';
        CREATE FUNCTION pdb."tantivyvalue_out"("input" pdb.TantivyValue) RETURNS cstring LANGUAGE c AS 'MODULE_PATHNAME', 'tantivyvalue_out_wrapper';
        CREATE TYPE pdb.TantivyValue (INTERNALLENGTH = variable, INPUT = pdb.tantivyvalue_in, OUTPUT = pdb.tantivyvalue_out);
        CREATE CAST (TEXT AS pdb.TantivyValue) WITH FUNCTION pdb."tantivyvalue_in";
        CREATE OPERATOR CLASS pdb.anyelement_bm25_ops DEFAULT FOR TYPE anyelement USING bm25 AS OPERATOR 1 pg_catalog.===(anyelement, text);
    "#;
    const FRAGMENT: &str = r#"
        ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.tantivyvalue_in(cstring) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.tantivyvalue_out(paradedb.tantivyvalue) SET SCHEMA pdb;
        ALTER TYPE paradedb.tantivyvalue SET SCHEMA pdb;
        ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
        ALTER OPERATOR FAMILY paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
    "#;

    #[test]
    fn references_follow_the_moved_objects() {
        check(BASE, HEAD, FRAGMENT).unwrap();
        assert!(check(BASE, HEAD, "").is_err());
    }

    #[test]
    fn a_base_that_already_has_the_moves_stays_as_it_is() {
        let head = format!(
            "{HEAD} CREATE TYPE pdb.RangeRelation AS ENUM ('Within'); CREATE DOMAIN paradedb.rangerelation AS pdb.rangerelation;"
        );
        let fragment = format!(
            "{FRAGMENT} ALTER TYPE paradedb.rangerelation SET SCHEMA pdb; CREATE DOMAIN paradedb.rangerelation AS pdb.rangerelation;"
        );
        check(&head, &head, &fragment).unwrap();
    }
}
