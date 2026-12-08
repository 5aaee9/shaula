//! Batched, bounded OTLP/HTTP metric exporter.
//! Aggregates deltas in lock-free atomic slots and flushes from a single
//! background task instead of spawning an unbounded task + TCP socket per event.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::runtime::Handle;
use tokio::sync::Notify;

use crate::{
    count_degraded_export, post_payload, CollectorEndpoint, MetricOperation, MetricResult,
};

const ALL_OPS: [MetricOperation; 8] = [
    MetricOperation::Http,
    MetricOperation::Registry,
    MetricOperation::Reconcile,
    MetricOperation::Runner,
    MetricOperation::IaC,
    MetricOperation::Exporter,
    MetricOperation::DiagnosticDrop,
    MetricOperation::DiagnosticWrite,
];

const ALL_RESULTS: [MetricResult; 3] = [
    MetricResult::Ok,
    MetricResult::Failed,
    MetricResult::Degraded,
];

const BATCH_COALESCE: Duration = Duration::from_millis(50);

pub(crate) struct OtlpExporter {
    endpoint: CollectorEndpoint,
    service_name: String,
    pending: [AtomicU64; 24],
    notify: Notify,
    worker_started: AtomicBool,
}

impl OtlpExporter {
    pub(crate) fn new(endpoint: CollectorEndpoint, service_name: String) -> Self {
        Self {
            endpoint,
            service_name,
            pending: [const { AtomicU64::new(0) }; 24],
            notify: Notify::new(),
            worker_started: AtomicBool::new(false),
        }
    }

    pub(crate) fn submit_metric(
        self: &Arc<Self>,
        operation: MetricOperation,
        result: MetricResult,
        delta: u64,
    ) {
        if delta == 0 {
            return;
        }
        let Ok(handle) = Handle::try_current() else {
            count_degraded_export(1);
            return;
        };
        let idx = operation.index() * ALL_RESULTS.len() + result.index();
        self.pending[idx].fetch_add(delta, Ordering::Relaxed);
        if !self.worker_started.swap(true, Ordering::AcqRel) {
            let exporter = Arc::clone(self);
            handle.spawn(async move {
                exporter.drain_loop().await;
            });
        }
        self.notify.notify_one();
    }

    async fn drain_loop(self: Arc<Self>) {
        let path = self.endpoint.signal_path("metrics");
        loop {
            let (points, count) = self.take_pending();
            if count == 0 {
                self.notify.notified().await;
                continue;
            }
            let body = build_batch_payload(&self.service_name, &points).to_string();
            post_payload(self.endpoint.clone(), path.clone(), body, count).await;
            // Coalesce rapid bursts into a single batch without adding latency to idle exports.
            tokio::time::sleep(BATCH_COALESCE).await;
        }
    }

    fn take_pending(&self) -> (Vec<(MetricOperation, MetricResult, u64)>, u64) {
        let mut points = Vec::new();
        let mut events = 0u64;
        for (op_idx, &op) in ALL_OPS.iter().enumerate() {
            for (res_idx, &res) in ALL_RESULTS.iter().enumerate() {
                let delta =
                    self.pending[op_idx * ALL_RESULTS.len() + res_idx].swap(0, Ordering::Relaxed);
                if delta > 0 {
                    points.push((op, res, delta));
                    events = events.saturating_add(1);
                }
            }
        }
        (points, events)
    }
}

fn build_batch_payload(
    service_name: &str,
    points: &[(MetricOperation, MetricResult, u64)],
) -> Value {
    let data_points: Vec<Value> = points
        .iter()
        .map(|(op, res, delta)| {
            json!({
                "asInt": delta.to_string(),
                "attributes": [
                    {"key": "operation", "value": {"stringValue": op.as_str()}},
                    {"key": "result", "value": {"stringValue": res.as_str()}}
                ]
            })
        })
        .collect();
    json!({
        "resourceMetrics": [{
            "resource": {"attributes": [
                {"key": "service.name", "value": {"stringValue": service_name}}
            ]},
            "scopeMetrics": [{
                "scope": {"name": "shaula"},
                "metrics": [{
                    "name": "shaula.operations.total",
                    "unit": "1",
                    "description": "Shaula operation outcomes",
                    "sum": {
                        "dataPoints": data_points,
                        "aggregationTemporality": 1,
                        "isMonotonic": true
                    }
                }]
            }]
        }]
    })
}
