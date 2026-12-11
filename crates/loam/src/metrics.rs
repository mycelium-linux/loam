//! `soil:metrics@0.2.0` — a registry the host owns and the Spore only writes to.
//!
//! A metric is a fact, not an action: it says what the work did, and it must
//! never be able to fail the work. That is why the budgets here are enforced at
//! write time (a bad name is refused loudly) and why the HTTP surface belongs to
//! the host: a Spore cannot choose a port, a path, or who scrapes it.
//!
//! Counters add, gauges replace, and histograms observe. Labels are sorted, so
//! the same series written with its labels in a different order is one series.
//! The host appends its own `spore` (and optional `instance`) label at render
//! time; a guest cannot forge either one.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;

/// Longest series or label name the registry accepts.
const MAX_NAME: usize = 100;
/// Longest label value.
const MAX_LABEL_VALUE: usize = 200;
/// Longest unit token.
const MAX_UNIT: usize = 32;
/// Most labels on one series, not counting the host-owned identity labels.
const MAX_LABELS: usize = 16;
/// Most series one registry holds before writes fail closed.
const MAX_SERIES: usize = 10_000;
/// Most finite buckets on one histogram, not counting the implicit `+Inf`.
const MAX_BUCKETS: usize = 64;

/// Label keys are owned by the host, never by the guest. `spore`/`instance`
/// carry trusted identity, and `__*` is reserved by Prometheus for internal
/// labels (`__name__`, `__address__`, …).
const RESERVED_LABELS: &[&str] = &["spore", "instance"];

/// The default histogram buckets, in seconds, when a guest does not name any.
/// These are the Prometheus client defaults; naming a different set is allowed
/// when the first observation creates the series, and then it is fixed.
pub const DEFAULT_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// What a sample does to its series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Monotonic: `emit` adds to the series.
    Counter,
    /// `emit` replaces the series.
    Gauge,
    /// `emit` observes one value into a cumulative histogram.
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// Trusted identity the host attaches to every rendered series.
///
/// The guest never supplies these values, so a Spore cannot publish a series
/// attributed to another Spore or to a different instance of itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetricScope {
    spore: String,
    instance: String,
}

impl MetricScope {
    #[must_use]
    pub fn new(spore: impl Into<String>) -> Self {
        Self {
            spore: spore.into(),
            instance: String::new(),
        }
    }

    #[must_use]
    pub fn with_instance(mut self, instance: impl Into<String>) -> Self {
        self.instance = instance.into();
        self
    }

    fn labels(&self) -> Vec<(String, String)> {
        let mut labels = Vec::new();
        if !self.spore.is_empty() {
            labels.push(("spore".to_owned(), self.spore.clone()));
        }
        if !self.instance.is_empty() {
            labels.push(("instance".to_owned(), self.instance.clone()));
        }
        labels
    }
}

/// One write into the registry.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub name: String,
    pub kind: Kind,
    pub value: f64,
    pub help: Option<String>,
    /// Optional unit from the OpenMetrics vocabulary (`seconds`, `bytes`, …).
    pub unit: Option<String>,
    pub labels: BTreeMap<String, String>,
    /// Finite histogram upper bounds. Empty means [`DEFAULT_BUCKETS`].
    /// Ignored for counters and gauges. Fixed when the series is created.
    pub buckets: Vec<f64>,
}

/// One cumulative histogram bucket, as `snapshot` reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Bucket {
    /// Finite upper bound. The implicit `+Inf` bucket is `count`.
    pub le: f64,
    /// Observations less than or equal to `le`.
    pub count: u64,
}

/// One series as the registry currently holds it.
#[derive(Debug, Clone, PartialEq)]
pub struct Series {
    pub name: String,
    pub kind: Kind,
    /// Current value for a counter or gauge; zero for a histogram.
    pub value: f64,
    pub help: Option<String>,
    pub unit: Option<String>,
    pub labels: BTreeMap<String, String>,
    /// Histogram observation count; zero for counters and gauges.
    pub count: u64,
    /// Histogram observation sum; zero for counters and gauges.
    pub sum: f64,
    /// Histogram finite buckets; empty for counters and gauges.
    pub buckets: Vec<Bucket>,
}

/// Why a write was refused. Every variant is the caller's bug, not a runtime
/// condition: a Spore that emits outside the budget is ignored, and the host
/// keeps serving the series it already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsError {
    Invalid,
    OverBudget,
}

type SeriesKey = (String, BTreeMap<String, String>);

#[derive(Debug, Clone)]
struct Entry {
    kind: Kind,
    value: f64,
    help: Option<String>,
    unit: Option<String>,
    count: u64,
    sum: f64,
    buckets: Vec<(f64, u64)>,
}

impl Entry {
    fn new(sample: &Sample, buckets: &[f64]) -> Self {
        Self {
            kind: sample.kind,
            value: 0.0,
            help: sample.help.clone(),
            unit: sample.unit.clone(),
            count: 0,
            sum: 0.0,
            buckets: buckets.iter().map(|le| (*le, 0)).collect(),
        }
    }

    fn observe(&mut self, value: f64) {
        self.count = self.count.saturating_add(1);
        self.sum += value;
        for (le, count) in &mut self.buckets {
            if value <= *le {
                *count = count.saturating_add(1);
            }
        }
    }
}

#[derive(Default)]
struct Registry {
    series: BTreeMap<SeriesKey, Entry>,
}

/// The per-Spore metrics registry. One instance per hosted Spore, shared by
/// every request store and the renderer, so `/metrics` shows exactly the series
/// that guest wrote; `emit` is the only writer.
#[derive(Default)]
pub struct Metrics {
    scope: MetricScope,
    registry: Mutex<Registry>,
}

impl Metrics {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Build a registry whose rendered series carry the host's identity.
    #[must_use]
    pub fn with_scope(scope: MetricScope) -> Self {
        Self {
            scope,
            registry: Mutex::new(Registry::default()),
        }
    }

    #[must_use]
    pub fn scope(&self) -> &MetricScope {
        &self.scope
    }

    /// Record samples. A counter adds, a gauge replaces, a histogram observes.
    ///
    /// # Errors
    /// [`MetricsError::Invalid`] for a name, label, unit, bucket or value
    /// outside the budget or inconsistent with the existing series;
    /// [`MetricsError::OverBudget`] when the registry is full.
    pub fn emit(&self, samples: &[Sample]) -> Result<(), MetricsError> {
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        for sample in samples {
            let buckets = validate(sample)?;
            let key = (sample.name.clone(), sample.labels.clone());
            let existing_kind = registry.series.get(&key).map(|entry| entry.kind);
            if existing_kind.is_some_and(|kind| kind != sample.kind) {
                // Same series, two kinds: the renderer cannot emit both a
                // counter and a gauge under one name.
                return Err(MetricsError::Invalid);
            }
            if existing_kind.is_none() && registry.series.len() >= MAX_SERIES {
                return Err(MetricsError::OverBudget);
            }
            let entry = registry
                .series
                .entry(key)
                .or_insert_with(|| Entry::new(sample, &buckets));
            // A histogram's buckets are part of its identity. Changing them
            // after the first observation would rewrite history, so refuse it.
            if entry.kind == Kind::Histogram
                && entry
                    .buckets
                    .iter()
                    .map(|(le, _)| *le)
                    .ne(buckets.iter().copied())
            {
                return Err(MetricsError::Invalid);
            }
            match sample.kind {
                Kind::Counter => entry.value += sample.value,
                Kind::Gauge => entry.value = sample.value,
                Kind::Histogram => entry.observe(sample.value),
            }
            if entry.help.is_none() {
                entry.help = sample.help.clone();
            }
            if entry.unit.is_none() {
                entry.unit = sample.unit.clone();
            }
        }
        Ok(())
    }

    /// Clear one name (all label sets) or the entire registry.
    ///
    /// Removing a counter is a reset: Prometheus sees the next sample as a new
    /// series starting at zero, and `rate()` handles the reset. A process
    /// restart has the same effect because this registry is in memory.
    pub fn reset(&self, name: Option<&str>) -> Result<u64, MetricsError> {
        if let Some(name) = name
            && (!valid_name(name) || name.len() > MAX_NAME)
        {
            return Err(MetricsError::Invalid);
        }
        let mut registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let before = registry.series.len();
        match name {
            Some(name) => registry.series.retain(|(series, _), _| series != name),
            None => registry.series.clear(),
        }
        Ok((before - registry.series.len()) as u64)
    }

    /// Every series currently held, sorted by name then labels.
    #[must_use]
    pub fn snapshot(&self) -> Vec<Series> {
        let registry = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        registry
            .series
            .iter()
            .map(|((name, labels), entry)| Series {
                name: name.clone(),
                kind: entry.kind,
                value: entry.value,
                help: entry.help.clone(),
                unit: entry.unit.clone(),
                labels: labels.clone(),
                count: entry.count,
                sum: entry.sum,
                buckets: entry
                    .buckets
                    .iter()
                    .map(|(le, count)| Bucket {
                        le: *le,
                        count: *count,
                    })
                    .collect(),
            })
            .collect()
    }

    /// Prometheus/OpenMetrics exposition of the current registry.
    ///
    /// `HELP`, `TYPE` and `UNIT` are written once per name, before its series.
    /// Histograms render the conventional `_bucket`, `_sum` and `_count`
    /// suffixes. The host-owned `spore`/`instance` labels are added here; the
    /// stored guest samples stay free of them.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        let mut last: Option<(&str, Kind)> = None;
        let identity = self.scope.labels();
        let snapshot = self.snapshot();
        if snapshot.is_empty() {
            return String::new();
        }
        for series in &snapshot {
            if last != Some((series.name.as_str(), series.kind)) {
                if let Some(help) = &series.help {
                    let _ = writeln!(out, "# HELP {} {}", series.name, escape_help(help));
                }
                let _ = writeln!(out, "# TYPE {} {}", series.name, series.kind.as_str());
                if let Some(unit) = &series.unit
                    && unit_is_suffix(&series.name, unit)
                {
                    let _ = writeln!(out, "# UNIT {} {unit}", series.name);
                }
                last = Some((series.name.as_str(), series.kind));
            }
            match series.kind {
                Kind::Counter | Kind::Gauge => {
                    out.push_str(&series.name);
                    render_labels(&mut out, &identity, &series.labels, None);
                    let _ = writeln!(out, " {}", series.value);
                }
                Kind::Histogram => {
                    for bucket in &series.buckets {
                        let _ = write!(out, "{}_bucket", series.name);
                        render_labels(
                            &mut out,
                            &identity,
                            &series.labels,
                            Some(&bucket.le.to_string()),
                        );
                        let _ = writeln!(out, " {}", bucket.count);
                    }
                    let _ = write!(out, "{}_bucket", series.name);
                    render_labels(&mut out, &identity, &series.labels, Some("+Inf"));
                    let _ = writeln!(out, " {}", series.count);
                    let _ = write!(out, "{}_sum", series.name);
                    render_labels(&mut out, &identity, &series.labels, None);
                    let _ = writeln!(out, " {}", series.sum);
                    let _ = write!(out, "{}_count", series.name);
                    render_labels(&mut out, &identity, &series.labels, None);
                    let _ = writeln!(out, " {}", series.count);
                }
            }
        }
        out.push_str("# EOF\n");
        out
    }
}

fn render_labels(
    out: &mut String,
    identity: &[(String, String)],
    labels: &BTreeMap<String, String>,
    le: Option<&str>,
) {
    let mut first = true;
    let mut open = |out: &mut String| {
        if first {
            out.push('{');
            first = false;
        } else {
            out.push(',');
        }
    };
    for (key, value) in identity {
        open(out);
        let _ = write!(out, "{key}=\"{}\"", escape_label(value));
    }
    for (key, value) in labels {
        open(out);
        let _ = write!(out, "{key}=\"{}\"", escape_label(value));
    }
    if let Some(le) = le {
        open(out);
        let _ = write!(out, "le=\"{le}\"");
    }
    if !first {
        out.push('}');
    }
}

/// Validate one sample, returning the finite buckets a histogram will use.
fn validate(sample: &Sample) -> Result<Vec<f64>, MetricsError> {
    if !valid_name(&sample.name) || sample.name.len() > MAX_NAME {
        return Err(MetricsError::Invalid);
    }
    if !sample.value.is_finite() {
        return Err(MetricsError::Invalid);
    }
    if sample.kind == Kind::Counter && sample.value < 0.0 {
        return Err(MetricsError::Invalid);
    }
    if sample.labels.len() > MAX_LABELS {
        return Err(MetricsError::OverBudget);
    }
    for (key, value) in &sample.labels {
        if !valid_name(key) || key.len() > MAX_NAME {
            return Err(MetricsError::Invalid);
        }
        if RESERVED_LABELS.contains(&key.as_str()) || key.starts_with("__") {
            return Err(MetricsError::Invalid);
        }
        if value.len() > MAX_LABEL_VALUE || value.contains(['\n', '"']) {
            return Err(MetricsError::Invalid);
        }
    }
    if sample
        .help
        .as_ref()
        .is_some_and(|help| help.contains(['\n', '\\']))
    {
        return Err(MetricsError::Invalid);
    }
    if sample
        .unit
        .as_ref()
        .is_some_and(|unit| unit.is_empty() || unit.len() > MAX_UNIT || !valid_unit(unit))
    {
        return Err(MetricsError::Invalid);
    }
    if sample.kind != Kind::Histogram {
        return Ok(Vec::new());
    }
    let buckets = if sample.buckets.is_empty() {
        DEFAULT_BUCKETS.to_vec()
    } else {
        sample.buckets.clone()
    };
    if buckets.len() > MAX_BUCKETS {
        return Err(MetricsError::OverBudget);
    }
    let mut previous = f64::NEG_INFINITY;
    for bucket in &buckets {
        if !bucket.is_finite() || *bucket <= previous {
            return Err(MetricsError::Invalid);
        }
        previous = *bucket;
    }
    Ok(buckets)
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// OpenMetrics requires the unit to be a suffix of the metric name. A guest may
/// still describe a unit that is not a suffix; the host keeps it in `snapshot`
/// but does not emit a `# UNIT` line the parser would (correctly) reject.
fn unit_is_suffix(name: &str, unit: &str) -> bool {
    // The parser compares the literal family name, so a counter's `_total`
    // suffix is part of the name here even though the unit vocabulary is not.
    name == unit || name.ends_with(&format!("_{unit}"))
}

fn valid_unit(unit: &str) -> bool {
    let mut chars = unit.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '%' | '-'))
}

fn escape_label(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn escape_help(value: &str) -> String {
    value.replace('\\', "\\\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str, kind: Kind, value: f64) -> Sample {
        Sample {
            name: name.to_owned(),
            kind,
            value,
            help: None,
            unit: None,
            labels: BTreeMap::new(),
            buckets: Vec::new(),
        }
    }

    fn labelled(name: &str, kind: Kind, value: f64, labels: &[(&str, &str)]) -> Sample {
        Sample {
            labels: labels
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..sample(name, kind, value)
        }
    }

    #[test]
    fn a_counter_adds_and_a_gauge_replaces() {
        let metrics = Metrics::new();
        metrics
            .emit(&[sample("soil_builds_total", Kind::Counter, 2.0)])
            .unwrap();
        metrics
            .emit(&[sample("soil_builds_total", Kind::Counter, 3.0)])
            .unwrap();
        metrics
            .emit(&[sample("soil_queue_depth", Kind::Gauge, 9.0)])
            .unwrap();
        metrics
            .emit(&[sample("soil_queue_depth", Kind::Gauge, 1.0)])
            .unwrap();
        let values: BTreeMap<_, _> = metrics
            .snapshot()
            .into_iter()
            .map(|s| (s.name, s.value))
            .collect();
        assert_eq!(values["soil_builds_total"], 5.0);
        assert_eq!(values["soil_queue_depth"], 1.0);
    }

    #[test]
    fn label_order_is_the_same_series() {
        let metrics = Metrics::new();
        metrics
            .emit(&[labelled(
                "soil_agents",
                Kind::Gauge,
                1.0,
                &[("host", "batty"), ("phase", "working")],
            )])
            .unwrap();
        metrics
            .emit(&[labelled(
                "soil_agents",
                Kind::Gauge,
                2.0,
                &[("phase", "working"), ("host", "batty")],
            )])
            .unwrap();
        assert_eq!(metrics.snapshot().len(), 1);
    }

    #[test]
    fn a_second_kind_for_one_series_is_refused() {
        let metrics = Metrics::new();
        metrics
            .emit(&[sample("soil_thing", Kind::Gauge, 1.0)])
            .unwrap();
        assert_eq!(
            metrics.emit(&[sample("soil_thing", Kind::Counter, 1.0)]),
            Err(MetricsError::Invalid)
        );
    }

    #[test]
    fn bad_names_and_values_are_refused() {
        let metrics = Metrics::new();
        for bad in [
            sample("1starts_with_digit", Kind::Gauge, 1.0),
            sample("has-dash", Kind::Gauge, 1.0),
            sample("has space", Kind::Gauge, 1.0),
            sample("", Kind::Gauge, 1.0),
            sample("nan", Kind::Gauge, f64::NAN),
            sample("negative_counter", Kind::Counter, -1.0),
        ] {
            assert_eq!(metrics.emit(&[bad]), Err(MetricsError::Invalid));
        }
    }

    #[test]
    fn a_label_value_with_a_quote_or_newline_is_refused() {
        let metrics = Metrics::new();
        for bad in [&["x\"y"][..], &["line\nbreak"][..]] {
            let mut sample = labelled("soil_agents", Kind::Gauge, 1.0, &[("host", "batty")]);
            sample.labels.insert("note".to_owned(), bad[0].to_owned());
            assert_eq!(metrics.emit(&[sample]), Err(MetricsError::Invalid));
        }
    }

    #[test]
    fn rendering_is_prometheus_text_with_one_help_and_type_per_name() {
        let metrics = Metrics::new();
        let mut s = labelled(
            "soil_agents",
            Kind::Gauge,
            3.0,
            &[("phase", "working"), ("host", "batty")],
        );
        s.help = Some("Agents by phase".to_owned());
        s.unit = Some("agents".to_owned());
        metrics.emit(&[s]).unwrap();
        let text = metrics.render();
        assert!(
            text.contains("# HELP soil_agents Agents by phase\n"),
            "{text}"
        );
        assert!(text.contains("# TYPE soil_agents gauge\n"), "{text}");
        assert!(text.contains("# UNIT soil_agents agents\n"), "{text}");
        assert!(
            text.contains("soil_agents{host=\"batty\",phase=\"working\"} 3\n"),
            "{text}"
        );
        assert_eq!(text.matches("# TYPE soil_agents").count(), 1);
        assert!(text.ends_with("# EOF\n"), "{text}");
    }

    #[test]
    fn identity_labels_are_host_owned_and_guest_cannot_forge_them() {
        let metrics = Metrics::with_scope(MetricScope::new("metrics-qual").with_instance("a"));
        metrics
            .emit(&[sample("soil_probe", Kind::Gauge, 1.0)])
            .unwrap();
        let text = metrics.render();
        assert!(
            text.contains("soil_probe{spore=\"metrics-qual\",instance=\"a\"} 1"),
            "{text}"
        );

        let mut forged = sample("soil_probe_forged", Kind::Gauge, 1.0);
        forged.labels.insert("spore".to_owned(), "other".to_owned());
        assert_eq!(metrics.emit(&[forged]), Err(MetricsError::Invalid));
    }

    #[test]
    fn histograms_render_cumulative_buckets_and_survive_a_counter_reset() {
        let metrics = Metrics::new();
        let mut observe = sample("soil_request_seconds", Kind::Histogram, 0.0);
        observe.help = Some("Request duration".to_owned());
        observe.unit = Some("seconds".to_owned());
        observe.buckets = vec![0.1, 0.5, 1.0];
        for value in [0.05, 0.2, 2.0] {
            observe.value = value;
            metrics.emit(&[observe.clone()]).unwrap();
        }
        let text = metrics.render();
        assert!(
            text.contains("soil_request_seconds_bucket{le=\"0.1\"} 1"),
            "{text}"
        );
        assert!(
            text.contains("soil_request_seconds_bucket{le=\"0.5\"} 2"),
            "{text}"
        );
        assert!(
            text.contains("soil_request_seconds_bucket{le=\"1\"} 2"),
            "{text}"
        );
        assert!(
            text.contains("soil_request_seconds_bucket{le=\"+Inf\"} 3"),
            "{text}"
        );
        assert!(text.contains("soil_request_seconds_sum 2.25"), "{text}");
        assert!(text.contains("soil_request_seconds_count 3"), "{text}");

        // A histogram's bucket layout is part of its identity.
        let mut changed = observe.clone();
        changed.buckets = vec![0.2, 1.0];
        assert_eq!(metrics.emit(&[changed]), Err(MetricsError::Invalid));

        // An explicit reset is the same observation Prometheus makes after a
        // process restart: the next counter sample starts from zero again.
        metrics
            .emit(&[sample("soil_requests_total", Kind::Counter, 4.0)])
            .unwrap();
        assert_eq!(metrics.reset(Some("soil_requests_total")).unwrap(), 1);
        metrics
            .emit(&[sample("soil_requests_total", Kind::Counter, 1.0)])
            .unwrap();
        let values: BTreeMap<_, _> = metrics
            .snapshot()
            .into_iter()
            .map(|s| (s.name, s.value))
            .collect();
        assert_eq!(values["soil_requests_total"], 1.0);
    }

    #[test]
    fn a_unit_that_is_not_a_name_suffix_is_kept_but_not_rendered() {
        let metrics = Metrics::new();
        let mut s = sample("soil_queue_depth", Kind::Gauge, 1.0);
        s.unit = Some("bytes".to_owned());
        metrics.emit(&[s]).unwrap();
        let text = metrics.render();
        assert!(!text.contains("# UNIT"), "{text}");
        assert_eq!(metrics.snapshot()[0].unit.as_deref(), Some("bytes"));
    }

    #[test]
    fn cardinality_budgets_fail_closed() {
        let metrics = Metrics::new();
        for i in 0..MAX_SERIES {
            metrics
                .emit(&[labelled(
                    "soil_series",
                    Kind::Gauge,
                    i as f64,
                    &[("id", &i.to_string())],
                )])
                .unwrap();
        }
        assert_eq!(
            metrics.emit(&[labelled("soil_series", Kind::Gauge, 1.0, &[("id", "over")],)]),
            Err(MetricsError::OverBudget)
        );

        let mut too_many_labels = sample("soil_labels", Kind::Gauge, 1.0);
        for i in 0..=MAX_LABELS {
            too_many_labels
                .labels
                .insert(format!("label_{i}"), "x".to_owned());
        }
        assert_eq!(
            metrics.emit(&[too_many_labels]),
            Err(MetricsError::OverBudget)
        );
    }
}
