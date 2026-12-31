//! Paired launch-level bootstrap, not an iteration-level or tail-latency interval.

/// Identical launches in both arms give an exact point-mass interval from this many pairs.
pub const MIN_POINT_MASS_PAIRS: usize = 3;
/// Resampled intervals need more pairs: with three, the percentile bootstrap collapses to
/// the extreme pair ratios and "every pair moved the same way" happens by chance 1 in 8.
pub const MIN_RESAMPLED_PAIRS: usize = 6;
pub const INTERVAL_METHOD: &str = "paired_percentile_bootstrap_ratio_of_means_4000_resamples; nominal 95% coverage, below nominal for few launch pairs";

pub fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    v[(n - 1) / 2].midpoint(v[n / 2])
}
/// Nearest-rank percentile: always an observed value. With few observations a high
/// percentile is the maximum, which errs toward failing a budget.
pub fn percentile(values: &[f64], p: f64) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    // The epsilon keeps 95% of 20 at rank 19 despite binary rounding.
    let rank = (p / 100.0 * v.len() as f64 - 1e-9).ceil().max(1.0) as usize;
    v.get(rank.min(v.len()).wrapping_sub(1))
        .copied()
        .unwrap_or(f64::NAN)
}
pub fn mean(values: &[f64]) -> f64 {
    if values.iter().any(|v| !v.is_finite()) {
        return f64::NAN;
    }
    let scale = values.iter().map(|v| v.abs()).fold(0.0, f64::max);
    if scale == 0.0 && !values.is_empty() {
        return 0.0;
    }
    values.iter().map(|v| v / scale).sum::<f64>() / values.len() as f64 * scale
}
/// xorshift64 with a splitmix64-mixed seed, so small or similar seeds do not start
/// from correlated low-entropy states.
pub struct Random(u64);
impl Random {
    pub fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        Self(if z == 0 { 0x9e37_79b9_7f4a_7c15 } else { z })
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    /// Uses the high bit; xorshift's low bits are its weakest.
    pub fn next_bool(&mut self) -> bool {
        self.next_u64() >> 63 == 1
    }
}
pub fn paired_interval(a: &[f64], b: &[f64]) -> Option<(f64, [f64; 2])> {
    if a.len() != b.len()
        || a.len() < MIN_POINT_MASS_PAIRS
        || a.iter().chain(b).any(|x| !x.is_finite() || *x < 0.0)
        || mean(a) <= 0.0
    {
        return None;
    }
    let effect = (mean(b) / mean(a) - 1.0) * 100.0;
    if !effect.is_finite() {
        return None;
    }
    // Identical values within each sample have a point-mass resampling distribution.
    if a.iter().all(|v| *v == a[0]) && b.iter().all(|v| *v == b[0]) {
        return Some((effect, [effect, effect]));
    }
    if a.len() < MIN_RESAMPLED_PAIRS {
        return None;
    }
    // Normalize once so resampled sums cannot overflow on finite observations.
    let scale = a.iter().chain(b).copied().fold(0.0, f64::max);
    let pairs: Vec<_> = a
        .iter()
        .zip(b)
        .map(|(a, b)| (a / scale, b / scale))
        .collect();
    let mut random = Random::new(0xc0ffee);
    let mut effects = Vec::with_capacity(4000);
    for _ in 0..4000 {
        let mut base = 0.0;
        let mut candidate = 0.0;
        for _ in 0..a.len() {
            let i = (random.next_u64() % a.len() as u64) as usize;
            base += pairs[i].0;
            candidate += pairs[i].1;
        }
        if base > 0.0 {
            let change = (candidate / base - 1.0) * 100.0;
            if change.is_finite() {
                effects.push(change);
            }
        }
    }
    if effects.len() < 3900 {
        return None;
    }
    effects.sort_by(f64::total_cmp);
    let n = effects.len();
    Some((effect, [effects[n * 25 / 1000], effects[n * 975 / 1000]]))
}

#[cfg(test)]
mod tests {
    use super::percentile;
    #[test]
    fn percentiles_are_observed_values() {
        let values: Vec<f64> = (1..=20).rev().map(f64::from).collect();
        for (p, expected) in [
            (0.1, 1.0),
            (50.0, 10.0),
            (95.0, 19.0),
            (95.1, 20.0),
            (100.0, 20.0),
        ] {
            assert_eq!(percentile(&values, p), expected, "p{p}");
        }
        assert_eq!(percentile(&values[..5], 95.0), 20.0);
        assert!(percentile(&[], 95.0).is_nan());
    }
}
