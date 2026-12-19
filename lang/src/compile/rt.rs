//! The runtime every compiled program carries, built by `build.rs` from
//! `rt/` (see `rt/link.rs`): its sections, ready to put first in a module,
//! and the indices of what it defines.

include!(concat!(env!("OUT_DIR"), "/rt.rs"));
