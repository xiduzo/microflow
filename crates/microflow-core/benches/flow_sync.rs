//! What one edit costs a runtime: the whole flow as a snapshot, against a
//! delta naming the one node that changed (ADR-0005).
//!
//! Each case takes the sync as the host receives it — a JSON string — so the
//! time is parse plus apply, which is what both hosts pay. The bytes each sync
//! puts on the wire are printed once per size.
//!
//! Run: `cargo bench -p microflow-core --features runtime --bench flow_sync`

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use microflow_core::flow::{FlowEdge, FlowNode, FlowUpdate, Position};
use microflow_core::flow_sync::{FlowDelta, FlowSync};
use microflow_core::runtime::FlowRuntime;
use serde_json::json;
use std::hint::black_box;

fn node(id: &str, instance: &str, data: serde_json::Value) -> FlowNode {
    FlowNode { id: id.to_string(), node_type: Some(instance.to_string()), data, position: Position { x: 0.0, y: 0.0 } }
}

/// `size` nodes: stopped Oscillators, each wired to an LED.
fn oscillator_flow(size: usize) -> FlowUpdate {
    let mut nodes = Vec::new();
    let mut edges = Vec::new();
    for i in 0..size / 2 {
        let oscillator = format!("osc{i}");
        let led = format!("led{i}");
        nodes.push(node(
            &oscillator,
            "Oscillator",
            json!({ "instance": "Oscillator", "waveform": "sinus", "period": 1000, "amplitude": 1, "autoStart": false }),
        ));
        nodes.push(node(&led, "Led", json!({ "instance": "Led", "pin": 3 + (i % 10) })));
        edges.push(FlowEdge {
            id: Some(format!("e{i}")),
            source: oscillator,
            target: led,
            source_handle: "value".into(),
            target_handle: "value".into(),
        });
    }
    FlowUpdate { nodes, edges }
}

fn seed_board(runtime: &mut FlowRuntime) {
    let pins: Vec<serde_json::Value> = (0..30)
        .map(|pin| json!({ "pin": pin, "supportedModes": [], "analogChannel": if pin >= 14 { pin - 14 } else { -1 } }))
        .collect();
    runtime.seed_pins(&serde_json::to_string(&pins).expect("pins json")).expect("seed pins");
}

fn bench_flow_sync(c: &mut Criterion) {
    let mut group = c.benchmark_group("flow_sync");
    for size in [50usize, 200, 500, 1000] {
        let flow = oscillator_flow(size);
        group.throughput(Throughput::Elements(size as u64));

        // The flow, with the first Oscillator's period set to `period`.
        let edited = |period: u64| {
            let mut flow = flow.clone();
            flow.nodes[0].data["period"] = json!(period);
            flow
        };
        let snapshot_json = |version: u64, period: u64| {
            serde_json::to_string(&FlowSync::Snapshot { version, flow: edited(period) }).expect("json")
        };
        let delta_json = |version: u64, period: u64| {
            serde_json::to_string(&FlowSync::Delta(FlowDelta {
                base: version - 1,
                version,
                nodes: vec![edited(period).nodes[0].clone()],
                ..FlowDelta::default()
            }))
            .expect("json")
        };
        println!(
            "flow_sync/{size}: snapshot {} bytes, delta {} bytes",
            snapshot_json(2, 1001).len(),
            delta_json(2, 1001).len()
        );

        let mut runtime = FlowRuntime::new();
        seed_board(&mut runtime);
        runtime.sync_flow(FlowSync::Snapshot { version: 1, flow: flow.clone() }).expect("first flow");
        let mut version = 1u64;
        group.bench_with_input(BenchmarkId::new("snapshot_one_node_changed", size), &size, |b, _| {
            b.iter_batched(
                || {
                    version += 1;
                    snapshot_json(version, 1000 + version)
                },
                |json| {
                    let sync: FlowSync = serde_json::from_str(&json).expect("sync");
                    black_box(runtime.sync_flow(sync).expect("applied"))
                },
                BatchSize::SmallInput,
            );
        });

        group.bench_with_input(BenchmarkId::new("delta_one_node_changed", size), &size, |b, _| {
            b.iter_batched(
                || {
                    version += 1;
                    delta_json(version, 1000 + version)
                },
                |json| {
                    let sync: FlowSync = serde_json::from_str(&json).expect("sync");
                    black_box(runtime.sync_flow(sync).expect("applied"))
                },
                BatchSize::SmallInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench_flow_sync);
criterion_main!(benches);
