//! The summary of a run of read times.

/// The spread of a run's read times, in nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub min: u64,
    pub median: u64,
    pub p90: u64,
    pub p99: u64,
    pub max: u64,
    pub mean: u64,
}

/// Sorts `times` and summarises them; `None` for no times. A percentile is the time at or under
/// which that share of the reads came back (nearest rank).
pub fn summarise(times: &mut [u64]) -> Option<Summary> {
    if times.is_empty() {
        return None;
    }
    times.sort_unstable();
    let n = times.len();
    let rank = |p: usize| times[(n * p).div_ceil(100).clamp(1, n) - 1];
    let total: u128 = times.iter().map(|&t| u128::from(t)).sum();
    Some(Summary {
        count: n,
        min: times[0],
        median: rank(50),
        p90: rank(90),
        p99: rank(99),
        max: times[n - 1],
        mean: u64::try_from(total / n as u128).unwrap_or(u64::MAX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_is_summarised_by_nearest_rank() {
        let mut times: Vec<u64> = (1..=100).rev().collect();
        let s = summarise(&mut times).unwrap();
        assert_eq!(
            s,
            Summary {
                count: 100,
                min: 1,
                median: 50,
                p90: 90,
                p99: 99,
                max: 100,
                mean: 50,
            }
        );
        assert_eq!(summarise(&mut [7]).unwrap().p99, 7);
        assert_eq!(summarise(&mut []), None);
    }
}
