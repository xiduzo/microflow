//! Flow sync — how the editor keeps a runtime on its flow without sending the
//! whole flow on every edit (ADR-0005).
//!
//! The editor sends a [`FlowSync`]: a **snapshot** (the whole flow) or a
//! **delta** (the nodes and edges added, changed or removed since the version
//! it is based on). Every sync carries the version it brings the runtime to;
//! a delta also names the version it was built against (`base`). A runtime
//! that holds another version refuses the delta with
//! [`FlowSyncError::VersionMismatch`] and changes nothing, and the editor
//! answers with a snapshot. A snapshot is never refused.
//!
//! [`FlowModel`] is the flow a runtime (or a host keeping one for a rebuilt
//! runtime) holds. Applying a delta costs what the delta holds; applying a
//! snapshot diffs it against the held flow. Either way the result is a
//! [`FlowChange`] naming what changed, which is all the runtime reconciles.
//!
//! **Identity.** A node is its `id`. An edge is its `id`, or — for an edge
//! without one — its four endpoints ([`edge_key`]). **Order.** A node or edge
//! that changes keeps its place; a new one goes last; a snapshot sets the
//! order. Edge order is behaviour (fan-out order), so a runtime that followed
//! a chain of deltas holds the edges in the order a snapshot of the same flow
//! would give them.

use crate::flow::{FlowEdge, FlowNode, FlowUpdate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use ts_rs::TS;

/// The text every version-mismatch refusal starts with, on both hosts. The
/// editor reads it as "send the whole flow".
pub const RESYNC_PREFIX: &str = "flow version mismatch";

/// One flow sync from the editor to a runtime.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum FlowSync {
    /// The whole flow, at `version`. Sent on start, after a reload or a
    /// failed send, and whenever the runtime refuses a delta.
    Snapshot {
        #[ts(type = "number")]
        version: u64,
        flow: FlowUpdate,
    },
    /// What changed since `base`.
    Delta(FlowDelta),
}

/// The nodes and edges that changed between two versions of a flow.
///
/// `nodes` and `edges` are added or changed (an upsert by id); `removed_nodes`
/// and `removed_edges` name what left, edges by [`edge_key`]. A node's
/// `position` rides along but is never a change by itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct FlowDelta {
    /// The version this delta was built against.
    #[ts(type = "number")]
    pub base: u64,
    /// The version applying it brings the runtime to.
    #[ts(type = "number")]
    pub version: u64,
    #[serde(default)]
    pub nodes: Vec<FlowNode>,
    #[serde(default)]
    pub removed_nodes: Vec<String>,
    #[serde(default)]
    pub edges: Vec<FlowEdge>,
    #[serde(default)]
    pub removed_edges: Vec<String>,
}

/// Why a sync was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowSyncError {
    /// The delta was built against a version the runtime does not hold.
    VersionMismatch { held: Option<u64>, base: u64 },
}

impl std::error::Error for FlowSyncError {}

impl std::fmt::Display for FlowSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { held: Some(held), base } => write!(
                f,
                "{RESYNC_PREFIX}: the runtime holds version {held}, the update was built on {base}"
            ),
            Self::VersionMismatch { held: None, base } => {
                write!(f, "{RESYNC_PREFIX}: the runtime holds no flow, the update was built on {base}")
            }
        }
    }
}

/// The key an edge is known by: its `id`, or its four endpoints when it has
/// none. The editor computes the same key for `removed_edges`.
#[must_use]
pub fn edge_key(edge: &FlowEdge) -> String {
    edge.id.clone().unwrap_or_else(|| {
        format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            edge.source, edge.source_handle, edge.target, edge.target_handle
        )
    })
}

/// What one applied sync changed in a [`FlowModel`].
#[derive(Debug, Default, Clone)]
pub struct FlowChange {
    /// Nodes that are new, or whose `type` or `data` changed, in the order the
    /// sync named them.
    pub upserted: Vec<String>,
    /// Nodes that left the flow.
    pub removed: Vec<String>,
    /// Edges that left, or were replaced, as they were: `(key, edge)`.
    pub edges_out: Vec<(String, FlowEdge)>,
    /// Keys of the edges that are new, or replaced.
    pub edges_in: Vec<String>,
    /// The edge order was set anew (a snapshot that changed the edges): every
    /// index built from the edges is to be rebuilt.
    pub edges_reset: bool,
}

impl FlowChange {
    /// Nothing changed that a runtime runs on.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.upserted.is_empty()
            && self.removed.is_empty()
            && self.edges_out.is_empty()
            && self.edges_in.is_empty()
            && !self.edges_reset
    }
}

#[derive(Debug, Clone)]
struct Slot<T> {
    order: u64,
    value: T,
}

/// The flow a runtime holds, with its version.
#[derive(Debug, Default, Clone)]
pub struct FlowModel {
    version: Option<u64>,
    nodes: HashMap<String, Slot<FlowNode>>,
    node_order: BTreeMap<u64, String>,
    next_node: u64,
    edges: HashMap<String, Slot<FlowEdge>>,
    edge_order: BTreeMap<u64, String>,
    next_edge: u64,
    /// Node id → keys of the edges with an end at it, whether or not the node
    /// at the other end (or this one) is in the flow.
    incident: HashMap<String, BTreeSet<String>>,
}

impl FlowModel {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The version held; `None` before the first snapshot.
    #[must_use]
    pub fn version(&self) -> Option<u64> {
        self.version
    }

    #[must_use]
    pub fn node(&self, id: &str) -> Option<&FlowNode> {
        self.nodes.get(id).map(|s| &s.value)
    }

    #[must_use]
    pub fn has_node(&self, id: &str) -> bool {
        self.nodes.contains_key(id)
    }

    #[must_use]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Every edge held, live or not.
    #[must_use]
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// The nodes in flow order.
    pub fn nodes(&self) -> impl Iterator<Item = &FlowNode> {
        self.node_order.values().filter_map(|id| self.node(id))
    }

    /// The edge under `key` with its order, when both its ends are in the
    /// flow. An edge to a node that is not (a node deleted while a
    /// collaborator wired it) is held but not live: it never fires.
    #[must_use]
    pub fn live_edge(&self, key: &str) -> Option<(u64, &FlowEdge)> {
        let slot = self.edges.get(key)?;
        let e = &slot.value;
        (self.has_node(&e.source) && self.has_node(&e.target)).then_some((slot.order, &slot.value))
    }

    /// Every live edge with its key and order, in order.
    pub fn live_edges(&self) -> impl Iterator<Item = (&str, u64, &FlowEdge)> {
        self.edge_order
            .values()
            .filter_map(|key| self.live_edge(key).map(|(order, e)| (key.as_str(), order, e)))
    }

    /// Keys of the edges with an end at `id`, live or not.
    pub fn incident(&self, id: &str) -> impl Iterator<Item = &str> {
        self.incident.get(id).into_iter().flatten().map(String::as_str)
    }

    /// The live edges with an end at `id`, cloned.
    #[must_use]
    pub fn live_edges_at(&self, id: &str) -> Vec<FlowEdge> {
        self.incident(id).filter_map(|k| self.live_edge(k)).map(|(_, e)| e.clone()).collect()
    }

    /// The flow as a snapshot payload, in order.
    #[must_use]
    pub fn to_update(&self) -> FlowUpdate {
        FlowUpdate {
            nodes: self.nodes().cloned().collect(),
            edges: self.edge_order.values().filter_map(|k| self.edges.get(k)).map(|s| s.value.clone()).collect(),
        }
    }

    /// The held flow as a snapshot sync at the held version — what a host
    /// hands a runtime it rebuilt. `None` before the first snapshot.
    #[must_use]
    pub fn to_snapshot(&self) -> Option<FlowSync> {
        self.version.map(|version| FlowSync::Snapshot { version, flow: self.to_update() })
    }

    /// Apply one sync.
    ///
    /// # Errors
    /// [`FlowSyncError::VersionMismatch`] for a delta not built on the held
    /// version; the model is then unchanged.
    pub fn apply(&mut self, sync: FlowSync) -> Result<FlowChange, FlowSyncError> {
        match sync {
            FlowSync::Snapshot { version, flow } => Ok(self.apply_snapshot(version, flow)),
            FlowSync::Delta(delta) => self.apply_delta(delta),
        }
    }

    /// Apply a delta in what it holds.
    ///
    /// # Errors
    /// [`FlowSyncError::VersionMismatch`] when `delta.base` is not the held
    /// version; the model is then unchanged.
    pub fn apply_delta(&mut self, delta: FlowDelta) -> Result<FlowChange, FlowSyncError> {
        if self.version != Some(delta.base) {
            return Err(FlowSyncError::VersionMismatch { held: self.version, base: delta.base });
        }
        let FlowDelta { version, nodes, removed_nodes, edges, removed_edges, .. } = delta;
        let mut change = FlowChange::default();
        for id in removed_nodes {
            if let Some(slot) = self.nodes.remove(&id) {
                self.node_order.remove(&slot.order);
                change.removed.push(id);
            }
        }
        for node in nodes {
            self.upsert_node(node, &mut change);
        }
        for key in removed_edges {
            if let Some(edge) = self.remove_edge(&key) {
                change.edges_out.push((key, edge));
            }
        }
        for edge in edges {
            self.upsert_edge(edge, &mut change);
        }
        self.version = Some(version);
        Ok(change)
    }

    /// Replace the held flow with `flow`, reporting what differs.
    pub fn apply_snapshot(&mut self, version: u64, flow: FlowUpdate) -> FlowChange {
        let FlowUpdate { nodes, edges } = flow;
        let mut change = FlowChange::default();

        // Nodes: diff by id, then take the snapshot's order.
        let seen: HashSet<&str> = nodes.iter().map(|n| n.id.as_str()).collect();
        let gone: Vec<String> = self.nodes.keys().filter(|id| !seen.contains(id.as_str())).cloned().collect();
        drop(seen);
        for id in gone {
            self.nodes.remove(&id);
            change.removed.push(id);
        }
        self.node_order.clear();
        self.next_node = 0;
        for node in nodes {
            let order = self.next_node;
            self.next_node += 1;
            let changed = self.nodes.get(&node.id).map_or(true, |held| !same_node(&held.value, &node));
            if changed {
                change.upserted.push(node.id.clone());
            }
            self.node_order.insert(order, node.id.clone());
            self.nodes.insert(node.id.clone(), Slot { order, value: node });
        }

        // Edges: unchanged in content and in order → keep them (and their
        // order keys) as they are. Otherwise take the snapshot's edges whole.
        let keyed: Vec<(String, FlowEdge)> = edges.into_iter().map(|e| (edge_key(&e), e)).collect();
        let unchanged = keyed.len() == self.edges.len()
            && keyed
                .iter()
                .zip(self.edge_order.values())
                .all(|((key, edge), held_key)| key == held_key && self.edges.get(key).is_some_and(|s| same_edge(&s.value, edge)));
        if !unchanged {
            let mut fresh: HashMap<String, FlowEdge> = HashMap::with_capacity(keyed.len());
            for (key, edge) in &keyed {
                fresh.insert(key.clone(), edge.clone());
            }
            for (key, slot) in &self.edges {
                if fresh.get(key).map_or(true, |e| !same_edge(&slot.value, e)) {
                    change.edges_out.push((key.clone(), slot.value.clone()));
                }
            }
            change.edges_out.sort_by(|a, b| a.0.cmp(&b.0));
            for (key, edge) in &keyed {
                if self.edges.get(key).map_or(true, |s| !same_edge(&s.value, edge)) {
                    change.edges_in.push(key.clone());
                }
            }
            self.edges.clear();
            self.edge_order.clear();
            self.incident.clear();
            self.next_edge = 0;
            for (key, edge) in keyed {
                // A key named twice keeps its last edge, in its first place.
                if let Some(held) = self.edges.get(&key).map(|s| s.value.clone()) {
                    self.unlink(&key, &held);
                    if let Some(slot) = self.edges.get_mut(&key) {
                        slot.value = edge.clone();
                    }
                } else {
                    let order = self.next_edge;
                    self.next_edge += 1;
                    self.edge_order.insert(order, key.clone());
                    self.edges.insert(key.clone(), Slot { order, value: edge.clone() });
                }
                self.link(&key, &edge);
            }
            change.edges_reset = true;
        }
        self.version = Some(version);
        change
    }

    fn upsert_node(&mut self, node: FlowNode, change: &mut FlowChange) {
        if let Some(slot) = self.nodes.get_mut(&node.id) {
            if !same_node(&slot.value, &node) {
                change.upserted.push(node.id.clone());
            }
            slot.value = node;
            return;
        }
        let order = self.next_node;
        self.next_node += 1;
        change.upserted.push(node.id.clone());
        self.node_order.insert(order, node.id.clone());
        self.nodes.insert(node.id.clone(), Slot { order, value: node });
    }

    fn upsert_edge(&mut self, edge: FlowEdge, change: &mut FlowChange) {
        let key = edge_key(&edge);
        if let Some(held) = self.edges.get(&key).map(|s| s.value.clone()) {
            if same_edge(&held, &edge) {
                return;
            }
            self.unlink(&key, &held);
            self.link(&key, &edge);
            if let Some(slot) = self.edges.get_mut(&key) {
                slot.value = edge;
            }
            change.edges_out.push((key.clone(), held));
            change.edges_in.push(key);
            return;
        }
        let order = self.next_edge;
        self.next_edge += 1;
        self.link(&key, &edge);
        self.edge_order.insert(order, key.clone());
        self.edges.insert(key.clone(), Slot { order, value: edge });
        change.edges_in.push(key);
    }

    fn remove_edge(&mut self, key: &str) -> Option<FlowEdge> {
        let slot = self.edges.remove(key)?;
        self.edge_order.remove(&slot.order);
        self.unlink(key, &slot.value);
        Some(slot.value)
    }

    fn link(&mut self, key: &str, edge: &FlowEdge) {
        for end in [&edge.source, &edge.target] {
            self.incident.entry(end.clone()).or_default().insert(key.to_string());
        }
    }

    fn unlink(&mut self, key: &str, edge: &FlowEdge) {
        for end in [&edge.source, &edge.target] {
            if let Some(keys) = self.incident.get_mut(end) {
                keys.remove(key);
                if keys.is_empty() {
                    self.incident.remove(end);
                }
            }
        }
    }
}

/// Two nodes a runtime cannot tell apart: same `type`, same `data`. Position
/// is the editor's.
fn same_node(a: &FlowNode, b: &FlowNode) -> bool {
    a.node_type == b.node_type && a.data == b.data
}

fn same_edge(a: &FlowEdge, b: &FlowEdge) -> bool {
    a.id == b.id
        && a.source == b.source
        && a.source_handle == b.source_handle
        && a.target == b.target
        && a.target_handle == b.target_handle
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::Position;
    use serde_json::json;

    fn node(id: &str, v: i64) -> FlowNode {
        FlowNode {
            id: id.into(),
            node_type: Some("Counter".into()),
            data: json!({ "instance": "Counter", "v": v }),
            position: Position { x: 0.0, y: 0.0 },
        }
    }

    fn edge(id: &str, s: &str, t: &str) -> FlowEdge {
        FlowEdge {
            id: Some(id.into()),
            source: s.into(),
            target: t.into(),
            source_handle: "value".into(),
            target_handle: "set".into(),
        }
    }

    #[test]
    fn a_delta_on_another_version_is_refused_and_changes_nothing() {
        let mut model = FlowModel::new();
        let refused = model.apply_delta(FlowDelta { base: 0, version: 1, ..FlowDelta::default() });
        assert_eq!(refused.unwrap_err(), FlowSyncError::VersionMismatch { held: None, base: 0 });
        model.apply_snapshot(3, FlowUpdate { nodes: vec![node("a", 1)], edges: vec![] });
        let refused = model.apply_delta(FlowDelta { base: 2, version: 4, removed_nodes: vec!["a".into()], ..FlowDelta::default() });
        assert!(refused.unwrap_err().to_string().starts_with(RESYNC_PREFIX));
        assert!(model.has_node("a"));
        assert_eq!(model.version(), Some(3));
    }

    #[test]
    fn a_moved_node_is_no_change() {
        let mut model = FlowModel::new();
        model.apply_snapshot(1, FlowUpdate { nodes: vec![node("a", 1)], edges: vec![] });
        let mut moved = node("a", 1);
        moved.position.x = 40.0;
        let change = model.apply_delta(FlowDelta { base: 1, version: 2, nodes: vec![moved.clone()], ..FlowDelta::default() }).unwrap();
        assert!(change.is_empty());
        let change = model.apply_snapshot(3, FlowUpdate { nodes: vec![moved], edges: vec![] });
        assert!(change.is_empty());
    }

    #[test]
    fn a_changed_edge_keeps_its_place_and_a_new_one_goes_last() {
        let mut model = FlowModel::new();
        model.apply_snapshot(
            1,
            FlowUpdate { nodes: vec![node("a", 1), node("b", 1)], edges: vec![edge("e1", "a", "b"), edge("e2", "b", "a")] },
        );
        let mut repointed = edge("e1", "b", "b");
        repointed.target_handle = "reset".into();
        model
            .apply_delta(FlowDelta { base: 1, version: 2, edges: vec![edge("e3", "a", "a"), repointed], ..FlowDelta::default() })
            .unwrap();
        let ids: Vec<_> = model.to_update().edges.into_iter().map(|e| e.id.unwrap()).collect();
        assert_eq!(ids, ["e1", "e2", "e3"]);
        assert_eq!(model.live_edges_at("a").len(), 2, "e2 and e3 end at a; e1 left it");
    }

    #[test]
    fn an_edge_to_a_missing_node_is_held_but_not_live() {
        let mut model = FlowModel::new();
        model.apply_snapshot(1, FlowUpdate { nodes: vec![node("a", 1)], edges: vec![edge("e", "a", "b")] });
        assert!(model.live_edge("e").is_none());
        model.apply_delta(FlowDelta { base: 1, version: 2, nodes: vec![node("b", 1)], ..FlowDelta::default() }).unwrap();
        assert!(model.live_edge("e").is_some());
        model.apply_delta(FlowDelta { base: 2, version: 3, removed_nodes: vec!["a".into()], ..FlowDelta::default() }).unwrap();
        assert!(model.live_edge("e").is_none());
        assert_eq!(model.incident("b").count(), 1);
    }

    #[test]
    fn the_wire_format() {
        let sync: FlowSync = serde_json::from_value(json!({
            "kind": "delta", "base": 4, "version": 5,
            "nodes": [], "removedNodes": ["x"], "edges": [], "removedEdges": ["e"]
        }))
        .unwrap();
        let FlowSync::Delta(delta) = sync else { panic!("a delta") };
        assert_eq!((delta.base, delta.version, delta.removed_nodes, delta.removed_edges), (4, 5, vec!["x".into()], vec!["e".into()]));
        let snapshot: FlowSync =
            serde_json::from_value(json!({ "kind": "snapshot", "version": 1, "flow": { "nodes": [], "edges": [] } })).unwrap();
        assert!(matches!(snapshot, FlowSync::Snapshot { version: 1, .. }));
    }
}
