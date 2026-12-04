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

//! A scan leaf's vector search statistics as DataFusion metrics, so they reach EXPLAIN ANALYZE
//! from every task, local or remote.
//!
//! Each [`ProbeField`] becomes one metric named `vector_<group>_<name>`: counts as gauges, set to
//! the leaf's current summary because a segment's stop reason can change between pulls; work as
//! a counter of thousandths; times as `Time`, which EXPLAIN shows only under VERBOSE. The filter
//! plan becomes a `vector_filtering_<label>` gauge of 1 per task.

use std::sync::Mutex;
use std::time::Duration;

use datafusion::execution::config::SessionConfig;
use datafusion::physical_plan::metrics::{
    Count, ExecutionPlanMetricsSet, Gauge, MetricBuilder, MetricValue, MetricsSet, Time,
};
use datafusion_distributed::DistributedConfig;
use tantivy::vector::{ProbeField, ProbeSummary, ProbeValue};

use crate::api::HashMap;
use crate::index::reader::vector::VectorFilterPlan;

const PREFIX: &str = "vector_";
const FILTERING: &str = "vector_filtering_";

/// Asks scan leaves to collect vector search metrics. Set on a serial plan's session under
/// EXPLAIN ANALYZE; a distributed plan carries the same switch as `collect_metrics`.
#[derive(Debug, Default)]
pub struct CollectVectorMetrics;

/// Whether a scan leaf running under `config` collects vector search metrics.
pub fn collects_vector_metrics(config: &SessionConfig) -> bool {
    config.get_extension::<CollectVectorMetrics>().is_some()
        || config
            .options()
            .extensions
            .get::<DistributedConfig>()
            .is_some_and(|distributed| distributed.collect_metrics)
}

/// `Rows Scored` is `rows_scored`.
fn snake(text: &str) -> String {
    text.chars()
        .filter_map(|c| match c {
            ' ' => Some('_'),
            c if c.is_ascii_alphanumeric() => Some(c.to_ascii_lowercase()),
            _ => None,
        })
        .collect()
}

fn metric_name(field: &ProbeField) -> String {
    format!("{PREFIX}{}_{}", snake(field.group), field.name)
}

/// One published metric and, for the additive kinds, what it holds.
enum Published {
    Gauge(Gauge),
    Count(Count, u64),
    Time(Time, u64),
}

/// The vector search metrics of one scan partition.
pub struct VectorScanMetrics {
    metrics: ExecutionPlanMetricsSet,
    partition: usize,
    published: Mutex<HashMap<String, Published>>,
}

impl VectorScanMetrics {
    pub fn new(metrics: &ExecutionPlanMetricsSet, partition: usize) -> Self {
        Self {
            metrics: metrics.clone(),
            partition,
            published: Default::default(),
        }
    }

    /// Sets every metric to `summary`, this partition's statistics so far.
    pub fn publish(&self, summary: &ProbeSummary) {
        let mut published = self.published.lock().unwrap();
        for field in summary.fields() {
            let name = metric_name(&field);
            let builder = MetricBuilder::new(&self.metrics);
            let metric = published
                .entry(name.clone())
                .or_insert_with(|| match field.value {
                    ProbeValue::Count(_) => Published::Gauge(builder.gauge(name, self.partition)),
                    ProbeValue::Work(_) => {
                        Published::Count(builder.counter(name, self.partition), 0)
                    }
                    ProbeValue::Nanos(_) => {
                        Published::Time(builder.subset_time(name, self.partition), 0)
                    }
                });
            match (metric, field.value) {
                (Published::Gauge(gauge), ProbeValue::Count(count)) => {
                    gauge.set(count as usize);
                }
                (Published::Count(counter, sent), ProbeValue::Work(work)) => {
                    let thousandths = (work * 1000.0).round() as u64;
                    counter.add(thousandths.saturating_sub(*sent) as usize);
                    *sent = thousandths.max(*sent);
                }
                (Published::Time(time, sent), ProbeValue::Nanos(nanos)) => {
                    time.add_duration(Duration::from_nanos(nanos.saturating_sub(*sent)));
                    *sent = nanos.max(*sent);
                }
                _ => unreachable!("a counter keeps its kind of value"),
            }
        }
    }

    /// Records this partition's filter plan.
    pub fn publish_filtering(&self, plan: VectorFilterPlan) {
        MetricBuilder::new(&self.metrics)
            .gauge(
                format!("{FILTERING}{}", snake(plan.label())),
                self.partition,
            )
            .set(1);
    }

    /// The statistics summed over every partition that published into `metrics`.
    pub fn read(metrics: &MetricsSet) -> ProbeSummary {
        let aggregated = metrics.aggregate_by_name();
        let fields = aggregated.iter().filter_map(|metric| {
            let name = metric.value().name();
            let rest = name.strip_prefix(PREFIX)?;
            let group = ProbeSummary::GROUPS
                .into_iter()
                .find(|group| rest.starts_with(&format!("{}_", snake(group))))?;
            let field_name = rest[snake(group).len() + 1..].to_string();
            let value = match metric.value() {
                MetricValue::Gauge { gauge, .. } => ProbeValue::Count(gauge.value() as u64),
                MetricValue::Count { count, .. } => ProbeValue::Work(count.value() as f64 / 1000.0),
                MetricValue::Time { time, .. } => ProbeValue::Nanos(time.value() as u64),
                _ => return None,
            };
            Some(ProbeField {
                group,
                name: field_name,
                value,
                detail: false,
            })
        });
        ProbeSummary::from_fields(fields.collect::<Vec<_>>())
    }

    /// Each filter plan's label with the number of partitions that used it.
    pub fn read_filtering(metrics: &MetricsSet) -> Vec<(&'static str, u64)> {
        let aggregated = metrics.aggregate_by_name();
        VectorFilterPlan::LABELS
            .into_iter()
            .filter_map(|label| {
                let name = format!("{FILTERING}{}", snake(label));
                let tasks = aggregated
                    .iter()
                    .find(|metric| metric.value().name() == name)
                    .map(|metric| metric.value().as_usize() as u64)?;
                (tasks > 0).then_some((label, tasks))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use datafusion::physical_plan::metrics::ExecutionPlanMetricsSet;
    use tantivy::vector::{ProbeField, ProbeSummary, ProbeValue};

    use super::VectorScanMetrics;

    fn summary(scale: u64) -> ProbeSummary {
        let mut summary = ProbeSummary::default();
        summary.ensure_layers(2);
        ProbeSummary::from_fields(summary.fields().into_iter().enumerate().map(
            |(index, mut field): (usize, ProbeField)| {
                let n = scale * (index as u64 + 1);
                field.value = match field.value {
                    ProbeValue::Count(_) => ProbeValue::Count(n),
                    ProbeValue::Work(_) => ProbeValue::Work(n as f64 / 4.0),
                    ProbeValue::Nanos(_) => ProbeValue::Nanos(n * 1000),
                };
                field
            },
        ))
    }

    /// Partitions publish their latest summary; reading sums partitions.
    #[test]
    fn published_summaries_read_back_summed() {
        let metrics = ExecutionPlanMetricsSet::new();
        let first = VectorScanMetrics::new(&metrics, 0);
        first.publish(&summary(1));
        first.publish(&summary(2));
        let second = VectorScanMetrics::new(&metrics, 1);
        second.publish(&summary(3));

        let mut expected = summary(2);
        expected.merge(&summary(3));
        assert_eq!(VectorScanMetrics::read(&metrics.clone_inner()), expected);
    }
}
