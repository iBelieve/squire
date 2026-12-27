//! The runtime every compiled program carries, built by `build.rs` from
//! `rt/` (see `rt/link.rs`): its sections, and the indices of what it
//! defines. The compiler uses these indices for the runtime's functions, and
//! `lang/parser/module.sq` gives those that a program keeps their numbers in
//! the module.

/// A function the runtime defines.
pub struct Func {
    pub ty: u32,
    /// Where its code is in the code section's items, without its size.
    pub start: usize,
    pub end: usize,
    /// Where its code names a function (see `module::Code`).
    pub funcs: &'static [u32],
    /// The data segments it uses.
    pub datas: &'static [u32],
}

include!(concat!(env!("OUT_DIR"), "/rt.rs"));
