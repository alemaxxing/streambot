use crate::status::Board;
use serde::Serialize;
use std::sync::{Arc, Mutex};

/// Who is allowed to push into the fan-out. One of these is active at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Rtmp,
    Browser,
}

struct Inner {
    kind: Option<SourceKind>,
    gen: u64,
}

/// The single active ingest. The first [`SourceSlot::claim`] wins.
pub struct SourceSlot {
    inner: Mutex<Inner>,
}

/// Held by the publisher that won [`SourceSlot::claim`]. Drop frees the slot.
pub struct Claim {
    slot: Arc<SourceSlot>,
    board: Arc<Board>,
    gen: u64,
}

impl SourceSlot {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(Inner { kind: None, gen: 0 }),
        })
    }

    pub fn kind(&self) -> Option<SourceKind> {
        self.lock().kind
    }

    /// `None` when a source is already active. The caller rejects that attempt.
    pub fn claim(self: &Arc<Self>, kind: SourceKind, board: &Arc<Board>) -> Option<Claim> {
        let mut inner = self.lock();
        if inner.kind.is_some() {
            return None;
        }
        inner.gen = inner.gen.wrapping_add(1);
        inner.kind = Some(kind);
        let gen = inner.gen;
        drop(inner);
        board.set_source(Some(kind));
        Some(Claim {
            slot: Arc::clone(self),
            board: Arc::clone(board),
            gen,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|err| err.into_inner())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut inner = self.slot.lock();
        if inner.gen != self.gen {
            return;
        }
        inner.kind = None;
        drop(inner);
        self.board.set_source(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::RelaySwitch;

    #[test]
    fn the_second_claim_loses_until_the_first_drops() {
        let relay = Arc::new(RelaySwitch::new());
        let board = Arc::new(Board::new(Arc::clone(&relay)));
        let slot = SourceSlot::new();
        let first = slot.claim(SourceKind::Rtmp, &board).unwrap();
        assert!(slot.claim(SourceKind::Browser, &board).is_none());
        assert_eq!(slot.kind(), Some(SourceKind::Rtmp));
        drop(first);
        assert_eq!(slot.kind(), None);
        let second = slot.claim(SourceKind::Browser, &board).unwrap();
        assert_eq!(slot.kind(), Some(SourceKind::Browser));
        drop(second);
        assert_eq!(slot.kind(), None);
    }
}
