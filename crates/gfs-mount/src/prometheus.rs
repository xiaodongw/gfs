//! The daemon's metrics, in Prometheus's text exposition format.
//!
//! Rendered by hand from counters the daemon keeps anyway -- the request
//! trace's atomics, the reports `gfs inspect` reads -- rather than through a
//! `metrics` recorder. The server's recorder keeps raw histogram samples until
//! a scrape or an upkeep pass drains them; a daemon answering ~27 000 requests
//! a second that nobody scrapes would grow without bound. Fixed buckets in
//! atomics cost the same whether anyone looks or not.
//!
//! Labels are the workspace and small closed sets (operation, area, control
//! request). Never a process or a path: a build spawns thousands of processes
//! and every label value is a series Prometheus keeps. Those belong in the
//! operation log ([`crate::oplog`]).

use std::fmt::Write;

use crate::trace::{Area, Latency, Op, RequestTrace, BUCKETS_MICROS};

/// A metrics page under construction. Samples are grouped by family as they
/// arrive, because the format requires each family's samples to be
/// contiguous and the page is written mount by mount.
#[derive(Debug, Default)]
pub struct Exposition {
  families: Vec<Family>,
  index: std::collections::HashMap<&'static str, usize>,
}

#[derive(Debug)]
struct Family {
  header: String,
  samples: String,
}

impl Exposition {
  fn family(&mut self, name: &'static str, kind: &str, help: &str) -> &mut String {
    let i = *self.index.entry(name).or_insert_with(|| {
      self.families.push(Family {
        header: format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"),
        samples: String::new(),
      });
      self.families.len() - 1
    });
    &mut self.families[i].samples
  }

  fn sample(
    out: &mut String,
    name: &str,
    labels: &[(&str, &str)],
    value: impl std::fmt::Display,
  ) {
    out.push_str(name);
    if !labels.is_empty() {
      out.push('{');
      for (i, (key, val)) in labels.iter().enumerate() {
        if i > 0 {
          out.push(',');
        }
        let _ = write!(out, "{key}=\"{}\"", escape(val));
      }
      out.push('}');
    }
    let _ = writeln!(out, " {value}");
  }

  pub fn gauge(&mut self, name: &'static str, help: &str, labels: &[(&str, &str)], value: f64) {
    let out = self.family(name, "gauge", help);
    Self::sample(out, name, labels, value);
  }

  pub fn counter(&mut self, name: &'static str, help: &str, labels: &[(&str, &str)], value: u64) {
    let out = self.family(name, "counter", help);
    Self::sample(out, name, labels, value);
  }

  /// A latency distribution in seconds, from microsecond buckets.
  pub fn histogram(
    &mut self,
    name: &'static str,
    help: &str,
    labels: &[(&str, &str)],
    latency: &Latency,
  ) {
    use std::sync::atomic::Ordering::Relaxed;
    let out = self.family(name, "histogram", help);
    let bucket = format!("{name}_bucket");
    let mut cumulative = 0;
    for (i, count) in latency.buckets.iter().enumerate() {
      cumulative += count.load(Relaxed);
      let le = match BUCKETS_MICROS.get(i) {
        Some(micros) => format!("{}", *micros as f64 / 1e6),
        None => "+Inf".to_string(),
      };
      let mut with_le = labels.to_vec();
      with_le.push(("le", &le));
      Self::sample(out, &bucket, &with_le, cumulative);
    }
    Self::sample(out, &format!("{name}_sum"), labels, latency.micros.load(Relaxed) as f64 / 1e6);
    Self::sample(out, &format!("{name}_count"), labels, latency.count.load(Relaxed));
  }

  pub fn finish(self) -> String {
    let mut text = String::new();
    for family in self.families {
      text.push_str(&family.header);
      text.push_str(&family.samples);
    }
    text
  }
}

fn escape(value: &str) -> String {
  value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n")
}

/// The request trace's families for one workspace. Operations that never
/// happened are left out rather than written as zero-filled histograms.
pub fn requests(out: &mut Exposition, workspace: &str, trace: &RequestTrace) {
  for op in Op::ALL {
    for area in Area::ALL {
      let latency = trace.latency(*op, area);
      if latency.count.load(std::sync::atomic::Ordering::Relaxed) == 0 {
        continue;
      }
      out.histogram(
        "gfs_fuse_request_seconds",
        "FUSE requests by operation and area (tree or .git), daemon-side time from arrival to reply.",
        &[("workspace", workspace), ("op", op.as_str()), ("area", area.as_str())],
        latency,
      );
    }
  }
  out.counter(
    "gfs_fuse_negative_lookups_total",
    "Lookups answered \"no such name\".",
    &[("workspace", workspace)],
    trace.negative_lookups(),
  );
}

/// Control-socket requests (`gfs status`, the fsmonitor hook, `gfs unmount`, ...).
pub fn control(out: &mut Exposition, workspace: &str, trace: &RequestTrace) {
  for (request, latency) in trace.control_latency() {
    out.histogram(
      "gfs_control_request_seconds",
      "Control-socket requests by name, from the request line to the reply.",
      &[("workspace", workspace), ("request", request)],
      &latency,
    );
  }
}

/// Every numeric field of a serialized stats struct, as one counter family
/// each (`<prefix>_<field>_total`), so a new field is exported without
/// touching this module.
pub fn counters_of(
  out: &mut Exposition,
  prefix: &str,
  help: &str,
  labels: &[(&str, &str)],
  stats: &impl serde::Serialize,
) {
  let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(stats) else {
    return;
  };
  for (field, value) in fields {
    if let Some(value) = value.as_u64() {
      // Family names are leaked once per distinct field: a fixed, small set.
      let name: &'static str = intern(format!("{prefix}_{field}_total"));
      out.counter(name, help, labels, value);
    }
  }
}

fn intern(name: String) -> &'static str {
  use std::collections::HashSet;
  use std::sync::{Mutex, OnceLock};
  static NAMES: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
  let mut names = NAMES.get_or_init(Mutex::default).lock().expect("metric names");
  if let Some(existing) = names.get(name.as_str()) {
    return existing;
  }
  let leaked: &'static str = Box::leak(name.into_boxed_str());
  names.insert(leaked);
  leaked
}
