//! Row-level diffs of the session list, so a push channel can ship the rows
//! that changed instead of the whole list.
//!
//! The list is rebuilt by a full source rescan on every change and used to be
//! pushed whole each time: ~1.7MB of JSON for ~1,150 rows on a busy box
//! (measured 2026-10-03), when a typical tick touches one or two rows.
//! [`DeltaTracker`] keeps a per-id content hash of the last list it framed and
//! turns the next list into a [`SessionsFrame::Delta`] against it.
//!
//! Frames are sequence-numbered so a consumer can tell when it missed one: a
//! delta applies only on top of the state named by its `base_seq`. A consumer
//! whose own seq differs must refetch a full frame
//! ([`DeltaTracker::snapshot`]) rather than apply it.
//!
//! The mobile relay diffs its slimmed snapshot with the same helpers
//! ([`per_id_hashes`], [`diff_snapshot`], [`snapshot_hash`]).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One push of the session list: the whole list, or the rows that changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SessionsFrame {
    /// The whole list, in display order. Replaces whatever the consumer held.
    #[serde(rename_all = "camelCase")]
    Full { seq: u64, sessions: Vec<Value> },
    /// Changes on top of the state the frame numbered `base_seq` produced.
    #[serde(rename_all = "camelCase")]
    Delta {
        seq: u64,
        base_seq: u64,
        /// New rows and rows whose content changed, whole.
        upsert: Vec<Value>,
        /// Ids no longer in the list.
        remove: Vec<String>,
        /// The full id order, present only when it differs from the previous
        /// frame's. Absent means: keep the existing rows where they are and
        /// append new ones at the end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        order: Option<Vec<String>>,
    },
}

impl SessionsFrame {
    pub fn seq(&self) -> u64 {
        match self {
            SessionsFrame::Full { seq, .. } | SessionsFrame::Delta { seq, .. } => *seq,
        }
    }
}

/// Turns successive session lists into frames. Not thread-safe on its own;
/// callers that emit from several threads hold it behind one mutex and emit
/// while holding it, so frames leave in seq order.
///
/// Two ways in: [`frame`](Self::frame) takes the whole list and hashes every
/// row; [`frame_partial`](Self::frame_partial) takes the id order plus just
/// the rows that may have changed, so a round that touched two rows of 1,500
/// serializes and hashes two rows.
#[derive(Debug, Default)]
pub struct DeltaTracker {
    seq: u64,
    /// False until the first frame, and after [`reset`](Self::reset): the
    /// next frame is then a full one.
    seeded: bool,
    /// id → (content hash, row) of the last list framed, kept so
    /// [`snapshot`](Self::snapshot) can answer a resync without a rescan.
    rows: BTreeMap<String, (u64, Value)>,
    order: Vec<String>,
    /// One entry per frame since the oldest one still answerable, newest last:
    /// the seq the frame was based on, the ids it upserted or removed, and —
    /// when the frame changed it — the id order as of that base. [`delta_since`](Self::delta_since) unions the
    /// changed ids from a base onwards, so a poller a few frames behind gets one
    /// delta instead of the whole list — without a per-frame copy of every hash.
    history: VecDeque<HistoryEntry>,
}

#[derive(Debug)]
struct HistoryEntry {
    base_seq: u64,
    changed: Vec<String>,
    /// The order before this frame, when this frame changed it.
    base_order: Option<Vec<String>>,
}

/// How many past frames [`DeltaTracker`] keeps for
/// [`DeltaTracker::delta_since`]. A poller every 3s against a list that
/// reframes about as often is rarely more than one or two behind.
const DELTA_HISTORY: usize = 16;

impl DeltaTracker {
    /// `const` so a process-wide tracker can live in a `static Mutex`.
    pub const fn new() -> Self {
        Self {
            seq: 0,
            seeded: false,
            rows: BTreeMap::new(),
            order: Vec::new(),
            history: VecDeque::new(),
        }
    }

    /// Has a list been framed since construction or the last
    /// [`reset`](Self::reset)? [`frame_partial`](Self::frame_partial) needs one.
    pub fn is_seeded(&self) -> bool {
        self.seeded
    }

    /// Frame `sessions` (a JSON array of session objects, in display order).
    /// `None` when nothing changed since the last frame — no seq is consumed.
    pub fn frame(&mut self, sessions: &[Value]) -> Option<SessionsFrame> {
        let order = ids_of(sessions);
        if !self.seeded {
            return Some(self.seed(sessions, order));
        }
        let present: HashSet<&str> = order.iter().map(String::as_str).collect();
        let removed: Vec<String> = self
            .rows
            .keys()
            .filter(|id| !present.contains(id.as_str()))
            .cloned()
            .collect();
        self.apply(order, sessions.iter().cloned(), removed)
    }

    /// Frame a list given as its full id order (display order) plus every row
    /// that may have changed since the last frame. Rows not in `candidates` are
    /// taken to be unchanged; ids missing from `order` are removed. A candidate
    /// whose content hashes the same as before is not resent.
    ///
    /// `None` when nothing changed. Must not be called before the tracker is
    /// [seeded](Self::is_seeded) — the caller frames the whole list first.
    pub fn frame_partial(
        &mut self,
        order: Vec<String>,
        candidates: Vec<Value>,
    ) -> Option<SessionsFrame> {
        debug_assert!(self.seeded, "frame_partial before a full frame");
        let present: HashSet<&str> = order.iter().map(String::as_str).collect();
        let removed: Vec<String> = self
            .rows
            .keys()
            .filter(|id| !present.contains(id.as_str()))
            .cloned()
            .collect();
        drop(present);
        self.apply(order, candidates.into_iter(), removed)
    }

    fn apply(
        &mut self,
        order: Vec<String>,
        candidates: impl Iterator<Item = Value>,
        removed: Vec<String>,
    ) -> Option<SessionsFrame> {
        let mut upsert = Vec::new();
        let mut changed: Vec<String> = Vec::new();
        for row in candidates {
            let Some(id) = row.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let h = snapshot_hash(&row);
            if self.rows.get(&id).map(|(old, _)| *old) == Some(h) {
                continue;
            }
            upsert.push(row.clone());
            self.rows.insert(id.clone(), (h, row));
            changed.push(id);
        }
        for id in &removed {
            self.rows.remove(id);
        }
        let order_changed = order != self.order;
        if upsert.is_empty() && removed.is_empty() && !order_changed {
            return None;
        }
        let base_seq = self.seq;
        self.seq += 1;
        changed.extend(removed.iter().cloned());
        let base_order = order_changed.then(|| std::mem::replace(&mut self.order, order));
        self.history.push_back(HistoryEntry {
            base_seq,
            changed,
            base_order,
        });
        if self.history.len() > DELTA_HISTORY {
            self.history.pop_front();
        }
        Some(SessionsFrame::Delta {
            seq: self.seq,
            base_seq,
            upsert,
            remove: removed,
            order: order_changed.then(|| self.order.clone()),
        })
    }

    /// The rows of the last list framed, in display order.
    pub fn rows(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter_map(|id| self.rows.get(id).map(|(_, v)| v.clone()))
            .collect()
    }

    /// The last list framed as `(id, content hash, row)`, in display order,
    /// borrowed — what `mobile_relay::publish_session_rows` mirrors.
    pub fn iter_rows(&self) -> impl Iterator<Item = (&str, u64, &Value)> + '_ {
        self.order.iter().filter_map(|id| {
            self.rows
                .get_key_value(id)
                .map(|(k, (h, v))| (k.as_str(), *h, v))
        })
    }

    /// A full frame of the last list framed, under the current seq. What a
    /// consumer that fell out of step fetches; consumes no seq, so deltas
    /// already in flight still apply on top of it.
    pub fn snapshot(&self) -> SessionsFrame {
        SessionsFrame::Full {
            seq: self.seq,
            sessions: self.rows(),
        }
    }

    /// One delta from the state framed as `base` to the current list, when
    /// `base` is a past seq still in the history. `None` means the caller
    /// should send [`snapshot`](Self::snapshot) instead (unknown or too old
    /// a seq, or `base` already current).
    pub fn delta_since(&self, base: u64) -> Option<SessionsFrame> {
        let start = self.history.iter().position(|e| e.base_seq == base)?;
        // The order at `base` is the one the first order-changing frame since
        // then replaced; no such frame means it is still the current one.
        let base_order = self
            .history
            .iter()
            .skip(start)
            .find_map(|e| e.base_order.as_ref())
            .unwrap_or(&self.order);
        let mut ids: HashSet<&str> = HashSet::new();
        for e in self.history.iter().skip(start) {
            ids.extend(e.changed.iter().map(String::as_str));
        }
        // Current order keeps the upserts in list order, as a full diff would.
        let upsert = self
            .order
            .iter()
            .filter(|id| ids.contains(id.as_str()))
            .filter_map(|id| self.rows.get(id).map(|(_, v)| v.clone()))
            .collect();
        // Only ids the base state had: one added and dropped again since then
        // is news to nobody.
        let base_ids: HashSet<&str> = base_order.iter().map(String::as_str).collect();
        let mut remove: Vec<String> = ids
            .iter()
            .filter(|id| !self.rows.contains_key(**id) && base_ids.contains(**id))
            .map(|id| id.to_string())
            .collect();
        remove.sort();
        Some(SessionsFrame::Delta {
            seq: self.seq,
            base_seq: base,
            upsert,
            remove,
            order: (*base_order != self.order).then(|| self.order.clone()),
        })
    }

    /// Make the next [`frame`](Self::frame) a full one.
    pub fn reset(&mut self) {
        self.seeded = false;
    }

    fn seed(&mut self, sessions: &[Value], order: Vec<String>) -> SessionsFrame {
        self.seq += 1;
        self.seeded = true;
        self.rows = sessions
            .iter()
            .filter_map(|s| Some((s.get("id")?.as_str()?.to_string(), (snapshot_hash(s), s.clone()))))
            .collect();
        self.order = order;
        self.history.clear();
        SessionsFrame::Full {
            seq: self.seq,
            sessions: sessions.to_vec(),
        }
    }
}

fn ids_of(rows: &[Value]) -> Vec<String> {
    rows.iter()
        .filter_map(|s| s.get("id").and_then(Value::as_str).map(str::to_string))
        .collect()
}

fn hashes_of(rows: &[Value]) -> HashMap<String, u64> {
    rows.iter()
        .filter_map(|s| Some((s.get("id")?.as_str()?.to_string(), snapshot_hash(s))))
        .collect()
}

fn diff_rows(prev: &HashMap<String, u64>, rows: &[Value]) -> (Vec<Value>, Vec<String>) {
    let mut upsert = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for s in rows {
        let Some(id) = s.get("id").and_then(Value::as_str) else {
            continue;
        };
        seen.insert(id);
        if prev.get(id) != Some(&snapshot_hash(s)) {
            upsert.push(s.clone());
        }
    }
    let remove = prev
        .keys()
        .filter(|id| !seen.contains(id.as_str()))
        .cloned()
        .collect();
    (upsert, remove)
}

/// Per-`id` hash of each session object in a JSON array. Sessions without a
/// string `id` are skipped (they can't be keyed).
pub(crate) fn per_id_hashes(list: &Value) -> HashMap<String, u64> {
    list.as_array().map(|a| hashes_of(a)).unwrap_or_default()
}

/// Diff a JSON array of sessions against a baseline, keyed by `id`. Returns
/// `(upsert, remove)`: every new or changed row whole, and every baseline id
/// the list no longer has. `upsert` keeps the list's order.
pub(crate) fn diff_snapshot(prev: &HashMap<String, u64>, list: &Value) -> (Vec<Value>, Vec<String>) {
    match list.as_array() {
        Some(a) => diff_rows(prev, a),
        None => (Vec::new(), prev.keys().cloned().collect()),
    }
}

/// Content hash of one JSON value. Never 0, which callers use as "nothing sent
/// yet".
pub(crate) fn snapshot_hash(v: &Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.to_string().hash(&mut h);
    h.finish() | 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rows(v: Value) -> Vec<Value> {
        v.as_array().unwrap().clone()
    }

    #[test]
    fn delta_since_spans_several_frames_in_one_delta() {
        let mut t = DeltaTracker::new();
        t.frame(&rows(json!([{"id":"a","n":1},{"id":"b","n":1},{"id":"c","n":1}])));
        let base = t.snapshot().seq();
        t.frame(&rows(json!([{"id":"a","n":2},{"id":"b","n":1},{"id":"c","n":1}])));
        t.frame(&rows(json!([{"id":"a","n":2},{"id":"b","n":1},{"id":"d","n":1}])));
        let Some(SessionsFrame::Delta { seq, base_seq, upsert, remove, order }) = t.delta_since(base)
        else {
            panic!("expected a delta");
        };
        assert_eq!((seq, base_seq), (t.snapshot().seq(), base));
        let ids: Vec<&str> = upsert.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["a", "d"]);
        assert_eq!(remove, ["c"]);
        assert_eq!(order.unwrap(), ["a", "b", "d"]);
        // The current seq and unknown seqs fall back to a full snapshot.
        assert!(t.delta_since(t.snapshot().seq()).is_none());
        assert!(t.delta_since(999).is_none());
    }

    #[test]
    fn delta_since_forgets_baselines_past_the_history_cap() {
        let mut t = DeltaTracker::new();
        t.frame(&rows(json!([{"id":"a","n":0}])));
        let first = t.snapshot().seq();
        for n in 1..=(DELTA_HISTORY as i64 + 1) {
            t.frame(&rows(json!([{"id":"a","n":n}])));
        }
        assert!(t.delta_since(first).is_none());
        assert!(t.delta_since(t.snapshot().seq() - 1).is_some());
    }

    #[test]
    fn first_frame_is_full_and_numbered_one() {
        let mut t = DeltaTracker::new();
        let list = rows(json!([{"id": "a"}, {"id": "b"}]));
        let f = t.frame(&list).unwrap();
        assert_eq!(f, SessionsFrame::Full { seq: 1, sessions: list });
    }

    #[test]
    fn unchanged_list_yields_no_frame_and_keeps_seq() {
        let mut t = DeltaTracker::new();
        let list = rows(json!([{"id": "a", "x": 1}]));
        t.frame(&list);
        assert!(t.frame(&list).is_none());
        assert_eq!(t.snapshot().seq(), 1);
    }

    #[test]
    fn delta_carries_changed_new_and_removed_rows_without_order_when_order_kept() {
        let mut t = DeltaTracker::new();
        t.frame(&rows(json!([{"id": "a", "x": 1}, {"id": "b", "x": 1}, {"id": "c"}])));
        let f = t
            .frame(&rows(json!([{"id": "a", "x": 1}, {"id": "b", "x": 2}])))
            .unwrap();
        // Dropping the tail row changes the id order, so `order` ships.
        assert_eq!(
            f,
            SessionsFrame::Delta {
                seq: 2,
                base_seq: 1,
                upsert: vec![json!({"id": "b", "x": 2})],
                remove: vec!["c".into()],
                order: Some(vec!["a".into(), "b".into()]),
            }
        );
        let f = t
            .frame(&rows(json!([{"id": "a", "x": 9}, {"id": "b", "x": 2}])))
            .unwrap();
        assert_eq!(
            f,
            SessionsFrame::Delta {
                seq: 3,
                base_seq: 2,
                upsert: vec![json!({"id": "a", "x": 9})],
                remove: vec![],
                order: None,
            }
        );
    }

    #[test]
    fn reorder_alone_is_a_frame_with_order_and_no_rows() {
        let mut t = DeltaTracker::new();
        t.frame(&rows(json!([{"id": "a"}, {"id": "b"}])));
        let f = t.frame(&rows(json!([{"id": "b"}, {"id": "a"}]))).unwrap();
        assert_eq!(
            f,
            SessionsFrame::Delta {
                seq: 2,
                base_seq: 1,
                upsert: vec![],
                remove: vec![],
                order: Some(vec!["b".into(), "a".into()]),
            }
        );
    }

    #[test]
    fn snapshot_returns_last_list_at_current_seq_and_reset_forces_full() {
        let mut t = DeltaTracker::new();
        t.frame(&rows(json!([{"id": "a"}])));
        let latest = rows(json!([{"id": "a"}, {"id": "b"}]));
        t.frame(&latest);
        assert_eq!(t.snapshot(), SessionsFrame::Full { seq: 2, sessions: latest.clone() });
        t.reset();
        assert_eq!(
            t.frame(&latest),
            Some(SessionsFrame::Full { seq: 3, sessions: latest })
        );
    }

    #[test]
    fn frames_serialize_with_camel_case_tags() {
        let f = SessionsFrame::Delta {
            seq: 2,
            base_seq: 1,
            upsert: vec![],
            remove: vec![],
            order: None,
        };
        assert_eq!(
            serde_json::to_value(&f).unwrap(),
            json!({"kind": "delta", "seq": 2, "baseSeq": 1, "upsert": [], "remove": []})
        );
        let back: SessionsFrame = serde_json::from_value(serde_json::to_value(&f).unwrap()).unwrap();
        assert_eq!(back, f);
    }
}
