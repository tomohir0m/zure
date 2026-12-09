//! Plain-text table and Markdown report.

use crate::compare::Verdict;
use crate::config::Config;
use crate::engine::{LocateReport, Results};
use crate::trace::{Growth, Hit, Shape, TraceResult};
use std::fmt::Write;

pub fn sci(x: f64) -> String {
    if x == 0.0 {
        "0.0".into()
    } else if x.is_infinite() {
        "inf".into()
    } else {
        format!("{x:.1e}")
    }
}

pub fn ulp(u: u64) -> String {
    if u == 0 {
        "0".into()
    } else if u == u64::MAX {
        "inf".into()
    } else if u < 100_000 {
        u.to_string()
    } else {
        format!("{:.1e}", u as f64)
    }
}

pub fn table(r: &Results) -> String {
    let w = r.builds.iter().map(|b| b.label.chars().count()).max().unwrap_or(5).max(5);
    let mut s = format!("{:<w$}  {:>11}  {:>9}  verdict\n", "build", "max_rel_err", "max_ulp");
    for b in &r.builds {
        let (rel, u) = match &b.diff {
            Some(d) => (sci(d.max_rel), ulp(d.max_ulp)),
            None => ("-".into(), "-".into()),
        };
        let _ = writeln!(s, "{:<w$}  {:>11}  {:>9}  {}", b.label, rel, u, b.verdict.text());
    }
    if r.noise_max > 0.0 {
        let _ = writeln!(s, "noise floor (max abs): {}", sci(r.noise_max));
    }
    s
}

pub fn hit_text(h: &Hit) -> String {
    let file = if h.file.is_empty() { String::new() } else { format!("{}, ", h.file) };
    format!(
        "{file}subroutine {} (call #{}, {})\n  variable: {}{}\n  baseline = {:.15e}\n  target   = {:.15e}\n  rel = {}, ulp = {}, {} value(s) differ\n  origin: {}\n  stack: {}",
        h.unit,
        h.call,
        h.at,
        h.var,
        h.index,
        h.base,
        h.target,
        sci(h.rel),
        ulp(h.ulp),
        h.n_diff,
        h.where_,
        h.stack.join(" > ")
    )
}

/// Levels of the sparkline, 1e-16 to 1 in equal steps of the log scale.
pub const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Sparkline of the running maximum of the growth on a fixed log scale, 1e-16 (▁) to 1 (█),
/// so routines without a difference between others do not break it up and the height is
/// comparable between runs; `×` from where a value is NaN or Inf on one side.
pub fn sparkline(g: &Growth) -> String {
    let mut m = 0.0f64;
    g.rel
        .iter()
        .map(|v| {
            m = m.max(*v);
            match m {
                x if !x.is_finite() => '×',
                x if x <= 0.0 => '·',
                x => BARS[((x.log10() + 16.0) / 16.0 * 7.0).round().clamp(0.0, 7.0) as usize],
            }
        })
        .collect()
}

fn decades(d: f64) -> String {
    match d.round() as i64 {
        1 => "1 decade".into(),
        n => format!("{n} decades"),
    }
}

/// Two lines: the sparkline with the first and the largest difference, then the shape. None
/// for fewer than three spans: nothing to see.
fn growth_text(g: &Growth) -> Option<String> {
    if g.rel.len() < 3 {
        return None;
    }
    let nz = || g.rel.iter().cloned().filter(|v| *v > 0.0 && v.is_finite());
    let what = match g.shape.as_ref()? {
        Shape::Flat => "stays near the first difference".to_string(),
        Shape::Steady { decades: d } => format!("grows steadily over {} (rounding amplified: chaotic or ill-conditioned)", decades(*d)),
        Shape::Jump { decades: d, record } => format!("jumps by {} around record {record} (a branch taken differently or a bug)", decades(*d)),
        Shape::NonFinite { record } => format!("a value becomes NaN or Inf on one side around record {record}"),
    };
    // both ends on the same scale as the sparkline
    let range = match Some(g.first).filter(|f| *f > 0.0).or(nz().next()) {
        Some(f) => {
            // a span with NaN or Inf may also hold the first finite difference
            let peak = if g.rel.iter().any(|v| v.is_infinite()) { "inf".into() } else { sci(nz().fold(f, f64::max)) };
            format!("  rel {} → {peak}", sci(f))
        }
        None => String::new(),
    };
    Some(format!("growth: {}{range}
  records {}–{}: {what}", sparkline(g), g.from, g.to))
}

/// `growth`: show how the difference grows (not for identical outputs, where differences in
/// the trace are uninitialized or unused values)
pub fn trace_text(t: &TraceResult, growth: bool) -> String {
    let mut s = String::new();
    if let Some(h) = &t.first_diff {
        let _ = writeln!(s, "→ first zure: {}", hit_text(h));
    }
    if let Some(h) = &t.first_significant {
        let same = t.first_diff.as_ref().map_or(false, |f| f.record == h.record);
        if !same {
            let _ = writeln!(s, "→ first beyond tolerance: {}", hit_text(h));
        }
    }
    if let Some(d) = &t.divergence {
        let _ = writeln!(s, "control flow: {d}");
    }
    if t.truncated {
        let _ = writeln!(s, "(trace truncated at locate.trace_limit)");
    }
    let _ = writeln!(s, "{} trace records compared", t.records);
    if let Some(g) = t.growth.as_ref().filter(|_| growth).and_then(growth_text) {
        let _ = writeln!(s, "{g}");
    }
    s
}

pub fn locate_text(r: &LocateReport) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "target {} vs baseline {}: {}", r.target, r.baseline, r.verdict.text());
    if !r.files.is_empty() {
        let _ = writeln!(s, "files: {}", r.files.join(", "));
    }
    if let Some(n) = &r.files_note {
        let _ = writeln!(s, "files: {n}");
    }
    if let Some(t) = &r.trace {
        s += &trace_text(t, r.verdict != Verdict::Identical);
    }
    if let Some(n) = &r.trace_note {
        let _ = writeln!(s, "note: {n}");
    }
    if let Some(h) = &r.loop_hit {
        let _ = writeln!(s, "→ loop: {}", hit_text(h));
    }
    if let Some(n) = &r.loop_note {
        let _ = writeln!(s, "loop: {n}");
    }
    for f in &r.fixes {
        let to = if f.files.is_empty() { "the whole build".to_string() } else { f.files.join(", ") };
        let _ = writeln!(s, "✓ fix: add {} to {to} → {}", f.flags.join(" "), f.verdict.text());
    }
    if let Some(n) = &r.fix_note {
        let _ = writeln!(s, "fix: {n}");
    }
    for h in &r.hints {
        let _ = writeln!(s, "hint: {h}");
    }
    s
}

pub fn hints(cfg: &Config, bi: usize, ti: usize, r: &LocateReport) -> Vec<String> {
    let (b, t) = (&cfg.builds[bi], &cfg.builds[ti]);
    let has = |k: &str| t.flags.iter().any(|f| f.contains(k)) && !b.flags.iter().any(|f| f.contains(k));
    // the loop search names the routine most precisely
    let unit = r
        .loop_hit
        .as_ref()
        .or_else(|| r.trace.as_ref().and_then(|t| t.first_diff.as_ref().or(t.first_significant.as_ref())))
        .map(|h| h.culprit.clone())
        .unwrap_or_else(|| "the culprit routine".into());
    let found = r.loop_hit.is_some() || r.trace.as_ref().is_some_and(|t| t.first_diff.is_some() || t.first_significant.is_some());
    // identical outputs and no difference traced: nothing to fix
    if !found && r.verdict == Verdict::Identical {
        return vec![];
    }
    let mut v = Vec::new();
    if !cfg.same_sources(bi, ti) {
        v.push(format!("the builds compile different sources: compare {unit} with its counterpart in the other sources"));
    }
    if has("fast-math") || has("Ofast") || has("fp-model=fast") || has("ffp-model=fast") {
        v.push(format!(
            "fast-math allows reassociation and reciprocal approximation; build {unit} with -fno-fast-math (or -fp-model=precise) or fix the summation order"
        ));
    }
    if has("march=native") || has("mfma") || has("xHost") || has("march=") || has("mcpu=") {
        v.push(format!("FMA contraction changes rounding; try -ffp-contract=off for {unit}"));
    }
    if has("O3") || has("ftree-vectorize") {
        let lp = r.loop_hit.as_ref().and_then(|h| h.at.strip_prefix("after loop at line ")).map(|l| format!("the loop at line {l} of {unit}"));
        v.push(format!("vectorized reductions reorder sums; check {}", lp.unwrap_or_else(|| format!("loops accumulating values in {unit}"))));
    }
    if cfg.compiler_cmd(&b.compiler) != cfg.compiler_cmd(&t.compiler) {
        v.push(format!(
            "different runtime libraries: intrinsics (EXP, LOG, SIN, **) may round differently in {unit}"
        ));
    }
    if r.files_note.as_deref().map_or(false, |n| n.contains("link-time")) {
        v.push("link-time flags change the FP environment (flush-to-zero / denormals-are-zero)".into());
    }
    if let Some(t) = &r.trace {
        if let (Some(f), Some(s)) = (&t.first_diff, &t.first_significant) {
            let shape = t.growth.as_ref().and_then(|g| g.shape.clone());
            if let (Some(Shape::Jump { record, .. }), Verdict::Zure) = (&shape, r.verdict) {
                v.push(format!("the difference jumps around trace record {record}: compare the branches taken there"));
            } else if let (Some(Shape::NonFinite { record }), Verdict::Zure) = (&shape, r.verdict) {
                v.push(format!("a value becomes NaN or Inf around trace record {record}: look for a division by zero, overflow or an invalid argument there"));
            } else if s.record > f.record && r.verdict == Verdict::Zure {
                v.push(
                    "tiny first difference grows over time: the computation amplifies rounding (chaotic or ill-conditioned); compare statistics rather than trajectories, or accept it as noise"
                        .into(),
                );
            }
        }
    }
    if v.is_empty() {
        v.push(format!("inspect {unit} for order-dependent floating-point operations"));
    }
    v
}

pub fn markdown(cfg: &Config, r: &Results) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "# zure report: {}\n", r.project);
    let _ = writeln!(s, "baseline: `{}`  ", r.baseline);
    if let Some(t) = &r.tol {
        let _ = writeln!(
            s,
            "tolerance: abs {} / rel {} / ulp {} ({})  ",
            sci(t.abs),
            sci(t.rel),
            t.ulp,
            if t.f32 { "f32" } else { "f64" }
        );
    }
    let _ = writeln!(s, "noise: {} baseline runs, floor {}\n", r.noise_runs, sci(r.noise_max));
    let _ = writeln!(s, "| build | max_abs | max_rel | max_ulp | differ | verdict |");
    let _ = writeln!(s, "|---|---|---|---|---|---|");
    for b in &r.builds {
        match &b.diff {
            Some(d) => {
                let _ = writeln!(
                    s,
                    "| `{}` | {} | {} | {} | {}/{} | {} |",
                    b.label,
                    sci(d.max_abs),
                    sci(d.max_rel),
                    ulp(d.max_ulp),
                    d.n_differ,
                    d.n_values,
                    b.verdict.text()
                );
            }
            None => {
                let _ = writeln!(s, "| `{}` | - | - | - | - | {} |", b.label, b.verdict.text());
            }
        }
    }
    for b in &r.builds {
        if let Some(e) = &b.error {
            let _ = writeln!(s, "\n## `{}` failed\n\n```\n{e}\n```", b.label);
        }
        let Some(d) = &b.diff else { continue };
        if d.n_differ == 0 && d.structural.is_none() {
            continue;
        }
        let _ = writeln!(s, "\n## `{}` — {}\n", b.label, b.verdict.text());
        if let Some(st) = &d.structural {
            let _ = writeln!(s, "structural difference: {st}\n");
        }
        if let Some(f) = &d.first_fail {
            let _ = writeln!(s, "first failing value: {} line {} col {}\n", f.output, f.line, f.col);
        }
        let _ = writeln!(s, "| output | line | col | baseline | target | rel | ulp |");
        let _ = writeln!(s, "|---|---|---|---|---|---|---|");
        for w in d.worst.iter().take(10) {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {:.15e} | {:.15e} | {} | {} |",
                w.output,
                w.line,
                w.col,
                w.base,
                w.target,
                sci(w.rel),
                ulp(w.ulp)
            );
        }
        if let Some(l) = r.locates.get(&b.label) {
            let _ = writeln!(s, "\n### locate\n\n```\n{}```", locate_text(l));
        } else if b.verdict == Verdict::Zure {
            let _ = writeln!(s, "\nrun `zure locate \"{}\"` to find the origin.", b.label);
        }
    }
    let _ = cfg;
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_sparkline() {
        let g = |rel: Vec<f64>| Growth { from: 1, to: rel.len() as u64, rel, first: 0.0, shape: None };
        // fixed scale, running maximum
        assert_eq!(sparkline(&g(vec![0.0, 1e-16, 1e-15, 1e-12, 0.0, 1e-14])), "·▁▁▃▃▃");
        assert_eq!(sparkline(&g(vec![1e-16, 2e-16])), "▁▁");
        assert_eq!(sparkline(&g(vec![1e-3, 1.0, 50.0])), "▇██");
        assert_eq!(sparkline(&g(vec![1e-15, f64::INFINITY, 1e-15])), "▁××");
        assert_eq!(decades(1.2), "1 decade");
        let nf = |rel: Vec<f64>, first: f64| Growth { from: 2, to: 6, rel, first, shape: Some(Shape::NonFinite { record: 2 }) };
        let t = growth_text(&nf(vec![f64::INFINITY; 3], 0.0)).unwrap();
        assert_eq!(t, "growth: ×××
  records 2–6: a value becomes NaN or Inf on one side around record 2");
        // too few spans
        assert!(growth_text(&nf(vec![f64::INFINITY; 2], 0.0)).is_none());
        // the first finite difference and the NaN in one span
        let t = growth_text(&nf(vec![f64::INFINITY; 3], 8.9e-16)).unwrap();
        assert!(t.starts_with("growth: ×××  rel 8.9e-16 → inf
"), "{t}");
    }
}
