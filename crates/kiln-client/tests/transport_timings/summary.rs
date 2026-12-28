//! The spread of a set of timings.

#[derive(Debug, Clone, Copy)]
pub struct Summary {
    pub runs: usize,
    pub min: f64,
    pub median: f64,
    /// The smallest sample at least 95% of them do not exceed.
    pub p95: f64,
    pub max: f64,
}

impl Summary {
    /// Needs at least one sample.
    pub fn of(samples: &[f64]) -> Summary {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let runs = sorted.len();
        Summary {
            runs,
            min: sorted[0],
            median: (sorted[(runs - 1) / 2] + sorted[runs / 2]) / 2.0,
            p95: sorted[(runs * 95).div_ceil(100) - 1],
            max: sorted[runs - 1],
        }
    }
}
