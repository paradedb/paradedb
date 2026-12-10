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
use pg_query::{DeparseOptions, Node, NodeEnum, protobuf as pb};
use std::collections::HashMap;
use std::hash::Hash;

type Name = Vec<String>;

// The install and update scripts run with `search_path` set to the schema in
// `pg_search.control`, so an unqualified name in them means this schema.
const EXTENSION_SCHEMA: &str = "paradedb";

// `ALTER ... SET SCHEMA` keeps the OID, so its dependents stay valid. Apply the
// moves to the base before the diff.
#[derive(Default)]
pub struct Moves {
    relations: HashMap<Name, String>,
    signatures: HashMap<(Name, Vec<String>), String>,
    routines: HashMap<Name, String>,
    classes: HashMap<(String, Name), String>,
    families: HashMap<(String, Name), String>,
    // Type moves that the base already shows. Only routine identities use them.
    applied_types: HashMap<Name, String>,
    pub notes: Vec<String>,
}

struct Alter<'a> {
    path: &'a str,
    statement: &'a pb::AlterObjectSchemaStmt,
    source: &'a str,
    // The statements after the move in the same fragment.
    later: &'a [ParsedStatement],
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

fn canonical(name: &[String]) -> Name {
    match name {
        [single] => vec![EXTENSION_SCHEMA.to_owned(), single.clone()],
        _ => name.to_vec(),
    }
}

fn relation_name(relation: &pb::RangeVar) -> Name {
    let name: Name = [&relation.schemaname, &relation.relname]
        .into_iter()
        .filter(|name| !name.is_empty())
        .cloned()
        .collect();
    canonical(&name)
}

fn moved(schema: &str, current: &[String]) -> Vec<Node> {
    vec![
        text(schema),
        text(current.last().map_or("", String::as_str)),
    ]
}

fn relocated(schema: Option<&String>, current: &Name) -> Name {
    match schema {
        Some(schema) => vec![schema.clone(), current.last().cloned().unwrap_or_default()],
        None => current.clone(),
    }
}

// CI checks a merged fragment until the release, so the base may already show its moves. A base
// shows a move when it has the result and either lacks the source or the fragment recreates it.
fn already_applied<K: PartialEq>(
    defined: &[K],
    source: &K,
    result: &K,
    recreated: impl FnOnce() -> Vec<K>,
) -> bool {
    source != result
        && defined.contains(result)
        && (!defined.contains(source) || recreated().contains(source))
}

// Returns a moved object and the name it takes from another object.
fn collision<K: Clone + Eq + Hash>(objects: impl IntoIterator<Item = (K, K)>) -> Option<(K, K)> {
    let mut owners: HashMap<K, K> = HashMap::new();
    for (before, after) in objects {
        match owners.get(&after) {
            Some(owner) if *owner != before => {
                let mover = if before == after {
                    owner.clone()
                } else {
                    before
                };
                return Some((mover, after));
            }
            Some(_) => {}
            None => {
                owners.insert(after, before);
            }
        }
    }
    None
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
                        name: canonical(&name),
                        arguments: routine_arguments(function),
                        procedure: function.is_procedure,
                    });
                }
            }
            Some(NodeEnum::CreateEnumStmt(enumeration)) => {
                found
                    .types
                    .extend(name(&enumeration.type_name).map(|name| canonical(&name)));
            }
            Some(NodeEnum::CreateDomainStmt(domain)) => {
                found
                    .types
                    .extend(name(&domain.domainname).map(|name| canonical(&name)));
            }
            Some(NodeEnum::DefineStmt(definition))
                if definition.kind == pb::ObjectType::ObjectType as i32 =>
            {
                found
                    .types
                    .extend(name(&definition.defnames).map(|name| canonical(&name)));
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
                    let name = canonical(&name);
                    // Without a FAMILY clause, Postgres creates a family of the same name.
                    if class.opfamilyname.is_empty() {
                        found.families.push((class.amname.clone(), name.clone()));
                    }
                    found.classes.push((class.amname.clone(), name));
                }
            }
            Some(NodeEnum::CreateOpFamilyStmt(family)) => {
                if let Some(name) = name(&family.opfamilyname) {
                    found
                        .families
                        .push((family.amname.clone(), canonical(&name)));
                }
            }
            _ => {}
        }
    }
    found
}

impl Moves {
    pub fn new(base: &[ParsedStatement], fragments: &[(String, String)]) -> Result<Self, String> {
        use pb::ObjectType as O;
        let mut moves = Moves::default();
        let mut parsed = Vec::new();
        for (path, fragment) in fragments {
            match crate::sql::parse(fragment) {
                Ok(statements) => parsed.push((path.as_str(), statements)),
                // The fragment check reports the error when the diff needs this fragment.
                Err(error) => moves
                    .notes
                    .push(format!("{path}: no moves applied: {error}")),
            }
        }
        let mut alters = Vec::new();
        for (path, statements) in &parsed {
            for (index, statement) in statements.iter().enumerate() {
                if let Some(NodeEnum::AlterObjectSchemaStmt(alter)) = &statement.node.node {
                    alters.push(Alter {
                        path,
                        statement: alter,
                        source: &statement.source,
                        later: &statements[index + 1..],
                    });
                }
            }
        }
        if alters.is_empty() {
            return Ok(moves);
        }
        let found = definitions(base);
        let relation_names: Vec<Name> = found
            .relations
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let unmatched =
            |source: &str| format!("this move matches no object of the base schema: {source}");
        let mut applied: Vec<&str> = Vec::new();

        let mut routine_alters = Vec::new();
        for alter in &alters {
            let Alter {
                statement, source, ..
            } = alter;
            let schema = &statement.newschema;
            let matched = match O::try_from(statement.object_type).unwrap_or(O::Undefined) {
                O::ObjectType | O::ObjectDomain => {
                    let Some(target) =
                        object_names(statement.object.as_deref()).map(|name| canonical(&name))
                    else {
                        moves.notes.push(unmatched(source));
                        continue;
                    };
                    let result = relocated(Some(schema), &target);
                    if already_applied(&found.types, &target, &result, || {
                        definitions(alter.later).types
                    }) {
                        moves.applied_types.insert(target, schema.clone());
                        applied.push(alter.path);
                        continue;
                    }
                    let matched = found.types.contains(&target);
                    if matched {
                        moves.relations.insert(target, schema.clone());
                    }
                    matched
                }
                O::ObjectTable | O::ObjectView | O::ObjectSequence => {
                    let Some(target) = statement.relation.as_ref().map(relation_name) else {
                        moves.notes.push(unmatched(source));
                        continue;
                    };
                    let result = relocated(Some(schema), &target);
                    if already_applied(&relation_names, &target, &result, || {
                        definitions(alter.later)
                            .relations
                            .into_iter()
                            .map(|(name, _)| name)
                            .collect()
                    }) {
                        applied.push(alter.path);
                        continue;
                    }
                    match found
                        .relations
                        .iter()
                        .find(|(defined, _)| *defined == target)
                    {
                        Some((defined, sequences)) => {
                            for name in std::iter::once(defined).chain(sequences) {
                                moves.relations.insert(name.clone(), schema.clone());
                            }
                            true
                        }
                        None => false,
                    }
                }
                kind @ (O::ObjectOpclass | O::ObjectOpfamily) => {
                    let Some(target) =
                        object_names(statement.object.as_deref()).and_then(|object| {
                            let (method, name) = object.split_first()?;
                            Some((method.clone(), canonical(name)))
                        })
                    else {
                        moves.notes.push(unmatched(source));
                        continue;
                    };
                    let classes = kind == O::ObjectOpclass;
                    let (defined, map) = if classes {
                        (&found.classes, &mut moves.classes)
                    } else {
                        (&found.families, &mut moves.families)
                    };
                    let result = (target.0.clone(), relocated(Some(schema), &target.1));
                    if already_applied(defined, &target, &result, || {
                        let later = definitions(alter.later);
                        if classes {
                            later.classes
                        } else {
                            later.families
                        }
                    }) {
                        applied.push(alter.path);
                        continue;
                    }
                    let matched = defined.contains(&target);
                    if matched {
                        map.insert(target, schema.clone());
                    }
                    matched
                }
                O::ObjectFunction | O::ObjectProcedure | O::ObjectRoutine => {
                    routine_alters.push(alter);
                    continue;
                }
                _ => {
                    moves
                        .notes
                        .push(format!("SchemaBot does not apply this move: {source}"));
                    continue;
                }
            };
            if !matched {
                moves.notes.push(unmatched(source));
            }
        }

        // Routine identities compare argument types after the type moves above.
        let mut routines: Vec<(Name, Vec<String>, bool)> = Vec::new();
        for routine in &found.routines {
            let identity = (
                routine.name.clone(),
                moves.keys(&routine.arguments),
                routine.procedure,
            );
            if !routines.contains(&identity) {
                routines.push(identity);
            }
        }
        let mut schemas: Vec<Option<String>> = vec![None; routines.len()];
        for alter in routine_alters {
            let Alter {
                statement, source, ..
            } = alter;
            let procedure = match O::try_from(statement.object_type) {
                Ok(O::ObjectFunction) => Some(false),
                Ok(O::ObjectProcedure) => Some(true),
                _ => None,
            };
            let Some(NodeEnum::ObjectWithArgs(object)) = statement
                .object
                .as_ref()
                .and_then(|object| object.node.as_ref())
            else {
                continue;
            };
            let Some(target) = name(&object.objname).map(|name| canonical(&name)) else {
                continue;
            };
            let arguments = moves.keys(&type_arguments(&object.objargs));
            // A move without arguments compares names only.
            let identity = |name: &Name, keys: &Vec<String>| {
                (
                    name.clone(),
                    (!object.args_unspecified).then(|| keys.clone()),
                )
            };
            let defined: Vec<_> = routines
                .iter()
                .map(|(name, keys, _)| identity(name, keys))
                .collect();
            let result = identity(&relocated(Some(&statement.newschema), &target), &arguments);
            if already_applied(&defined, &identity(&target, &arguments), &result, || {
                definitions(alter.later)
                    .routines
                    .iter()
                    .map(|routine| identity(&routine.name, &moves.keys(&routine.arguments)))
                    .collect()
            }) {
                applied.push(alter.path);
                continue;
            }
            let matches: Vec<usize> = (0..routines.len())
                .filter(|index| {
                    let (name, keys, is_procedure) = &routines[*index];
                    procedure.is_none_or(|procedure| procedure == *is_procedure)
                        && *name == target
                        && (object.args_unspecified || *keys == arguments)
                })
                .collect();
            match matches.as_slice() {
                [] => moves.notes.push(unmatched(source)),
                // Postgres rejects a name without arguments that matches several routines.
                [_, _, ..] if object.args_unspecified => moves
                    .notes
                    .push(format!("this move matches several routines: {source}")),
                _ => {
                    for index in matches {
                        schemas[index] = Some(statement.newschema.clone());
                        moves.signatures.insert(
                            (target.clone(), routines[index].1.clone()),
                            statement.newschema.clone(),
                        );
                    }
                }
            }
        }
        let mut counts: Vec<(&str, usize)> = Vec::new();
        for path in applied {
            match counts.iter_mut().find(|(counted, _)| *counted == path) {
                Some((_, count)) => *count += 1,
                None => counts.push((path, 1)),
            }
        }
        for (path, count) in counts {
            moves.notes.push(format!(
                "{path}: skipped {count} move(s) that the base schema already shows"
            ));
        }
        // A reference by name alone can mean any overload, so it follows the move
        // only when every base routine of that name moves to the same schema.
        let mut overloads: HashMap<&Name, Vec<Option<&String>>> = HashMap::new();
        for ((name, _, _), schema) in routines.iter().zip(&schemas) {
            overloads.entry(name).or_default().push(schema.as_ref());
        }
        for (name, targets) in overloads {
            if let Some(Some(first)) = targets.first()
                && targets.iter().all(|target| *target == Some(*first))
            {
                moves.routines.insert(name.clone(), (*first).clone());
            }
        }
        moves.check_collisions(&found, &routines, &schemas)?;
        Ok(moves)
    }

    // Postgres refuses to move an object onto a name that the schema already has,
    // unless that object moves away too.
    fn check_collisions(
        &self,
        found: &Definitions,
        routines: &[(Name, Vec<String>, bool)],
        schemas: &[Option<String>],
    ) -> Result<(), String> {
        let refused = |mover: &Name, target: &Name, detail: &str| {
            format!(
                "cannot move `{}` to `{}`: the base schema already has `{}`{detail}",
                mover.join("."),
                target.first().map_or("", String::as_str),
                target.join("."),
            )
        };
        // Types and relations share a namespace, because each relation has a row type.
        let relations = found
            .types
            .iter()
            .chain(
                found
                    .relations
                    .iter()
                    .flat_map(|(relation, sequences)| std::iter::once(relation).chain(sequences)),
            )
            .map(|name| (name.clone(), relocated(self.relations.get(name), name)));
        if let Some((mover, target)) = collision(relations) {
            return Err(refused(&mover, &target, ""));
        }
        let routines = routines
            .iter()
            .zip(schemas)
            .map(|((name, keys, _), schema)| {
                (
                    (name.clone(), keys.clone()),
                    (relocated(schema.as_ref(), name), keys.clone()),
                )
            });
        if let Some(((mover, _), (target, _))) = collision(routines) {
            return Err(refused(&mover, &target, " with the same argument types"));
        }
        for (defined, map) in [
            (&found.classes, &self.classes),
            (&found.families, &self.families),
        ] {
            let objects = defined.iter().map(|key| {
                let (method, name) = key;
                (key.clone(), (method.clone(), relocated(map.get(key), name)))
            });
            if let Some(((method, mover), (_, target))) = collision(objects) {
                return Err(refused(&mover, &target, &format!(" for `{method}`")));
            }
        }
        Ok(())
    }

    fn keys(&self, arguments: &[pb::TypeName]) -> Vec<String> {
        arguments
            .iter()
            .map(|argument| {
                let mut argument = argument.clone();
                if !self.type_name(&mut argument) && !argument.pct_type {
                    Self::rename(&self.applied_types, &mut argument.names);
                }
                // Postgres ignores type modifiers in a routine's identity. An unqualified
                // type name can mean `pg_catalog` or `EXTENSION_SCHEMA`, so drop both.
                argument.typmods.clear();
                argument.typemod = -1;
                if matches!(name(&argument.names).as_deref(), Some([schema, _]) if schema == "pg_catalog" || schema == EXTENSION_SCHEMA)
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

    // Only names in DDL clauses and defaults are renamed. A view query or routine
    // body that names a moved object is a real change, and the fragment recreates it.
    pub fn apply(&self, statements: &mut [ParsedStatement]) {
        if self.is_empty() {
            return;
        }
        for statement in statements {
            if self.statement(&mut statement.node) {
                statement.comparison = comparison(&statement.node);
                if let Some(Ok(source)) = statement
                    .node
                    .node
                    .as_ref()
                    .map(|node| node.deparse(DeparseOptions::default()))
                {
                    statement.source = source;
                }
            }
        }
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
                        | self.optional_expression(&mut parameter.defexpr)
                }
                Some(NodeEnum::ColumnDef(column)) => {
                    self.optional_type(&mut column.type_name)
                        | self.optional_expression(&mut column.raw_default)
                        | self.nodes(&mut column.constraints)
                }
                Some(NodeEnum::Constraint(constraint)) => {
                    self.optional_expression(&mut constraint.raw_expr)
                }
                Some(NodeEnum::List(list)) => self.nodes(&mut list.items),
                Some(NodeEnum::DefElem(option)) => self.option(option),
                _ => false,
            };
        }
        changed
    }

    // Postgres stores a default or a CHECK constraint by OID, so the names in it follow the move.
    fn expression(&self, node: &mut Node) -> bool {
        match &mut node.node {
            Some(NodeEnum::TypeCast(cast)) => {
                self.optional_type(&mut cast.type_name) | self.optional_expression(&mut cast.arg)
            }
            Some(NodeEnum::FuncCall(call)) => {
                Self::rename(&self.routines, &mut call.funcname) | self.expressions(&mut call.args)
            }
            Some(NodeEnum::AArrayExpr(array)) => self.expressions(&mut array.elements),
            Some(NodeEnum::AExpr(expression)) => {
                self.optional_expression(&mut expression.lexpr)
                    | self.optional_expression(&mut expression.rexpr)
            }
            Some(NodeEnum::BoolExpr(expression)) => self.expressions(&mut expression.args),
            Some(NodeEnum::RowExpr(row)) => self.expressions(&mut row.args),
            Some(NodeEnum::List(list)) => self.expressions(&mut list.items),
            _ => false,
        }
    }

    fn expressions(&self, nodes: &mut [Node]) -> bool {
        nodes
            .iter_mut()
            .fold(false, |changed, node| self.expression(node) | changed)
    }

    fn optional_expression(&self, node: &mut Option<Box<Node>>) -> bool {
        node.as_deref_mut()
            .is_some_and(|node| self.expression(node))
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
        let Some(schema) = map.get(&(method.to_owned(), canonical(&current))) else {
            return false;
        };
        *names = moved(schema, &current);
        true
    }

    // Without a FAMILY clause, Postgres uses a family of the same name and schema.
    // If only one of the two moves, name the family, so a head without FAMILY differs.
    fn implicit_family(&self, class: &mut pb::CreateOpClassStmt) -> bool {
        let Some(current) = name(&class.opclassname) else {
            return false;
        };
        let key = (class.amname.clone(), canonical(&current));
        let family = self.families.get(&key);
        if self.classes.get(&key) == family {
            return false;
        }
        class.opfamilyname = match family {
            Some(schema) => moved(schema, &current),
            None => class.opclassname.clone(),
        };
        true
    }

    fn comment(&self, comment: &mut pb::CommentStmt) -> bool {
        use pb::ObjectType as O;
        let kind = O::try_from(comment.objtype).unwrap_or(O::Undefined);
        let list = match comment
            .object
            .as_deref_mut()
            .and_then(|object| object.node.as_mut())
        {
            Some(NodeEnum::ObjectWithArgs(routine)) => return self.routine(routine),
            Some(NodeEnum::TypeName(type_name)) => return self.type_name(type_name),
            Some(NodeEnum::List(list)) => list,
            _ => return false,
        };
        match kind {
            O::ObjectTable | O::ObjectView | O::ObjectSequence => {
                Self::rename(&self.relations, &mut list.items)
            }
            O::ObjectColumn => {
                let column = list.items.pop();
                let changed = Self::rename(&self.relations, &mut list.items);
                list.items.extend(column);
                changed
            }
            O::ObjectOpclass | O::ObjectOpfamily => {
                let map = if kind == O::ObjectOpclass {
                    &self.classes
                } else {
                    &self.families
                };
                let method = match list.items.first().and_then(|method| method.node.as_ref()) {
                    Some(NodeEnum::String(method)) => method.sval.clone(),
                    _ => return false,
                };
                let mut names = list.items.split_off(1);
                let changed = Self::operator_class(map, &method, &mut names);
                list.items.extend(names);
                changed
            }
            _ => self.nodes(&mut list.items),
        }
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
                        .get(&(canonical(&current), self.keys(&routine_arguments(function))))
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
                let family = if class.opfamilyname.is_empty() {
                    self.implicit_family(class)
                } else {
                    Self::operator_class(&self.families, &class.amname, &mut class.opfamilyname)
                };
                family
                    | Self::operator_class(&self.classes, &class.amname, &mut class.opclassname)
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
                let types = [O::ObjectType as i32, O::ObjectDomain as i32].contains(&grant.objtype);
                let mut changed = false;
                for object in &mut grant.objects {
                    changed |= match &mut object.node {
                        Some(NodeEnum::ObjectWithArgs(routine)) if routines => {
                            self.routine(routine)
                        }
                        Some(NodeEnum::RangeVar(relation)) => self.relation(relation),
                        Some(NodeEnum::List(list)) if types => {
                            Self::rename(&self.relations, &mut list.items)
                        }
                        _ => false,
                    };
                }
                changed
            }
            Some(NodeEnum::CommentStmt(comment)) => self.comment(comment),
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
                    | self.nodes(&mut domain.constraints)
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

    fn fragments(fragment: &str) -> [(String, String); 1] {
        [("fragment.sql".to_owned(), fragment.to_owned())]
    }

    fn moves(base: &str, fragment: &str) -> Result<Moves, String> {
        Moves::new(&crate::sql::parse(base)?, &fragments(fragment))
    }

    fn check(base: &str, head: &str, fragment: &str) -> Result<(), String> {
        let mut before = crate::sql::parse(base)?;
        Moves::new(&before, &fragments(fragment))?.apply(&mut before);
        let diff = crate::schema::diff(&before, &crate::sql::parse(head)?)?;
        let fragments = [fragment.to_owned()];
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
        for fragment in [
            "ALTER FUNCTION paradedb.f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION paradedb.f_support(internal) SET SCHEMA pdb;",
            "ALTER FUNCTION f(anyelement, text) SET SCHEMA pdb; ALTER FUNCTION f_support SET SCHEMA pdb;",
        ] {
            check(OPERATOR_BASE, OPERATOR_HEAD, fragment).unwrap();
        }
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
    fn an_unqualified_base_name_is_in_the_extension_schema() {
        let base = r#"
            CREATE FUNCTION "f"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE OPERATOR pg_catalog.=== (PROCEDURE = f, LEFTARG = int, RIGHTARG = int);
        "#;
        let head = r#"
            CREATE FUNCTION pdb."f"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE OPERATOR pg_catalog.=== (PROCEDURE = pdb.f, LEFTARG = int, RIGHTARG = int);
        "#;
        for fragment in [
            "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;",
            "ALTER FUNCTION f(integer) SET SCHEMA pdb;",
        ] {
            check(base, head, fragment).unwrap();
        }
        let elsewhere = "ALTER FUNCTION nosuch.f(int) SET SCHEMA pdb;";
        assert!(check(base, head, elsewhere).is_err());
        assert_eq!(
            moves(base, elsewhere).unwrap().notes,
            [format!(
                "this move matches no object of the base schema: {}",
                elsewhere.trim_end_matches(';')
            )]
        );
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
    fn quoted_names_and_name_prefixes_do_not_match() {
        let base = r#"
            CREATE FUNCTION "Foo"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'upper';
            CREATE FUNCTION "foo"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'lower';
            CREATE FUNCTION "f"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE FUNCTION "f_bar"(int) RETURNS bool LANGUAGE c AS 'MODULE_PATHNAME', 'f_bar';
            CREATE OPERATOR pg_catalog.=== (PROCEDURE = "Foo", LEFTARG = int, RIGHTARG = int);
            CREATE OPERATOR pg_catalog.==== (PROCEDURE = f_bar, LEFTARG = int, RIGHTARG = int);
        "#;
        let head = base
            .replace(r#"FUNCTION "foo""#, r#"FUNCTION pdb."foo""#)
            .replace(r#"FUNCTION "f"("#, r#"FUNCTION pdb."f"("#);
        let fragment = "ALTER FUNCTION paradedb.foo(int) SET SCHEMA pdb; ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;";
        check(base, &head, fragment).unwrap();
        let wrong = head.replace(r#"PROCEDURE = "Foo""#, r#"PROCEDURE = pdb."Foo""#);
        assert!(check(base, &wrong, fragment).is_err());
        let wrong = head.replace("PROCEDURE = f_bar", "PROCEDURE = pdb.f_bar");
        assert!(check(base, &wrong, fragment).is_err());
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
    fn domains_composite_columns_comments_and_grants_follow_the_move() {
        let base = r#"
            CREATE DOMAIN d AS text;
            CREATE TYPE pdb.c AS (x d);
            CREATE TYPE t AS ENUM ('a');
            CREATE TABLE paradedb.tab (x t);
            CREATE FUNCTION "f"("x" t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            COMMENT ON DOMAIN d IS 'domain';
            COMMENT ON TYPE t IS 'type';
            COMMENT ON TABLE tab IS 'table';
            COMMENT ON COLUMN tab.x IS 'column';
            COMMENT ON FUNCTION f(t) IS 'function';
            GRANT USAGE ON DOMAIN d TO PUBLIC;
            GRANT USAGE ON TYPE t TO PUBLIC;
        "#;
        let head = r#"
            CREATE DOMAIN pdb.d AS text;
            CREATE TYPE pdb.c AS (x pdb.d);
            CREATE TYPE pdb.t AS ENUM ('a');
            CREATE TABLE pdb.tab (x pdb.t);
            CREATE FUNCTION pdb."f"("x" pdb.t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            COMMENT ON DOMAIN pdb.d IS 'domain';
            COMMENT ON TYPE pdb.t IS 'type';
            COMMENT ON TABLE pdb.tab IS 'table';
            COMMENT ON COLUMN pdb.tab.x IS 'column';
            COMMENT ON FUNCTION pdb.f(pdb.t) IS 'function';
            GRANT USAGE ON DOMAIN pdb.d TO PUBLIC;
            GRANT USAGE ON TYPE pdb.t TO PUBLIC;
        "#;
        let fragment = "ALTER DOMAIN paradedb.d SET SCHEMA pdb; ALTER TYPE paradedb.t SET SCHEMA pdb; ALTER TABLE paradedb.tab SET SCHEMA pdb; ALTER FUNCTION paradedb.f(pdb.t) SET SCHEMA pdb;";
        check(base, head, fragment).unwrap();
        assert!(
            check(
                base,
                head,
                &fragment.replace("ALTER DOMAIN paradedb.d SET SCHEMA pdb;", "")
            )
            .is_err()
        );
    }

    #[test]
    fn defaults_and_checks_follow_the_move() {
        let base = r#"
            CREATE TYPE t AS ENUM ('a');
            CREATE FUNCTION "g"() RETURNS t LANGUAGE c AS 'MODULE_PATHNAME', 'g';
            CREATE DOMAIN pdb.dc AS t CHECK (VALUE = g());
            CREATE FUNCTION pdb."h"("x" t[] DEFAULT ARRAY[]::t[]) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'h';
            CREATE TABLE paradedb.tab (x t DEFAULT g(), y t DEFAULT 'a'::t);
        "#;
        let head = r#"
            CREATE TYPE pdb.t AS ENUM ('a');
            CREATE FUNCTION pdb."g"() RETURNS pdb.t LANGUAGE c AS 'MODULE_PATHNAME', 'g';
            CREATE DOMAIN pdb.dc AS pdb.t CHECK (VALUE = pdb.g());
            CREATE FUNCTION pdb."h"("x" pdb.t[] DEFAULT ARRAY[]::pdb.t[]) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'h';
            CREATE TABLE paradedb.tab (x pdb.t DEFAULT pdb.g(), y pdb.t DEFAULT 'a'::pdb.t);
        "#;
        check(
            base,
            head,
            "ALTER TYPE paradedb.t SET SCHEMA pdb; ALTER FUNCTION paradedb.g() SET SCHEMA pdb;",
        )
        .unwrap();
    }

    #[test]
    fn access_methods_triggers_and_aggregates_follow_the_move() {
        let base = r#"
            CREATE FUNCTION "handler"("internal" internal) RETURNS index_am_handler LANGUAGE c AS 'MODULE_PATHNAME', 'handler';
            CREATE ACCESS METHOD bm25 TYPE INDEX HANDLER handler;
            CREATE FUNCTION "audit"() RETURNS trigger LANGUAGE c AS 'MODULE_PATHNAME', 'audit';
            CREATE TABLE paradedb.tab (x int);
            CREATE TRIGGER tab_audit AFTER INSERT ON paradedb.tab FOR EACH ROW EXECUTE FUNCTION audit();
            CREATE TYPE state AS (n int);
            CREATE FUNCTION "step"("current" state, "value" int) RETURNS state LANGUAGE c AS 'MODULE_PATHNAME', 'step';
            CREATE AGGREGATE pdb.total(int) (SFUNC = step, STYPE = state);
        "#;
        let head = r#"
            CREATE FUNCTION pdb."handler"("internal" internal) RETURNS index_am_handler LANGUAGE c AS 'MODULE_PATHNAME', 'handler';
            CREATE ACCESS METHOD bm25 TYPE INDEX HANDLER pdb.handler;
            CREATE FUNCTION pdb."audit"() RETURNS trigger LANGUAGE c AS 'MODULE_PATHNAME', 'audit';
            CREATE TABLE paradedb.tab (x int);
            CREATE TRIGGER tab_audit AFTER INSERT ON paradedb.tab FOR EACH ROW EXECUTE FUNCTION pdb.audit();
            CREATE TYPE pdb.state AS (n int);
            CREATE FUNCTION pdb."step"("current" pdb.state, "value" int) RETURNS pdb.state LANGUAGE c AS 'MODULE_PATHNAME', 'step';
            CREATE AGGREGATE pdb.total(int) (SFUNC = pdb.step, STYPE = pdb.state);
        "#;
        let fragment = "ALTER FUNCTION paradedb.handler(internal) SET SCHEMA pdb; ALTER FUNCTION paradedb.audit() SET SCHEMA pdb; ALTER TYPE paradedb.state SET SCHEMA pdb; ALTER FUNCTION paradedb.step(pdb.state, int) SET SCHEMA pdb;";
        check(base, head, fragment).unwrap();
        assert!(
            check(
                base,
                head,
                &fragment.replace("ALTER FUNCTION paradedb.audit() SET SCHEMA pdb;", "")
            )
            .is_err()
        );
    }

    #[test]
    fn views_and_procedures_follow_the_move() {
        let base = r#"
            CREATE VIEW paradedb.v AS SELECT 1 AS x;
            GRANT SELECT ON paradedb.v TO PUBLIC;
            CREATE PROCEDURE "p"("x" int) LANGUAGE c AS 'MODULE_PATHNAME', 'p';
            GRANT EXECUTE ON PROCEDURE p(int) TO PUBLIC;
        "#;
        let head = base
            .replace("paradedb.v", "pdb.v")
            .replace(r#"PROCEDURE "p""#, r#"PROCEDURE pdb."p""#)
            .replace("PROCEDURE p(int)", "PROCEDURE pdb.p(int)");
        check(
            base,
            &head,
            "ALTER VIEW paradedb.v SET SCHEMA pdb; ALTER PROCEDURE paradedb.p(int) SET SCHEMA pdb;",
        )
        .unwrap();
        assert!(
            check(
                base,
                &head,
                "ALTER VIEW paradedb.v SET SCHEMA pdb; ALTER FUNCTION paradedb.p(int) SET SCHEMA pdb;",
            )
            .is_err()
        );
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
        let class = "ALTER OPERATOR CLASS paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;";
        let family =
            "ALTER OPERATOR FAMILY paradedb.anyelement_bm25_ops USING bm25 SET SCHEMA pdb;";
        check(base, &head, &format!("{class} {family}")).unwrap();
        // The class and its implicit family must move together.
        assert!(check(base, &head, class).is_err());
        assert!(check(base, base, family).is_err());
        assert!(check(base, &head, family).is_err());
        assert!(
            check(
                base,
                &head,
                &format!("{class} {family}").replace("USING bm25", "USING btree")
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
    fn operator_class_operators_and_support_functions_follow_the_move() {
        let base = r#"
            CREATE TYPE t AS ENUM ('a');
            CREATE FUNCTION "f"("left" t, "right" t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE OPERATOR CLASS pdb.c FOR TYPE t USING btree AS OPERATOR 1 pg_catalog.<(t, t), FUNCTION 1 f(t, t);
        "#;
        let head = r#"
            CREATE TYPE pdb.t AS ENUM ('a');
            CREATE FUNCTION pdb."f"("left" pdb.t, "right" pdb.t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE OPERATOR CLASS pdb.c FOR TYPE pdb.t USING btree AS OPERATOR 1 pg_catalog.<(pdb.t, pdb.t), FUNCTION 1 pdb.f(pdb.t, pdb.t);
        "#;
        let fragment = "ALTER TYPE paradedb.t SET SCHEMA pdb; ALTER FUNCTION paradedb.f(pdb.t, pdb.t) SET SCHEMA pdb;";
        check(base, head, fragment).unwrap();
        assert!(check(base, head, "ALTER TYPE paradedb.t SET SCHEMA pdb;").is_err());
    }

    #[test]
    fn a_move_onto_an_existing_object_fails() {
        let functions = r#"
            CREATE FUNCTION "f"(int) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE FUNCTION pdb."f"(int4) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'pdb_f';
            CREATE FUNCTION pdb."f"(text) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'pdb_f_text';
        "#;
        let error = moves(functions, "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;")
            .err()
            .unwrap();
        assert!(error.contains("already has `pdb.f`"), "{error}");
        moves(
            functions,
            "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb; ALTER FUNCTION pdb.f(int) SET SCHEMA other;",
        )
        .unwrap();
        let without_int = functions.replace(r#"pdb."f"(int4)"#, r#"pdb."g"(int4)"#);
        moves(
            &without_int,
            "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;",
        )
        .unwrap();

        // A table's row type takes the name of a type.
        let types = "CREATE TYPE t AS ENUM ('a'); CREATE TABLE pdb.t (x int);";
        assert!(moves(types, "ALTER TYPE paradedb.t SET SCHEMA pdb;").is_err());
        moves(
            types,
            "ALTER TYPE paradedb.t SET SCHEMA pdb; ALTER TABLE pdb.t SET SCHEMA other;",
        )
        .unwrap();

        let classes = "CREATE OPERATOR CLASS c FOR TYPE int USING bm25 AS STORAGE int; CREATE OPERATOR CLASS pdb.c FOR TYPE text USING bm25 AS STORAGE text;";
        assert!(
            moves(
                classes,
                "ALTER OPERATOR CLASS paradedb.c USING bm25 SET SCHEMA pdb;"
            )
            .is_err()
        );
        assert!(
            moves(
                classes,
                "ALTER OPERATOR FAMILY paradedb.c USING bm25 SET SCHEMA pdb;"
            )
            .is_err()
        );
        moves(
            classes,
            "ALTER OPERATOR CLASS paradedb.c USING btree SET SCHEMA pdb;",
        )
        .unwrap();
    }

    #[test]
    fn moves_that_the_base_already_shows_are_skipped() {
        let base = r#"
            CREATE TYPE t AS ENUM ('a');
            CREATE FUNCTION "f"("x" t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE TABLE paradedb.tab (x int);
            CREATE OPERATOR CLASS c FOR TYPE int USING bm25 AS STORAGE int;
        "#;
        let head = r#"
            CREATE TYPE pdb.t AS ENUM ('a');
            CREATE DOMAIN paradedb.t AS pdb.t;
            CREATE FUNCTION pdb."f"("x" pdb.t) RETURNS int LANGUAGE c AS 'MODULE_PATHNAME', 'f';
            CREATE TABLE pdb.tab (x int);
            CREATE OPERATOR CLASS pdb.c FOR TYPE int USING bm25 AS STORAGE int;
        "#;
        let fragment = r#"
            ALTER TYPE paradedb.t SET SCHEMA pdb;
            CREATE DOMAIN paradedb.t AS pdb.t;
            ALTER FUNCTION paradedb.f(paradedb.t) SET SCHEMA pdb;
            ALTER TABLE paradedb.tab SET SCHEMA pdb;
            ALTER OPERATOR CLASS paradedb.c USING bm25 SET SCHEMA pdb;
            ALTER OPERATOR FAMILY paradedb.c USING bm25 SET SCHEMA pdb;
        "#;
        check(base, head, fragment).unwrap();
        // CI keeps the fragment until the release, so a later base already has it.
        check(head, head, fragment).unwrap();
        assert_eq!(
            moves(head, fragment).unwrap().notes,
            ["fragment.sql: skipped 5 move(s) that the base schema already shows"]
        );
        // A source that exists before the move is a real collision.
        let created_first = r#"
            CREATE DOMAIN paradedb.t AS pdb.t;
            ALTER TYPE paradedb.t SET SCHEMA pdb;
        "#;
        assert!(moves(head, created_first).is_err());
    }

    #[test]
    fn moves_that_change_nothing_print_a_note() {
        let schema = r#"CREATE FUNCTION pdb."f"(int) RETURNS int LANGUAGE sql AS $$SELECT 1$$;"#;
        let unmatched = "ALTER FUNCTION paradedb.f(int) SET SCHEMA pdb;";
        check(schema, schema, unmatched).unwrap();
        assert!(check("", schema, unmatched).is_err());
        assert_eq!(moves(schema, unmatched).unwrap().notes.len(), 1);
        let unsupported = "CREATE MATERIALIZED VIEW m AS SELECT 1; CREATE AGGREGATE a(int) (SFUNC = int4pl, STYPE = int);";
        let notes = moves(
            unsupported,
            "ALTER MATERIALIZED VIEW m SET SCHEMA pdb; ALTER AGGREGATE a(int) SET SCHEMA pdb;",
        )
        .unwrap()
        .notes;
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(
            notes
                .iter()
                .all(|note| note.starts_with("SchemaBot does not apply this move")),
            "{notes:?}"
        );
        let unparsed = Moves::new(&[], &[("broken.sql".into(), "ALTER FUNCTION (".into())])
            .unwrap()
            .notes;
        assert!(unparsed[0].starts_with("broken.sql: "), "{unparsed:?}");
    }

    #[test]
    fn applied_moves_rewrite_the_source() {
        let mut base = crate::sql::parse("CREATE TYPE t AS ENUM ('a');").unwrap();
        Moves::new(&base, &fragments("ALTER TYPE t SET SCHEMA pdb;"))
            .unwrap()
            .apply(&mut base);
        assert_eq!(base[0].source, "CREATE TYPE pdb.t AS ENUM ('a')");
    }
}
