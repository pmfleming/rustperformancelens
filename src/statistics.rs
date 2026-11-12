//! Paired launch-level bootstrap, not an iteration-level or tail-latency interval.
pub fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    v[(n - 1) / 2].midpoint(v[n / 2])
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
pub struct Random(u64);
impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}
pub fn paired_interval(a: &[f64], b: &[f64]) -> Option<(f64, [f64; 2])> {
    if a.len() != b.len()
        || a.len() < 3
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
