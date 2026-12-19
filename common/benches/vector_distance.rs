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

use common::vector::distance::{cosine, dot, l2, l2_squared, negative_inner_product};
use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;

const DIMENSIONS: &[usize] = &[3, 100, 384, 768, 1024, 1025, 1536];
const STREAMING_BYTES: usize = 16 * 1024 * 1024;

#[repr(C, align(64))]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct CacheLine([f32; 16]);

struct AlignedVec {
    storage: Vec<CacheLine>,
    len: usize,
}

impl AlignedVec {
    fn from_seed(mut state: u64, len: usize) -> Self {
        let mut storage = vec![CacheLine([0.0; 16]); len.div_ceil(16)];
        let flat: &mut [f32] = bytemuck::cast_slice_mut(&mut storage);
        for slot in &mut flat[..len] {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let unit = ((z >> 40) as f32) / ((1u32 << 24) as f32);
            *slot = unit * 2.0 - 1.0;
        }
        Self { storage, len }
    }

    fn as_slice(&self) -> &[f32] {
        let flat: &[f32] = bytemuck::cast_slice(&self.storage);
        &flat[..self.len]
    }
}

fn bench_hot_pair<T>(c: &mut Criterion, group_name: &str, kernel: fn(&[f32], &[f32]) -> T) {
    let mut group = c.benchmark_group(group_name);
    for &dim in DIMENSIONS {
        let left = AlignedVec::from_seed(11 + dim as u64, dim);
        let right = AlignedVec::from_seed(101 + dim as u64, dim);
        let left = left.as_slice();
        let right = right.as_slice();
        group.throughput(Throughput::Bytes((2 * dim * size_of::<f32>()) as u64));
        group.bench_with_input(BenchmarkId::from_parameter(dim), &dim, |b, _| {
            b.iter(|| black_box(kernel(black_box(left), black_box(right))));
        });
    }
    group.finish();
}

fn bench_streaming_pair<T>(c: &mut Criterion, group_name: &str, kernel: fn(&[f32], &[f32]) -> T) {
    let mut group = c.benchmark_group(group_name);
    for &dim in &[768usize, 1024, 1025, 1536] {
        let pair_bytes = 2 * dim * size_of::<f32>();
        let pair_count = (STREAMING_BYTES / pair_bytes).max(64).next_power_of_two();
        let left_pool = AlignedVec::from_seed(211 + dim as u64, pair_count * dim);
        let right_pool = AlignedVec::from_seed(307 + dim as u64, pair_count * dim);
        let left_slice = left_pool.as_slice();
        let right_slice = right_pool.as_slice();
        let mask = pair_count - 1;
        let mut idx = 0usize;

        group.throughput(Throughput::Bytes(pair_bytes as u64));
        group.bench_with_input(BenchmarkId::from_parameter(dim), &dim, |b, _| {
            b.iter(|| {
                let offset = (idx & mask) * dim;
                idx = idx.wrapping_add(1);
                let left = &left_slice[offset..offset + dim];
                let right = &right_slice[offset..offset + dim];
                black_box(kernel(black_box(left), black_box(right)))
            });
        });
    }
    group.finish();
}

fn bench_vector_distance(c: &mut Criterion) {
    bench_hot_pair(c, "dot/hot", dot);
    bench_hot_pair(c, "l2_squared/hot", l2_squared);
    bench_hot_pair(c, "l2/hot", l2);
    bench_hot_pair(c, "negative_inner_product/hot", negative_inner_product);
    bench_hot_pair(c, "cosine/hot", cosine);

    bench_streaming_pair(c, "dot/streaming", dot);
    bench_streaming_pair(c, "l2_squared/streaming", l2_squared);
    bench_streaming_pair(c, "cosine/streaming", cosine);
}

criterion_group!(benches, bench_vector_distance);
criterion_main!(benches);
