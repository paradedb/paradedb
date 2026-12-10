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

#![allow(unsafe_op_in_unsafe_fn)]

use std::sync::Arc;

use crate::api::{HashSet, QueryVector};
use crate::index::mvcc::MvccSatisfies;
use crate::index::reader::index::SearchIndexReader;
use crate::postgres::customscan::builders::custom_path::CustomPathBuilder;
use crate::postgres::customscan::builders::custom_scan::CustomScanBuilder;
use crate::postgres::customscan::builders::custom_state::CustomScanStateWrapper;
use crate::postgres::customscan::collation_semantics::{CollationOperation, collation_supports};
use crate::postgres::customscan::limit_offset::LimitOffset;
use crate::postgres::customscan::orderby::{SortExpressionType, extract_vector_distance};
use crate::postgres::customscan::pullup::{ResTarget, SourceContext};
use crate::postgres::customscan::range_table::{get_plain_relation_relid, get_rte};
use crate::postgres::customscan::{CreateUpperPathsHookArgs, CustomScan, Explainer};
use crate::postgres::heap::VisibilityChecker;
use crate::postgres::node::NodeExt;
use crate::postgres::rel::PgSearchRelation;
use crate::postgres::search_operator_relations::rte_alias;
use crate::postgres::types::TantivyValue;
use crate::postgres::var::VarContext;
use crate::query::{SearchQueryInput, value_to_term};
use crate::schema::SearchFieldType;
use crate::vector::metric::VectorMetric;
use crate::{gucs, nodecast};
use pgrx::{IntoDatum, PgList, PgOid, pg_sys};
use tantivy::query::TermSetQuery;
use tantivy::schema::OwnedValue;
use tantivy::vector::{MaxSimFruit, MaxSimHit, ProbeStats};

use super::{AggregateScan, PrivateData};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Plan {
    index: pg_sys::Oid,
    group: String,
    group_type: pg_sys::Oid,
    embedding: String,
    query: QueryVector,
    fetch: usize,
    key_first: bool,
    warning_context: String,
}

pub(super) fn create_path(
    builder: CustomPathBuilder<AggregateScan>,
    plan: Plan,
    child: Option<*mut pg_sys::Path>,
) -> pg_sys::CustomPath {
    let mut paths = PgList::new();
    let child_cost = child.map_or(0.0, |path| unsafe {
        paths.push(path);
        (*path).total_cost
    });
    let rows = builder.args().output_rel().rows.min(plan.fetch as f64);
    builder
        .set_rows(rows)
        .set_startup_cost(child_cost)
        .set_total_cost(child_cost + rows * unsafe { pg_sys::cpu_tuple_cost })
        .set_custom_paths(paths)
        .build(PrivateData::MaxSim(plan))
}

pub(super) fn plan_path(mut builder: CustomScanBuilder<AggregateScan>) -> pg_sys::CustomScan {
    builder.set_scanrelid(0);
    let first = builder.args().tlist.get_ptr(0).unwrap();
    let PrivateData::MaxSim(plan) = builder.custom_private_mut() else {
        unreachable!()
    };
    AggregateScan::mark_contexts_successful(plan.warning_context.as_str());
    plan.key_first = unsafe { nodecast!(Var, (*first).expr).is_some() };
    let mut scan = builder.build();
    scan.custom_scan_tlist =
        unsafe { pg_sys::copyObjectImpl(scan.scan.plan.targetlist.cast()).cast() };
    scan
}

pub(super) fn init_child(
    state: &mut CustomScanStateWrapper<AggregateScan>,
    estate: *mut pg_sys::EState,
    eflags: i32,
) {
    unsafe {
        let scan = state.csstate.ss.ps.plan.cast::<pg_sys::CustomScan>();
        if let Some(plan) = PgList::<pg_sys::Plan>::from_pg((*scan).custom_plans).get_ptr(0) {
            let child = pg_sys::ExecInitNode(plan, estate, eflags);
            let mut children = PgList::new();
            children.push(child);
            state.csstate.custom_ps = children.into_pg();
            state.custom_state_mut().maxsim.as_mut().unwrap().child = Some(child);
        }
    }
}

pub(super) struct State {
    plan: Plan,
    child: Option<*mut pg_sys::PlanState>,
    rows: Option<std::vec::IntoIter<MaxSimHit>>,
    clusters_probed: Option<usize>,
}

impl State {
    pub(super) fn new(plan: Plan) -> Self {
        Self {
            plan,
            child: None,
            rows: None,
            clusters_probed: None,
        }
    }

    pub(super) fn next(
        &mut self,
        slot: *mut pg_sys::TupleTableSlot,
        snapshot: pg_sys::Snapshot,
    ) -> *mut pg_sys::TupleTableSlot {
        let plan = &self.plan;
        let rows = self.rows.get_or_insert_with(|| {
            let result = unsafe { search(plan, self.child, snapshot) };
            self.clusters_probed = Some(result.stats.iter().map(ProbeStats::clusters_probed).sum());
            result.results.into_iter()
        });
        unsafe { pg_sys::ExecClearTuple(slot) };
        let Some(hit) = rows.next() else { return slot };
        let value = match hit.group_key {
            OwnedValue::I64(key) => key.into(),
            OwnedValue::U64(key) => key.into(),
            OwnedValue::Bool(key) => key.into(),
            OwnedValue::Str(key) => key.into(),
            _ => unreachable!("planner checks MaxSim group types"),
        };
        unsafe {
            let key = TantivyValue(value)
                .try_into_datum(PgOid::from(plan.group_type))
                .unwrap()
                .unwrap();
            let distance = (1.0 - f64::from(hit.similarity).clamp(-1.0, 1.0))
                .into_datum()
                .unwrap();
            let key_index = usize::from(!plan.key_first);
            *(*slot).tts_values.add(key_index) = key;
            *(*slot).tts_values.add(1 - key_index) = distance;
            *(*slot).tts_isnull = false;
            *(*slot).tts_isnull.add(1) = false;
            pg_sys::ExecStoreVirtualTuple(slot)
        }
    }

    pub(super) fn rescan(&mut self) {
        self.rows = None;
        self.clusters_probed = None;
        if let Some(child) = self.child {
            unsafe { pg_sys::ExecReScan(child) };
        }
    }

    pub(super) fn end(self) {
        if let Some(child) = self.child {
            unsafe { pg_sys::ExecEndNode(child) };
        }
    }

    pub(super) fn explain(&self, explainer: &mut Explainer) {
        explainer.add_text("Backend", "MaxSim");
        explainer.add_text("Group By", &self.plan.group);
        explainer.add_unsigned_integer("Group Limit", self.plan.fetch as u64, None);
        if self.child.is_some() {
            explainer.add_text("Vector Filter", "Eligible groups from join");
        }
        if explainer.is_analyze()
            && gucs::vector_stats()
            && let Some(probed) = self.clusters_probed
        {
            explainer.add_unsigned_integer("Vector Clusters Probed", probed as u64, None);
        }
    }
}

unsafe fn search(
    plan: &Plan,
    child: Option<*mut pg_sys::PlanState>,
    snapshot: pg_sys::Snapshot,
) -> MaxSimFruit {
    let index = PgSearchRelation::open(plan.index);
    let heap = index.heap_relation().unwrap();
    let mut reader = SearchIndexReader::open(
        &index,
        Arc::new(SearchQueryInput::All),
        false,
        MvccSatisfies::Snapshot,
    )
    .unwrap();
    let group = reader.schema().search_field(&plan.group).unwrap();
    let embedding = reader
        .schema()
        .search_field(&plan.embedding)
        .unwrap()
        .field();
    if let Some(child) = child {
        let mut keys = HashSet::default();
        loop {
            pgrx::check_for_interrupts();
            let slot = (*child).ExecProcNode.unwrap()(child);
            if pg_sys::TupIsNull!(slot) {
                break;
            }
            let mut is_null = false;
            let key = pg_sys::slot_getattr(slot, 1, &mut is_null);
            if !is_null {
                keys.insert(
                    TantivyValue::try_from_datum(key, PgOid::from(plan.group_type))
                        .unwrap()
                        .0,
                );
            }
        }
        if keys.is_empty() {
            return MaxSimFruit::default();
        }
        let terms: Vec<_> = keys
            .into_iter()
            .map(|key| {
                value_to_term(
                    group.field(),
                    &key,
                    group.field_entry().field_type(),
                    None,
                    index.created_by_version(),
                )
                .unwrap()
            })
            .collect();
        reader.inject_and_query(Box::new(TermSetQuery::new(terms)));
    }
    reader.vector_filter_strategy = Some(
        reader
            .plan_vector_filter(&plan.embedding.as_str().into())
            .unwrap(),
    );
    let QueryVector::Resolved(query) = &plan.query else {
        unreachable!()
    };
    reader
        .search_maxsim(
            embedding,
            group.field(),
            query.clone(),
            plan.fetch,
            VisibilityChecker::with_rel_and_snap(&heap, snapshot),
        )
        .unwrap()
}

pub(super) unsafe fn plan_grouped_top_k(
    args: &CreateUpperPathsHookArgs,
) -> Option<(Plan, Option<*mut pg_sys::Path>)> {
    if args.stage != pg_sys::UpperRelationKind::UPPERREL_GROUP_AGG
        || !gucs::enable_custom_scan()
        || !gucs::enable_aggregate_custom_scan()
    {
        return None;
    }
    let root = args.root;
    let query = (*root).parse.as_ref()?;
    if query.commandType != pg_sys::CmdType::CMD_SELECT
        || query.hasWindowFuncs
        || query.hasTargetSRFs
        || query.hasSubLinks
        || query.hasModifyingCTE
        || !query.groupingSets.is_null()
        || !query.havingQual.is_null()
        || !query.distinctClause.is_null()
        || !query.rowMarks.is_null()
        || query.limitOption == pg_sys::LimitOption::LIMIT_OPTION_WITH_TIES
    {
        return None;
    }
    let fetch = LimitOffset::from_parse((*root).parse)?
        .static_fetch()
        .filter(|fetch| *fetch > 0)?;
    let groups = PgList::<pg_sys::SortGroupClause>::from_pg(query.groupClause);
    let sorts = PgList::<pg_sys::SortGroupClause>::from_pg(query.sortClause);
    if groups.len() != 1 || !(1..=2).contains(&sorts.len()) {
        return None;
    }
    let group_clause = groups.get_ptr(0)?;
    let project_group = pg_sys::get_sortgroupclause_tle(group_clause, query.targetList);
    let group_var = nodecast!(Var, (*project_group).expr)?;
    let context = VarContext::from_planner(root);
    let (heap_oid, group_attno) = context.var_relation(group_var);
    let sort = sorts.get_ptr(0)?;
    if !ascending(sort) {
        return None;
    }
    if let Some(tie_break) = sorts.get_ptr(1)
        && (!ascending(tie_break)
            || (*tie_break).tleSortGroupRef != (*group_clause).tleSortGroupRef)
    {
        return None;
    }
    let project_min = pg_sys::get_sortgroupclause_tle(sort, query.targetList);
    let min = nodecast!(Aggref, (*project_min).expr)?;
    let target = PgList::<pg_sys::TargetEntry>::from_pg(query.targetList);
    if target.len() != 2
        || (*min).aggfnoid.to_u32() != pg_sys::F_MIN_FLOAT8
        || !(*min).aggfilter.is_null()
        || !(*min).aggdistinct.is_null()
        || !(*min).aggorder.is_null()
    {
        return None;
    }
    let arg = PgList::<pg_sys::TargetEntry>::from_pg((*min).args).get_ptr(0)?;
    let distance = (*arg).expr.cast::<pg_sys::Node>();
    let embedding_var = distance.find_single_node::<pg_sys::Var>()?;
    let chunk_rti = (*embedding_var).varno as pg_sys::Index;
    let rte = get_rte(
        (*root).simple_rel_array_size as usize,
        (*root).simple_rte_array,
        chunk_rti,
    )?;
    let group_var = base_group_var((*root).parse, group_var)?;
    if get_plain_relation_relid(rte)? != heap_oid
        || (*group_var).varno as pg_sys::Index != chunk_rti
        || !(*rte).securityQuals.is_null()
    {
        return None;
    }
    let heap = PgSearchRelation::open(heap_oid);
    let index = heap.paradedb_index()?;
    if !index.rd_indpred.is_null() {
        return None;
    }
    let index_oid = index.oid();
    let source = SourceContext::new(chunk_rti, heap, Some(index), None);
    let (_, sort) = extract_vector_distance(distance, context, &source)?;
    let SortExpressionType::VectorDistance {
        query_vector: query_vector @ QueryVector::Resolved(_),
        metric: VectorMetric::Cosine,
    } = sort
    else {
        return None;
    };
    let group = source.resolve_heap_field(ResTarget::Attno(group_attno))?;
    if !group.field.is_raw_sortable()
        || !matches!(
            group.field.field_type(),
            SearchFieldType::I64(_)
                | SearchFieldType::U64(_)
                | SearchFieldType::Bool(_)
                | SearchFieldType::Uuid(_)
                | SearchFieldType::Text(_)
        )
        || !collation_supports((*group_var).varcollid, CollationOperation::Ordering)
    {
        return None;
    }
    let group_type = (*group_var).vartype;
    if !matches!(
        group_type,
        pg_sys::INT2OID
            | pg_sys::INT4OID
            | pg_sys::INT8OID
            | pg_sys::OIDOID
            | pg_sys::BOOLOID
            | pg_sys::TEXTOID
            | pg_sys::VARCHAROID
            | pg_sys::UUIDOID
    ) {
        return None;
    }
    let mut clauses = Vec::new();
    inner_join_clauses(query.jointree.cast(), &mut clauses)?;
    let mut join_key = None;
    let mut group_not_null = false;
    let mut embedding_not_null = false;
    for clause in clauses {
        let relations = pg_sys::pull_varnos(root, clause);
        if pg_sys::bms_num_members(relations) == 0 {
            return None;
        }
        if !pg_sys::bms_is_member(chunk_rti as i32, relations) {
            continue;
        }
        if let Some(test) = nodecast!(NullTest, clause)
            && (*test).nulltesttype == pg_sys::NullTestType::IS_NOT_NULL
            && let Some(var) = nodecast!(Var, (*test).arg)
            && (*var).varno as pg_sys::Index == chunk_rti
        {
            if (*var).varattno == group_attno {
                group_not_null = true;
                continue;
            }
            if (*var).varattno == (*embedding_var).varattno {
                embedding_not_null = true;
                continue;
            }
        }
        if join_key.is_some()
            || !group.field.field_entry().is_indexed()
            || (group.field.is_text() && !group.field.is_keyword())
        {
            return None;
        }
        let op = nodecast!(OpExpr, clause)?;
        let (mut left, mut right) = {
            let args = PgList::<pg_sys::Node>::from_pg((*op).args);
            (
                nodecast!(Var, args.get_ptr(0)?)?,
                nodecast!(Var, args.get_ptr(1)?)?,
            )
        };
        if (*right).varno as pg_sys::Index == chunk_rti {
            std::mem::swap(&mut left, &mut right);
        }
        let equality = pg_sys::lookup_type_cache(group_type, pg_sys::TYPECACHE_EQ_OPR as i32);
        if (*left).varno as pg_sys::Index != chunk_rti
            || (*left).varattno != group_attno
            || (*right).varno as pg_sys::Index == chunk_rti
            || (*right).vartype != group_type
            || (*op).opno != (*equality).eq_opr
        {
            return None;
        }
        join_key = Some(right);
        group_not_null = true;
    }
    if !group_not_null || !embedding_not_null {
        return None;
    }
    let other_rels =
        pg_sys::bms_del_member(pg_sys::bms_copy(args.input_rel().relids), chunk_rti as i32);
    let child = match join_key {
        Some(key) if gucs::enable_join_custom_scan() => {
            Some(eligible_post_path(root, other_rels, key)?)
        }
        None if pg_sys::bms_num_members(other_rels) == 0 => None,
        _ => return None,
    };
    Some((
        Plan {
            index: index_oid,
            group: group.name.to_string(),
            group_type,
            embedding: source.get_attname((*embedding_var).varattno)?.to_string(),
            query: query_vector,
            fetch,
            key_first: false,
            warning_context: if child.is_some() {
                "join".to_string()
            } else {
                rte_alias(&*rte)
            },
        },
        child,
    ))
}

unsafe fn base_group_var(
    _parse: *mut pg_sys::Query,
    var: *mut pg_sys::Var,
) -> Option<*mut pg_sys::Var> {
    if (*var).varlevelsup != 0 {
        return None;
    }
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
    {
        let rte = PgList::<pg_sys::RangeTblEntry>::from_pg((*_parse).rtable)
            .get_ptr(usize::try_from((*var).varno).ok()?.checked_sub(1)?)?;
        if (*rte).rtekind == pg_sys::RTEKind::RTE_GROUP {
            let expr = PgList::<pg_sys::Node>::from_pg((*rte).groupexprs)
                .get_ptr(usize::try_from((*var).varattno).ok()?.checked_sub(1)?)?;
            return nodecast!(Var, expr);
        }
    }
    Some(var)
}

unsafe fn ascending(clause: *mut pg_sys::SortGroupClause) -> bool {
    let mut reverse = false;
    pg_sys::get_equality_op_for_ordering_op((*clause).sortop, &mut reverse) == (*clause).eqop
        && !reverse
}

unsafe fn inner_join_clauses(
    node: *mut pg_sys::Node,
    clauses: &mut Vec<*mut pg_sys::Node>,
) -> Option<()> {
    if let Some(from) = nodecast!(FromExpr, node) {
        for child in PgList::<pg_sys::Node>::from_pg((*from).fromlist).iter_ptr() {
            inner_join_clauses(child, clauses)?;
        }
        append_quals((*from).quals, clauses);
    } else if let Some(join) = nodecast!(JoinExpr, node) {
        if (*join).jointype != pg_sys::JoinType::JOIN_INNER {
            return None;
        }
        inner_join_clauses((*join).larg, clauses)?;
        inner_join_clauses((*join).rarg, clauses)?;
        append_quals((*join).quals, clauses);
    } else if nodecast!(RangeTblRef, node).is_none() {
        return None;
    }
    Some(())
}

unsafe fn append_quals(node: *mut pg_sys::Node, clauses: &mut Vec<*mut pg_sys::Node>) {
    if let Some(and) = nodecast!(BoolExpr, node)
        && (*and).boolop == pg_sys::BoolExprType::AND_EXPR
    {
        for child in PgList::<pg_sys::Node>::from_pg((*and).args).iter_ptr() {
            append_quals(child, clauses);
        }
    } else if let Some(list) = nodecast!(List, node) {
        for child in PgList::<pg_sys::Node>::from_pg(list).iter_ptr() {
            append_quals(child, clauses);
        }
    } else if !node.is_null() {
        clauses.push(node);
    }
}

unsafe fn eligible_post_path(
    root: *mut pg_sys::PlannerInfo,
    relids: pg_sys::Relids,
    key: *mut pg_sys::Var,
) -> Option<*mut pg_sys::Path> {
    let rel = if pg_sys::bms_num_members(relids) == 1 {
        *(*root)
            .simple_rel_array
            .add(pg_sys::bms_singleton_member(relids) as usize)
    } else {
        pg_sys::find_join_rel(root, relids)
    };
    let path = rel.as_ref()?.cheapest_total_path;
    if !path.as_ref()?.param_info.is_null() {
        return None;
    }
    let target = pg_sys::create_empty_pathtarget();
    pg_sys::add_new_column_to_pathtarget(target, key.cast());
    Some(pg_sys::create_projection_path(root, rel, path, target).cast())
}
