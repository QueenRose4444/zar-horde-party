//! Battle state-hash cross-check against every remote player (findings B11/B12).
//!
//! Vanilla keeps one local and one remote hash list and checks them pairwise (`sub_1400eae60`),
//! which only works for a single partner. Here every local hash (captured from the outgoing HASH
//! message) is kept for a bounded window, and each remote hash is checked against the local hash of
//! the same tick whichever arrives first. Both sides are bounded, so nothing grows during a battle.

use std::collections::VecDeque;

/// Local hashes kept (one per 30 ticks: 256 entries cover about two minutes at 60 ticks/s).
pub const LOCAL_WINDOW: usize = 256;
/// Remote hashes waiting for the local hash of their tick, across all peers.
pub const PENDING_LIMIT: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mismatch {
    pub tick: i64,
    pub player: u8,
    pub local: u64,
    pub remote: u64,
}

#[derive(Debug, Default)]
pub struct HashBook {
    local: VecDeque<(i64, u64)>,
    pending: VecDeque<(i64, u8, u64)>,
    /// Remote hashes that matched.
    pub matched: u64,
    /// Remote hashes dropped because their tick was older than the local window.
    pub unverifiable: u64,
}

impl HashBook {
    pub fn clear(&mut self) {
        self.local.clear();
        self.pending.clear();
        self.matched = 0;
        self.unverifiable = 0;
    }

    fn local_hash(&self, tick: i64) -> Option<u64> {
        self.local.iter().rev().find(|&&(t, _)| t == tick).map(|&(_, h)| h)
    }

    /// Record the local hash for `tick`; returns mismatches with remote hashes that were waiting.
    pub fn push_local(&mut self, tick: i64, hash: u64) -> Vec<Mismatch> {
        if self.local.len() >= LOCAL_WINDOW {
            self.local.pop_front();
        }
        self.local.push_back((tick, hash));
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.pending.len() {
            let (t, p, h) = self.pending[i];
            if t == tick {
                if h == hash {
                    self.matched += 1;
                } else {
                    out.push(Mismatch { tick, player: p, local: hash, remote: h });
                }
                self.pending.remove(i);
            } else {
                i += 1;
            }
        }
        out
    }

    /// Check (or park) a remote hash. Returns a mismatch when the local hash of that tick differs.
    pub fn push_remote(&mut self, tick: i64, player: u8, hash: u64) -> Option<Mismatch> {
        if let Some(local) = self.local_hash(tick) {
            if local == hash {
                self.matched += 1;
                return None;
            }
            return Some(Mismatch { tick, player, local, remote: hash });
        }
        if self.local.len() >= LOCAL_WINDOW && self.local.front().is_some_and(|&(t, _)| tick < t) {
            self.unverifiable += 1;
            return None;
        }
        if self.pending.len() >= PENDING_LIMIT {
            self.pending.pop_front();
            self.unverifiable += 1;
        }
        self.pending.push_back((tick, player, hash));
        None
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_after_local_and_before_local() {
        let mut b = HashBook::default();
        assert!(b.push_local(30, 0xAA).is_empty());
        assert_eq!(b.push_remote(30, 2, 0xAA), None); // late remote, same hash
        assert_eq!(b.push_remote(60, 3, 0xBB), None); // early remote, parked
        assert_eq!(b.pending_len(), 1);
        assert!(b.push_local(60, 0xBB).is_empty());
        assert_eq!(b.pending_len(), 0);
        assert_eq!(b.matched, 2);
    }

    #[test]
    fn mismatch_both_orders() {
        let mut b = HashBook::default();
        b.push_local(30, 1);
        assert_eq!(
            b.push_remote(30, 2, 9),
            Some(Mismatch { tick: 30, player: 2, local: 1, remote: 9 })
        );
        assert_eq!(b.push_remote(60, 3, 7), None);
        let m = b.push_local(60, 8);
        assert_eq!(m, vec![Mismatch { tick: 60, player: 3, local: 8, remote: 7 }]);
    }

    #[test]
    fn bounded() {
        let mut b = HashBook::default();
        for t in 0..(LOCAL_WINDOW as i64 * 3) {
            b.push_local(t * 30, t as u64);
        }
        for t in 0..(PENDING_LIMIT as i64 * 3) {
            b.push_remote(1_000_000 + t, 1, 0);
        }
        assert!(b.local.len() <= LOCAL_WINDOW);
        assert!(b.pending_len() <= PENDING_LIMIT);
        // A remote hash older than the whole local window cannot be checked and is not parked.
        let before = b.pending_len();
        assert_eq!(b.push_remote(-5, 1, 0), None);
        assert_eq!(b.pending_len(), before);
    }
}
