//! Per-kernel observations from `--jit-dump=trace`. A trace of a helper, or a compiled
//! loop that no caller entered, is not evidence that the kernel ran as native code.

use std::collections::BTreeMap;

use super::{Batch, Language, Mode};
use crate::process::Failure;

/// A verifier rejection is a finding, even if a different trace ran in the same kernel.
pub(super) fn invalid_ir(log: &str) -> Option<&str> {
    log.lines()
        .find(|line| line.starts_with("[jit] ") && line.contains("invalid IR:"))
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Seen {
    #[default]
    None,
    Installed,
    Entered,
}

/// One generated code object can have several root, side or retired trace summaries.
fn observation(line: &str) -> Option<(u64, Seen)> {
    let (_, summary) = line
        .strip_prefix("[jit] summary trace ")?
        .split_once(" at k")?;
    let (seed, counters) = summary.split_once(" pc ")?;
    let seed = seed.parse().ok()?;
    let counter = |label| -> Option<u64> {
        let (prefix, _) = counters.split_once(label)?;
        prefix.rsplit_once(' ')?.1.parse().ok()
    };
    let seen = if counter(" slow entries")? > 0 || counter(" fast entries")? > 0 {
        Seen::Entered
    } else {
        Seen::Installed
    };
    Some((seed, seen))
}

#[derive(Default)]
struct Row {
    kernels: usize,
    installed: usize,
    entered: usize,
    families: BTreeMap<&'static str, bool>,
    missing: Vec<(u64, &'static str, &'static str)>,
}

/// Separate counters per language and mode, reusing the per-batch hit buffer.
#[derive(Default)]
pub(super) struct Coverage {
    rows: BTreeMap<(&'static str, &'static str), Row>,
    hits: Vec<Seen>,
}

impl Coverage {
    /// Record the strongest observation of each kernel exactly once, including kernels
    /// without a trace. This is called only on passing, trace-enabled runs.
    pub(super) fn record(&mut self, log: &str, batch: Batch, lang: Language, mode: &Mode) {
        self.hits.clear();
        self.hits.resize(batch.count, Seen::None);
        for (seed, seen) in log.lines().filter_map(observation) {
            if let Some(hit) = self.hits.get_mut(seed.wrapping_sub(batch.seed) as usize) {
                *hit = (*hit).max(seen);
            }
        }
        let row = self.rows.entry((lang.extension(), mode.name)).or_default();
        for (index, &seen) in self.hits.iter().enumerate() {
            let seed = batch.seed.wrapping_add(index as u64);
            let family = batch.selection.name(seed);
            if seen != Seen::Entered
                && let Some(form) = batch.selection.matrix_form(seed)
            {
                row.missing.push((seed, family, form));
            }
            row.kernels += 1;
            row.installed += usize::from(seen >= Seen::Installed);
            row.entered += usize::from(seen == Seen::Entered);
            *row.families.entry(family).or_default() |= seen == Seen::Entered;
        }
    }

    /// Combine disjoint batches without counting an entered family twice.
    pub(super) fn merge(&mut self, other: Self) {
        for (key, counts) in other.rows {
            let row = self.rows.entry(key).or_default();
            row.kernels += counts.kernels;
            row.installed += counts.installed;
            row.entered += counts.entered;
            row.missing.extend(counts.missing);
            for (family, hit) in counts.families {
                *row.families.entry(family).or_default() |= hit;
            }
        }
    }

    /// Report direct kernel entries separately from successful output comparisons.
    pub(super) fn report(self, eligible: usize) -> Result<(), Failure> {
        let mut missed = 0;
        for ((language, mode), mut row) in self.rows {
            let gaps: Vec<_> = row
                .families
                .iter()
                .filter_map(|(&name, &hit)| (!hit).then_some(name))
                .collect();
            let generated = row.families.len();
            println!(
                "coverage {language}/{mode}: {} kernels, {} installed, {} entered; primary families: {generated}/{eligible} generated, {}/{eligible} entered",
                row.kernels,
                row.installed,
                row.entered,
                generated - gaps.len()
            );
            if !gaps.is_empty() {
                println!("  no kernel entry observed: {}", gaps.join(", "));
            }
            missed += row.missing.len();
            row.missing.sort_unstable();
            for (seed, family, form) in row.missing {
                println!("  no native entry: {family}/{form} seed={seed}");
            }
        }
        if missed != 0 {
            return Err(Failure::new(format!(
                "jitfuzz: {missed} missing kernel entries in exhaustive sweep"
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Batch, Coverage, Language, Mode, Seen, invalid_ir, observation};
    use crate::jitfuzz::kernel::Selection;

    #[test]
    fn one_hot_form_does_not_hide_a_cold_form_of_the_same_family() {
        let mut selection = Selection::named("send").unwrap();
        selection.exhaust(u64::MAX);
        let mode = Mode {
            name: "jit",
            flags: &["--jit=on"],
        };
        let batch = Batch {
            seed: u64::MAX,
            count: 2,
            selection,
        };
        let log = "[jit] summary trace 1 Loop at k18446744073709551615 pc 9: 32 bytes, 2 slow entries, 0 fast entries
[jit] summary trace 2 Loop at k0 pc 8: 32 bytes, 0 slow entries, 0 fast entries";
        let mut results = Coverage::default();
        let mut worker = Coverage::default();
        worker.record(log, batch, Language::Py, &mode);
        results.merge(worker);
        assert!(results.report(selection.len()).is_err());
    }

    #[test]
    fn verifier_rejection_is_not_an_ordinary_trace_abort() {
        let ordinary = "[jit] abort at pc 5: inner loop (penalty)";
        let rejected =
            "[jit] abort side trace of trace 3 exit 5: invalid IR: ERRCHK needs a val (penalty)";
        assert_eq!(invalid_ir(ordinary), None);
        assert_eq!(
            invalid_ir(&format!("{ordinary}\n{rejected}")),
            Some(rejected)
        );
    }

    #[test]
    fn helper_entries_and_zero_entry_installs_do_not_count_as_kernel_execution() {
        for (name, slow, fast, expected) in [
            ("k42.<locals>.read", 9, 0, None),
            ("k42", 0, 0, Some((42, Seen::Installed))),
            ("k42", 1, 0, Some((42, Seen::Entered))),
            ("k42", 0, 1, Some((42, Seen::Entered))),
        ] {
            let line = format!(
                "[jit] summary trace 3 Loop (retired) at {name} pc 11: 112 bytes, {slow} slow entries, {fast} fast entries, 0 measured (avg 0 model ns), 2 counted exits []"
            );
            assert!(observation(&line) == expected, "{line}");
        }
    }
}
