//! Plan counters of debug builds.
//!
//! Per quickened form, how often a site installed it and how
//! often it missed; per plan variant inside a form, how often a site installed it and how often
//! its fast path ran; per canonical opcode, failed and given-up specialisation attempts.
//!
//! `--cache-stats` appends them to its report as `plan-stats` lines in a debug build
//! ([`report`]), so a plan that a workload never installs, or installs and never takes, shows
//! up as a zero next to the executions the counting driver saw. Release builds compile every
//! counter to nothing.
//!
//! A variant is a fast path inside one quickened form, named by a static label (`"append"`,
//! `"len"`, `"bound"`, …); the label `""` stands for the form itself. The counters are
//! process-wide (every thread and interpreter) and never touch the garbage-collected heap.

use abi::Op;

#[cfg(debug_assertions)]
use std::collections::BTreeMap;
#[cfg(debug_assertions)]
use std::fmt::Write;
#[cfg(debug_assertions)]
use std::sync::{Mutex, PoisonError};

/// The counters of one form or variant.
#[cfg(debug_assertions)]
#[derive(Clone, Copy, Default)]
struct Counts {
    installed: u64,
    taken: u64,
    misses: u64,
    failed: u64,
    disabled: u64,
}

/// Counters by opcode byte and variant label.
#[cfg(debug_assertions)]
static TABLE: Mutex<BTreeMap<(u8, &'static str), Counts>> = Mutex::new(BTreeMap::new());

/// Applies `update` to the counters of `op`'s `variant`.
#[cfg(debug_assertions)]
fn bump(op: Op, variant: &'static str, update: impl FnOnce(&mut Counts)) {
    let mut table = TABLE.lock().unwrap_or_else(PoisonError::into_inner);
    update(table.entry((op as u8, variant)).or_default());
}

/// Counts a site switching to `form` (`variant` `""`) or installing one of its variants.
#[inline(always)]
pub fn installed(form: Op, variant: &'static str) {
    #[cfg(debug_assertions)]
    bump(form, variant, |counts| counts.installed += 1);
    #[cfg(not(debug_assertions))]
    let _ = (form, variant);
}

/// Counts one run of `variant`'s fast path in the quickened `form`.
#[inline(always)]
pub fn taken(form: Op, variant: &'static str) {
    #[cfg(debug_assertions)]
    bump(form, variant, |counts| counts.taken += 1);
    #[cfg(not(debug_assertions))]
    let _ = (form, variant);
}

/// Counts a guard miss in the quickened `form`.
#[inline(always)]
pub fn missed(form: Op) {
    #[cfg(debug_assertions)]
    bump(form, "", |counts| counts.misses += 1);
    #[cfg(not(debug_assertions))]
    let _ = form;
}

/// Counts a failed specialisation attempt at a `canonical` site, and whether the site gave up.
#[inline(always)]
pub fn failed(canonical: Op, disabled: bool) {
    #[cfg(debug_assertions)]
    bump(canonical, "", |counts| {
        counts.failed += 1;
        counts.disabled += u64::from(disabled);
    });
    #[cfg(not(debug_assertions))]
    let _ = (canonical, disabled);
}

/// The `plan-stats` lines of a debug build (empty in a release build), given the counting
/// driver's executions per opcode byte.
///
/// One line per opcode with counters, `plan-stats op=NAME installed=N executed=N misses=N
/// failed=N disabled=N`, followed by one line per variant of it, `plan-stats op=NAME
/// variant=LABEL installed=N taken=N`.
pub fn report(executions: &[u64; 256]) -> String {
    #[cfg(debug_assertions)]
    {
        let table = TABLE.lock().unwrap_or_else(PoisonError::into_inner);
        let mut text = String::new();
        for (&(byte, variant), counts) in table.iter() {
            let name = Op::from_u8(byte).map_or("?", Op::name);
            let _ = if variant.is_empty() {
                writeln!(
                    text,
                    "plan-stats op={name} installed={} executed={} misses={} failed={} disabled={}",
                    counts.installed,
                    executions[usize::from(byte)],
                    counts.misses,
                    counts.failed,
                    counts.disabled,
                )
            } else {
                writeln!(
                    text,
                    "plan-stats op={name} variant={variant} installed={} taken={}",
                    counts.installed, counts.taken,
                )
            };
        }
        text
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = executions;
        String::new()
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    fn report_lists_forms_and_variants_with_their_counts() {
        installed(Op::CALL_METHOD_NATIVE, "");
        installed(Op::CALL_METHOD_NATIVE, "test_variant");
        taken(Op::CALL_METHOD_NATIVE, "test_variant");
        taken(Op::CALL_METHOD_NATIVE, "test_variant");
        failed(Op::CALL_KW, true);
        let mut executions = [0; 256];
        executions[Op::CALL_METHOD_NATIVE as usize] = 7;
        let text = report(&executions);
        assert!(
            text.contains(
                "plan-stats op=CALL_METHOD_NATIVE variant=test_variant installed=1 taken=2\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("plan-stats op=CALL_METHOD_NATIVE installed="),
            "{text}"
        );
        assert!(text.contains(" executed=7 "), "{text}");
        assert!(
            text.contains("plan-stats op=CALL_KW installed=0 "),
            "{text}"
        );
    }
}
