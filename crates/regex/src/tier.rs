//! The tier policy every front end shares (`_sre`, JavaScript `RegExp`, the Rust API).
//!
//! A pattern's first matches run in its portable tier, which needs no preparation: SRE words
//! for Python, [`crate::interp::Program`] (or the JavaScript backtracker) otherwise. Its
//! compiled tier (native code, the lazy DFA, and for `_sre` the translation to [`crate::hir`]
//! with the Unicode sets it needs) is prepared only once the pattern has done enough work in the
//! portable tier to pay for it, or before a single search long enough to pay for it alone. Like
//! [Irregexp's tier-up](https://v8.dev/blog/regexp-tier-up), a pattern used once on a short
//! subject never compiles; unlike it, the trigger is work done, not calls made, so a pattern
//! matched over a long subject compiles at once and one matched over tiny ones stays put.

use core::sync::atomic::{AtomicU32, Ordering};

/// Portable-tier work (interpreter steps, or code units scanned where a tier does not count
/// steps) after which preparing the compiled tier pays for itself.
///
/// Preparing costs some 20–40 µs (translation, analysis and native code; HEAD measured 20.6 µs
/// for `_sre`'s second match of a simple pattern and 38 µs for a first JavaScript `exec`), about
/// what the portable tiers spend on this many steps: deciding after spending as much as the
/// preparation costs keeps the total within twice the best choice made in hindsight.
pub const WARM_WORK: u32 = 8192;

/// The span, in code units, from which a single unanchored search prepares the compiled tier
/// before it runs: scanning it in the portable tier alone could cost the preparation.
pub const LONG_SEARCH: usize = WARM_WORK as usize;

/// One pattern's progress towards its compiled tier. Shared across threads with the pattern;
/// concurrent updates may lose some work, which only delays the switch.
#[derive(Debug, Default)]
pub struct Warmup {
    work: AtomicU32,
}

impl Warmup {
    /// A pattern that has done no work yet.
    pub const fn new() -> Self {
        Self {
            work: AtomicU32::new(0),
        }
    }

    /// Whether the compiled tier has been chosen.
    #[inline]
    pub fn is_warm(&self) -> bool {
        self.work.load(Ordering::Relaxed) >= WARM_WORK
    }

    /// Chooses the compiled tier from now on (a caller whose own portable tier already paid).
    pub fn warm_up(&self) {
        self.work.store(WARM_WORK, Ordering::Relaxed);
    }

    /// Whether the next match should use the compiled tier: the pattern is warm, or it is an
    /// unanchored search over at least [`LONG_SEARCH`] code units (which makes it warm).
    #[inline]
    pub fn ready(&self, search: bool, span: usize) -> bool {
        if self.is_warm() {
            return true;
        }
        if search && span >= LONG_SEARCH {
            self.warm_up();
            return true;
        }
        false
    }

    /// Records `work` done by one portable-tier match.
    #[inline]
    pub fn charge(&self, work: usize) {
        let done = self.work.load(Ordering::Relaxed);
        if done < WARM_WORK {
            let work = u32::try_from(work).unwrap_or(u32::MAX);
            self.work
                .store(done.saturating_add(work).min(WARM_WORK), Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LONG_SEARCH, WARM_WORK, Warmup};

    #[test]
    fn work_done_or_a_long_search_chooses_the_compiled_tier() {
        let warmup = Warmup::new();
        assert!(!warmup.ready(true, LONG_SEARCH - 1));
        assert!(!warmup.ready(false, usize::MAX));
        warmup.charge(WARM_WORK as usize - 1);
        assert!(!warmup.is_warm());
        warmup.charge(1);
        assert!(warmup.ready(false, 0));

        let long = Warmup::new();
        assert!(long.ready(true, LONG_SEARCH));
        assert!(long.is_warm());

        let huge = Warmup::new();
        huge.charge(usize::MAX);
        assert!(huge.is_warm());
    }
}
