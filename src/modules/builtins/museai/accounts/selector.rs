//! Pure domain load-balancing policy for Muse AI account selection.
//!
//! Zero I/O, zero synchronization primitives, and zero heap allocations:
//! selects the eligible account with the lowest active `in_flight` count,
//! breaking ties by round-robin distance from the rotation cursor.

/// Zero-copy snapshot of an account's scheduling eligibility and active load.
#[derive(Clone, Copy, Debug)]
pub struct AccountCandidate<'a> {
    pub id: &'a str,
    pub enabled: bool,
    pub has_credentials: bool,
    pub on_cooldown: bool,
    pub in_flight: usize,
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
    if len == 0 || max_per_account == 0 {
        return None;
    }

    let origin = start % len;
    let mut best: Option<(usize, usize)> = None; // (index, in_flight)

    for step in 0..len {
        let idx = (origin + step) % len;
        let candidate = candidate_at(idx);
        if !candidate.is_eligible(max_per_account, exclude_ids) {
            continue;
        }
        let is_better = match best {
            None => true,
            Some((_, best_load)) => candidate.in_flight < best_load,
        };
        if is_better {
            best = Some((idx, candidate.in_flight));
            if candidate.in_flight == 0 {
                // Optimal load (idle) at the earliest round-robin offset.
                break;
            }
        }
    }

    best.map(|(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::{select_least_loaded_round_robin, AccountCandidate};

    fn make_candidate<'a>(id: &'a str, in_flight: usize) -> AccountCandidate<'a> {
        AccountCandidate {
            id,
            enabled: true,
            has_credentials: true,
            on_cooldown: false,
            in_flight,
        }
    }

    #[test]
    fn prefers_idle_account_even_when_cursor_points_to_busy_account() {
        let pool = [
            make_candidate("acc-a", 1),
            make_candidate("acc-b", 0),
            make_candidate("acc-c", 2),
        ];
        // Cursor starts at 0 ("acc-a", load=1), but "acc-b" has load=0.
        let picked = select_least_loaded_round_robin(pool.len(), 0, 3, &[], |i| pool[i]);
        assert_eq!(picked, Some(1));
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
        // acc-c excluded, acc-d saturated (2 == max_per=2), acc-e eligible (1 < 2)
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
}
