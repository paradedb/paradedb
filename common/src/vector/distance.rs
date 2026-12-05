//! Distance kernels for native SQL operators.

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

#[inline]
fn sum_lanes<const LANES: usize>(mut sums: [f32; LANES]) -> f32 {
    let mut stride = LANES / 2;
    while stride > 0 {
        for lane in 0..stride {
            sums[lane] += sums[lane + stride];
        }
        stride /= 2;
    }
    sums[0]
}

#[inline]
fn reduce(left: &[f32], right: &[f32], accumulate: impl Fn(f32, f32, f32) -> f32) -> f32 {
    debug_assert_eq!(left.len(), right.len());
    let (left, left_tail) = left.as_chunks::<REDUCTION_LANES>();
    let (right, right_tail) = right.as_chunks::<REDUCTION_LANES>();
    let mut sums = [0.0; REDUCTION_LANES];
    for (left, right) in left.iter().zip(right) {
        for lane in 0..REDUCTION_LANES {
            sums[lane] = accumulate(left[lane], right[lane], sums[lane]);
        }
    }
    let mut sum = sum_lanes(sums);
    for (&left, &right) in left_tail.iter().zip(right_tail) {
        sum = accumulate(left, right, sum);
    }
    sum
}

#[inline]
pub fn l2(left: &[f32], right: &[f32]) -> f64 {
    f64::from(reduce(left, right, |left, right, sum| {
        let difference = left - right;
        multiply_add(difference, difference, sum)
    }))
    .sqrt()
}

#[inline]
pub fn negative_inner_product(left: &[f32], right: &[f32]) -> f64 {
    -f64::from(reduce(left, right, |left, right, sum| {
        multiply_add(left, right, sum)
    }))
}

#[inline]
pub fn cosine(left: &[f32], right: &[f32]) -> f64 {
    debug_assert_eq!(left.len(), right.len());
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

#[cfg(test)]
mod tests {
    use super::*;

    const DISTANCE_TOLERANCE: f64 = 1e-6;

    #[test]
    fn kernels_cover_chunk_boundaries() {
        for dimensions in [1, 7, 8, 15, 16, 17, 31, 32, 33, 128, 768, 1536] {
            let left: Vec<_> = (0..dimensions).map(|i| i as f32 / 11.0 - 0.5).collect();
            let right: Vec<_> = (0..dimensions).map(|i| i as f32 / 7.0 + 0.3).collect();
            let squared: f64 = left
                .iter()
                .zip(&right)
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).powi(2))
                .sum();
            let dot: f64 = left
                .iter()
                .zip(&right)
                .map(|(&a, &b)| f64::from(a) * f64::from(b))
                .sum();
            for (actual, expected) in [
                (l2(&left, &right), squared.sqrt()),
                (negative_inner_product(&left, &right), -dot),
                (cosine(&left, &right), cosine_wide(&left, &right)),
            ] {
                assert!(
                    (actual - expected).abs() <= DISTANCE_TOLERANCE * expected.abs().max(1.0),
                    "{dimensions}: {actual} != {expected}"
                );
            }
        }
    }

    #[test]
    fn cosine_handles_extreme_finite_values_and_zero_norms() {
        for scale in [f32::MAX / 4.0, f32::MIN_POSITIVE, f32::from_bits(1)] {
            let left = [3.0 * scale, 4.0 * scale];
            let right = [4.0 * scale, -3.0 * scale];
            assert_eq!(cosine(&left, &left), 0.0);
            assert_eq!(cosine(&left, &right), 1.0);
        }
        assert!(cosine(&[0.0, 0.0], &[1.0, 0.0]).is_nan());
    }
}
