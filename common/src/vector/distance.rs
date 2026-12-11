use crate::vector::metric::VectorMetric;

const CENTROIDS_PER_BLOCK: usize = 8;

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
    #[inline]
    fn active() -> Self {
        use std::sync::atomic::{AtomicU8, Ordering};
        static ACTIVE: AtomicU8 = AtomicU8::new(0);

        #[cold]
        #[inline(never)]
        fn detect(slot: &AtomicU8) -> Tier {
            let tier = [Tier::Avx512, Tier::Avx2]
                .into_iter()
                .find(|tier| tier.is_supported())
                .unwrap_or(Tier::Scalar);
            slot.store(tier as u8, Ordering::Relaxed);
            tier
        }

        match ACTIVE.load(Ordering::Relaxed) {
            1 => Self::Scalar,
            2 => Self::Avx2,
            3 => Self::Avx512,
            _ => detect(&ACTIVE),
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
            Self::Scalar => FallbackSimd::LANES,
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => x86_simd::Avx2::LANES,
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => x86_simd::Avx512::LANES,
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => arm_simd::Neon::LANES,
        }
    }

    fn block_len(self, dimensions: usize) -> usize {
        dimensions.div_ceil(self.lanes()) * CENTROIDS_PER_BLOCK * self.lanes()
    }

    fn reduce<const L2: bool>(self, left: &[f32], right: &[f32]) -> f32 {
        assert_eq!(left.len(), right.len(), "vector dimension mismatch");
        match self {
            Self::Scalar => reduce_portable::<L2>(left, right),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { reduce_avx2::<L2>(left, right) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { reduce_avx512::<L2>(left, right) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => reduce_portable::<L2>(left, right),
        }
    }

    fn cosine(self, left: &[f32], right: &[f32]) -> f64 {
        assert_eq!(left.len(), right.len(), "vector dimension mismatch");
        let [dot, left_norm, right_norm] = match self {
            Self::Scalar => cosine_terms_portable(left, right),
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { cosine_terms_avx2(left, right) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { cosine_terms_avx512(left, right) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => cosine_terms_portable(left, right),
        };
        // Normal f32 inputs can still produce subnormal squared norms that lose up to 22 bits;
        // requiring sum(x_i^2) >= n * MIN_POSITIVE bounds total subnormal error to <= 2^-24.
        let min_norm = (left.len().max(1) as f32) * f32::MIN_POSITIVE;
        if dot.is_finite()
            && left_norm.is_finite()
            && right_norm.is_finite()
            && left_norm >= min_norm
            && right_norm >= min_norm
        {
            1.0 - (f64::from(dot) / (f64::from(left_norm) * f64::from(right_norm)).sqrt())
                .clamp(-1.0, 1.0)
        } else {
            cosine_wide(left, right)
        }
    }

    fn nearest<const L2: bool>(self, vector: &[f32], packed: &[f32], count: usize) -> usize {
        let block_len = self.block_len(vector.len());
        match self {
            Self::Scalar => unsafe {
                nearest_simd::<FallbackSimd, L2>(vector, packed, block_len, count)
            },
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { nearest_avx2::<L2>(vector, packed, block_len, count) },
            #[cfg(target_arch = "x86_64")]
            Self::Avx512 => unsafe { nearest_avx512::<L2>(vector, packed, block_len, count) },
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            Self::Neon => unsafe {
                nearest_simd::<arm_simd::Neon, L2>(vector, packed, block_len, count)
            },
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

#[inline(always)]
fn reduce_portable<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
    left.iter().zip(right).fold(0.0_f32, |acc, (&a, &b)| {
        if L2 {
            let diff = a.algebraic_sub(b);
            acc.algebraic_add(diff.algebraic_mul(diff))
        } else {
            acc.algebraic_add(a.algebraic_mul(b))
        }
    })
}

#[inline(always)]
fn cosine_terms_portable(left: &[f32], right: &[f32]) -> [f32; 3] {
    let mut dot = 0.0_f32;
    let mut left_norm = 0.0_f32;
    let mut right_norm = 0.0_f32;
    for (&a, &b) in left.iter().zip(right) {
        dot = dot.algebraic_add(a.algebraic_mul(b));
        left_norm = left_norm.algebraic_add(a.algebraic_mul(a));
        right_norm = right_norm.algebraic_add(b.algebraic_mul(b));
    }
    [dot, left_norm, right_norm]
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn reduce_avx2<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
    reduce_portable::<L2>(left, right)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx2,fma")]
unsafe fn reduce_avx512<const L2: bool>(left: &[f32], right: &[f32]) -> f32 {
    reduce_portable::<L2>(left, right)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn cosine_terms_avx2(left: &[f32], right: &[f32]) -> [f32; 3] {
    cosine_terms_portable(left, right)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx2,fma")]
unsafe fn cosine_terms_avx512(left: &[f32], right: &[f32]) -> [f32; 3] {
    cosine_terms_portable(left, right)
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
    count: usize,
    /// All centroids packed into blocks of [`CENTROIDS_PER_BLOCK`] (the last partial block
    /// zero-padded), interleaved in chunks of the tier's lane width (the last chunk zero-padded),
    /// so every centroid scores through the same accumulator tree and one sequential pass loads
    /// each row chunk once across all centroids in the block.
    packed: Vec<CacheLine>,
}

impl CentroidTable {
    pub fn new(centroids: &[f32], dimensions: usize, metric: VectorMetric) -> Self {
        Self::with_tier(Tier::active(), centroids, dimensions, metric)
    }

    fn with_tier(tier: Tier, centroids: &[f32], dimensions: usize, metric: VectorMetric) -> Self {
        let lanes = tier.lanes();
        let block_len = tier.block_len(dimensions);
        let count = centroids.len().checked_div(dimensions).unwrap_or(0);
        let blocks = count.div_ceil(CENTROIDS_PER_BLOCK);
        let packed_floats = blocks * block_len;
        debug_assert_eq!(packed_floats % CacheLine::FLOATS, 0);
        let mut packed =
            vec![CacheLine([0.0; CacheLine::FLOATS]); packed_floats / CacheLine::FLOATS];
        let packed_f32 = CacheLine::as_f32_slice_mut(&mut packed);
        for centroid in 0..count {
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
            count,
            packed,
        }
    }

    /// The partition whose centroid is nearest `vector`, the lowest one on ties, or 0 when there
    /// are no centroids.
    pub fn nearest(&self, vector: &[f32]) -> usize {
        if self.count == 0 {
            return 0;
        }
        assert_eq!(vector.len(), self.dimensions, "vector dimension mismatch");
        let packed = CacheLine::as_f32_slice(&self.packed);
        match self.metric {
            VectorMetric::L2 => self.tier.nearest::<true>(vector, packed, self.count),
            // Angular training keeps centroids on the unit sphere; the row norm is constant
            // across centroids and does not affect its assignment.
            VectorMetric::Cosine | VectorMetric::InnerProduct => {
                self.tier.nearest::<false>(vector, packed, self.count)
            }
        }
    }
}

trait SimdF32 {
    const LANES: usize;
    type Vec: Copy;

    unsafe fn zero() -> Self::Vec;
    unsafe fn load(ptr: *const f32) -> Self::Vec;
    unsafe fn load_tail(tail: &[f32]) -> Self::Vec;
    unsafe fn sub(a: Self::Vec, b: Self::Vec) -> Self::Vec;
    unsafe fn fmadd(a: Self::Vec, b: Self::Vec, c: Self::Vec) -> Self::Vec;
    unsafe fn hsum(v: Self::Vec) -> f32;
}

#[inline(always)]
unsafe fn score_block_simd<S: SimdF32, const L2: bool>(
    row: &[f32],
    block: &[f32],
) -> [f32; CENTROIDS_PER_BLOCK] {
    let lanes = S::LANES;
    let chunks = row.len() / lanes;
    let mut sums = [unsafe { S::zero() }; CENTROIDS_PER_BLOCK];
    let row_base = row.as_ptr();
    let block_base = block.as_ptr();
    for i in 0..chunks {
        let r = unsafe { S::load(row_base.add(i * lanes)) };
        let b = unsafe { block_base.add(i * CENTROIDS_PER_BLOCK * lanes) };
        for (slot, sum) in sums.iter_mut().enumerate() {
            let c = unsafe { S::load(b.add(slot * lanes)) };
            *sum = if L2 {
                let diff = unsafe { S::sub(r, c) };
                unsafe { S::fmadd(diff, diff, *sum) }
            } else {
                unsafe { S::fmadd(r, c, *sum) }
            };
        }
    }
    let tail = &row[chunks * lanes..];
    if !tail.is_empty() {
        let r = unsafe { S::load_tail(tail) };
        let b = unsafe { block_base.add(chunks * CENTROIDS_PER_BLOCK * lanes) };
        for (slot, sum) in sums.iter_mut().enumerate() {
            let c = unsafe { S::load(b.add(slot * lanes)) };
            *sum = if L2 {
                let diff = unsafe { S::sub(r, c) };
                unsafe { S::fmadd(diff, diff, *sum) }
            } else {
                unsafe { S::fmadd(r, c, *sum) }
            };
        }
    }
    let mut scores = [0.0_f32; CENTROIDS_PER_BLOCK];
    for (score, sum) in scores.iter_mut().zip(sums) {
        *score = unsafe { S::hsum(sum) };
    }
    scores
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

#[inline(always)]
unsafe fn nearest_simd<S: SimdF32, const L2: bool>(
    row: &[f32],
    packed: &[f32],
    block_len: usize,
    count: usize,
) -> usize {
    if block_len == 0 {
        return 0;
    }
    let mut best_partition = 0;
    let mut best_distance = f32::INFINITY;
    let mut partition = 0;
    let full_blocks = count / CENTROIDS_PER_BLOCK;
    let (full, tail) = packed.split_at(full_blocks * block_len);
    for block in full.chunks_exact(block_len) {
        for score in unsafe { score_block_simd::<S, L2>(row, block) } {
            update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
            partition += 1;
        }
    }
    let rem = count - partition;
    if rem > 0 {
        let scores = unsafe { score_block_simd::<S, L2>(row, &tail[..block_len]) };
        for &score in &scores[..rem] {
            update_best::<L2>(partition, score, &mut best_partition, &mut best_distance);
            partition += 1;
        }
    }
    best_partition
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn nearest_avx2<const L2: bool>(
    row: &[f32],
    packed: &[f32],
    block_len: usize,
    count: usize,
) -> usize {
    unsafe { nearest_simd::<x86_simd::Avx2, L2>(row, packed, block_len, count) }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx2,fma")]
unsafe fn nearest_avx512<const L2: bool>(
    row: &[f32],
    packed: &[f32],
    block_len: usize,
    count: usize,
) -> usize {
    unsafe { nearest_simd::<x86_simd::Avx512, L2>(row, packed, block_len, count) }
}

#[inline(always)]
fn padded<const N: usize>(values: &[f32]) -> [f32; N] {
    let mut buf = [0.0; N];
    buf[..values.len()].copy_from_slice(values);
    buf
}

#[cfg(target_arch = "x86_64")]
mod x86_simd {
    use super::{SimdF32, padded};
    use std::arch::x86_64::*;

    pub struct Sse2;

    impl SimdF32 for Sse2 {
        const LANES: usize = 4;
        type Vec = __m128;

        #[inline(always)]
        unsafe fn zero() -> __m128 {
            unsafe { _mm_setzero_ps() }
        }

        #[inline(always)]
        unsafe fn load(ptr: *const f32) -> __m128 {
            unsafe { _mm_loadu_ps(ptr) }
        }

        #[inline(always)]
        unsafe fn load_tail(tail: &[f32]) -> __m128 {
            unsafe { _mm_loadu_ps(padded::<4>(tail).as_ptr()) }
        }

        #[inline(always)]
        unsafe fn sub(a: __m128, b: __m128) -> __m128 {
            unsafe { _mm_sub_ps(a, b) }
        }

        #[inline(always)]
        unsafe fn fmadd(a: __m128, b: __m128, c: __m128) -> __m128 {
            unsafe { _mm_add_ps(_mm_mul_ps(a, b), c) }
        }

        #[inline(always)]
        unsafe fn hsum(v: __m128) -> f32 {
            unsafe {
                let s = _mm_add_ps(v, _mm_movehl_ps(v, v));
                _mm_cvtss_f32(_mm_add_ss(s, _mm_shuffle_ps::<0x55>(s, s)))
            }
        }
    }

    pub struct Avx2;

    impl Avx2 {
        const TAIL_MASKS: [[i32; 8]; 8] = [
            [0, 0, 0, 0, 0, 0, 0, 0],
            [-1, 0, 0, 0, 0, 0, 0, 0],
            [-1, -1, 0, 0, 0, 0, 0, 0],
            [-1, -1, -1, 0, 0, 0, 0, 0],
            [-1, -1, -1, -1, 0, 0, 0, 0],
            [-1, -1, -1, -1, -1, 0, 0, 0],
            [-1, -1, -1, -1, -1, -1, 0, 0],
            [-1, -1, -1, -1, -1, -1, -1, 0],
        ];
    }

    impl SimdF32 for Avx2 {
        const LANES: usize = 8;
        type Vec = __m256;

        #[inline(always)]
        unsafe fn zero() -> __m256 {
            unsafe { _mm256_setzero_ps() }
        }

        #[inline(always)]
        unsafe fn load(ptr: *const f32) -> __m256 {
            unsafe { _mm256_loadu_ps(ptr) }
        }

        /// Masked-off lanes suppress memory faults and zero-fill, so the load stays inside `tail`.
        #[inline(always)]
        unsafe fn load_tail(tail: &[f32]) -> __m256 {
            unsafe {
                let mask = _mm256_loadu_si256(Self::TAIL_MASKS[tail.len().min(7)].as_ptr().cast());
                _mm256_maskload_ps(tail.as_ptr(), mask)
            }
        }

        #[inline(always)]
        unsafe fn sub(a: __m256, b: __m256) -> __m256 {
            unsafe { _mm256_sub_ps(a, b) }
        }

        #[inline(always)]
        unsafe fn fmadd(a: __m256, b: __m256, c: __m256) -> __m256 {
            unsafe { _mm256_fmadd_ps(a, b, c) }
        }

        #[inline(always)]
        unsafe fn hsum(v: __m256) -> f32 {
            unsafe {
                let s = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps::<1>(v));
                Sse2::hsum(s)
            }
        }
    }

    pub struct Avx512;

    impl SimdF32 for Avx512 {
        const LANES: usize = 16;
        type Vec = __m512;

        #[inline(always)]
        unsafe fn zero() -> __m512 {
            unsafe { _mm512_setzero_ps() }
        }

        #[inline(always)]
        unsafe fn load(ptr: *const f32) -> __m512 {
            unsafe { _mm512_loadu_ps(ptr) }
        }

        /// Masked-off lanes are zero and never touch memory, so the load stays inside `tail`.
        #[inline(always)]
        unsafe fn load_tail(tail: &[f32]) -> __m512 {
            let mask = ((1_u32 << tail.len().min(Self::LANES)) - 1) as __mmask16;
            unsafe { _mm512_maskz_loadu_ps(mask, tail.as_ptr()) }
        }

        #[inline(always)]
        unsafe fn sub(a: __m512, b: __m512) -> __m512 {
            unsafe { _mm512_sub_ps(a, b) }
        }

        #[inline(always)]
        unsafe fn fmadd(a: __m512, b: __m512, c: __m512) -> __m512 {
            unsafe { _mm512_fmadd_ps(a, b, c) }
        }

        #[inline(always)]
        unsafe fn hsum(v: __m512) -> f32 {
            unsafe { _mm512_reduce_add_ps(v) }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
mod arm_simd {
    use super::{SimdF32, padded};
    use std::arch::aarch64::*;

    pub struct Neon;

    impl SimdF32 for Neon {
        const LANES: usize = 4;
        type Vec = float32x4_t;

        #[inline(always)]
        unsafe fn zero() -> float32x4_t {
            unsafe { vdupq_n_f32(0.0) }
        }

        #[inline(always)]
        unsafe fn load(ptr: *const f32) -> float32x4_t {
            unsafe { vld1q_f32(ptr) }
        }

        #[inline(always)]
        unsafe fn load_tail(tail: &[f32]) -> float32x4_t {
            unsafe { vld1q_f32(padded::<4>(tail).as_ptr()) }
        }

        #[inline(always)]
        unsafe fn sub(a: float32x4_t, b: float32x4_t) -> float32x4_t {
            unsafe { vsubq_f32(a, b) }
        }

        #[inline(always)]
        unsafe fn fmadd(a: float32x4_t, b: float32x4_t, c: float32x4_t) -> float32x4_t {
            unsafe { vfmaq_f32(c, a, b) }
        }

        #[inline(always)]
        unsafe fn hsum(v: float32x4_t) -> f32 {
            unsafe { vaddvq_f32(v) }
        }
    }
}

#[cfg(target_arch = "x86_64")]
type FallbackSimd = x86_simd::Sse2;

#[cfg(not(target_arch = "x86_64"))]
struct FallbackSimd;

#[cfg(not(target_arch = "x86_64"))]
impl SimdF32 for FallbackSimd {
    const LANES: usize = 4;
    type Vec = [f32; 4];

    #[inline(always)]
    unsafe fn zero() -> [f32; 4] {
        [0.0; 4]
    }

    #[inline(always)]
    unsafe fn load(ptr: *const f32) -> [f32; 4] {
        unsafe { ptr.cast::<[f32; 4]>().read() }
    }

    #[inline(always)]
    unsafe fn load_tail(tail: &[f32]) -> [f32; 4] {
        padded::<4>(tail)
    }

    #[inline(always)]
    unsafe fn sub(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
        [a[0] - b[0], a[1] - b[1], a[2] - b[2], a[3] - b[3]]
    }

    #[inline(always)]
    unsafe fn fmadd(a: [f32; 4], b: [f32; 4], c: [f32; 4]) -> [f32; 4] {
        [
            c[0].algebraic_add(a[0].algebraic_mul(b[0])),
            c[1].algebraic_add(a[1].algebraic_mul(b[1])),
            c[2].algebraic_add(a[2].algebraic_mul(b[2])),
            c[3].algebraic_add(a[3].algebraic_mul(b[3])),
        ]
    }

    #[inline(always)]
    unsafe fn hsum(v: [f32; 4]) -> f32 {
        (v[0] + v[1]) + (v[2] + v[3])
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
        let count = 25;
        for dimensions in [17, 19, 33, 64, 128] {
            let query = values(77 + dimensions as u64, dimensions);
            let near: Vec<f32> = query.iter().map(|value| value + 0.123_456_7).collect();
            let far: Vec<f32> = query.iter().map(|value| -value * 8.0).collect();
            for tier in tiers() {
                for metric in METRICS {
                    let nearest = |best: &[usize]| {
                        let centroids: Vec<f32> = (0..count)
                            .flat_map(|i| if best.contains(&i) { &near } else { &far })
                            .copied()
                            .collect();
                        CentroidTable::with_tier(tier, &centroids, dimensions, metric)
                            .nearest(&query)
                    };
                    let context = format!("{tier:?} {metric:?} d={dimensions}");
                    assert_eq!(nearest(&(0..count).collect::<Vec<_>>()), 0, "{context}");
                    for best in [[0, 8], [2, 6], [3, 8], [6, 13], [13, 24], [7, 16], [16, 24]] {
                        assert_eq!(nearest(&best), best[0], "{context}: {best:?}");
                    }
                    assert_eq!(nearest(&[24]), 24, "{context}");
                }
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
            for scale in [
                f32::MAX / 4.0,
                5e-21,
                1e-21,
                1e-22,
                2.65e-23,
                f32::MIN_POSITIVE,
                f32::from_bits(1),
            ] {
                for dimensions in [2, 33, 1024] {
                    let mut left = vec![0.0; dimensions];
                    let mut right = vec![0.0; dimensions];
                    (left[0], left[dimensions - 1]) = (3.0 * scale, 4.0 * scale);
                    (right[0], right[dimensions - 1]) = (4.0 * scale, -3.0 * scale);
                    let context = format!("{tier:?} {scale:e} {dimensions}");
                    assert_close(tier.cosine(&left, &left), 0.0, 1.0, &context);
                    assert_close(tier.cosine(&left, &right), 1.0, 1.0, &context);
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
