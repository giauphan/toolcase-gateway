//! Pure domain load-balancing policy for Muse AI account selection.
//!
//! Zero I/O, zero synchronization primitives, and zero heap allocations:
//! selects the eligible account with the lowest rolling 7-day clip load (`clips_7d`)
//! and lowest active `in_flight` count, breaking ties by round-robin distance.

/// Rotation strategy for selecting an eligible Muse account from the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RotationStrategy {
    /// Picks the lowest `(clips_7d, in_flight)` eligible account, breaking ties by round-robin offset.
    #[default]
    LeastLoadedRoundRobin = 0,
    /// Strictly cycles through eligible accounts in round-robin cursor order.
    RoundRobin = 1,
}

impl RotationStrategy {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "least_loaded_round_robin" | "least-loaded-round-robin" | "least_loaded" => {
                Some(Self::LeastLoadedRoundRobin)
            }
            "round_robin" | "round-robin" | "strict_round_robin" => Some(Self::RoundRobin),
            _ => None,
        }
    }

    pub fn from_u8(code: u8) -> Self {
        match code {
            1 => Self::RoundRobin,
            _ => Self::LeastLoadedRoundRobin,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeastLoadedRoundRobin => "least_loaded_round_robin",
            Self::RoundRobin => "round_robin",
        }
    }
}

/// Zero-copy snapshot of an account's scheduling eligibility, active load, and 7-day video usage.
#[derive(Clone, Copy, Debug)]
pub struct AccountCandidate<'a> {
    pub id: &'a str,
    pub enabled: bool,
    pub has_credentials: bool,
    pub on_cooldown: bool,
    pub in_flight: usize,
    pub clips_7d: u32,
}

impl AccountCandidate<'_> {
    fn is_eligible(&self, max_per_account: usize, exclude_ids: &[&str]) -> bool {
        self.enabled
            && self.has_credentials
            && !self.on_cooldown
            && self.in_flight < max_per_account
            && !exclude_ids.contains(&self.id)
    }
}

/// Selects an eligible account index according to `round_robin_enabled` and `strategy`.
pub fn select_account_by_strategy<'a, F>(
    len: usize,
    start: usize,
    max_per_account: usize,
    round_robin_enabled: bool,
    strategy: RotationStrategy,
    exclude_ids: &[&str],
    candidate_at: F,
) -> Option<usize>
where
    F: Fn(usize) -> AccountCandidate<'a>,
{
    if len == 0 || max_per_account == 0 {
        return None;
    }

    let origin = if round_robin_enabled { start % len } else { 0 };
    if round_robin_enabled && strategy == RotationStrategy::RoundRobin {
        for step in 0..len {
            let idx = (origin + step) % len;
            if candidate_at(idx).is_eligible(max_per_account, exclude_ids) {
                return Some(idx);
            }
        }
        return None;
    }

    let mut best: Option<(usize, (u32, usize))> = None; // (index, (clips_7d, in_flight))
    for step in 0..len {
        let idx = (origin + step) % len;
        let candidate = candidate_at(idx);
        if !candidate.is_eligible(max_per_account, exclude_ids) {
            continue;
        }
        if !round_robin_enabled {
            return Some(idx);
        }
        let score = (candidate.clips_7d, candidate.in_flight);
        let is_better = match best {
            None => true,
            Some((_, best_score)) => score < best_score,
        };
        if is_better {
            best = Some((idx, score));
            if score == (0, 0) {
                break;
            }
        }
    }

    best.map(|(idx, _)| idx)
}

/// Selects the index of the least-loaded eligible account, breaking ties by
/// round-robin order starting at `start % len`.
pub fn select_least_loaded_round_robin<'a, F>(
    len: usize,
    start: usize,
    max_per_account: usize,
    exclude_ids: &[&str],
    candidate_at: F,
) -> Option<usize>
where
    F: Fn(usize) -> AccountCandidate<'a>,
{
    select_account_by_strategy(
        len,
        start,
        max_per_account,
        true,
        RotationStrategy::LeastLoadedRoundRobin,
        exclude_ids,
        candidate_at,
    )
}

#[cfg(test)]
mod tests {
    use super::{
        select_account_by_strategy, select_least_loaded_round_robin, AccountCandidate,
        RotationStrategy,
    };

    fn make_candidate<'a>(id: &'a str, in_flight: usize) -> AccountCandidate<'a> {
        AccountCandidate {
            id,
            enabled: true,
            has_credentials: true,
            on_cooldown: false,
            in_flight,
            clips_7d: 0,
        }
    }

    #[test]
    fn prefers_idle_account_even_when_cursor_points_to_busy_account() {
        let pool = [
            make_candidate("acc-a", 1),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 2),
        ];
        let picked = select_least_loaded_round_robin(pool.len(), 0, 3, &[], |i| pool[i]);
        assert_eq!(picked, Some(1));
    }

    #[test]
    fn prefers_lower_7d_video_clip_count_across_idle_accounts() {
        let mut pool = [
            make_candidate("acc-a", 0),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 0),
        ];
        pool[0].clips_7d = 8;
        pool[1].clips_7d = 5;
        pool[2].clips_7d = 2;
        assert_eq!(
            select_least_loaded_round_robin(pool.len(), 0, 2, &[], |i| pool[i]),
            Some(2)
        );
    }

    #[test]
    fn breaks_equal_load_ties_with_round_robin_cursor() {
        let pool = [
            make_candidate("acc-a", 1),
            make_candidate("acc-b", 1),
            make_candidate("acc-c", 1),
        ];
        assert_eq!(
            select_least_loaded_round_robin(pool.len(), 0, 3, &[], |i| pool[i]),
            Some(0)
        );
        assert_eq!(
            select_least_loaded_round_robin(pool.len(), 1, 3, &[], |i| pool[i]),
            Some(1)
        );
        assert_eq!(
            select_least_loaded_round_robin(pool.len(), 2, 3, &[], |i| pool[i]),
            Some(2)
        );
    }

    #[test]
    fn skips_disabled_cooled_down_excluded_and_saturated_accounts() {
        let mut pool = [
            make_candidate("acc-a", 0),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 0),
            make_candidate("acc-d", 2),
            make_candidate("acc-e", 1),
        ];
        pool[0].enabled = false;
        pool[1].on_cooldown = true;
        let picked = select_least_loaded_round_robin(pool.len(), 0, 2, &["acc-c"], |i| pool[i]);
        assert_eq!(picked, Some(4));
    }

    #[test]
    fn returns_none_for_empty_pool_or_zero_capacity() {
        let pool = [make_candidate("acc-a", 0)];
        assert_eq!(
            select_least_loaded_round_robin(0, 0, 2, &[], |i| pool[i]),
            None
        );
        assert_eq!(
            select_least_loaded_round_robin(pool.len(), 0, 0, &[], |i| pool[i]),
            None
        );
    }

    #[test]
    fn strict_round_robin_cycles_even_with_unequal_in_flight_load() {
        let pool = [
            make_candidate("acc-a", 1),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 0),
        ];
        assert_eq!(
            select_account_by_strategy(
                pool.len(),
                0,
                3,
                true,
                RotationStrategy::RoundRobin,
                &[],
                |i| pool[i],
            ),
            Some(0)
        );
        assert_eq!(
            select_account_by_strategy(
                pool.len(),
                1,
                3,
                true,
                RotationStrategy::RoundRobin,
                &[],
                |i| pool[i],
            ),
            Some(1)
        );
    }

    #[test]
    fn disabled_round_robin_uses_primary_until_saturated_or_unavailable() {
        let mut pool = [
            make_candidate("acc-a", 1),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 0),
        ];
        assert_eq!(
            select_account_by_strategy(
                pool.len(),
                2,
                2,
                false,
                RotationStrategy::LeastLoadedRoundRobin,
                &[],
                |i| pool[i],
            ),
            Some(0)
        );
        pool[0].in_flight = 2;
        assert_eq!(
            select_account_by_strategy(
                pool.len(),
                2,
                2,
                false,
                RotationStrategy::LeastLoadedRoundRobin,
                &[],
                |i| pool[i],
            ),
            Some(1)
        );
    }
}
