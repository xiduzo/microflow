//! Flow sync equivalence (ADR-0005): a runtime fed deltas ends up where a
//! runtime fed the whole flow on every edit ends up, and where a fresh runtime
//! given only the final flow starts — over random edit sequences.

use super::FlowRuntime;
use crate::flow::{FlowEdge, FlowNode, FlowUpdate, Position};
use crate::flow_sync::{edge_key, FlowDelta, FlowSync, RESYNC_PREFIX};
use serde_json::{json, Value};
use std::collections::HashMap;

/// xorshift64*: enough randomness for edit sequences, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        (!items.is_empty()).then(|| &items[self.below(items.len())])
    }
}

/// A Mega-shaped board: digital pins with input/output (PWM on a few), analog
/// pins from 14.
fn seed(rt: &mut FlowRuntime) {
    let pins: Vec<Value> = (0..30)
        .map(|pin| {
            let modes: Vec<u8> = if pin >= 14 {
                vec![0, 1, 2]
            } else if [3, 5, 6, 9, 10, 11].contains(&pin) {
                vec![0, 1, 3, 4]
            } else {
                vec![0, 1]
            };
            json!({ "pin": pin, "supportedModes": modes, "analogChannel": if pin >= 14 { pin - 14 } else { -1 } })
        })
        .collect();
    rt.seed_pins(&pins_json(&pins)).expect("seed pins");
}

fn pins_json(pins: &[Value]) -> String {
    serde_json::to_string(pins).expect("pins")
}

/// One node of a random kind and setting. Pins collide on purpose: two nodes
/// listening on one pin, a PWM write on a pin without PWM, a pin past the board.
fn random_data(rng: &mut Rng) -> (String, Value) {
    let pin = rng.below(34);
    let (instance, data) = match rng.below(9) {
        0 => ("Led", json!({ "instance": "Led", "pin": pin })),
        1 => ("Button", json!({ "instance": "Button", "pin": pin })),
        2 => ("Sensor", json!({ "instance": "Sensor", "pin": format!("A{}", rng.below(18)), "type": "analog", "threshold": 1 + rng.below(4) })),
        3 => ("Counter", json!({ "instance": "Counter" })),
        4 => (
            "Oscillator",
            json!({ "instance": "Oscillator", "waveform": "sinus", "period": 500 + rng.below(5) * 100, "amplitude": 1, "autoStart": false }),
        ),
        5 => {
            let accelerator = ["a", "b", "Shift+C"][rng.below(3)];
            ("Hotkey", json!({ "instance": "Hotkey", "accelerator": accelerator }))
        }
        6 => {
            let gate = ["and", "or", "xor"][rng.below(3)];
            ("Gate", json!({ "instance": "Gate", "gate": gate }))
        }
        7 => ("Constant", json!({ "instance": "Constant", "value": rng.below(10) })),
        _ => ("Nonsense", json!({ "instance": "Nonsense" })),
    };
    (instance.to_string(), data)
}

const HANDLES: [&str; 4] = ["value", "change", "set", "reset"];

/// The editor's side: the flow as a document holds it, edited at random.
struct Editor {
    nodes: Vec<FlowNode>,
    edges: Vec<FlowEdge>,
    next_id: usize,
}

impl Editor {
    fn new() -> Self {
        Self { nodes: Vec::new(), edges: Vec::new(), next_id: 0 }
    }

    fn flow(&self) -> FlowUpdate {
        FlowUpdate { nodes: self.nodes.clone(), edges: self.edges.clone() }
    }

    fn fresh_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}{}", self.next_id)
    }

    fn some_node_id(&self, rng: &mut Rng) -> String {
        // Now and then an id no node has: a dangling end, as a shared document
        // can hold.
        if rng.below(10) == 0 {
            return "ghost".to_string();
        }
        rng.pick(&self.nodes).map_or_else(|| "ghost".to_string(), |n| n.id.clone())
    }

    fn edit(&mut self, rng: &mut Rng) {
        match rng.below(10) {
            0 | 1 => {
                let (instance, data) = random_data(rng);
                let id = self.fresh_id("n");
                self.nodes.push(FlowNode { id, node_type: Some(instance), data, position: Position { x: 0.0, y: 0.0 } });
            }
            2 if !self.nodes.is_empty() => {
                // Deleting a node leaves its edges in the document now and then.
                let at = rng.below(self.nodes.len());
                let id = self.nodes.remove(at).id;
                if rng.below(3) > 0 {
                    self.edges.retain(|e| e.source != id && e.target != id);
                }
            }
            3 if !self.nodes.is_empty() => {
                // A settings change: same kind, another setting.
                let at = rng.below(self.nodes.len());
                let kind = self.nodes[at].node_type.clone();
                let (instance, data) = loop {
                    let (instance, data) = random_data(rng);
                    if Some(&instance) == kind.as_ref() || rng.below(6) == 0 {
                        break (instance, data);
                    }
                };
                self.nodes[at].node_type = Some(instance);
                self.nodes[at].data = data;
            }
            4 if !self.nodes.is_empty() => {
                // A move: no change to the runtime.
                let at = rng.below(self.nodes.len());
                self.nodes[at].position.x += 10.0;
            }
            5..=7 => {
                let id = self.fresh_id("e");
                let source = self.some_node_id(rng);
                let target = self.some_node_id(rng);
                self.edges.push(FlowEdge {
                    id: Some(id),
                    source,
                    target,
                    source_handle: HANDLES[rng.below(2)].to_string(),
                    target_handle: HANDLES[rng.below(HANDLES.len())].to_string(),
                });
            }
            8 if !self.edges.is_empty() => {
                let at = rng.below(self.edges.len());
                self.edges.remove(at);
            }
            9 if !self.edges.is_empty() => {
                // Re-point an edge in place.
                let at = rng.below(self.edges.len());
                if rng.below(2) == 0 {
                    self.edges[at].target_handle = HANDLES[rng.below(HANDLES.len())].to_string();
                } else {
                    self.edges[at].target = self.some_node_id(rng);
                }
            }
            _ => {}
        }
    }
}

/// The delta between two editor states, built as the editor's dispatcher
/// builds it: nodes and edges that are new or differ, in document order, and
/// the ids of the ones that left. A moved node is sent too (a position is
/// never a change to the runtime).
fn delta(before: &FlowUpdate, after: &FlowUpdate, base: u64, version: u64) -> FlowDelta {
    let held: HashMap<&str, &FlowNode> = before.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let now: HashMap<&str, &FlowNode> = after.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let held_edges: HashMap<String, &FlowEdge> = before.edges.iter().map(|e| (edge_key(e), e)).collect();
    let now_edges: HashMap<String, &FlowEdge> = after.edges.iter().map(|e| (edge_key(e), e)).collect();
    FlowDelta {
        base,
        version,
        nodes: after
            .nodes
            .iter()
            .filter(|n| {
                held.get(n.id.as_str()).map_or(true, |h| h.node_type != n.node_type || h.data != n.data || (h.position.x - n.position.x).abs() > f64::EPSILON)
            })
            .cloned()
            .collect(),
        removed_nodes: before.nodes.iter().filter(|n| !now.contains_key(n.id.as_str())).map(|n| n.id.clone()).collect(),
        edges: after
            .edges
            .iter()
            .filter(|e| {
                held_edges.get(&edge_key(e)).map_or(true, |h| {
                    h.source != e.source || h.target != e.target || h.source_handle != e.source_handle || h.target_handle != e.target_handle
                })
            })
            .cloned()
            .collect(),
        removed_edges: before.edges.iter().map(edge_key).filter(|k| !now_edges.contains_key(k)).collect(),
    }
}

/// Everything about a runtime that a flow update decides, in a form two
/// runtimes can be compared on.
fn state(rt: &FlowRuntime) -> String {
    state_of(rt, true)
}

/// [`state`], leaving out the inputs that rejected a value when `inputs` is
/// false: those are what the flow did, not what an update decided.
fn state_of(rt: &FlowRuntime, inputs: bool) -> String {
    let mut components: Vec<(String, String)> =
        rt.components.iter().map(|(id, c)| (id.clone(), c.component_type().to_string())).collect();
    components.sort();
    let mut node_data: Vec<(&String, &Value)> = rt.node_data.iter().collect();
    node_data.sort_by(|a, b| a.0.cmp(b.0));
    let edges: Vec<String> = rt
        .router
        .edges()
        .map(|e| format!("{}:{}>{}:{}", e.source, e.source_handle, e.target, e.target_handle))
        .collect();
    let sorted = |m: &HashMap<u8, Vec<std::sync::Arc<str>>>| {
        let mut v: Vec<(u8, Vec<String>)> =
            m.iter().map(|(k, ids)| (*k, { let mut ids: Vec<String> = ids.iter().map(ToString::to_string).collect(); ids.sort(); ids })).collect();
        v.sort();
        v
    };
    let mut i2c: Vec<(u8, Vec<(u8, String)>)> = rt
        .i2c_listeners
        .iter()
        .map(|(k, v)| (*k, { let mut v: Vec<(u8, String)> = v.iter().map(|(r, id)| (*r, id.to_string())).collect(); v.sort(); v }))
        .collect();
    i2c.sort();
    let mut keys: Vec<(&String, &Vec<std::sync::Arc<str>>)> = rt.key_listeners.iter().collect();
    keys.sort_by(|a, b| a.0.cmp(b.0));
    let mut report: Vec<(&u8, &bool)> = rt.report_set.iter().collect();
    report.sort();
    let mut active: Vec<&u8> = rt.active_pins.iter().collect();
    active.sort();
    format!(
        "components {components:?}\ndata {node_data:?}\nedges {edges:?}\npins {:?}\ni2c {i2c:?}\nkeys {keys:?}\nmidi {:?}\nreport {report:?}\nactive {active:?}\nbus {:?}\nbadges {:?}",
        sorted(&rt.pin_listeners),
        rt.midi_listeners,
        rt.bus,
        rt.health.badges(inputs),
    )
}

fn sorted_diagnostics(effects: &super::Effects) -> Vec<String> {
    let mut d: Vec<String> = effects.node_diagnostics.iter().map(|d| format!("{d:?}")).collect();
    d.sort();
    d
}

#[test]
fn deltas_and_whole_flows_reach_the_same_runtime() {
    for seed_value in 1..=40u64 {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ seed_value.wrapping_mul(0x1000_0000_01b3));
        let mut editor = Editor::new();
        let mut by_delta = FlowRuntime::new();
        let mut by_flow = FlowRuntime::new();
        seed(&mut by_delta);
        seed(&mut by_flow);
        by_delta.sync_flow(FlowSync::Snapshot { version: 1, flow: editor.flow() }).expect("a snapshot is never refused");
        by_flow.update_flow(editor.flow());
        for step in 0..120u64 {
            let version = step + 1;
            let before = editor.flow();
            for _ in 0..=rng.below(3) {
                editor.edit(&mut rng);
            }
            let after = editor.flow();
            let delta = delta(&before, &after, version, version + 1);

            let a = by_delta.sync_flow(FlowSync::Delta(delta)).expect("the delta is on the held version");
            let b = by_flow.update_flow(after.clone());
            let at = format!("seed {seed_value}, step {step}");
            assert_eq!(a.outbound_bytes, b.outbound_bytes, "board writes differ at {at}");
            assert_eq!(sorted_diagnostics(&a), sorted_diagnostics(&b), "badges sent differ at {at}");
            assert_eq!(state(&by_delta), state(&by_flow), "runtimes differ at {at}");
        }

        // A runtime that never saw the history starts where both ended.
        let mut fresh = FlowRuntime::new();
        seed(&mut fresh);
        fresh.update_flow(editor.flow());
        // What the history did (an input that rejected a value a node sent on
        // an edge since removed) is not the flow's to decide.
        assert_eq!(state_of(&by_delta, false), state_of(&fresh, false), "a fresh runtime differs, seed {seed_value}");
        assert_eq!(by_delta.flow().to_update().edges.len(), editor.edges.len());
    }
}

#[test]
fn a_delta_on_another_version_changes_nothing_and_a_snapshot_resyncs() {
    let mut rt = FlowRuntime::new();
    seed(&mut rt);
    let led = |pin: u32| FlowNode {
        id: "led".into(),
        node_type: Some("Led".into()),
        data: json!({ "instance": "Led", "pin": pin }),
        position: Position { x: 0.0, y: 0.0 },
    };
    rt.sync_flow(FlowSync::Snapshot { version: 7, flow: FlowUpdate { nodes: vec![led(13)], edges: vec![] } }).unwrap();
    let before = state(&rt);

    let stale = FlowDelta { base: 6, version: 8, removed_nodes: vec!["led".into()], ..FlowDelta::default() };
    let refused = rt.sync_flow(FlowSync::Delta(stale)).unwrap_err();
    assert!(refused.to_string().starts_with(RESYNC_PREFIX));
    assert_eq!(state(&rt), before, "a refused delta changes nothing");
    assert_eq!(rt.flow().version(), Some(7));

    rt.sync_flow(FlowSync::Snapshot { version: 9, flow: FlowUpdate { nodes: vec![led(12)], edges: vec![] } }).unwrap();
    assert_eq!(rt.flow().version(), Some(9));
    let next = FlowDelta { base: 9, version: 10, nodes: vec![led(11)], ..FlowDelta::default() };
    rt.sync_flow(FlowSync::Delta(next)).expect("a delta on the resynced version");
    assert_eq!(rt.node_data["led"]["pin"], json!(11));
}

#[test]
fn a_settings_change_reconciles_only_the_board_it_touches() {
    // One Counter changing its settings wires nothing: no board write.
    let mut rt = FlowRuntime::new();
    seed(&mut rt);
    let node = |id: &str, data: Value| FlowNode {
        id: id.into(),
        node_type: data["instance"].as_str().map(String::from),
        data,
        position: Position { x: 0.0, y: 0.0 },
    };
    let flow = FlowUpdate {
        nodes: vec![node("btn", json!({ "instance": "Button", "pin": 2 })), node("c", json!({ "instance": "Constant", "value": 1 }))],
        edges: vec![],
    };
    rt.sync_flow(FlowSync::Snapshot { version: 1, flow }).unwrap();
    let edit = FlowDelta { base: 1, version: 2, nodes: vec![node("c", json!({ "instance": "Constant", "value": 2 }))], ..FlowDelta::default() };
    let effects = rt.sync_flow(FlowSync::Delta(edit)).unwrap();
    assert!(effects.outbound_bytes.is_empty(), "nothing about the board changed");
    let repin = FlowDelta { base: 2, version: 3, nodes: vec![node("btn", json!({ "instance": "Button", "pin": 4 }))], ..FlowDelta::default() };
    let effects = rt.sync_flow(FlowSync::Delta(repin)).unwrap();
    assert!(!effects.outbound_bytes.is_empty(), "the button moved pins: reporting and its pin mode change");
    assert_eq!(rt.pin_listeners.keys().copied().collect::<Vec<_>>(), vec![4]);
}
