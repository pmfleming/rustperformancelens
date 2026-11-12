//! Paired launch-level bootstrap, not an iteration-level or tail-latency interval.
pub fn median(values: &[f64]) -> f64 {
    let mut v = values.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n == 0 {
        return f64::NAN;
    }
    (v[(n - 1) / 2] + v[n / 2]) / 2.0
}
pub fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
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
    let mut random = Random::new(0xc0ffee);
    let mut effects = Vec::with_capacity(4000);
    for _ in 0..4000 {
        let mut base = 0.0;
        let mut candidate = 0.0;
        for _ in 0..a.len() {
            let i = (random.next_u64() % a.len() as u64) as usize;
            base += a[i];
            candidate += b[i];
        }
        if base > 0.0 {
            effects.push((candidate / base - 1.0) * 100.0);
        }
    }
    if effects.len() < 3900 {
        return None;
    }
    effects.sort_by(f64::total_cmp);
    let n = effects.len();
    Some((effect, [effects[n * 25 / 1000], effects[n * 975 / 1000]]))
}
