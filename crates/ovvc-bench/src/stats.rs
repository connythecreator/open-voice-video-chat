use std::time::Duration;

use serde::Serialize;

/// A latency distribution in milliseconds.
///
/// Percentiles use the nearest-rank definition, so the figure is an observed
/// sample rather than an interpolation: `p95` of 40 samples is the 38th
/// smallest. That is deliberately the pessimistic definition and it makes the
/// report deterministic for a fixed sample set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct LatencySummary {
    pub samples: usize,
    pub mean_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    pub min_ms: f64,
}

impl LatencySummary {
    pub fn from_durations(durations: &[Duration]) -> Self {
        let millis: Vec<f64> = durations
            .iter()
            .map(|duration| duration.as_secs_f64() * 1_000.0)
            .collect();
        Self::from_millis(millis)
    }

    pub fn from_millis(millis: Vec<f64>) -> Self {
        if millis.is_empty() {
            return Self::default();
        }
        let mut values = millis;
        values.sort_by(f64::total_cmp);
        let count = values.len();
        let sum: f64 = values.iter().sum();
        let min = values[0];
        let max = values[count - 1];
        Self {
            samples: count,
            mean_ms: sum / count as f64,
            p50_ms: nearest_rank(&values, 50.0),
            p95_ms: nearest_rank(&values, 95.0),
            p99_ms: nearest_rank(&values, 99.0),
            max_ms: max,
            min_ms: min,
        }
    }
}

fn nearest_rank(sorted: &[f64], percentile: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    let rank = ((percentile / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Count per second for a positive elapsed time, or zero for a zero interval.
pub fn rate_per_second(count: usize, seconds: f64) -> f64 {
    if seconds <= 0.0 {
        0.0
    } else {
        count as f64 / seconds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nearest_rank_is_pessimistic() {
        let values = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        let summary = LatencySummary::from_millis(values);
        assert_eq!(summary.samples, 10);
        assert_eq!(summary.p50_ms, 5.0);
        assert_eq!(summary.p95_ms, 10.0);
        assert_eq!(summary.p99_ms, 10.0);
        assert_eq!(summary.max_ms, 10.0);
        assert_eq!(summary.min_ms, 1.0);
    }

    #[test]
    fn an_empty_sample_set_is_all_zero() {
        let summary = LatencySummary::from_millis(Vec::new());
        assert_eq!(summary, LatencySummary::default());
    }

    #[test]
    fn percentile_ranks_round_up() {
        let values = vec![10.0, 20.0, 30.0];
        let summary = LatencySummary::from_millis(values);
        // ceil(0.95 × 3) = 3, so p95 is the largest sample.
        assert_eq!(summary.p95_ms, 30.0);
    }

    #[test]
    fn rate_guards_a_zero_interval() {
        assert_eq!(rate_per_second(100, 0.0), 0.0);
        assert!((rate_per_second(100, 2.0) - 50.0).abs() < f64::EPSILON);
    }
}
