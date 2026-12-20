//! Snapshots and the visibility rule (access layer design §6.6).
//!
//! One rule decides every row version and every index entry; engines and
//! index code call it, nothing else interprets a version word. A word is
//! resolved through the [`VisibilitySource`] — never by its own shape alone —
//! because stamps stay `uncommitted(xid)` until the background stamper
//! rewrites them after commit (D-1): the status table is the truth.

use cascade_types::{Hlc, TxnId, VersionWord};

/// What a version word resolves to for one snapshot (word-level).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    /// The word's transaction is over and its effect is at or below `read_ts`.
    Visible,
    /// The transaction committed, but above this snapshot's `read_ts`.
    CommittedAfterSnapshot {
        /// The commit timestamp above this snapshot's `read_ts`.
        commit_ts: Hlc,
    },
    /// Another transaction is still in flight.
    InProgress {
        /// The holder's top-level transaction id.
        holder: TxnId,
    },
    /// Rolled back — the word has no effect for anyone.
    Aborted,
}

/// Row-level result: is the row born, and is it deleted?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowVisibility {
    /// Born and not deleted: the visible version.
    Live,
    /// The creator is not visible to this snapshot.
    NotBornYet,
    /// Born, but deleted by a transaction visible to this snapshot.
    /// `own` is true when the reader's own transaction did the delete.
    Deleted {
        /// `true` when the reader's own transaction deleted the row.
        own: bool,
    },
}

/// A transaction's resolved status: in-flight (under its top), committed at a
/// timestamp, or aborted. Sub-transaction ids resolve through their top, with
/// a per-sub rolled-back flag winning first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxnStatus {
    /// In flight; `top` is the top-level transaction the id belongs to.
    InProgress {
        /// The top-level transaction the id belongs to.
        top: TxnId,
    },
    /// Committed at `ts`.
    Committed {
        /// The commit timestamp.
        ts: Hlc,
    },
    /// Aborted — a rolled-back transaction or a sub-id rolled to a savepoint.
    Aborted,
}

/// The reader's own transaction, as one statement sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnView {
    /// The reader's top-level transaction id.
    pub top: TxnId,
    /// The statement horizon: the next transaction id at the moment the
    /// statement began. Own words at or above it were written by this
    /// statement (or a later one) and are invisible to it; words below it
    /// are earlier statements' writes and are visible.
    pub horizon: TxnId,
}

/// One snapshot: a read timestamp plus, for a writing transaction, the
/// reader's own view. `Copy` — snapshots are passed around freely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    /// The read timestamp everything is compared against.
    pub read_ts: Hlc,
    /// The reader's own transaction, when it is a writing transaction.
    pub own: Option<OwnView>,
}

/// Resolution of an id's status. Injected (A8): engines name this trait,
/// never the transaction layer's concrete state.
pub trait VisibilitySource: Send + Sync {
    /// The status of one transaction id. Sub-ids resolve through their top;
    /// a rolled-back sub reports [`TxnStatus::Aborted`] regardless of its
    /// top. Pure, total, and never blocks. An unknown id reports `Aborted`.
    fn status(&self, xid: TxnId) -> TxnStatus;
}

impl Snapshot {
    /// The word-level visibility of one version word.
    ///
    /// A zero (empty) word reports [`Visibility::Aborted`]: it is never a
    /// valid creator, and refusing it here keeps engines free to treat the
    /// row as absent without their own zero checks.
    pub fn visible(&self, word: VersionWord, src: &dyn VisibilitySource) -> Visibility {
        if word.is_empty() {
            return Visibility::Aborted;
        }
        if !word.is_uncommitted() {
            // Already stamped with its commit timestamp.
            let ts = word.commit_ts();
            return self.vs_ts(ts);
        }
        // Stamped uncommitted: the status table is the truth.
        let xid = word.xid();
        match src.status(xid) {
            TxnStatus::Aborted => Visibility::Aborted,
            TxnStatus::Committed { ts } => self.vs_ts(ts),
            TxnStatus::InProgress { top } => {
                if self.is_own(top) && self.own_below_horizon(xid) {
                    Visibility::Visible
                } else {
                    Visibility::InProgress { holder: top }
                }
            }
        }
    }

    /// The row-level verdict for a creator word and its optional deleter.
    pub fn row_visible(
        &self,
        creator: VersionWord,
        deleter: Option<VersionWord>,
        src: &dyn VisibilitySource,
    ) -> RowVisibility {
        match self.visible(creator, src) {
            // Committed after the snapshot also means "not born yet" at row
            // level: the row's birth is above read_ts.
            Visibility::Visible => {}
            _ => return RowVisibility::NotBornYet,
        }
        let Some(d) = deleter else {
            return RowVisibility::Live;
        };
        if d.is_empty() {
            return RowVisibility::Live;
        }
        match self.deleter_outcome(d, src) {
            Some(own) => RowVisibility::Deleted { own },
            None => RowVisibility::Live,
        }
    }

    /// A committed timestamp against `read_ts`.
    fn vs_ts(&self, ts: Hlc) -> Visibility {
        if ts <= self.read_ts {
            Visibility::Visible
        } else {
            Visibility::CommittedAfterSnapshot { commit_ts: ts }
        }
    }

    /// The deleter word's outcome: `Some(own)` = deleted (by own or another),
    /// `None` = still live. Follows the deleter truth table.
    fn deleter_outcome(&self, d: VersionWord, src: &dyn VisibilitySource) -> Option<bool> {
        if !d.is_uncommitted() {
            let ts = d.commit_ts();
            return (ts <= self.read_ts).then_some(false);
        }
        let xid = d.xid();
        match src.status(xid) {
            TxnStatus::Aborted => None, // delete rolled back: live
            TxnStatus::Committed { ts } => {
                if ts <= self.read_ts {
                    Some(false)
                } else {
                    None
                }
            }
            TxnStatus::InProgress { top } => {
                if self.is_own(top) && self.own_below_horizon(xid) {
                    Some(true) // an earlier statement of our own txn deleted it
                } else {
                    None // our own current statement's delete, or another's: live
                }
            }
        }
    }

    fn is_own(&self, top: TxnId) -> bool {
        self.own.is_some_and(|o| o.top == top)
    }

    fn own_below_horizon(&self, xid: TxnId) -> bool {
        match self.own {
            Some(o) => xid < o.horizon,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A scripted status source: a fixed map, for the truth-table tests.
    struct FakeStatus(HashMap<TxnId, TxnStatus>);
    impl VisibilitySource for FakeStatus {
        fn status(&self, xid: TxnId) -> TxnStatus {
            self.0.get(&xid).copied().unwrap_or(TxnStatus::Aborted)
        }
    }

    fn u(x: u64) -> VersionWord {
        VersionWord::uncommitted(TxnId(x))
    }
    fn c(ts: u64) -> VersionWord {
        VersionWord::committed(Hlc(ts))
    }
    fn snap(read_ts: u64, top: Option<u64>, horizon: u64) -> Snapshot {
        Snapshot {
            read_ts: Hlc(read_ts),
            own: top.map(|t| OwnView { top: TxnId(t), horizon: TxnId(horizon) }),
        }
    }

    // ---- TX-1: the creator truth table (7 rows) ----

    #[test]
    fn tx1_1_zero_creator_never_born() {
        let s = snap(100, Some(1), 5);
        assert_eq!(s.visible(VersionWord::EMPTY, &FakeStatus(HashMap::new())), Visibility::Aborted);
        assert_eq!(
            s.row_visible(VersionWord::EMPTY, None, &FakeStatus(HashMap::new())),
            RowVisibility::NotBornYet
        );
    }

    #[test]
    fn tx1_2_own_aborted_sub_not_born() {
        // Own word (top 1), sub 2, rolled back to a savepoint.
        let mut m = HashMap::new();
        m.insert(TxnId(2), TxnStatus::Aborted);
        let s = snap(100, Some(1), 5);
        assert_eq!(s.visible(u(2), &FakeStatus(m)), Visibility::Aborted);
    }

    #[test]
    fn tx1_3_own_at_or_above_horizon_not_born() {
        // Own sub 5 written by this statement (horizon 5): invisible to it.
        let mut m = HashMap::new();
        m.insert(TxnId(5), TxnStatus::InProgress { top: TxnId(1) });
        let s = snap(100, Some(1), 5);
        assert_eq!(
            s.visible(u(5), &FakeStatus(m.clone())),
            Visibility::InProgress { holder: TxnId(1) }
        );
        // A later statement's id (7 > 5) likewise.
        m.insert(TxnId(7), TxnStatus::InProgress { top: TxnId(1) });
        assert_eq!(s.visible(u(7), &FakeStatus(m)), Visibility::InProgress { holder: TxnId(1) });
    }

    #[test]
    fn tx1_4_own_below_horizon_born() {
        // An earlier statement of our own txn (4 < horizon 5): visible.
        let mut m = HashMap::new();
        m.insert(TxnId(4), TxnStatus::InProgress { top: TxnId(1) });
        let s = snap(100, Some(1), 5);
        assert_eq!(s.visible(u(4), &FakeStatus(m)), Visibility::Visible);
    }

    #[test]
    fn tx1_5_other_in_progress_or_aborted_not_born() {
        let mut m = HashMap::new();
        m.insert(TxnId(9), TxnStatus::InProgress { top: TxnId(8) });
        m.insert(TxnId(10), TxnStatus::Aborted);
        let s = snap(100, None, 0);
        assert_eq!(
            s.visible(u(9), &FakeStatus(m.clone())),
            Visibility::InProgress { holder: TxnId(8) }
        );
        assert_eq!(s.visible(u(10), &FakeStatus(m)), Visibility::Aborted);
    }

    #[test]
    fn tx1_6_other_committed_above_and_below_read_ts() {
        let mut m = HashMap::new();
        m.insert(TxnId(9), TxnStatus::Committed { ts: Hlc(50) });
        m.insert(TxnId(11), TxnStatus::Committed { ts: Hlc(150) });
        let s = snap(100, None, 0);
        assert_eq!(s.visible(u(9), &FakeStatus(m.clone())), Visibility::Visible);
        assert_eq!(
            s.visible(u(11), &FakeStatus(m)),
            Visibility::CommittedAfterSnapshot { commit_ts: Hlc(150) }
        );
    }

    #[test]
    fn tx1_7_committed_word_above_and_below_read_ts() {
        let s = snap(100, None, 0);
        assert_eq!(s.visible(c(50), &FakeStatus(HashMap::new())), Visibility::Visible);
        assert_eq!(
            s.visible(c(150), &FakeStatus(HashMap::new())),
            Visibility::CommittedAfterSnapshot { commit_ts: Hlc(150) }
        );
    }

    // ---- TX-1: the deleter truth table (6 rows) ----

    #[test]
    fn tx1_d1_zero_deleter_live() {
        let s = snap(100, None, 0);
        assert_eq!(s.row_visible(c(50), None, &FakeStatus(HashMap::new())), RowVisibility::Live);
        assert_eq!(
            s.row_visible(c(50), Some(VersionWord::EMPTY), &FakeStatus(HashMap::new())),
            RowVisibility::Live
        );
    }

    #[test]
    fn tx1_d2_own_aborted_or_above_horizon_live() {
        // Own delete rolled back, or made by this statement: live either way.
        let mut m = HashMap::new();
        m.insert(TxnId(2), TxnStatus::Aborted);
        m.insert(TxnId(5), TxnStatus::InProgress { top: TxnId(1) });
        let s = snap(100, Some(1), 5);
        assert_eq!(s.row_visible(c(1), Some(u(2)), &FakeStatus(m.clone())), RowVisibility::Live);
        assert_eq!(s.row_visible(c(1), Some(u(5)), &FakeStatus(m)), RowVisibility::Live);
    }

    #[test]
    fn tx1_d3_own_below_horizon_deleted_own() {
        let mut m = HashMap::new();
        m.insert(TxnId(4), TxnStatus::InProgress { top: TxnId(1) });
        let s = snap(100, Some(1), 5);
        assert_eq!(
            s.row_visible(c(1), Some(u(4)), &FakeStatus(m)),
            RowVisibility::Deleted { own: true }
        );
    }

    #[test]
    fn tx1_d4_other_in_progress_or_aborted_live() {
        let mut m = HashMap::new();
        m.insert(TxnId(9), TxnStatus::InProgress { top: TxnId(8) });
        m.insert(TxnId(10), TxnStatus::Aborted);
        let s = snap(100, None, 0);
        assert_eq!(s.row_visible(c(1), Some(u(9)), &FakeStatus(m.clone())), RowVisibility::Live);
        assert_eq!(s.row_visible(c(1), Some(u(10)), &FakeStatus(m)), RowVisibility::Live);
    }

    #[test]
    fn tx1_d5_other_committed_deleter_per_ts() {
        let mut m = HashMap::new();
        m.insert(TxnId(9), TxnStatus::Committed { ts: Hlc(50) });
        m.insert(TxnId(11), TxnStatus::Committed { ts: Hlc(150) });
        let s = snap(100, None, 0);
        assert_eq!(
            s.row_visible(c(1), Some(u(9)), &FakeStatus(m.clone())),
            RowVisibility::Deleted { own: false }
        );
        assert_eq!(
            s.row_visible(c(1), Some(u(11)), &FakeStatus(m)),
            RowVisibility::Live
        );
    }

    #[test]
    fn tx1_d6_committed_deleter_word_per_ts() {
        let s = snap(100, None, 0);
        assert_eq!(
            s.row_visible(c(1), Some(c(50)), &FakeStatus(HashMap::new())),
            RowVisibility::Deleted { own: false }
        );
        assert_eq!(s.row_visible(c(1), Some(c(150)), &FakeStatus(HashMap::new())), RowVisibility::Live);
    }

    #[test]
    fn tx1_not_born_wins_over_deleter() {
        // A row deleted by a committed transaction, but created by one still
        // in flight: not born — the deleter is never consulted.
        let mut m = HashMap::new();
        m.insert(TxnId(9), TxnStatus::InProgress { top: TxnId(8) });
        let s = snap(100, None, 0);
        assert_eq!(
            s.row_visible(u(9), Some(c(50)), &FakeStatus(m)),
            RowVisibility::NotBornYet
        );
    }
}
