//! VM context for rooted scratch slots (G1).

use abi::{RootContext, Thread};

pub use abi::rooted;

use crate::state::VmThread;

// SAFETY: VmThread is address-stable and embeds the Rt of its running thread.
unsafe impl RootContext for VmThread {
    #[inline]
    fn root_thread(&mut self) -> &mut Thread {
        self.rt.thread_mut()
    }
}
