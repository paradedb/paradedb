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

type Name = Vec<String>;

// `ALTER ... SET SCHEMA` keeps the object's OID, so the operators, casts, types
// and indexes that depend on it stay valid. A DROP and CREATE cannot do that, so
// the moves in the fragments are applied to the base schema before the diff.
#[derive(Default)]
pub struct Moves {
    // Types and relations, by each name the base or a fragment writes them with.
    relations: HashMap<Name, String>,
    // Routines by name and argument types.
    signatures: HashMap<(Name, Vec<String>), String>,
    // Routines that every reference by name can mean, such as an operator's function.
    routines: HashMap<Name, String>,
    // Operator classes and families by access method and name.
    classes: HashMap<(String, Name), String>,
    families: HashMap<(String, Name), String>,
}

struct Routine {
    name: Name,
    arguments: Vec<pb::TypeName>,
    procedure: bool,
}

#[derive(Default)]
struct Definitions {
    types: Vec<Name>,
    // A table's SERIAL and identity sequences move with it.
    relations: Vec<(Name, Vec<Name>)>,
    routines: Vec<Routine>,
    classes: Vec<(String, Name)>,
    families: Vec<(String, Name)>,
}

const SERIAL_TYPES: [&str; 6] = [
    "smallserial",
    "serial2",
    "serial",
    "serial4",
    "bigserial",
    "serial8",
];

// `OPCLASS_ITEM_FUNCTION` in Postgres's parsenodes.h.
const OPCLASS_ITEM_FUNCTION: i32 = 2;

// Options such as INPUT, PROCEDURE or SUPPORT name a routine.
const ROUTINE_OPTIONS: [&str; 21] = [
    "procedure",
    "function",
    "restrict",
    "join",
    "input",
    "output",
    "receive",
    "send",
    "typmod_in",
    "typmod_out",
    "analyze",
    "subscript",
    "support",
    "sfunc",
    "finalfunc",
    "combinefunc",
    "serialfunc",
    "deserialfunc",
    "msfunc",
    "minvfunc",
    "mfinalfunc",
];

fn name(nodes: &[Node]) -> Option<Name> {
    nodes
        .iter()
        .map(|node| match &node.node {
            Some(NodeEnum::String(name)) => Some(name.sval.clone()),
            _ => None,
        })
        .collect()
}

fn relation_name(relation: &pb::RangeVar) -> Name {
    [&relation.schemaname, &relation.relname]
        .into_iter()
        .filter(|name| !name.is_empty())
        .cloned()
        .collect()
}

fn moved(schema: &str, current: &Name) -> Vec<Node> {
    vec![
        text(schema),
        text(current.last().map_or("", String::as_str)),
    ]
}

// A fragment may qualify an object that the base defines without a schema,
// because the update script resolves that name in the extension schema.
fn names_match(alter: &Name, defined: &Name) -> bool {
    alter == defined || (alter.len() == 2 && defined.len() == 1 && alter[1] == defined[0])
}

fn object_names(object: Option<&Node>) -> Option<Name> {
    match object.and_then(|object| object.node.as_ref()) {
        Some(NodeEnum::List(list)) => name(&list.items),
        Some(NodeEnum::TypeName(type_name)) => name(&type_name.names),
        _ => None,
    }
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

fn type_arguments(nodes: &[Node]) -> Vec<pb::TypeName> {
    nodes
        .iter()
        .filter_map(|node| match &node.node {
            Some(NodeEnum::TypeName(type_name)) => Some(type_name.clone()),
            _ => None,
        })
        .collect()
}

fn owned_sequences(table: &pb::CreateStmt, relation: &pb::RangeVar) -> Vec<Name> {
    table
        .table_elts
        .iter()
        .filter_map(|element| match &element.node {
            Some(NodeEnum::ColumnDef(column)) => Some(column),
            _ => None,
        })
        .filter(|column| {
            !column.identity.is_empty()
                || column
                    .type_name
                    .as_ref()
                    .and_then(|type_name| name(&type_name.names))
                    .is_some_and(|name| {
                        matches!(name.as_slice(), [single] if SERIAL_TYPES.contains(&single.as_str()))
                    })
        })
        .map(|column| {
            let mut sequence = relation_name(relation);
            if let Some(last) = sequence.last_mut() {
                *last = format!("{}_{}_seq", relation.relname, column.colname);
            }
            sequence
        })
        .collect()
}

fn definitions(base: &[ParsedStatement]) -> Definitions {
    let mut found = Definitions::default();
    for statement in base {
        match &statement.node.node {
            Some(NodeEnum::CreateFunctionStmt(function)) => {
                if let Some(name) = name(&function.funcname) {
                    found.routines.push(Routine {
                        name,
                        arguments: routine_arguments(function),
                        procedure: function.is_procedure,
                    });
                }
            }
            Some(NodeEnum::CreateEnumStmt(enumeration)) => {
                found.types.extend(name(&enumeration.type_name));
            }
            Some(NodeEnum::CreateDomainStmt(domain)) => {
                found.types.extend(name(&domain.domainname));
            }
            Some(NodeEnum::DefineStmt(definition))
                if definition.kind == pb::ObjectType::ObjectType as i32 =>
            {
                found.types.extend(name(&definition.defnames));
            }
            Some(NodeEnum::CompositeTypeStmt(composite)) => {
                found
                    .types
                    .extend(composite.typevar.as_ref().map(relation_name));
            }
            Some(NodeEnum::CreateStmt(table)) => {
                if let Some(relation) = &table.relation {
                    found
                        .relations
                        .push((relation_name(relation), owned_sequences(table, relation)));
                }
            }
            Some(NodeEnum::ViewStmt(view)) => {
                if let Some(relation) = &view.view {
                    found.relations.push((relation_name(relation), Vec::new()));
                }
            }
            Some(NodeEnum::CreateSeqStmt(sequence)) => {
                if let Some(relation) = &sequence.sequence {
                    found.relations.push((relation_name(relation), Vec::new()));
                }
            }
            Some(NodeEnum::CreateOpClassStmt(class)) => {
                if let Some(name) = name(&class.opclassname) {
                    // Without a FAMILY clause, Postgres creates a family of the same name.
                    if class.opfamilyname.is_empty() {
                        found.families.push((class.amname.clone(), name.clone()));
                    }
                    found.classes.push((class.amname.clone(), name));
                }
            }
            Some(NodeEnum::CreateOpFamilyStmt(family)) => {
                if let Some(name) = name(&family.opfamilyname) {
                    found.families.push((family.amname.clone(), name));
                }
            }
            _ => {}
        }
    }
    found
}

impl Moves {
    pub fn new(base: &[ParsedStatement], fragments: &[String]) -> Result<Self, String> {
        use pb::ObjectType as O;
        let mut alters = Vec::new();
        for fragment in fragments {
            for statement in crate::sql::parse(fragment)? {
                if let Some(NodeEnum::AlterObjectSchemaStmt(alter)) = statement.node.node {
                    alters.push(*alter);
                }
            }
        }
        let mut moves = Moves::default();
        if alters.is_empty() {
            return Ok(moves);
        }
        let found = definitions(base);

        // A move that matches no base object, such as one from an earlier release
        // cycle, changes nothing. The diff then reports the object as usual.
        for alter in &alters {
            let schema = &alter.newschema;
            let kind = O::try_from(alter.object_type).unwrap_or(O::Undefined);
            match kind {
                O::ObjectType | O::ObjectDomain => {
                    let Some(alter_name) = object_names(alter.object.as_deref()) else {
                        continue;
                    };
                    for defined in found.types.iter().filter(|d| names_match(&alter_name, d)) {
                        for form in [defined, &alter_name] {
                            moves.relations.insert(form.clone(), schema.clone());
                        }
                    }
                }
                O::ObjectTable | O::ObjectView | O::ObjectSequence | O::ObjectMatview => {
                    let Some(alter_name) = alter.relation.as_ref().map(relation_name) else {
                        continue;
                    };
                    for (defined, sequences) in found
                        .relations
                        .iter()
                        .filter(|(defined, _)| names_match(&alter_name, defined))
                    {
                        for form in [defined, &alter_name] {
                            moves.relations.insert(form.clone(), schema.clone());
                        }
                        for sequence in sequences {
                            let mut qualified = alter_name.clone();
                            qualified
                                .last_mut()
                                .unwrap()
                                .clone_from(sequence.last().unwrap());
                            for form in [sequence, &qualified] {
                                moves.relations.insert(form.clone(), schema.clone());
                            }
                        }
                    }
                }
                O::ObjectOpclass | O::ObjectOpfamily => {
                    let Some(object) = object_names(alter.object.as_deref()) else {
                        continue;
                    };
                    let Some((method, alter_name)) = object.split_first() else {
                        continue;
                    };
                    let alter_name = alter_name.to_vec();
                    let (defined, target) = if kind == O::ObjectOpclass {
                        (&found.classes, &mut moves.classes)
                    } else {
                        (&found.families, &mut moves.families)
                    };
                    for (_, defined) in defined
                        .iter()
                        .filter(|(am, defined)| am == method && names_match(&alter_name, defined))
                    {
                        for form in [defined, &alter_name] {
                            target.insert((method.clone(), form.clone()), schema.clone());
                        }
                    }
                }
                _ => {}
            }
        }

        // Routine signatures are compared after the type moves above.
        let keys: Vec<_> = found
            .routines
            .iter()
            .map(|routine| moves.keys(&routine.arguments))
            .collect();
        // Each base routine's new schema and every name that moves it.
        let mut routine_moves: Vec<Option<(String, Vec<Name>)>> = vec![None; found.routines.len()];
        for alter in &alters {
            let procedure = match O::try_from(alter.object_type) {
                Ok(O::ObjectFunction) => Some(false),
                Ok(O::ObjectProcedure) => Some(true),
                Ok(O::ObjectRoutine) => None,
                _ => continue,
            };
            let Some(NodeEnum::ObjectWithArgs(object)) = alter
                .object
                .as_ref()
                .and_then(|object| object.node.as_ref())
            else {
                continue;
            };
            let Some(alter_name) = name(&object.objname) else {
                continue;
            };
            let alter_keys = moves.keys(&type_arguments(&object.objargs));
            let matches: Vec<_> = (0..found.routines.len())
                .filter(|index| {
                    let routine = &found.routines[*index];
                    procedure.is_none_or(|procedure| procedure == routine.procedure)
                        && names_match(&alter_name, &routine.name)
                        && (object.args_unspecified || keys[*index] == alter_keys)
                })
                .collect();
            // Postgres rejects a name without arguments that matches several routines.
            if object.args_unspecified && matches.len() > 1 {
                continue;
            }
            for index in matches {
                let routine = &found.routines[index];
                let (schema, forms) = routine_moves[index].get_or_insert_default();
                schema.clone_from(&alter.newschema);
                forms.extend([routine.name.clone(), alter_name.clone()]);
                for form in [&routine.name, &alter_name] {
                    moves
                        .signatures
                        .insert((form.clone(), keys[index].clone()), alter.newschema.clone());
                }
            }
        }
        // A reference by name alone can mean any overload, so it follows the move
        // only when every base routine of that name moves to the same schema.
        let mut overloads: HashMap<&str, Vec<usize>> = HashMap::new();
        for (index, routine) in found.routines.iter().enumerate() {
            if let Some(last) = routine.name.last() {
                overloads.entry(last).or_default().push(index);
            }
        }
        for indexes in overloads.values() {
            let schemas: Vec<_> = indexes
                .iter()
                .map(|index| routine_moves[*index].as_ref().map(|(schema, _)| schema))
                .collect();
            let Some(Some(schema)) = schemas.first().copied() else {
                continue;
            };
            if schemas.iter().all(|other| *other == Some(schema)) {
                for (_, forms) in indexes
                    .iter()
                    .filter_map(|index| routine_moves[*index].as_ref())
                {
                    for form in forms {
                        moves.routines.insert(form.clone(), schema.clone());
                    }
                }
            }
        }
        Ok(moves)
    }

    fn keys(&self, arguments: &[pb::TypeName]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| {
                let mut argument = argument.clone();
                self.type_name(&mut argument);
                // Postgres ignores type modifiers in a routine's identity, and the
                // parser writes `integer` as `pg_catalog.int4` but `int4` as `int4`.
                argument.typmods.clear();
                argument.typemod = -1;
                if matches!(name(&argument.names).as_deref(), Some([schema, _]) if schema == "pg_catalog")
                {
                    argument.names.remove(0);
                }
                comparison(&wrap(NodeEnum::TypeName(argument)))
            })
            .collect()
    }

    fn is_empty(&self) -> bool {
        self.relations.is_empty()
            && self.signatures.is_empty()
            && self.routines.is_empty()
            && self.classes.is_empty()
            && self.families.is_empty()
    }

    // Only names in DDL clauses are renamed. A view query or routine body that
    // names a moved object is a real change, and the fragment recreates it.
    pub fn apply(&self, statements: &mut [ParsedStatement]) {
        if self.is_empty() {
            return;
        }
        for statement in statements {
            if self.statement(&mut statement.node) {
                statement.comparison = comparison(&statement.node);
            }
        }
    }

    fn rename(map: &HashMap<Name, String>, names: &mut Vec<Node>) -> bool {
        let Some(current) = name(names) else {
            return false;
        };
        let Some(schema) = map.get(&current) else {
            return false;
        };
        *names = moved(schema, &current);
        true
    }

    fn type_name(&self, type_name: &mut pb::TypeName) -> bool {
        // A %TYPE reference names a column, not a type.
        !type_name.pct_type && Self::rename(&self.relations, &mut type_name.names)
    }

    fn optional_type(&self, type_name: &mut Option<pb::TypeName>) -> bool {
        type_name
            .as_mut()
            .is_some_and(|type_name| self.type_name(type_name))
    }

    fn relation(&self, relation: &mut pb::RangeVar) -> bool {
        let Some(schema) = self.relations.get(&relation_name(relation)) else {
            return false;
        };
        relation.catalogname.clear();
        relation.schemaname.clone_from(schema);
        true
    }

    fn optional_relation(&self, relation: &mut Option<pb::RangeVar>) -> bool {
        relation
            .as_mut()
            .is_some_and(|relation| self.relation(relation))
    }

    fn nodes(&self, nodes: &mut [Node]) -> bool {
        let mut changed = false;
        for node in nodes {
            changed |= match &mut node.node {
                Some(NodeEnum::TypeName(type_name)) => self.type_name(type_name),
                Some(NodeEnum::FunctionParameter(parameter)) => {
                    self.optional_type(&mut parameter.arg_type)
                }
                Some(NodeEnum::ColumnDef(column)) => self.optional_type(&mut column.type_name),
                Some(NodeEnum::List(list)) => self.nodes(&mut list.items),
                Some(NodeEnum::DefElem(option)) => self.option(option),
                _ => false,
            };
        }
        changed
    }

    fn option(&self, option: &mut pb::DefElem) -> bool {
        let routine = ROUTINE_OPTIONS.contains(&option.defname.as_str());
        match option.arg.as_deref_mut().and_then(|arg| arg.node.as_mut()) {
            Some(NodeEnum::TypeName(type_name)) if routine => {
                Self::rename(&self.routines, &mut type_name.names)
            }
            Some(NodeEnum::List(list)) if routine => Self::rename(&self.routines, &mut list.items),
            Some(NodeEnum::TypeName(type_name)) => self.type_name(type_name),
            _ => false,
        }
    }

    fn routine(&self, routine: &mut pb::ObjectWithArgs) -> bool {
        let changed = self.nodes(&mut routine.objargs) | self.nodes(&mut routine.objfuncargs);
        let Some(current) = name(&routine.objname) else {
            return changed;
        };
        let schema = if routine.args_unspecified {
            None
        } else {
            self.signatures.get(&(
                current.clone(),
                self.keys(&type_arguments(&routine.objargs)),
            ))
        };
        match schema.or_else(|| self.routines.get(&current)) {
            Some(schema) => {
                routine.objname = moved(schema, &current);
                true
            }
            None => changed,
        }
    }

    fn optional_routine(&self, routine: &mut Option<pb::ObjectWithArgs>) -> bool {
        routine
            .as_mut()
            .is_some_and(|routine| self.routine(routine))
    }

    fn operator_items(&self, items: &mut [Node]) -> bool {
        let mut changed = false;
        for item in items {
            if let Some(NodeEnum::CreateOpClassItem(item)) = &mut item.node {
                if item.itemtype == OPCLASS_ITEM_FUNCTION {
                    changed |= self.optional_routine(&mut item.name);
                } else if let Some(operator) = &mut item.name {
                    changed |= self.nodes(&mut operator.objargs);
                }
                changed |= self.nodes(&mut item.class_args);
                changed |= self.optional_type(&mut item.storedtype);
            }
        }
        changed
    }

    fn operator_class(
        map: &HashMap<(String, Name), String>,
        method: &str,
        names: &mut Vec<Node>,
    ) -> bool {
        let Some(current) = name(names) else {
            return false;
        };
        let Some(schema) = map.get(&(method.to_owned(), current.clone())) else {
            return false;
        };
        *names = moved(schema, &current);
        true
    }

    fn statement(&self, node: &mut Node) -> bool {
        use pb::ObjectType as O;
        match &mut node.node {
            Some(NodeEnum::CreateFunctionStmt(function)) => {
                let mut changed = self.nodes(&mut function.parameters)
                    | self.optional_type(&mut function.return_type)
                    | self.nodes(&mut function.options);
                if let Some(current) = name(&function.funcname)
                    && let Some(schema) = self
                        .signatures
                        .get(&(current.clone(), self.keys(&routine_arguments(function))))
                {
                    function.funcname = moved(schema, &current);
                    changed = true;
                }
                changed
            }
            Some(NodeEnum::DefineStmt(definition)) => {
                (definition.kind == O::ObjectType as i32
                    && Self::rename(&self.relations, &mut definition.defnames))
                    | self.nodes(&mut definition.args)
                    | self.nodes(&mut definition.definition)
            }
            Some(NodeEnum::AlterFunctionStmt(function)) => {
                self.optional_routine(&mut function.func) | self.nodes(&mut function.actions)
            }
            Some(NodeEnum::AlterTypeStmt(alter)) => {
                Self::rename(&self.relations, &mut alter.type_name) | self.nodes(&mut alter.options)
            }
            Some(NodeEnum::CreateCastStmt(cast)) => {
                self.optional_type(&mut cast.sourcetype)
                    | self.optional_type(&mut cast.targettype)
                    | self.optional_routine(&mut cast.func)
            }
            Some(NodeEnum::CreateOpClassStmt(class)) => {
                Self::operator_class(&self.classes, &class.amname, &mut class.opclassname)
                    | Self::operator_class(&self.families, &class.amname, &mut class.opfamilyname)
                    | self.optional_type(&mut class.datatype)
                    | self.operator_items(&mut class.items)
            }
            Some(NodeEnum::CreateOpFamilyStmt(family)) => {
                Self::operator_class(&self.families, &family.amname, &mut family.opfamilyname)
            }
            Some(NodeEnum::AlterOpFamilyStmt(family)) => {
                Self::operator_class(&self.families, &family.amname, &mut family.opfamilyname)
                    | self.operator_items(&mut family.items)
            }
            Some(NodeEnum::GrantStmt(grant)) => {
                let routines = [
                    O::ObjectFunction as i32,
                    O::ObjectProcedure as i32,
                    O::ObjectRoutine as i32,
                ]
                .contains(&grant.objtype);
                let mut changed = false;
                for object in &mut grant.objects {
                    changed |= match &mut object.node {
                        Some(NodeEnum::ObjectWithArgs(routine)) if routines => {
                            self.routine(routine)
                        }
                        Some(NodeEnum::RangeVar(relation)) => self.relation(relation),
                        Some(NodeEnum::TypeName(type_name)) => self.type_name(type_name),
                        _ => false,
                    };
                }
                changed
            }
            Some(NodeEnum::CommentStmt(comment)) => match comment
                .object
                .as_deref_mut()
                .and_then(|object| object.node.as_mut())
            {
                Some(NodeEnum::ObjectWithArgs(routine)) => self.routine(routine),
                Some(NodeEnum::TypeName(type_name)) => self.type_name(type_name),
                _ => false,
            },
            Some(NodeEnum::CreateAmStmt(method)) => {
                Self::rename(&self.routines, &mut method.handler_name)
            }
            Some(NodeEnum::CreateEventTrigStmt(trigger)) => {
                Self::rename(&self.routines, &mut trigger.funcname)
            }
            Some(NodeEnum::CreateTrigStmt(trigger)) => {
                Self::rename(&self.routines, &mut trigger.funcname)
                    | self.optional_relation(&mut trigger.relation)
            }
            Some(NodeEnum::CreateEnumStmt(enumeration)) => {
                Self::rename(&self.relations, &mut enumeration.type_name)
            }
            Some(NodeEnum::CreateDomainStmt(domain)) => {
                Self::rename(&self.relations, &mut domain.domainname)
                    | self.optional_type(&mut domain.type_name)
            }
            Some(NodeEnum::CompositeTypeStmt(composite)) => {
                self.optional_relation(&mut composite.typevar)
                    | self.nodes(&mut composite.coldeflist)
            }
            Some(NodeEnum::CreateStmt(table)) => {
                self.optional_relation(&mut table.relation) | self.nodes(&mut table.table_elts)
            }
            Some(NodeEnum::ViewStmt(view)) => self.optional_relation(&mut view.view),
            Some(NodeEnum::CreateSeqStmt(sequence)) => {
                self.optional_relation(&mut sequence.sequence)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(base: &str, head: &str, fragment: &str) -> Result<(), String> {
        let fragments = [fragment.to_owned()];
        let mut before = crate::sql::parse(base)?;
        Moves::new(&before, &fragments)?.apply(&mut before);
        let diff = crate::schema::diff(&before, &crate::sql::parse(head)?)?;
        crate::migration::check(&diff.sql, &fragments)?;
        crate::migration::check_manual(&diff.manual_objects, &fragments)
    }

    const OPERATOR_BASE: &str = r#"
        CREATE FUNCTION "f"("_field" anyelement, "term" TEXT) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_wrapper';
        CREATE OPERATOR pg_catalog.=== (PROCEDURE="f", LEFTARG=anyelement, RIGHTARG=TEXT);
        CREATE FUNCTION "f_support"("arg" internal) RETURNS internal LANGUAGE c AS 'MODULE_PATHNAME', 'f_support_wrapper';
        ALTER FUNCTION paradedb.f SUPPORT paradedb.f_support;
    "#;
    const OPERATOR_HEAD: &str = r#"
        CREATE FUNCTION pdb."f"("_field" anyelement, "term" TEXT) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_wrapper';
        CREATE OPERATOR pg_catalog.=== (PROCEDURE = pdb.f, LEFTARG = anyelement, RIGHTARG = text);
        CREATE FUNCTION pdb."f_support"("arg" internal) RETURNS internal LANGUAGE c AS 'MODULE_PATHNAME', 'f_support_wrapper';
        ALTER FUNCTION pdb.f SUPPORT pdb.f_support;
    "#;

    #[test]
    fn moved_routines_keep_their_operator_and_support() {
        check(
            OPERATOR_BASE,
            OPERATOR_HEAD,
            "ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA pdb;",
        )
        .unwrap();
        // An unqualified move does not say which schema `paradedb.f` is in, so the
        // fragment repeats the statements that reference it.
        let unqualified = "ALTER FUNCTION f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION f_support SET SCHEMA pdb;";
        assert!(check(OPERATOR_BASE, OPERATOR_HEAD, unqualified).is_err());
        check(
            OPERATOR_BASE,
            OPERATOR_HEAD,
            &format!("{unqualified} ALTER FUNCTION pdb.f SUPPORT pdb.f_support;"),
        )
        .unwrap();
        for fragment in [
            "",
            "ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb;",
            "ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA other;",
            "ALTER FUNCTION other.f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION other.f_support(internal) SET SCHEMA pdb;",
            "ALTER PROCEDURE paradedb.f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA pdb;",
        ] {
            assert!(
                check(OPERATOR_BASE, OPERATOR_HEAD, fragment).is_err(),
                "{fragment}"
            );
        }
    }

    #[test]
    fn references_by_name_need_every_overload_to_move() {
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
        let both = head.replace(
            r#"CREATE FUNCTION "f"(text)"#,
            r#"CREATE FUNCTION pdb."f"(text)"#,
        );
        check(
            base,
            &both,
            "ALTER FUNCTION paradedb.f(int4) SET SCHEMA pdb; ALTER FUNCTION paradedb.f(text) SET SCHEMA pdb;",
        )
        .unwrap();
    }

    #[test]
    fn type_functions_and_casts_follow_the_move() {
        let base = r#"
            CREATE TYPE pdb.boost;
            CREATE FUNCTION "boost_in"("input" cstring, "_typoid" oid, "typmod" INT) RETURNS pdb.boost LANGUAGE c AS 'MODULE_PATHNAME', 'boost_in_wrapper';
            CREATE FUNCTION "boost_out"("input" pdb.boost) RETURNS cstring LANGUAGE c AS 'MODULE_PATHNAME', 'boost_out_wrapper';
            CREATE TYPE pdb.boost (INPUT = boost_in, OUTPUT = boost_out, INTERNALLENGTH = VARIABLE);
            CREATE FUNCTION "text_array_to_boost"("input" TEXT[], "typmod" INT, "is_explicit" bool) RETURNS pdb.boost LANGUAGE c AS 'MODULE_PATHNAME', 'text_array_to_boost_wrapper';
            CREATE CAST (text[] AS pdb.boost) WITH FUNCTION text_array_to_boost(text[], integer, boolean) AS ASSIGNMENT;
            ALTER TYPE pdb.boost SET (RECEIVE = boost_in, SEND = boost_out);
        "#;
        let head = base
            .replace(r#"FUNCTION "boost_in""#, r#"FUNCTION pdb."boost_in""#)
            .replace(r#"FUNCTION "boost_out""#, r#"FUNCTION pdb."boost_out""#)
            .replace(
                "INPUT = boost_in, OUTPUT = boost_out",
                "INPUT = pdb.boost_in, OUTPUT = pdb.boost_out",
            )
            .replace(
                "RECEIVE = boost_in, SEND = boost_out",
                "RECEIVE = pdb.boost_in, SEND = pdb.boost_out",
            )
            .replace(
                r#"FUNCTION "text_array_to_boost""#,
                r#"FUNCTION pdb."text_array_to_boost""#,
            )
            .replace(
                "WITH FUNCTION text_array_to_boost",
                "WITH FUNCTION pdb.text_array_to_boost",
            );
        let fragment = "ALTER FUNCTION paradedb.boost_in(cstring, oid, int4) SET SCHEMA pdb; ALTER FUNCTION paradedb.boost_out(pdb.boost) SET SCHEMA pdb; ALTER FUNCTION paradedb.text_array_to_boost(text[], int, bool) SET SCHEMA pdb;";
        check(base, &head, fragment).unwrap();
        // Without the move of its input function, the type itself changes.
        let error = check(
            base,
            &head,
            &fragment.replacen("paradedb.boost_in", "paradedb.other_in", 1),
        )
        .unwrap_err();
        assert!(
            error.contains("CREATE FUNCTION pdb.\"boost_in\""),
            "{error}"
        );
    }

    #[test]
    fn types_tables_and_their_sequences_follow_the_move() {
        let base = r#"
            CREATE TYPE RangeRelation AS ENUM ('Intersects', 'Contains');
            CREATE FUNCTION pdb."range_term"("range" int4range, "relation" RangeRelation) RETURNS pdb.query LANGUAGE c AS 'MODULE_PATHNAME', 'range_term_wrapper';
            CREATE TABLE paradedb._cache(id SERIAL NOT NULL PRIMARY KEY, typmod text[] NOT NULL UNIQUE);
            GRANT SELECT ON TABLE paradedb._cache TO PUBLIC;
            GRANT SELECT ON SEQUENCE paradedb._cache_id_seq TO PUBLIC;
        "#;
        let head = base
            .replace("TYPE RangeRelation", "TYPE pdb.RangeRelation")
            .replace(
                r#""relation" RangeRelation"#,
                r#""relation" pdb.RangeRelation"#,
            )
            .replace("paradedb._cache", "pdb._cache");
        check(
            base,
            &head,
            "ALTER TYPE paradedb.rangerelation SET SCHEMA pdb; ALTER TABLE paradedb._cache SET SCHEMA pdb;",
        )
        .unwrap();
        assert!(check(base, &head, "ALTER TABLE paradedb._cache SET SCHEMA pdb;").is_err());
    }

    #[test]
    fn a_moved_routine_with_a_new_body_needs_its_replacement() {
        let base = r#"
            CREATE FUNCTION paradedb.event() RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN PERFORM paradedb.attach(); END$$;
            REVOKE ALL ON FUNCTION paradedb.event() FROM PUBLIC;
            CREATE EVENT TRIGGER attach ON ddl_command_end EXECUTE FUNCTION paradedb.event();
        "#;
        let head = base.replace("paradedb.", "pdb.");
        let moved = "ALTER FUNCTION paradedb.event() SET SCHEMA pdb;";
        assert!(check(base, &head, moved).is_err());
        let replaced = format!(
            "{moved} CREATE OR REPLACE FUNCTION pdb.event() RETURNS event_trigger LANGUAGE plpgsql AS $$BEGIN PERFORM pdb.attach(); END$$;"
        );
        check(base, &head, &replaced).unwrap();
    }

    #[test]
    fn operator_classes_and_their_families_follow_the_move() {
        let base = "CREATE OPERATOR CLASS anyelement_bm25_ops DEFAULT FOR TYPE anyelement USING bm25 AS OPERATOR 1 pg_catalog.@@@(anyelement, text), STORAGE anyelement;";
        let head = base.replace("CLASS anyelement_bm25_ops", "CLASS pdb.anyelement_bm25_ops");
        check(
            base,
            &head,
            "ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb; ALTER OPERATOR FAMILY paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;",
        )
        .unwrap();
        assert!(
            check(
                base,
                &head,
                "ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING btree SET SCHEMA pdb;"
            )
            .is_err()
        );
        let family = "CREATE OPERATOR FAMILY ops USING bm25; CREATE OPERATOR CLASS c FOR TYPE int USING bm25 FAMILY ops AS STORAGE int;";
        check(
            family,
            &family.replace("FAMILY ops", "FAMILY pdb.ops"),
            "ALTER OPERATOR FAMILY ops USING bm25 SET SCHEMA pdb;",
        )
        .unwrap();
    }

    #[test]
    fn moves_of_objects_the_base_does_not_define_change_nothing() {
        let schema = r#"CREATE FUNCTION pdb."f"(int) RETURNS int LANGUAGE sql AS $$SELECT 1$$;"#;
        check(
            schema,
            schema,
            "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;",
        )
        .unwrap();
        assert!(check("", schema, "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;").is_err());
    }
}
