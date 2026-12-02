//! The picture cache per workspace (`feature::STASH`, docs/protocol.md): what each side
//! keeps of the workspaces left, under niri's workspace ids. Both sides apply the same
//! [`crate::wire::Msg::TileStash`] messages in the same order to a [`Stashes`], so they
//! keep (and drop) the same ones without saying so.

/// How many workspaces are kept at most.
pub const MAX: usize = 8;
/// The most their copies take, on each side: each is a desktop-sized copy of the tiles (29
/// MB at 5120×1440: 4 kept; 8 at 1920×1080).
pub const BUDGET: u64 = 128 << 20;

/// How many workspaces a desktop of `width` × `height` keeps (both sides work it out alike).
pub fn max_for(width: u32, height: u32) -> usize {
    let one = u64::from(width) * u64::from(height) * 4;
    (BUDGET / one.max(1)).clamp(1, MAX as u64) as usize
}

/// The workspaces put away, least recently put away first.
pub struct Stashes<T> {
    kept: Vec<(u64, T)>,
    max: usize,
}

impl<T> Stashes<T> {
    /// At most `max` kept ([`max_for`]).
    pub fn new(max: usize) -> Self {
        Stashes {
            kept: Vec::new(),
            max: max.max(1),
        }
    }

    /// Whether workspace `id` is put away.
    pub fn has(&self, id: u64) -> bool {
        id != 0 && self.kept.iter().any(|(k, _)| *k == id)
    }

    /// Put `id`'s tiles away (replacing what was kept for it). The one put away longest ago
    /// goes when there are more than its most: returned, to free.
    pub fn save(&mut self, id: u64, t: T) -> Option<T> {
        if id == 0 {
            return Some(t);
        }
        self.kept.retain(|(k, _)| *k != id);
        self.kept.push((id, t));
        (self.kept.len() > self.max).then(|| self.kept.remove(0).1)
    }

    /// Take `id`'s tiles out (they are the live ones now; kept no longer).
    pub fn load(&mut self, id: u64) -> Option<T> {
        let at = self.kept.iter().position(|(k, _)| *k == id)?;
        Some(self.kept.remove(at).1)
    }

    pub fn len(&self) -> usize {
        self.kept.len()
    }

    pub fn is_empty(&self) -> bool {
        self.kept.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_last_ones_put_away() {
        assert_eq!(max_for(5120, 1440), 4);
        assert_eq!(max_for(1920, 1080), 8);
        assert_eq!(max_for(16384, 16384), 1);
        let mut s = Stashes::new(MAX);
        for id in 1..=MAX as u64 {
            assert!(s.save(id, id * 10).is_none());
        }
        // Again for 1: it is now the newest; 2 goes when one more comes.
        assert!(s.save(1, 11).is_none());
        assert_eq!(s.save(100, 1000), Some(20));
        assert!(!s.has(2));
        assert_eq!(s.load(1), Some(11));
        assert!(!s.has(1));
        assert_eq!(s.load(1), None);
        assert_eq!(s.save(0, 5), Some(5));
        assert!(!s.has(0));
    }
}
