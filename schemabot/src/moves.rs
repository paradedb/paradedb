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

use crate::schema::{text, wrap};
use crate::sql::{ParsedStatement, comparison};
use pg_query::{Node, NodeEnum, protobuf as pb};
use std::collections::HashMap;
use std::hash::Hash;

type Name = Vec<String>;
type Routine = (Name, Vec<String>);

// The install and update scripts run with `search_path` set to the schema in
// `pg_search.control`, so an unqualified name in them means this schema.
const EXTENSION_SCHEMA: &str = "paradedb";

/// Applies the `ALTER ... SET SCHEMA` statements of the fragments to the base and
/// returns a note for each move it does not apply. A move keeps the object's OID, so
/// the objects that use it need no statement in the fragment.
pub fn apply(base: &mut [ParsedStatement], fragments: &[String]) -> Vec<String> {
    let moves = Moves::new(base, fragments);
    for statement in base.iter_mut() {
        if moves.statement(&mut statement.node) {
            statement.comparison = comparison(&statement.node);
        }
    }
    moves.notes
}

#[derive(Default)]
struct Moves {
    types: HashMap<Name, String>,
    signatures: HashMap<Routine, String>,
    // References without argument types.
    routines: HashMap<Name, String>,
    classes: HashMap<(String, Name), String>,
    families: HashMap<(String, Name), String>,
    notes: Vec<String>,
}

#[derive(Default)]
struct Definitions {
    types: Vec<Name>,
    routines: Vec<(Name, Vec<pb::TypeName>)>,
    classes: Vec<(String, Name)>,
    families: Vec<(String, Name)>,
}

fn name(nodes: &[Node]) -> Option<Name> {
    nodes
        .iter()
        .map(|node| match &node.node {
            Some(NodeEnum::String(name)) => Some(name.sval.clone()),
            _ => None,
        })
        .collect()
}

fn canonical(name: &[String]) -> Name {
    match name {
        [single] => vec![EXTENSION_SCHEMA.to_owned(), single.clone()],
        _ => name.to_vec(),
    }
}

fn relocated(schema: &str, current: &[String]) -> Name {
    vec![
        schema.to_owned(),
        current.last().cloned().unwrap_or_default(),
    ]
}

fn moved(schema: &str, current: &[String]) -> Vec<Node> {
    relocated(schema, current)
        .iter()
        .map(|name| text(name))
        .collect()
}

// CI checks a merged fragment until the release, so a later base already has the result.
fn record<K: Eq + Hash>(
    defined: &[K],
    map: &mut HashMap<K, String>,
    source: K,
    result: K,
    schema: &str,
) -> bool {
    if defined.contains(&source) {
        map.insert(source, schema.to_owned());
        true
    } else {
        defined.contains(&result)
    }
}

fn type_arguments(nodes: &[Node]) -> Vec<pb::TypeName> {
    nodes
        .iter()
        .filter_map(|node| match &node.node {
            Some(NodeEnum::TypeName(type_name)) => Some(type_name.clone()),
            _ => None,
        })
        .collect()
}

fn routine_arguments(function: &pb::CreateFunctionStmt) -> Vec<pb::TypeName> {
    let skipped = [
        pb::FunctionParameterMode::FuncParamOut as i32,
        pb::FunctionParameterMode::FuncParamTable as i32,
    ];
    function
        .parameters
        .iter()
        .filter_map(|parameter| match &parameter.node {
            Some(NodeEnum::FunctionParameter(parameter)) if !skipped.contains(&parameter.mode) => {
                parameter.arg_type.clone()
            }
            _ => None,
        })
        .collect()
}

fn definitions(base: &[ParsedStatement]) -> Definitions {
    let mut found = Definitions::default();
    for statement in base {
        match &statement.node.node {
            Some(NodeEnum::CreateFunctionStmt(function)) => found.routines.extend(
                name(&function.funcname)
                    .map(|name| (canonical(&name), routine_arguments(function))),
            ),
            Some(NodeEnum::DefineStmt(definition))
                if definition.kind == pb::ObjectType::ObjectType as i32 =>
            {
                found
                    .types
                    .extend(name(&definition.defnames).map(|name| canonical(&name)));
            }
            Some(NodeEnum::CreateEnumStmt(enumeration)) => {
                found
                    .types
                    .extend(name(&enumeration.type_name).map(|name| canonical(&name)));
            }
            Some(NodeEnum::CreateOpClassStmt(class)) => {
                if let Some(name) = name(&class.opclassname) {
                    let key = (class.amname.clone(), canonical(&name));
                    // Without a FAMILY clause, Postgres creates a family of the same name.
                    if class.opfamilyname.is_empty() {
                        found.families.push(key.clone());
                    }
                    found.classes.push(key);
                }
            }
            _ => {}
        }
    }
    found
}

impl Moves {
    fn new(base: &[ParsedStatement], fragments: &[String]) -> Self {
        use pb::ObjectType as O;
        let found = definitions(base);
        let mut moves = Moves::default();
        // The fragment check reports the parse errors.
        let parsed: Vec<_> = fragments
            .iter()
            .filter_map(|fragment| crate::sql::parse(fragment).ok())
            .collect();
        let routine_kinds = [O::ObjectFunction, O::ObjectProcedure, O::ObjectRoutine];
        // Routine identities compare argument types after the type moves.
        let (routine_alters, alters): (Vec<_>, Vec<_>) = parsed
            .iter()
            .flatten()
            .filter_map(|statement| match &statement.node.node {
                Some(NodeEnum::AlterObjectSchemaStmt(alter)) => {
                    Some((alter, statement.source.as_str()))
                }
                _ => None,
            })
            .partition(|(alter, _)| {
                routine_kinds
                    .map(|kind| kind as i32)
                    .contains(&alter.object_type)
            });

        for (alter, sql) in alters {
            let schema = &alter.newschema;
            let names = match alter
                .object
                .as_ref()
                .and_then(|object| object.node.as_ref())
            {
                Some(NodeEnum::List(list)) => name(&list.items).unwrap_or_default(),
                _ => Vec::new(),
            };
            let applied = match (O::try_from(alter.object_type), names.as_slice()) {
                (Ok(O::ObjectType), [_, ..]) => {
                    let source = canonical(&names);
                    let result = relocated(schema, &source);
                    record(&found.types, &mut moves.types, source, result, schema)
                }
                (Ok(kind @ (O::ObjectOpclass | O::ObjectOpfamily)), [method, class @ ..])
                    if !class.is_empty() =>
                {
                    let (defined, map) = match kind {
                        O::ObjectOpclass => (&found.classes, &mut moves.classes),
                        _ => (&found.families, &mut moves.families),
                    };
                    let source = canonical(class);
                    let result = (method.clone(), relocated(schema, &source));
                    record(defined, map, (method.clone(), source), result, schema)
                }
                _ => false,
            };
            if !applied {
                moves.note(sql);
            }
        }

        let routines: Vec<Routine> = found
            .routines
            .iter()
            .map(|(name, arguments)| (name.clone(), moves.keys(arguments)))
            .collect();
        let mut schemas: Vec<Option<&String>> = vec![None; routines.len()];
        for (alter, sql) in routine_alters {
            let Some(NodeEnum::ObjectWithArgs(object)) = alter
                .object
                .as_ref()
                .and_then(|object| object.node.as_ref())
            else {
                moves.note(sql);
                continue;
            };
            let Some(target) = name(&object.objname).map(|name| canonical(&name)) else {
                moves.note(sql);
                continue;
            };
            let arguments = moves.keys(&type_arguments(&object.objargs));
            let mut applied = false;
            for (index, routine) in routines.iter().enumerate() {
                if routine.0 == target && (object.args_unspecified || routine.1 == arguments) {
                    schemas[index] = Some(&alter.newschema);
                    moves
                        .signatures
                        .insert(routine.clone(), alter.newschema.clone());
                    applied = true;
                }
            }
            let result = relocated(&alter.newschema, &target);
            if !applied && !routines.iter().any(|(name, _)| *name == result) {
                moves.note(sql);
            }
        }
        // A reference by name alone can mean any overload, so it follows the move only
        // when every overload moves to the same schema.
        for (index, (name, _)) in routines.iter().enumerate() {
            let Some(schema) = schemas[index] else {
                continue;
            };
            if routines
                .iter()
                .zip(&schemas)
                .all(|((other, _), target)| other != name || *target == Some(schema))
            {
                moves.routines.insert(name.clone(), schema.clone());
            }
        }
        moves
    }

    fn note(&mut self, sql: &str) {
        self.notes
            .push(format!("SchemaBot does not apply this move: {sql}"));
    }

    fn keys(&self, arguments: &[pb::TypeName]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| {
                let mut argument = argument.clone();
                self.type_name(&mut argument);
                // Postgres ignores type modifiers in a routine's identity. An unqualified
                // type name can mean `pg_catalog` or `EXTENSION_SCHEMA`, so drop both.
                argument.typmods.clear();
                argument.typemod = -1;
                if let Some([schema, _]) = name(&argument.names).as_deref()
                    && [EXTENSION_SCHEMA, "pg_catalog"].contains(&schema.as_str())
                {
                    argument.names.remove(0);
                }
                comparison(&wrap(NodeEnum::TypeName(argument)))
            })
            .collect()
    }

    fn rename(map: &HashMap<Name, String>, names: &mut Vec<Node>) -> bool {
        let Some(current) = name(names) else {
            return false;
        };
        let Some(schema) = map.get(&canonical(&current)) else {
            return false;
        };
        *names = moved(schema, &current);
        true
    }

    fn type_name(&self, type_name: &mut pb::TypeName) -> bool {
        Self::rename(&self.types, &mut type_name.names)
    }

    fn optional_type(&self, type_name: &mut Option<pb::TypeName>) -> bool {
        type_name
            .as_mut()
            .is_some_and(|type_name| self.type_name(type_name))
    }

    fn routine(&self, routine: &mut pb::ObjectWithArgs) -> bool {
        let changed = self.nodes(&mut routine.objargs) | self.nodes(&mut routine.objfuncargs);
        let Some(current) = name(&routine.objname) else {
            return changed;
        };
        let target = canonical(&current);
        let schema = if routine.args_unspecified {
            None
        } else {
            self.signatures
                .get(&(target.clone(), self.keys(&type_arguments(&routine.objargs))))
        };
        match schema.or_else(|| self.routines.get(&target)) {
            Some(schema) => {
                routine.objname = moved(schema, &current);
                true
            }
            None => changed,
        }
    }

    fn nodes(&self, nodes: &mut [Node]) -> bool {
        let mut changed = false;
        for node in nodes {
            changed |= match &mut node.node {
                Some(NodeEnum::TypeName(type_name)) => self.type_name(type_name),
                Some(NodeEnum::FunctionParameter(parameter)) => {
                    self.optional_type(&mut parameter.arg_type)
                }
                Some(NodeEnum::List(list)) => self.nodes(&mut list.items),
                // An option such as INPUT or PROCEDURE names a routine, and LEFTARG a type.
                Some(NodeEnum::DefElem(option)) => {
                    match option.arg.as_deref_mut().and_then(|arg| arg.node.as_mut()) {
                        Some(NodeEnum::TypeName(type_name)) => {
                            Self::rename(&self.routines, &mut type_name.names)
                                || self.type_name(type_name)
                        }
                        Some(NodeEnum::List(list)) => Self::rename(&self.routines, &mut list.items),
                        _ => false,
                    }
                }
                Some(NodeEnum::ObjectWithArgs(routine)) => self.routine(routine),
                // An operator name never matches a moved routine, so only its argument
                // types change.
                Some(NodeEnum::CreateOpClassItem(item)) => {
                    item.name
                        .as_mut()
                        .is_some_and(|routine| self.routine(routine))
                        | self.nodes(&mut item.class_args)
                }
                _ => false,
            };
        }
        changed
    }

    // Only names in DDL clauses are renamed. A view query or routine body that names a
    // moved object is a real change, and the fragment recreates it.
    fn statement(&self, node: &mut Node) -> bool {
        match &mut node.node {
            Some(NodeEnum::CreateFunctionStmt(function)) => {
                let mut changed = self.nodes(&mut function.parameters)
                    | self.optional_type(&mut function.return_type);
                if let Some(current) = name(&function.funcname)
                    && let Some(schema) = self
                        .signatures
                        .get(&(canonical(&current), self.keys(&routine_arguments(function))))
                {
                    function.funcname = moved(schema, &current);
                    changed = true;
                }
                changed
            }
            Some(NodeEnum::DefineStmt(definition)) => {
                (definition.kind == pb::ObjectType::ObjectType as i32
                    && Self::rename(&self.types, &mut definition.defnames))
                    | self.nodes(&mut definition.args)
                    | self.nodes(&mut definition.definition)
            }
            Some(NodeEnum::CreateEnumStmt(enumeration)) => {
                Self::rename(&self.types, &mut enumeration.type_name)
            }
            Some(NodeEnum::AlterTypeStmt(alter)) => {
                Self::rename(&self.types, &mut alter.type_name) | self.nodes(&mut alter.options)
            }
            Some(NodeEnum::AlterFunctionStmt(function)) => {
                function
                    .func
                    .as_mut()
                    .is_some_and(|routine| self.routine(routine))
                    | self.nodes(&mut function.actions)
            }
            Some(NodeEnum::CreateCastStmt(cast)) => {
                self.optional_type(&mut cast.sourcetype)
                    | self.optional_type(&mut cast.targettype)
                    | cast
                        .func
                        .as_mut()
                        .is_some_and(|routine| self.routine(routine))
            }
            Some(NodeEnum::CreateOpClassStmt(class)) => {
                let mut changed =
                    self.optional_type(&mut class.datatype) | self.nodes(&mut class.items);
                for (map, names) in [
                    (&self.classes, &mut class.opclassname),
                    (&self.families, &mut class.opfamilyname),
                ] {
                    if let Some(current) = name(names)
                        && let Some(schema) = map.get(&(class.amname.clone(), canonical(&current)))
                    {
                        *names = moved(schema, &current);
                        changed = true;
                    }
                }
                changed
            }
            Some(NodeEnum::GrantStmt(grant)) => self.nodes(&mut grant.objects),
            Some(NodeEnum::CreateAmStmt(method)) => {
                Self::rename(&self.routines, &mut method.handler_name)
            }
            Some(NodeEnum::CreateEventTrigStmt(trigger)) => {
                Self::rename(&self.routines, &mut trigger.funcname)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notes(base: &str, fragment: &str) -> Vec<String> {
        apply(
            &mut crate::sql::parse(base).unwrap(),
            &[fragment.to_owned()],
        )
    }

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
        CREATE FUNCTION "to_value"("input" TEXT) RETURNS TantivyValue LANGUAGE c AS 'MODULE_PATHNAME', 'to_value_wrapper';
        CREATE CAST (TEXT AS TantivyValue) WITH FUNCTION "to_value";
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
        CREATE FUNCTION pdb."to_value"("input" TEXT) RETURNS pdb.TantivyValue LANGUAGE c AS 'MODULE_PATHNAME', 'to_value_wrapper';
        CREATE CAST (TEXT AS pdb.TantivyValue) WITH FUNCTION pdb."to_value";
        CREATE OPERATOR CLASS pdb.anyelement_bm25_ops DEFAULT FOR TYPE anyelement USING bm25 AS OPERATOR 1 pg_catalog.===(anyelement, text);
    "#;
    const FRAGMENT: &str = r#"
        ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.tantivyvalue_in(cstring) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.tantivyvalue_out(paradedb.tantivyvalue) SET SCHEMA pdb;
        ALTER FUNCTION paradedb.to_value(text) SET SCHEMA pdb;
        ALTER TYPE paradedb.tantivyvalue SET SCHEMA pdb;
        ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
        ALTER OPERATOR FAMILY paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;
    "#;

    #[test]
    fn references_follow_the_moved_objects() {
        assert_eq!(notes(BASE, FRAGMENT), Vec::<String>::new());
        check(BASE, HEAD, FRAGMENT).unwrap();
        assert!(check(BASE, HEAD, "").is_err());
    }

    #[test]
    fn a_name_alone_follows_only_when_every_overload_moves() {
        let base = r#"
            CREATE FUNCTION "f"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_int';
            CREATE FUNCTION "f"(text) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_text';
            CREATE OPERATOR pg_catalog.=== (PROCEDURE="f", LEFTARG=int, RIGHTARG=int);
        "#;
        let head = r#"
            CREATE FUNCTION pdb."f"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_int';
            CREATE FUNCTION "f"(text) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_text';
            CREATE OPERATOR pg_catalog.=== (PROCEDURE=pdb."f", LEFTARG=int, RIGHTARG=int);
        "#;
        assert!(check(base, head, "ALTER FUNCTION paradedb.f(int4) SET SCHEMA pdb").is_err());
        let both = head.replace(r#"FUNCTION "f"(text)"#, r#"FUNCTION pdb."f"(text)"#);
        let fragment = "ALTER FUNCTION paradedb.f(int4) SET SCHEMA pdb; ALTER FUNCTION paradedb.f(text) SET SCHEMA pdb;";
        check(base, &both, fragment).unwrap();
    }

    #[test]
    fn a_base_that_already_shows_the_moves_stays_as_it_is() {
        let domain = r#"
            CREATE TYPE pdb.RangeRelation AS ENUM ('Intersects');
            CREATE DOMAIN paradedb.rangerelation AS pdb.rangerelation;
        "#;
        let head = format!("{HEAD} {domain}");
        let fragment =
            format!("{FRAGMENT} ALTER TYPE paradedb.rangerelation SET SCHEMA pdb; {domain}");
        assert_eq!(notes(&head, &fragment), Vec::<String>::new());
        check(&head, &head, &fragment).unwrap();
        assert_eq!(
            notes(&head, "ALTER FUNCTION paradedb.g(int) SET SCHEMA pdb;"),
            ["SchemaBot does not apply this move: ALTER FUNCTION paradedb.g(int) SET SCHEMA pdb"]
        );
    }
}
