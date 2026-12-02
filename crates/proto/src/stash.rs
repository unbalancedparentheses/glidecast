//! The picture cache per workspace (`feature::STASH`, docs/protocol.md): what each side
//! keeps of the workspaces left, under niri's workspace ids. Both sides apply the same
//! [`crate::wire::Msg::TileStash`] messages in the same order to a [`Stashes`], so they
//! keep (and drop) the same ones without saying so.

/// How many workspaces are kept at most (each is a desktop-sized copy of the tiles: 29 MB
/// at 5120×1440, on each side).
pub const MAX: usize = 8;

/// The workspaces put away, least recently put away first.
pub struct Stashes<T> {
    kept: Vec<(u64, T)>,
}

impl<T> Default for Stashes<T> {
    fn default() -> Self {
        Stashes { kept: Vec::new() }
    }
}

impl<T> Stashes<T> {
    /// Whether workspace `id` is put away.
    pub fn has(&self, id: u64) -> bool {
        id != 0 && self.kept.iter().any(|(k, _)| *k == id)
    }

    /// Put `id`'s tiles away (replacing what was kept for it). The one put away longest ago
    /// goes when there are more than [`MAX`]: returned, to free.
    pub fn save(&mut self, id: u64, t: T) -> Option<T> {
        if id == 0 {
            return Some(t);
        }
        self.kept.retain(|(k, _)| *k != id);
        self.kept.push((id, t));
        (self.kept.len() > MAX).then(|| self.kept.remove(0).1)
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
        let mut s = Stashes::default();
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
