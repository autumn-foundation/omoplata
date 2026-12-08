//! Vector operations over embeddings — model-agnostic (they see only vectors).

/// Cosine similarity of two vectors, in `[-1, 1]`.
///
/// Returns `0.0` when either vector has zero norm (there is no orientation to
/// compare) or when the lengths differ (mismatched embedders) — a defensive
/// guard so a caller never divides by zero or reads out of bounds. The result
/// is clamped to `[-1, 1]` to absorb floating-point overshoot at the extremes.
///
/// For unit vectors (as produced by [`crate::HashingEmbedder`]) this reduces to
/// the dot product, so `cosine(v, v) == 1.0` up to rounding.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let (dot, na, nb) = dot_and_norms(a, b);
    if na <= 0.0 || nb <= 0.0 {
        return 0.0;
    }
    (dot / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)
}

/// Cosine similarity when both squared norms are already known.
///
/// `norm_sq_a`/`norm_sq_b` must be [`norm_sq`] of `a`/`b`; callers comparing
/// one vector against many (such as [`crate::find_duplicates`]) compute each
/// norm once instead of once per pair. Same guards and clamping as [`cosine`].
#[must_use]
pub fn cosine_with_norms(a: &[f32], norm_sq_a: f32, b: &[f32], norm_sq_b: f32) -> f32 {
    if a.len() != b.len() || norm_sq_a <= 0.0 || norm_sq_b <= 0.0 {
        return 0.0;
    }
    (dot(a, b) / (norm_sq_a.sqrt() * norm_sq_b.sqrt())).clamp(-1.0, 1.0)
}

/// Squared Euclidean norm of `v`, summed in the same lane order as [`dot`].
#[must_use]
pub fn norm_sq(v: &[f32]) -> f32 {
    dot(v, v)
}

/// Number of independent accumulators in the reductions below.
///
/// A single `f32` accumulator is a serial dependency chain that LLVM may not
/// reorder (float addition is not associative), so the loop runs one scalar
/// add at a time. Splitting the sum across `LANES` accumulators that are only
/// combined at the end makes the order explicit and lets the optimizer emit
/// packed SIMD adds/multiplies (8 × f32 = one AVX register, two SSE ones).
const LANES: usize = 8;

/// Dot product of equal-length slices, accumulated across [`LANES`] lanes.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len());
    let mut acc = [0.0f32; LANES];
    let (ca, ra) = a.as_chunks::<LANES>();
    let (cb, rb) = b.as_chunks::<LANES>();
    for (x, y) in ca.iter().zip(cb) {
        for l in 0..LANES {
            acc[l] += x[l] * y[l];
        }
    }
    let mut tail = 0.0f32;
    for (x, y) in ra.iter().zip(rb) {
        tail += x * y;
    }
    sum_lanes(&acc) + tail
}

/// `(a·b, a·a, b·b)` in one pass, each accumulated across [`LANES`] lanes.
fn dot_and_norms(a: &[f32], b: &[f32]) -> (f32, f32, f32) {
    debug_assert_eq!(a.len(), b.len());
    let mut d = [0.0f32; LANES];
    let mut na = [0.0f32; LANES];
    let mut nb = [0.0f32; LANES];
    let (ca, ra) = a.as_chunks::<LANES>();
    let (cb, rb) = b.as_chunks::<LANES>();
    for (x, y) in ca.iter().zip(cb) {
        for l in 0..LANES {
            d[l] += x[l] * y[l];
            na[l] += x[l] * x[l];
            nb[l] += y[l] * y[l];
        }
    }
    let (mut td, mut ta, mut tb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in ra.iter().zip(rb) {
        td += x * y;
        ta += x * x;
        tb += y * y;
    }
    (sum_lanes(&d) + td, sum_lanes(&na) + ta, sum_lanes(&nb) + tb)
}

/// Pairwise (tree) sum of the lane accumulators: fixed order, so the result is
/// deterministic across runs and targets.
fn sum_lanes(acc: &[f32; LANES]) -> f32 {
    ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Reference implementation in f64 with a plain serial sum.
    fn cosine_ref(a: &[f32], b: &[f32]) -> f64 {
        let (mut d, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
        for (x, y) in a.iter().zip(b) {
            let (x, y) = (f64::from(*x), f64::from(*y));
            d += x * y;
            na += x * x;
            nb += y * y;
        }
        if na <= 0.0 || nb <= 0.0 {
            return 0.0;
        }
        (d / (na.sqrt() * nb.sqrt())).clamp(-1.0, 1.0)
    }

    fn pair() -> impl Strategy<Value = (Vec<f32>, Vec<f32>)> {
        // Lengths 0..=70 cover empty input, sub-lane tails and several full
        // lanes; values are small histogram-like counts, as the embedders emit.
        (0usize..=70).prop_flat_map(|n| {
            (
                prop::collection::vec(-50.0f32..50.0, n),
                prop::collection::vec(-50.0f32..50.0, n),
            )
        })
    }

    proptest! {
        #[test]
        fn lane_sum_matches_f64_reference((a, b) in pair()) {
            let got = f64::from(cosine(&a, &b));
            prop_assert!((got - cosine_ref(&a, &b)).abs() < 1e-4, "got {got}");
        }

        #[test]
        fn cosine_with_norms_agrees_with_cosine((a, b) in pair()) {
            let pre = cosine_with_norms(&a, norm_sq(&a), &b, norm_sq(&b));
            prop_assert!((pre - cosine(&a, &b)).abs() < 1e-5);
        }

        #[test]
        fn cosine_is_symmetric_and_bounded((a, b) in pair()) {
            let ab = cosine(&a, &b);
            prop_assert_eq!(ab.to_bits(), cosine(&b, &a).to_bits());
            prop_assert!((-1.0..=1.0).contains(&ab));
        }
    }

    #[test]
    fn tail_only_and_multi_lane_lengths_score_one_with_self() {
        for n in [1usize, 7, 8, 9, 256, 257] {
            let v: Vec<f32> = (0..n).map(|i| (i % 5) as f32 + 1.0).collect();
            assert!((cosine(&v, &v) - 1.0).abs() < 1e-6, "n = {n}");
        }
    }

    #[test]
    fn cosine_with_norms_guards_zero_norm_and_length_mismatch() {
        let a = [1.0, 2.0];
        assert_eq!(cosine_with_norms(&a, norm_sq(&a), &[0.0, 0.0], 0.0), 0.0);
        assert_eq!(cosine_with_norms(&a, norm_sq(&a), &[1.0], 1.0), 0.0);
    }

    #[test]
    fn identical_vectors_score_one() {
        let v = vec![0.5, 0.5, 0.5, 0.5];
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn orthogonal_vectors_score_zero() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(cosine(&a, &b).abs() < 1e-6);
    }

    #[test]
    fn opposite_vectors_score_minus_one() {
        let a = vec![1.0, 0.0];
        let b = vec![-1.0, 0.0];
        assert!((cosine(&a, &b) + 1.0).abs() < 1e-6);
    }

    #[test]
    fn zero_norm_is_zero() {
        let a = vec![0.0, 0.0];
        let b = vec![1.0, 1.0];
        assert_eq!(cosine(&a, &b), 0.0);
    }

    #[test]
    fn length_mismatch_is_zero() {
        assert_eq!(cosine(&[1.0, 0.0], &[1.0]), 0.0);
    }

    #[test]
    fn result_is_bounded() {
        let a = vec![3.0, 4.0];
        let b = vec![6.0, 8.0];
        let c = cosine(&a, &b);
        assert!((-1.0..=1.0).contains(&c));
        assert!((c - 1.0).abs() < 1e-6);
    }
}
