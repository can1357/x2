//! The x86-64 side of the baseline tier: no backend on this host yet, so [`SUPPORTED`] is
//! false and [`super::Tier::new`] declines (the interpreter and the trace JIT run as without
//! `--baseline`).

use super::{Assembled, Input, RuntimeOffsets, Shared};

/// This host has no baseline backend.
pub const SUPPORTED: bool = false;

/// Never reached: the tier does not exist on this host.
pub const fn assemble(_input: &Input<'_>) -> Option<Assembled> {
    None
}

/// Never reached: the tier does not exist on this host.
pub const fn runtime(_shared: *const Shared) -> Option<(Vec<u8>, RuntimeOffsets)> {
    None
}

/// Never reached: the tier does not exist on this host.
pub const fn link(_code: &mut [u8], _offset: usize, _at: usize, _target: usize) -> bool {
    false
}
