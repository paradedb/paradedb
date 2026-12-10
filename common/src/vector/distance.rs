use crate::vector::metric::VectorMetric;

const CENTROIDS_PER_BLOCK: usize = 8;

/// Independent accumulators per single-pair SIMD kernel, enough to hide FMA latency.
#[cfg(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_feature = "neon")
))]
const UNROLL: usize = 4;

/// The instruction set the kernels run on. A SIMD tier is only constructed once its CPU features
/// are detected or enabled at compile time, which is what makes calling its kernels sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Tier {
    #[cfg_attr(
        all(target_arch = "aarch64", target_feature = "neon"),
        allow(dead_code)
    )]
    Scalar = 1,
    #[cfg(target_arch = "x86_64")]
    Avx2 = 2,
    #[cfg(target_arch = "x86_64")]
    Avx512 = 3,
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    Neon = 4,
}

impl Tier {
    #[cfg(target_arch = "x86_64")]
    fn active() -> Self {
        use std::sync::atomic::{AtomicU8, Ordering};
        static ACTIVE: AtomicU8 = AtomicU8::new(0);
        match ACTIVE.load(Ordering::Relaxed) {
            1 => Self::Scalar,
            2 => Self::Avx2,
            3 => Self::Avx512,
            _ => {
                let tier = [Self::Avx512, Self::Avx2]
                    .into_iter()
                    .find(|tier| tier.is_supported())
                    .unwrap_or(Self::Scalar);
                ACTIVE.store(tier as u8, Ordering::Relaxed);
                tier
            }
        }
    }

    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    fn active() -> Self {
        Self::Neon
    }

    #[cfg(not(any(
        target_arch = "x86_64",
        all(target_arch = "aarch64", target_feature = "neon")
    )))]
    fn active() -> Self {
        Self::Scalar
    }

    #[cfg(target_arch = "x86_64")]
    fn is_supported(self) -> bool {
        let avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");
        match self {
            Self::Scalar => true,
            Self::Avx2 => avx2,
            Self::Avx512 => avx2 && is_x86_feature_detected!("avx512f"),
        }
    }

    fn lanes(self) -> usize {
        match self {
            Self::Scalar => scalar::LANES,
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => avx2::LANES,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => avx512::LANES,
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => neon::LANES,
        }
    }

    fn block_len(self, dimensions: usize) -> usize {
        dimensions.div_ceil(self.lanes()) * CENTROIDS_PER_BLOCK * self.lanes()
    }

    fn reduce<const L2: bool>(self, left: &[f32], right: &[f32]) -> f32 {
        assert_eq!(left.len(), right.len(), "vector dimension mismatch");
        match self {
            Self::Scalar => scalar::reduce::<L2>(left, right),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { avx2::reduce::<L2>(left, right) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { avx512::reduce::<L2>(left, right) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => unsafe { neon::reduce::<L2>(left, right) },
        }
    }

    fn cosine(self, left: &[f32], right: &[f32]) -> f64 {
        assert_eq!(left.len(), right.len(), "vector dimension mismatch");
        let [dot, left_norm, right_norm] = match self {
            Self::Scalar => scalar::cosine_terms(left, right),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { avx2::cosine_terms(left, right) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { avx512::cosine_terms(left, right) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => unsafe { neon::cosine_terms(left, right) },
        };
        if dot.is_finite()
            && left_norm.is_finite()
            && right_norm.is_finite()
            && left_norm > 0.0
            && right_norm > 0.0
        {
            1.0 - (f64::from(dot) / (f64::from(left_norm) * f64::from(right_norm)).sqrt())
                .clamp(-1.0, 1.0)
        } else {
            cosine_wide(left, right)
        }
    }

    fn nearest<const L2: bool>(self, vector: &[f32], packed: &[f32], remainder: &[f32]) -> usize {
        let block_len = self.block_len(vector.len());
        match self {
            Self::Scalar => scalar::nearest::<L2>(vector, packed, block_len, remainder),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { avx2::nearest::<L2>(vector, packed, block_len, remainder) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { avx512::nearest::<L2>(vector, packed, block_len, remainder) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => unsafe { neon::nearest::<L2>(vector, packed, block_len, remainder) },
        }
    }
}

#[inline]
pub fn dot(left: &[f32], right: &[f32]) -> f32 {
    Tier::active().reduce::<false>(left, right)
}

#[inline]
pub fn l2_squared(left: &[f32], right: &[f32]) -> f32 {
    Tier::active().reduce::<true>(left, right)
}

#[inline]
pub fn l2(left: &[f32], right: &[f32]) -> f64 {
    f64::from(l2_squared(left, right)).sqrt()
}

#[inline]
pub fn negative_inner_product(left: &[f32], right: &[f32]) -> f64 {
    -f64::from(dot(left, right))
}

#[inline]
pub fn cosine(left: &[f32], right: &[f32]) -> f64 {
    Tier::active().cosine(left, right)
}

fn cosine_wide(left: &[f32], right: &[f32]) -> f64 {
    let mut dot = 0.0_f64;
    let mut left_norm = 0.0_f64;
    let mut right_norm = 0.0_f64;
    for (&left, &right) in left.iter().zip(right) {
        let (left, right) = (f64::from(left), f64::from(right));
        dot += left * right;
        left_norm += left * left;
        right_norm += right * right;
    }
    1.0 - (dot / (left_norm * right_norm).sqrt()).clamp(-1.0, 1.0)
}

/// 64-byte cache-line-aligned storage so 512-bit and 256-bit centroid loads never split a cache line.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct CacheLine([f32; 16]);

impl CacheLine {
    const FLOATS: usize = 16;

    fn as_f32_slice(lines: &[Self]) -> &[f32] {
        const { assert!(size_of::<CacheLine>() == Self::FLOATS * size_of::<f32>()) };
        unsafe { std::slice::from_raw_parts(lines.as_ptr().cast(), lines.len() * Self::FLOATS) }
    }

    fn as_f32_slice_mut(lines: &mut [Self]) -> &mut [f32] {
        const { assert!(size_of::<CacheLine>() == Self::FLOATS * size_of::<f32>()) };
        unsafe {
            std::slice::from_raw_parts_mut(lines.as_mut_ptr().cast(), lines.len() * Self::FLOATS)
        }
    }
}

pub struct CentroidTable {
    tier: Tier,
    metric: VectorMetric,
    dimensions: usize,
    /// Each full block of [`CENTROIDS_PER_BLOCK`] centroids, interleaved in chunks of the tier's lane width
    /// (the last chunk zero-padded), so one sequential pass over a block loads each chunk of the
    /// row once and scores all of its centroids.
    packed: Vec<CacheLine>,
    remainder: Vec<f32>,
}

impl CentroidTable {
    pub fn new(centroids: &[f32], dimensions: usize, metric: VectorMetric) -> Self {
        Self::with_tier(Tier::active(), centroids, dimensions, metric)
    }

    fn with_tier(tier: Tier, centroids: &[f32], dimensions: usize, metric: VectorMetric) -> Self {
        let lanes = tier.lanes();
        let block_len = tier.block_len(dimensions);
        let count = centroids.len().checked_div(dimensions).unwrap_or(0);
        let blocked = count / CENTROIDS_PER_BLOCK * CENTROIDS_PER_BLOCK;
        let packed_floats = blocked / CENTROIDS_PER_BLOCK * block_len;
        debug_assert_eq!(packed_floats % CacheLine::FLOATS, 0);
        let mut packed =
            vec![CacheLine([0.0; CacheLine::FLOATS]); packed_floats / CacheLine::FLOATS];
        let packed_f32 = CacheLine::as_f32_slice_mut(&mut packed);
        for centroid in 0..blocked {
            let (block, slot) = (
                centroid / CENTROIDS_PER_BLOCK,
                centroid % CENTROIDS_PER_BLOCK,
            );
            let values = &centroids[centroid * dimensions..][..dimensions];
            for (chunk, values) in values.chunks(lanes).enumerate() {
                let start = block * block_len + (chunk * CENTROIDS_PER_BLOCK + slot) * lanes;
                packed_f32[start..start + values.len()].copy_from_slice(values);
            }
        }
        Self {
            tier,
            metric,
            dimensions,
            packed,
            remainder: centroids[blocked * dimensions..count * dimensions].to_vec(),
        }
    }

    /// The partition whose centroid is nearest `vector`, the lowest one on ties, or 0 when there
    /// are no centroids.
    pub fn nearest(&self, vector: &[f32]) -> usize {
        if self.packed.is_empty() && self.remainder.is_empty() {
            return 0;
        }
        assert_eq!(vector.len(), self.dimensions, "vector dimension mismatch");
        let packed = CacheLine::as_f32_slice(&self.packed);
        match self.metric {
            VectorMetric::L2 => self.tier.nearest::<true>(vector, packed, &self.remainder),
            // Angular training keeps centroids on the unit sphere; the row norm is constant
            // across centroids and does not affect its assignment.
            VectorMetric::Cosine | VectorMetric::InnerProduct => {
                self.tier.nearest::<false>(vector, packed, &self.remainder)
            }
        }
    }
}

#[inline(always)]
fn update_best<const L2: bool>(
    partition: usize,
    score: f32,
    best_partition: &mut usize,
    best_distance: &mut f32,
) {
    let distance = if L2 { score } else { -score };
    if distance.total_cmp(best_distance).is_lt() {
        *best_distance = distance;
        *best_partition = partition;
    }
}

#[inline]
fn padded<const N: usize>(values: &[f32]) -> [f32; N] {
    let mut padded = [0.0; N];
    padded[..values.len()].copy_from_slice(values);
    padded
}

mod scalar {
    use super::{CENTROIDS_PER_BLOCK, padded, update_best};

    pub const LANES: usize = 8;
    const REDUCTION_LANES: usize = 16;
    const COSINE_REDUCTION_LANES: usize = 32;

    #[inline(always)]
    fn multiply_add(left: f32, right: f32, sum: f32) -> f32 {
        #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
        {
            left.mul_add(right, sum)
        }
        #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
        {
            left * right + sum
        }
    }

    #[inline(always)]
    fn accumulate<const L2: bool>(left: f32, right: f32, sum: f32) -> f32 {
        if L2 {
            let difference = left - right;
            multiply_add(difference, difference, sum)
        } else {
            multiply_add(left, right, sum)
        }
    }

    #[inline]
    fn sum_lanes<const N: usize>(mut sums: [f32; N]) -> f32 {
        let mut stride = N / 2;
        while stride > 0 {
            for lane in 0..stride {
                sums[lane] += sums[lane + stride];
            }
            stride /= 2;
        }
        sums[0]
    }

    pub fn reduce<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
        let (left, left_tail) = left.as_chunks::<REDUCTION_LANES>();
        let (right, right_tail) = right.as_chunks::<REDUCTION_LANES>();
        let mut sums = [0.0; REDUCTION_LANES];
        for (left, right) in left.iter().zip(right) {
            for lane in 0..REDUCTION_LANES {
                sums[lane] = accumulate::<L2>(left[lane], right[lane], sums[lane]);
            }
        }
        let mut sum = sum_lanes(sums);
        for (&left, &right) in left_tail.iter().zip(right_tail) {
            sum = accumulate::<L2>(left, right, sum);
        }
        sum
    }

    pub fn cosine_terms(left: &[f32], right: &[f32]) -> [f32; 3] {
        let mut dots = [0.0_f32; COSINE_REDUCTION_LANES];
        let mut left_norms = [0.0_f32; COSINE_REDUCTION_LANES];
        let mut right_norms = [0.0_f32; COSINE_REDUCTION_LANES];
        let (left_chunks, left_tail) = left.as_chunks::<COSINE_REDUCTION_LANES>();
        let (right_chunks, right_tail) = right.as_chunks::<COSINE_REDUCTION_LANES>();
        for (left, right) in left_chunks.iter().zip(right_chunks) {
            for lane in 0..COSINE_REDUCTION_LANES {
                dots[lane] = multiply_add(left[lane], right[lane], dots[lane]);
                left_norms[lane] = multiply_add(left[lane], left[lane], left_norms[lane]);
                right_norms[lane] = multiply_add(right[lane], right[lane], right_norms[lane]);
            }
        }
        let mut dot = sum_lanes(dots);
        let mut left_norm = sum_lanes(left_norms);
        let mut right_norm = sum_lanes(right_norms);
        for (&left, &right) in left_tail.iter().zip(right_tail) {
            dot = multiply_add(left, right, dot);
            left_norm = multiply_add(left, left, left_norm);
            right_norm = multiply_add(right, right, right_norm);
        }
        [dot, left_norm, right_norm]
    }

    fn score_block<const L2: bool>(row: &[f32], block: &[f32]) -> [f32; CENTROIDS_PER_BLOCK] {
        let (chunks, tail) = row.as_chunks::<LANES>();
        let block_chunks = block
            .as_chunks::<LANES>()
            .0
            .as_chunks::<CENTROIDS_PER_BLOCK>()
            .0;
        let mut sums = [[0.0; LANES]; CENTROIDS_PER_BLOCK];
        for (row, centroids) in chunks.iter().zip(block_chunks) {
            for (sums, centroid) in sums.iter_mut().zip(centroids) {
                for lane in 0..LANES {
                    sums[lane] = accumulate::<L2>(row[lane], centroid[lane], sums[lane]);
                }
            }
        }
        if !tail.is_empty() {
            let row = padded::<LANES>(tail);
            for (sums, centroid) in sums.iter_mut().zip(&block_chunks[chunks.len()]) {
                for lane in 0..LANES {
                    sums[lane] = accumulate::<L2>(row[lane], centroid[lane], sums[lane]);
                }
            }
        }
        sums.map(sum_lanes)
    }

    pub fn nearest<const L2: bool>(
        row: &[f32],
        packed: &[f32],
        block_len: usize,
        remainder: &[f32],
    ) -> usize {
        let mut best_partition = 0;
        let mut best_distance = f32::INFINITY;
        let mut partition = 0;
        if block_len > 0 {
            for block in packed.chunks_exact(block_len) {
                for score in score_block::<L2>(row, block) {
                    update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                    partition += 1;
                }
            }
        }
        if !row.is_empty() {
            for centroid in remainder.chunks_exact(row.len()) {
                let score = reduce::<L2>(row, centroid);
                update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                partition += 1;
            }
        }
        best_partition
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{CENTROIDS_PER_BLOCK, UNROLL, padded, update_best};
    use std::arch::x86_64::*;

    pub const LANES: usize = 8;

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn load(values: &[f32; LANES]) -> __m256 {
        unsafe { _mm256_loadu_ps(values.as_ptr()) }
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn load_tail(values: &[f32]) -> __m256 {
        load(&padded(values))
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn accumulate<const L2: bool>(left: __m256, right: __m256, sum: __m256) -> __m256 {
        if L2 {
            let difference = _mm256_sub_ps(left, right);
            _mm256_fmadd_ps(difference, difference, sum)
        } else {
            _mm256_fmadd_ps(left, right, sum)
        }
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn accumulate_cosine(left: __m256, right: __m256, sums: [__m256; 3]) -> [__m256; 3] {
        [
            _mm256_fmadd_ps(left, right, sums[0]),
            _mm256_fmadd_ps(left, left, sums[1]),
            _mm256_fmadd_ps(right, right, sums[2]),
        ]
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn horizontal_sum(sums: __m256) -> f32 {
        let sums = _mm_add_ps(
            _mm256_castps256_ps128(sums),
            _mm256_extractf128_ps::<1>(sums),
        );
        let sums = _mm_add_ps(sums, _mm_movehl_ps(sums, sums));
        _mm_cvtss_f32(_mm_add_ss(sums, _mm_movehdup_ps(sums)))
    }

    #[target_feature(enable = "avx2,fma")]
    pub fn reduce<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
        let (left, left_tail) = left.as_chunks::<LANES>();
        let (right, right_tail) = right.as_chunks::<LANES>();
        let (left_groups, left) = left.as_chunks::<UNROLL>();
        let (right_groups, right) = right.as_chunks::<UNROLL>();
        let mut sums = [_mm256_setzero_ps(); UNROLL];
        for (left, right) in left_groups.iter().zip(right_groups) {
            for ((sum, left), right) in sums.iter_mut().zip(left).zip(right) {
                *sum = accumulate::<L2>(load(left), load(right), *sum);
            }
        }
        for (left, right) in left.iter().zip(right) {
            sums[0] = accumulate::<L2>(load(left), load(right), sums[0]);
        }
        if !left_tail.is_empty() {
            sums[1] = accumulate::<L2>(load_tail(left_tail), load_tail(right_tail), sums[1]);
        }
        horizontal_sum(_mm256_add_ps(
            _mm256_add_ps(sums[0], sums[1]),
            _mm256_add_ps(sums[2], sums[3]),
        ))
    }

    #[target_feature(enable = "avx2,fma")]
    pub fn cosine_terms(left: &[f32], right: &[f32]) -> [f32; 3] {
        let (left_chunks, left_tail) = left.as_chunks::<LANES>();
        let (right_chunks, right_tail) = right.as_chunks::<LANES>();
        let (left_pairs, left_rem) = left_chunks.as_chunks::<2>();
        let (right_pairs, right_rem) = right_chunks.as_chunks::<2>();
        let mut sums0 = [_mm256_setzero_ps(); 3];
        let mut sums1 = [_mm256_setzero_ps(); 3];
        for (left, right) in left_pairs.iter().zip(right_pairs) {
            sums0 = accumulate_cosine(load(&left[0]), load(&right[0]), sums0);
            sums1 = accumulate_cosine(load(&left[1]), load(&right[1]), sums1);
        }
        let mut sums = [
            _mm256_add_ps(sums0[0], sums1[0]),
            _mm256_add_ps(sums0[1], sums1[1]),
            _mm256_add_ps(sums0[2], sums1[2]),
        ];
        for (left, right) in left_rem.iter().zip(right_rem) {
            sums = accumulate_cosine(load(left), load(right), sums);
        }
        if !left_tail.is_empty() {
            sums = accumulate_cosine(load_tail(left_tail), load_tail(right_tail), sums);
        }
        [
            horizontal_sum(sums[0]),
            horizontal_sum(sums[1]),
            horizontal_sum(sums[2]),
        ]
    }

    #[inline]
    #[target_feature(enable = "avx2,fma")]
    fn score_block<const L2: bool>(row: &[f32], block: &[f32]) -> [f32; CENTROIDS_PER_BLOCK] {
        let (chunks, tail) = row.as_chunks::<LANES>();
        let block_chunks = block
            .as_chunks::<LANES>()
            .0
            .as_chunks::<CENTROIDS_PER_BLOCK>()
            .0;
        let mut sums = [_mm256_setzero_ps(); CENTROIDS_PER_BLOCK];
        for (row, centroids) in chunks.iter().zip(block_chunks) {
            let row = load(row);
            for (sum, centroid) in sums.iter_mut().zip(centroids) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        if !tail.is_empty() {
            let row = load_tail(tail);
            for (sum, centroid) in sums.iter_mut().zip(&block_chunks[chunks.len()]) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        let mut scores = [0.0; CENTROIDS_PER_BLOCK];
        for (score, sums) in scores.iter_mut().zip(sums) {
            *score = horizontal_sum(sums);
        }
        scores
    }

    #[target_feature(enable = "avx2,fma")]
    pub fn nearest<const L2: bool>(
        row: &[f32],
        packed: &[f32],
        block_len: usize,
        remainder: &[f32],
    ) -> usize {
        let mut best_partition = 0;
        let mut best_distance = f32::INFINITY;
        let mut partition = 0;
        if block_len > 0 {
            for block in packed.chunks_exact(block_len) {
                for score in score_block::<L2>(row, block) {
                    update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                    partition += 1;
                }
            }
        }
        if !row.is_empty() {
            for centroid in remainder.chunks_exact(row.len()) {
                let score = reduce::<L2>(row, centroid);
                update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                partition += 1;
            }
        }
        best_partition
    }
}

#[cfg(target_arch = "x86_64")]
mod avx512 {
    use super::{CENTROIDS_PER_BLOCK, UNROLL, update_best};
    use std::arch::x86_64::*;

    pub const LANES: usize = 16;

    #[inline]
    #[target_feature(enable = "avx512f,avx2,fma")]
    fn load(values: &[f32; LANES]) -> __m512 {
        unsafe { _mm512_loadu_ps(values.as_ptr()) }
    }

    /// Masked-off lanes are zero and never touch memory, so the load stays inside `values`.
    #[inline]
    #[target_feature(enable = "avx512f,avx2,fma")]
    fn load_tail(values: &[f32]) -> __m512 {
        let mask = ((1_u32 << values.len().min(LANES)) - 1) as __mmask16;
        unsafe { _mm512_maskz_loadu_ps(mask, values.as_ptr()) }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx2,fma")]
    fn accumulate<const L2: bool>(left: __m512, right: __m512, sum: __m512) -> __m512 {
        if L2 {
            let difference = _mm512_sub_ps(left, right);
            _mm512_fmadd_ps(difference, difference, sum)
        } else {
            _mm512_fmadd_ps(left, right, sum)
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx2,fma")]
    fn accumulate_cosine(left: __m512, right: __m512, sums: [__m512; 3]) -> [__m512; 3] {
        [
            _mm512_fmadd_ps(left, right, sums[0]),
            _mm512_fmadd_ps(left, left, sums[1]),
            _mm512_fmadd_ps(right, right, sums[2]),
        ]
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub fn reduce<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
        let (left, left_tail) = left.as_chunks::<LANES>();
        let (right, right_tail) = right.as_chunks::<LANES>();
        let (left_groups, left) = left.as_chunks::<UNROLL>();
        let (right_groups, right) = right.as_chunks::<UNROLL>();
        let mut sums = [_mm512_setzero_ps(); UNROLL];
        for (left, right) in left_groups.iter().zip(right_groups) {
            for ((sum, left), right) in sums.iter_mut().zip(left).zip(right) {
                *sum = accumulate::<L2>(load(left), load(right), *sum);
            }
        }
        for (left, right) in left.iter().zip(right) {
            sums[0] = accumulate::<L2>(load(left), load(right), sums[0]);
        }
        if !left_tail.is_empty() {
            sums[1] = accumulate::<L2>(load_tail(left_tail), load_tail(right_tail), sums[1]);
        }
        _mm512_reduce_add_ps(_mm512_add_ps(
            _mm512_add_ps(sums[0], sums[1]),
            _mm512_add_ps(sums[2], sums[3]),
        ))
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub fn cosine_terms(left: &[f32], right: &[f32]) -> [f32; 3] {
        let (left_chunks, left_tail) = left.as_chunks::<LANES>();
        let (right_chunks, right_tail) = right.as_chunks::<LANES>();
        let (left_pairs, left_rem) = left_chunks.as_chunks::<2>();
        let (right_pairs, right_rem) = right_chunks.as_chunks::<2>();
        let mut sums0 = [_mm512_setzero_ps(); 3];
        let mut sums1 = [_mm512_setzero_ps(); 3];
        for (left, right) in left_pairs.iter().zip(right_pairs) {
            sums0 = accumulate_cosine(load(&left[0]), load(&right[0]), sums0);
            sums1 = accumulate_cosine(load(&left[1]), load(&right[1]), sums1);
        }
        let mut sums = [
            _mm512_add_ps(sums0[0], sums1[0]),
            _mm512_add_ps(sums0[1], sums1[1]),
            _mm512_add_ps(sums0[2], sums1[2]),
        ];
        for (left, right) in left_rem.iter().zip(right_rem) {
            sums = accumulate_cosine(load(left), load(right), sums);
        }
        if !left_tail.is_empty() {
            sums = accumulate_cosine(load_tail(left_tail), load_tail(right_tail), sums);
        }
        [
            _mm512_reduce_add_ps(sums[0]),
            _mm512_reduce_add_ps(sums[1]),
            _mm512_reduce_add_ps(sums[2]),
        ]
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx2,fma")]
    fn score_block<const L2: bool>(row: &[f32], block: &[f32]) -> [f32; CENTROIDS_PER_BLOCK] {
        let (chunks, tail) = row.as_chunks::<LANES>();
        let block_chunks = block
            .as_chunks::<LANES>()
            .0
            .as_chunks::<CENTROIDS_PER_BLOCK>()
            .0;
        let mut sums = [_mm512_setzero_ps(); CENTROIDS_PER_BLOCK];
        for (row, centroids) in chunks.iter().zip(block_chunks) {
            let row = load(row);
            for (sum, centroid) in sums.iter_mut().zip(centroids) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        if !tail.is_empty() {
            let row = load_tail(tail);
            for (sum, centroid) in sums.iter_mut().zip(&block_chunks[chunks.len()]) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        let mut scores = [0.0; CENTROIDS_PER_BLOCK];
        for (score, sums) in scores.iter_mut().zip(sums) {
            *score = _mm512_reduce_add_ps(sums);
        }
        scores
    }

    #[target_feature(enable = "avx512f,avx2,fma")]
    pub fn nearest<const L2: bool>(
        row: &[f32],
        packed: &[f32],
        block_len: usize,
        remainder: &[f32],
    ) -> usize {
        let mut best_partition = 0;
        let mut best_distance = f32::INFINITY;
        let mut partition = 0;
        if block_len > 0 {
            for block in packed.chunks_exact(block_len) {
                for score in score_block::<L2>(row, block) {
                    update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                    partition += 1;
                }
            }
        }
        if !row.is_empty() {
            for centroid in remainder.chunks_exact(row.len()) {
                let score = reduce::<L2>(row, centroid);
                update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                partition += 1;
            }
        }
        best_partition
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod neon {
    use super::{CENTROIDS_PER_BLOCK, UNROLL, padded, update_best};
    use std::arch::aarch64::*;

    pub const LANES: usize = 4;

    #[inline]
    #[target_feature(enable = "neon")]
    fn load(values: &[f32; LANES]) -> float32x4_t {
        unsafe { vld1q_f32(values.as_ptr()) }
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn load_tail(values: &[f32]) -> float32x4_t {
        load(&padded(values))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn accumulate<const L2: bool>(
        left: float32x4_t,
        right: float32x4_t,
        sum: float32x4_t,
    ) -> float32x4_t {
        if L2 {
            let difference = vsubq_f32(left, right);
            vfmaq_f32(sum, difference, difference)
        } else {
            vfmaq_f32(sum, left, right)
        }
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn accumulate_cosine(
        left: float32x4_t,
        right: float32x4_t,
        sums: [float32x4_t; 3],
    ) -> [float32x4_t; 3] {
        [
            vfmaq_f32(sums[0], left, right),
            vfmaq_f32(sums[1], left, left),
            vfmaq_f32(sums[2], right, right),
        ]
    }

    #[target_feature(enable = "neon")]
    pub fn reduce<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
        let (left, left_tail) = left.as_chunks::<LANES>();
        let (right, right_tail) = right.as_chunks::<LANES>();
        let (left_groups, left) = left.as_chunks::<UNROLL>();
        let (right_groups, right) = right.as_chunks::<UNROLL>();
        let mut sums = [vdupq_n_f32(0.0); UNROLL];
        for (left, right) in left_groups.iter().zip(right_groups) {
            for ((sum, left), right) in sums.iter_mut().zip(left).zip(right) {
                *sum = accumulate::<L2>(load(left), load(right), *sum);
            }
        }
        for (left, right) in left.iter().zip(right) {
            sums[0] = accumulate::<L2>(load(left), load(right), sums[0]);
        }
        if !left_tail.is_empty() {
            sums[1] = accumulate::<L2>(load_tail(left_tail), load_tail(right_tail), sums[1]);
        }
        vaddvq_f32(vaddq_f32(
            vaddq_f32(sums[0], sums[1]),
            vaddq_f32(sums[2], sums[3]),
        ))
    }

    #[target_feature(enable = "neon")]
    pub fn cosine_terms(left: &[f32], right: &[f32]) -> [f32; 3] {
        let (left_chunks, left_tail) = left.as_chunks::<LANES>();
        let (right_chunks, right_tail) = right.as_chunks::<LANES>();
        let (left_pairs, left_rem) = left_chunks.as_chunks::<2>();
        let (right_pairs, right_rem) = right_chunks.as_chunks::<2>();
        let mut sums0 = [vdupq_n_f32(0.0); 3];
        let mut sums1 = [vdupq_n_f32(0.0); 3];
        for (left, right) in left_pairs.iter().zip(right_pairs) {
            sums0 = accumulate_cosine(load(&left[0]), load(&right[0]), sums0);
            sums1 = accumulate_cosine(load(&left[1]), load(&right[1]), sums1);
        }
        let mut sums = [
            vaddq_f32(sums0[0], sums1[0]),
            vaddq_f32(sums0[1], sums1[1]),
            vaddq_f32(sums0[2], sums1[2]),
        ];
        for (left, right) in left_rem.iter().zip(right_rem) {
            sums = accumulate_cosine(load(left), load(right), sums);
        }
        if !left_tail.is_empty() {
            sums = accumulate_cosine(load_tail(left_tail), load_tail(right_tail), sums);
        }
        [
            vaddvq_f32(sums[0]),
            vaddvq_f32(sums[1]),
            vaddvq_f32(sums[2]),
        ]
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn score_block<const L2: bool>(row: &[f32], block: &[f32]) -> [f32; CENTROIDS_PER_BLOCK] {
        let (chunks, tail) = row.as_chunks::<LANES>();
        let block_chunks = block
            .as_chunks::<LANES>()
            .0
            .as_chunks::<CENTROIDS_PER_BLOCK>()
            .0;
        let mut sums = [vdupq_n_f32(0.0); CENTROIDS_PER_BLOCK];
        for (row, centroids) in chunks.iter().zip(block_chunks) {
            let row = load(row);
            for (sum, centroid) in sums.iter_mut().zip(centroids) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        if !tail.is_empty() {
            let row = load_tail(tail);
            for (sum, centroid) in sums.iter_mut().zip(&block_chunks[chunks.len()]) {
                *sum = accumulate::<L2>(row, load(centroid), *sum);
            }
        }
        let mut scores = [0.0; CENTROIDS_PER_BLOCK];
        for (score, sums) in scores.iter_mut().zip(sums) {
            *score = vaddvq_f32(sums);
        }
        scores
    }

    #[target_feature(enable = "neon")]
    pub fn nearest<const L2: bool>(
        row: &[f32],
        packed: &[f32],
        block_len: usize,
        remainder: &[f32],
    ) -> usize {
        let mut best_partition = 0;
        let mut best_distance = f32::INFINITY;
        let mut partition = 0;
        if block_len > 0 {
            for block in packed.chunks_exact(block_len) {
                for score in score_block::<L2>(row, block) {
                    update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                    partition += 1;
                }
            }
        }
        if !row.is_empty() {
            for centroid in remainder.chunks_exact(row.len()) {
                let score = reduce::<L2>(row, centroid);
                update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
                partition += 1;
            }
        }
        best_partition
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIMENSIONS: [usize; 22] = [
        0, 1, 2, 3, 7, 8, 9, 15, 16, 17, 31, 32, 33, 63, 64, 65, 128, 384, 513, 768, 1024, 1536,
    ];
    const CENTROID_COUNTS: [usize; 11] = [0, 1, 2, 4, 7, 8, 9, 15, 16, 17, 25];
    const METRICS: [VectorMetric; 3] = [
        VectorMetric::L2,
        VectorMetric::Cosine,
        VectorMetric::InnerProduct,
    ];
    const TOLERANCE: f64 = 1e-5;

    fn tiers() -> Vec<Tier> {
        [
            Tier::Scalar,
            #[cfg(target_arch = "x86_64")]
            Tier::Avx2,
            #[cfg(target_arch = "x86_64")]
            Tier::Avx512,
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Tier::Neon,
        ]
        .into_iter()
        .filter(|&tier| tier as u8 <= Tier::active() as u8)
        .collect()
    }

    fn values(seed: u64, len: usize) -> Vec<f32> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 40) as f32 / (1_u64 << 23) as f32 - 1.0
            })
            .collect()
    }

    fn wide(left: &[f32], right: &[f32], term: impl Fn(f64, f64) -> f64) -> (f64, f64) {
        left.iter()
            .zip(right)
            .map(|(&left, &right)| term(f64::from(left), f64::from(right)))
            .fold((0.0, 0.0), |(sum, magnitude), term| {
                (sum + term, magnitude + term.abs())
            })
    }

    fn wide_dot(left: &[f32], right: &[f32]) -> (f64, f64) {
        wide(left, right, |left, right| left * right)
    }

    fn wide_l2_squared(left: &[f32], right: &[f32]) -> (f64, f64) {
        wide(left, right, |left, right| (left - right).powi(2))
    }

    fn assert_close(actual: f64, expected: f64, magnitude: f64, context: &str) {
        assert!(
            (actual - expected).abs() <= TOLERANCE * magnitude.max(1.0),
            "{context}: {actual} != {expected}"
        );
    }

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn active_tier_is_the_widest_supported() {
        let widest = [Tier::Avx512, Tier::Avx2]
            .into_iter()
            .find(|tier| tier.is_supported())
            .unwrap_or(Tier::Scalar);
        for _ in 0..2 {
            assert_eq!(Tier::active(), widest);
        }
    }

    #[test]
    fn kernels_match_wide_reference_on_every_tier() {
        for dimensions in DIMENSIONS {
            let left = values(1, dimensions);
            let right = values(2, dimensions);
            let (dot_product, dot_magnitude) = wide_dot(&left, &right);
            let (squared, _) = wide_l2_squared(&left, &right);
            let wide_cosine = cosine_wide(&left, &right);
            let scalar_dot = f64::from(Tier::Scalar.reduce::<false>(&left, &right));
            let scalar_squared = f64::from(Tier::Scalar.reduce::<true>(&left, &right));
            let scalar_cosine = Tier::Scalar.cosine(&left, &right);
            for tier in tiers() {
                let context = format!("{tier:?} at {dimensions} dimensions");
                let tier_dot = f64::from(tier.reduce::<false>(&left, &right));
                let tier_squared = f64::from(tier.reduce::<true>(&left, &right));
                let tier_cosine = tier.cosine(&left, &right);
                assert_close(tier_dot, dot_product, dot_magnitude, &context);
                assert_close(-tier_dot, -dot_product, dot_magnitude, &context);
                assert_close(tier_squared, squared, squared, &context);
                assert_close(
                    tier_squared.sqrt(),
                    squared.sqrt(),
                    squared.sqrt(),
                    &context,
                );
                assert_close(tier_dot, scalar_dot, dot_magnitude, &context);
                assert_close(tier_squared, scalar_squared, squared, &context);
                if dimensions == 0 {
                    assert!(tier_cosine.is_nan(), "{context}");
                } else {
                    assert_close(tier_cosine, wide_cosine, 1.0, &context);
                    assert_close(tier_cosine, scalar_cosine, 1.0, &context);
                }
            }

            let context = format!("active tier at {dimensions} dimensions");
            assert_close(
                f64::from(dot(&left, &right)),
                dot_product,
                dot_magnitude,
                &context,
            );
            assert_close(
                negative_inner_product(&left, &right),
                -dot_product,
                dot_magnitude,
                &context,
            );
            assert_close(
                f64::from(l2_squared(&left, &right)),
                squared,
                squared,
                &context,
            );
            assert_close(l2(&left, &right), squared.sqrt(), squared.sqrt(), &context);
            if dimensions > 0 {
                assert_close(cosine(&left, &right), wide_cosine, 1.0, &context);
            }
        }
    }

    #[test]
    fn centroid_table_finds_the_nearest_centroid_on_every_tier() {
        for dimensions in DIMENSIONS {
            for count in CENTROID_COUNTS {
                let centroids = values(31 * dimensions as u64 + count as u64, count * dimensions);
                let rows: Vec<_> = (0..3).map(|row| values(1000 + row, dimensions)).collect();
                for metric in METRICS {
                    for tier in tiers() {
                        let table = CentroidTable::with_tier(tier, &centroids, dimensions, metric);
                        for row in &rows {
                            let partition = table.nearest(row);
                            let context =
                                format!("{tier:?} {metric:?} {count}x{dimensions}: {partition}");
                            if count == 0 || dimensions == 0 {
                                assert_eq!(partition, 0, "{context}");
                                continue;
                            }
                            let distances: Vec<_> = centroids
                                .chunks_exact(dimensions)
                                .map(|centroid| match metric {
                                    VectorMetric::L2 => wide_l2_squared(row, centroid),
                                    VectorMetric::Cosine | VectorMetric::InnerProduct => {
                                        let (dot, magnitude) = wide_dot(row, centroid);
                                        (-dot, magnitude)
                                    }
                                })
                                .collect();
                            let best = distances
                                .iter()
                                .map(|(distance, _)| *distance)
                                .fold(f64::INFINITY, f64::min);
                            let (distance, magnitude) = distances[partition];
                            assert!(
                                distance - best <= TOLERANCE * magnitude.max(1.0),
                                "{context}: {distance} > {best}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn centroid_table_breaks_ties_toward_the_lowest_partition() {
        let dimensions = 19;
        let near: Vec<f32> = (0..dimensions).map(|i| i as f32).collect();
        let far: Vec<f32> = near.iter().map(|value| value - 8.0).collect();
        let count = 25;
        for tier in tiers() {
            for metric in METRICS {
                let nearest = |best: &[usize]| {
                    let centroids: Vec<f32> = (0..count)
                        .flat_map(|i| if best.contains(&i) { &near } else { &far })
                        .copied()
                        .collect();
                    CentroidTable::with_tier(tier, &centroids, dimensions, metric).nearest(&near)
                };
                let context = format!("{tier:?} {metric:?}");
                assert_eq!(nearest(&(0..count).collect::<Vec<_>>()), 0, "{context}");
                for best in [[2, 6], [6, 13], [13, 24], [7, 16], [16, 24]] {
                    assert_eq!(nearest(&best), best[0], "{context}: {best:?}");
                }
                assert_eq!(nearest(&[24]), 24, "{context}");
            }
        }
    }

    #[test]
    fn zero_vectors() {
        for tier in tiers() {
            for dimensions in DIMENSIONS {
                let zeros = vec![0.0; dimensions];
                let other = values(5, dimensions);
                assert_eq!(tier.reduce::<false>(&zeros, &other), 0.0);
                assert_eq!(tier.reduce::<true>(&zeros, &zeros), 0.0);
                assert!(tier.cosine(&zeros, &other).is_nan());
            }
            let centroids = values(6, 25 * 33);
            for metric in [VectorMetric::Cosine, VectorMetric::InnerProduct] {
                let table = CentroidTable::with_tier(tier, &centroids, 33, metric);
                assert_eq!(table.nearest(&[0.0; 33]), 0, "{tier:?} {metric:?}");
            }
        }
    }

    #[test]
    fn cosine_handles_extreme_finite_values_and_zero_norms() {
        for tier in tiers() {
            for scale in [f32::MAX / 4.0, f32::MIN_POSITIVE, f32::from_bits(1)] {
                for dimensions in [2, 33] {
                    let mut left = vec![0.0; dimensions];
                    let mut right = vec![0.0; dimensions];
                    (left[0], left[dimensions - 1]) = (3.0 * scale, 4.0 * scale);
                    (right[0], right[dimensions - 1]) = (4.0 * scale, -3.0 * scale);
                    let context = format!("{tier:?} {scale} {dimensions}");
                    assert_eq!(tier.cosine(&left, &left), 0.0, "{context}");
                    assert_eq!(tier.cosine(&left, &right), 1.0, "{context}");
                }
            }
            assert!(tier.cosine(&[0.0, 0.0], &[1.0, 0.0]).is_nan());
        }
    }

    #[test]
    #[should_panic(expected = "vector dimension mismatch")]
    fn dot_rejects_mismatched_dimensions() {
        dot(&[1.0, 2.0], &[3.0]);
    }

    #[test]
    #[should_panic(expected = "vector dimension mismatch")]
    fn l2_squared_rejects_mismatched_dimensions() {
        l2_squared(&[1.0, 2.0], &[3.0]);
    }

    #[test]
    #[should_panic(expected = "vector dimension mismatch")]
    fn cosine_rejects_mismatched_dimensions() {
        cosine(&[1.0, 2.0], &[3.0]);
    }

    #[test]
    #[should_panic(expected = "vector dimension mismatch")]
    fn nearest_rejects_mismatched_dimensions() {
        CentroidTable::new(&[1.0, 2.0], 2, VectorMetric::L2).nearest(&[1.0]);
    }
}
