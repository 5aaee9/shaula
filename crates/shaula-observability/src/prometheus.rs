//! Prometheus text exposition (format 0.0.4) of bounded process metrics.
//!
//! Every label value passes [`label_value`]: fixed codes only, so series
//! cardinality stays bounded and no identifier, URL or secret can become a
//! label. Generation and job IDs are never labels.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

/// Upper bounds, in seconds, of IaC effect duration buckets.
pub const DURATION_BUCKETS: [f64; 11] = [
    1.0, 5.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1200.0, 1800.0, 3600.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// One metric family: its exposition name, help text and type.
#[derive(Debug)]
pub struct Family {
    pub name: &'static str,
    pub help: &'static str,
    pub kind: Kind,
}

type Labels = Vec<(&'static str, String)>;

#[derive(Default)]
struct Histogram {
    buckets: [u64; DURATION_BUCKETS.len()],
    sum: f64,
    count: u64,
}

#[derive(Default)]
struct Registry {
    families: BTreeMap<&'static str, &'static Family>,
    counters: BTreeMap<(&'static str, Labels), u64>,
    histograms: BTreeMap<(&'static str, Labels), Histogram>,
}

static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

const OP_NAMES: [&str; 8] = [
    "http",
    "registry",
    "reconcile",
    "runner",
    "iac",
    "exporter",
    "diagnostic_drop",
    "diagnostic_write",
];
const RES_NAMES: [&str; 3] = ["ok", "failed", "degraded"];

static OP_COUNTERS: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];

/// Lock-free, allocation-free counter increment for `shaula_operations_total`.
#[inline]
pub(crate) fn count_operation(op_idx: usize, res_idx: usize, delta: u64) {
    if let Some(slot) = OP_COUNTERS.get(op_idx * RES_NAMES.len() + res_idx) {
        slot.fetch_add(delta, Ordering::Relaxed);
    }
}

fn with_registry<T>(f: impl FnOnce(&mut Registry) -> T) -> T {
    let mut guard = REGISTRY.lock().unwrap_or_else(PoisonError::into_inner);
    f(guard.get_or_insert_with(Registry::default))
}

fn owned(labels: &[(&'static str, &str)]) -> Labels {
    labels
        .iter()
        .map(|(name, value)| (*name, label_value(value)))
        .collect()
}

/// A fixed-code label value: 1..=64 characters of `[A-Za-z0-9_.:-]`.
/// Anything else (free text, URLs, paths) collapses to `other`.
pub fn label_value(value: &str) -> String {
    let fixed = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'));
    if fixed {
        value.to_owned()
    } else {
        "other".to_owned()
    }
}

/// Adds `delta` to a process-lifetime counter.
pub fn count(family: &'static Family, labels: &[(&'static str, &str)], delta: u64) {
    with_registry(|registry| {
        registry.families.insert(family.name, family);
        *registry
            .counters
            .entry((family.name, owned(labels)))
            .or_default() += delta;
    });
}

/// Records one observation, in seconds, into a [`DURATION_BUCKETS`] histogram.
pub fn observe(family: &'static Family, labels: &[(&'static str, &str)], seconds: f64) {
    with_registry(|registry| {
        registry.families.insert(family.name, family);
        let histogram = registry
            .histograms
            .entry((family.name, owned(labels)))
            .or_default();
        for (slot, bound) in DURATION_BUCKETS.iter().enumerate() {
            if seconds <= *bound {
                histogram.buckets[slot] += 1;
            }
        }
        histogram.sum += seconds;
        histogram.count += 1;
    });
}

/// A scrape body under construction: scrape-time gauges plus every
/// recorded counter and histogram, grouped by family.
#[derive(Default)]
pub struct Exposition {
    families: BTreeMap<&'static str, (&'static Family, Vec<String>)>,
}

impl Exposition {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds one scrape-time sample (a gauge, or a counter owned elsewhere).
    pub fn sample(&mut self, family: &'static Family, labels: &[(&'static str, &str)], value: f64) {
        let mut line = String::with_capacity(family.name.len() + labels.len() * 24 + 16);
        line.push_str(family.name);
        write_borrowed_labels(&mut line, labels);
        line.push(' ');
        write_number(&mut line, value);
        self.lines(family).push(line);
    }

    fn lines(&mut self, family: &'static Family) -> &mut Vec<String> {
        &mut self
            .families
            .entry(family.name)
            .or_insert_with(|| (family, Vec::new()))
            .1
    }

    /// Renders the body, including the process-lifetime registry.
    pub fn finish(mut self) -> String {
        for (op_idx, op_name) in OP_NAMES.iter().enumerate() {
            for (res_idx, res_name) in RES_NAMES.iter().enumerate() {
                let value = OP_COUNTERS[op_idx * RES_NAMES.len() + res_idx].load(Ordering::Relaxed);
                if value > 0 {
                    let mut line = String::with_capacity(64);
                    let _ = write!(
                        line,
                        "shaula_operations_total{{operation=\"{op_name}\",result=\"{res_name}\"}} {value}"
                    );
                    self.lines(&crate::OPERATIONS).push(line);
                }
            }
        }
        with_registry(|registry| {
            for ((name, labels), value) in &registry.counters {
                let family = registry.families[name];
                let mut line = String::with_capacity(name.len() + labels.len() * 24 + 16);
                line.push_str(name);
                write_labels(&mut line, labels);
                let _ = write!(line, " {value}");
                self.lines(family).push(line);
            }
            for ((name, labels), histogram) in &registry.histograms {
                let family = registry.families[name];
                let lines = histogram_lines(name, labels, histogram);
                self.lines(family).extend(lines);
            }
        });
        let mut body = String::with_capacity(self.families.len() * 128);
        for (name, (family, lines)) in &self.families {
            let _ = writeln!(body, "# HELP {name} {}", family.help);
            let _ = writeln!(body, "# TYPE {name} {}", family.kind.as_str());
            for line in lines {
                body.push_str(line);
                body.push('\n');
            }
        }
        body
    }
}

fn histogram_lines(name: &str, labels: &Labels, histogram: &Histogram) -> Vec<String> {
    let mut lines = Vec::with_capacity(DURATION_BUCKETS.len() + 3);
    let mut base = String::new();
    for (i, (k, v)) in labels.iter().enumerate() {
        if i > 0 {
            base.push(',');
        }
        let _ = write!(base, "{k}=\"{v}\"");
    }
    let sep = if base.is_empty() { "" } else { "," };
    for (slot, bound) in DURATION_BUCKETS.iter().enumerate() {
        let mut line = String::with_capacity(name.len() + base.len() + 32);
        let _ = write!(line, "{name}_bucket{{{base}{sep}le=\"");
        write_number(&mut line, *bound);
        let _ = write!(line, "\"}} {}", histogram.buckets[slot]);
        lines.push(line);
    }
    lines.push(format!(
        "{name}_bucket{{{base}{sep}le=\"+Inf\"}} {}",
        histogram.count
    ));
    let mut sum_line = String::with_capacity(name.len() + base.len() + 24);
    let _ = write!(sum_line, "{name}_sum");
    if !base.is_empty() {
        let _ = write!(sum_line, "{{{base}}}");
    }
    sum_line.push(' ');
    write_number(&mut sum_line, histogram.sum);
    lines.push(sum_line);
    let mut count_line = String::with_capacity(name.len() + base.len() + 24);
    let _ = write!(count_line, "{name}_count");
    if !base.is_empty() {
        let _ = write!(count_line, "{{{base}}}");
    }
    let _ = write!(count_line, " {}", histogram.count);
    lines.push(count_line);
    lines
}

fn write_labels(out: &mut String, labels: &Labels) {
    if labels.is_empty() {
        return;
    }
    out.push('{');
    for (i, (name, value)) in labels.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(name);
        out.push_str("=\"");
        out.push_str(value);
        out.push('"');
    }
    out.push('}');
}

fn write_borrowed_labels(out: &mut String, labels: &[(&'static str, &str)]) {
    if labels.is_empty() {
        return;
    }
    out.push('{');
    for (i, (name, value)) in labels.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(name);
        out.push_str("=\"");
        let fixed = !value.is_empty()
            && value.len() <= 64
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'));
        out.push_str(if fixed { value } else { "other" });
        out.push('"');
    }
    out.push('}');
}

fn write_number(out: &mut String, value: f64) {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        let _ = write!(out, "{value:.0}");
    } else {
        let _ = write!(out, "{value}");
    }
}
