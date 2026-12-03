use super::{cache, enqueue, ensure, Family, Profile, Slot};
use crate::bot::OpponentStats;
use std::time::Instant;
use uuid::Uuid;

/// Refresh a seat from the shared account profile. Before the first load,
/// the seat only holds its own observations and can still use them locally.
pub fn bind(family: Family, user: Uuid, stats: &mut OpponentStats) {
    update(family, user, stats, None);
}

/// Add only this settled hand's observations. Concurrent tables start from
/// the current shared profile, so neither can replace the other's history
/// with an older seat snapshot.
pub fn observe(family: Family, user: Uuid, stats: &mut OpponentStats, hand: &OpponentStats) {
    update(family, user, stats, Some(hand));
}

fn update(family: Family, user: Uuid, stats: &mut OpponentStats, hand: Option<&OpponentStats>) {
    if stats.profile_owner.is_some_and(|owner| owner != user) {
        *stats = OpponentStats::default();
    }
    let now = Instant::now();
    let mut cache = cache();
    ensure(&mut cache, user, family, now);
    let Some(Slot::Ready(Profile::Reads(stored), touched)) = cache.get_mut(&(user, family)) else {
        if let Some(hand) = hand {
            let owner = stats.profile_owner;
            *stats = hand.after(stats);
            stats.profile_owner = owner;
        }
        return;
    };
    *touched = now;
    if merge_loaded(user, stats, stored, hand) {
        // Queue in the same order as the cache updates. Coalescing can then
        // keep the newest snapshot, including both tables' observations.
        enqueue(user, family, Profile::Reads(Box::new(stored.stored())));
    }
}

/// Refresh a seat and commit its new observations while holding the cache
/// lock. Cap only the database snapshot: rounding after every hand would
/// bias cumulative ratios down once the count reached their cap.
fn merge_loaded(
    user: Uuid,
    seat: &mut OpponentStats,
    shared: &mut OpponentStats,
    hand: Option<&OpponentStats>,
) -> bool {
    let unshared = seat.profile_owner.is_none() && seat.hands > 0;
    *seat = if unshared {
        seat.after(shared)
    } else {
        *shared
    };
    if let Some(hand) = hand {
        *seat = hand.after(seat);
    }
    if unshared || hand.is_some() {
        *shared = *seat;
    }
    seat.profile_owner = Some(user);
    unshared || hand.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_shark_reads_from_two_tables_accumulate_without_replaying_history() {
        let user = Uuid::from_u128(42);
        let mut shared = OpponentStats {
            hands: 400,
            vpip_hands: 200,
            ..Default::default()
        };
        let mut first = OpponentStats::default();
        let mut second = OpponentStats {
            hands: 1,
            ..Default::default()
        };
        second.observe_river_half_pot(2, false);
        assert!(!merge_loaded(user, &mut first, &mut shared, None));
        assert!(merge_loaded(user, &mut second, &mut shared, None));
        assert!(!merge_loaded(user, &mut second, &mut shared, None));
        let mut hand = OpponentStats {
            hands: 1,
            vpip_hands: 1,
            ..Default::default()
        };
        hand.observe_river_half_pot(2, true);
        assert!(merge_loaded(user, &mut first, &mut shared, Some(&hand)));
        assert!(merge_loaded(user, &mut second, &mut shared, Some(&hand)));
        assert_eq!((shared.hands, shared.vpip_hands), (403, 202));
        let window = shared.river_half_pot_folds.unwrap()[0];
        assert_eq!((window.opportunities, window.recent), (3, 0b011));
        assert!(!merge_loaded(user, &mut first, &mut shared, None));
        assert_eq!(first, second);
    }
}
