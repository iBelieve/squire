//! Platform hooks for Wasmtime's runtime, which the compiler links but
//! never runs.
//!
//! The kernel runs components that use the component model's async ABI, and
//! Wasmtime only loads code compiled with the same `concurrency support`
//! setting, which needs its `component-model-async` feature here too. That
//! feature brings Wasmtime's runtime along, and on `wasm32-unknown-unknown`
//! the runtime wants a few platform functions to link. The compiler only
//! compiles: it never creates a store, a memory or a fiber. So each hook
//! below fails, or returns nothing, if it is ever called.

use core::ffi::c_void;
use core::ptr;

/// Wasmtime's error code for "this platform cannot do that".
const UNSUPPORTED: i32 = -1;

#[unsafe(no_mangle)]
extern "C" fn wasmtime_mmap_new(_size: usize, _prot_flags: u32, _ret: &mut *mut u8) -> i32 {
    UNSUPPORTED
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_munmap(_ptr: *mut u8, _size: usize) -> i32 {
    UNSUPPORTED
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_mprotect(_ptr: *mut u8, _size: usize, _prot_flags: u32) -> i32 {
    UNSUPPORTED
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_page_size() -> usize {
    64 << 10
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_new(_ptr: *const u8, _len: usize, ret: &mut *mut c_void) -> i32 {
    // No image, which is not an error: Wasmtime copies memory contents in.
    *ret = ptr::null_mut();
    0
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_map_at(_image: *mut c_void, _addr: *mut u8, _len: usize) -> i32 {
    UNSUPPORTED
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_tls_get(_slot: usize) -> *mut u8 {
    ptr::null_mut()
}

#[unsafe(no_mangle)]
extern "C" fn wasmtime_memory_image_free(_image: *mut c_void) {}
