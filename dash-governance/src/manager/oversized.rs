//! The triggers refused for the size of their data.

use std::collections::BTreeMap;

/// Core's `m_oversized_triggers`, an `Uint256LruHashMap<bool, 1000>`: once it holds more than
/// twice [`Self::KEPT`] hashes, only the [`Self::KEPT`] used last stay.
// Core: v24.1.0-rc.3 governance/governance.h:278, unordered_lru_cache.h
#[derive(Clone, Debug, Default)]
pub(super) struct OversizedTriggers {
    last_use: BTreeMap<[u8; 32], u64>,
    uses: u64,
}

impl OversizedTriggers {
    const KEPT: usize = 1000;

    pub(super) fn insert(&mut self, hash: [u8; 32]) {
        self.last_use.insert(hash, self.uses);
        self.uses += 1;
        if self.last_use.len() > 2 * Self::KEPT {
            let mut uses: Vec<u64> = self.last_use.values().copied().collect();
            let dropped = uses.len() - Self::KEPT;
            let oldest_kept = *uses.select_nth_unstable(dropped).1;
            self.last_use.retain(|_, used| *used >= oldest_kept);
        }
    }

    /// Whether `hash` was refused; asking counts as a use.
    pub(super) fn contains(&mut self, hash: &[u8; 32]) -> bool {
        let Some(used) = self.last_use.get_mut(hash) else {
            return false;
        };
        *used = self.uses;
        self.uses += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hashes_used_last_stay() {
        let hash = |n: usize| {
            let mut h = [0; 32];
            h[..8].copy_from_slice(&n.to_le_bytes());
            h
        };
        let mut kept = OversizedTriggers::default();
        for n in 0..2000 {
            kept.insert(hash(n));
        }
        assert_eq!(kept.last_use.len(), 2000);
        assert!(kept.contains(&hash(0)));
        kept.insert(hash(5));
        kept.insert(hash(2000));
        assert_eq!(kept.last_use.len(), 1000);
        for n in [0, 5, 1003, 2000] {
            assert!(kept.contains(&hash(n)), "{n}");
        }
        for n in [1, 1002, 2001] {
            assert!(!kept.contains(&hash(n)), "{n}");
        }
    }
}
