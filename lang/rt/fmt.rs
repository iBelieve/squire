//! The part of compiled Squire's runtime written in Rust: formatting and
//! parsing numbers and quoting strings (`text.rs`, which the interpreter
//! shares), over byte buffers in linear memory, and the canonical ABI's
//! allocator.
//!
//! `build.rs` compiles this file with `rustc` alone (no crates, no
//! allocator) to a `wasm32` module and links it with `rt.wat`, which calls
//! these functions with buffers from [`sq_scratch`] and copies the bytes
//! to and from GC arrays. Every function is `unsafe`: its callers there
//! pass pointers to memory that is theirs.

#![no_std]

mod text;

use text::Out;

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

unsafe extern "C" {
    /// Where the linker puts the first byte after the stack and data.
    static __heap_base: u8;
}

/// The bump allocator's next free byte, for `cabi_realloc`: 0 until first
/// used.
static mut NEXT: usize = 0;

fn heap_base() -> usize {
    // Only its address is taken.
    &raw const __heap_base as usize
}

/// Make sure the memory has `end` bytes, growing it if not.
fn reserve(end: usize) {
    let have = core::arch::wasm32::memory_size(0) * 65536;
    if end > have {
        let pages = (end - have).div_ceil(65536);
        if core::arch::wasm32::memory_grow(0, pages) == usize::MAX {
            core::arch::wasm32::unreachable();
        }
    }
}

/// A buffer of `len` bytes that the runtime may use until its next call:
/// past what `cabi_realloc` handed out.
#[unsafe(no_mangle)]
pub extern "C" fn sq_scratch(len: usize) -> *mut u8 {
    // SAFETY: one thread; NEXT is only read and written here and in
    // cabi_realloc.
    let start = unsafe { NEXT }.max(heap_base()).next_multiple_of(8);
    reserve(start + len);
    start as *mut u8
}

/// The canonical ABI's allocator: a bump allocator. A program gets its
/// arguments once; a file's glue releases what each call took
/// ([`sq_heap_release`]).
///
/// # Safety
///
/// The component model calls it as its ABI says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cabi_realloc(old: *mut u8, old_len: usize, align: usize, len: usize) -> *mut u8 {
    // SAFETY: one thread.
    let start = unsafe { NEXT }.max(heap_base()).next_multiple_of(align.max(1));
    reserve(start + len);
    // SAFETY: one thread.
    unsafe { NEXT = start + len };
    if !old.is_null() && old_len > 0 {
        // SAFETY: the old block and the new one are both in memory, and
        // the new one starts after the old one ends.
        unsafe { core::ptr::copy_nonoverlapping(old, start as *mut u8, old_len.min(len)) };
    }
    start as *mut u8
}

/// Where the next allocation goes: a mark to release back to.
#[unsafe(no_mangle)]
pub extern "C" fn sq_heap_mark() -> usize {
    // SAFETY: one thread.
    unsafe { NEXT }
}

/// Free everything allocated since `mark` (from [`sq_heap_mark`]): a
/// file's glue releases what a call of an import or export took once it
/// has copied it into GC values (nothing a program keeps lives in linear
/// memory).
#[unsafe(no_mangle)]
pub extern "C" fn sq_heap_release(mark: usize) {
    // SAFETY: one thread.
    unsafe { NEXT = mark };
}

/// An output buffer of `cap` bytes at `out`.
///
/// # Safety
///
/// The caller owns those bytes.
unsafe fn out<'a>(out: *mut u8, cap: usize) -> Out<'a> {
    // SAFETY: as the caller promises.
    Out::new(unsafe { core::slice::from_raw_parts_mut(out, cap) })
}

/// # Safety
///
/// `ptr` and `len` are bytes in memory.
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    // SAFETY: as the caller promises.
    unsafe { core::slice::from_raw_parts(ptr, len) }
}

/// A Float as the interpreter shows it ([`text::float`]): always with a
/// point or an exponent. At most 32 bytes.
///
/// # Safety
///
/// `out` has room for 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_fmt_float(x: f64, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 32) };
    text::float(x, &mut out);
    out.len
}

/// A Float as Rust's `{}` shows it (in `int`'s error): at most 330 bytes
/// (`f64::MAX` in full).
///
/// # Safety
///
/// `out` has room for 330 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_fmt_float_plain(x: f64, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 330) };
    text::float_plain(x, &mut out);
    out.len
}

/// `a % b` for Floats, as Rust does it (WebAssembly has no instruction).
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmod(a: f64, b: f64) -> f64 {
    a % b
}

/// An Int in decimal. At most 20 bytes.
///
/// # Safety
///
/// `out` has room for 20 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_fmt_int(n: i64, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 20) };
    text::int(n, &mut out);
    out.len
}

/// A U64 in decimal. At most 20 bytes.
///
/// # Safety
///
/// `out` has room for 20 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_fmt_u64(n: u64, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 20) };
    text::uint(n, &mut out);
    out.len
}

/// `bits` in hex, with at least `digits` digits (`x.hex()`). At most 16
/// bytes.
///
/// # Safety
///
/// `out` has room for 16 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_fmt_hex(bits: u64, digits: usize, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 16) };
    text::hex(bits, digits, &mut out);
    out.len
}

/// 1 if the `len` bytes at `ptr` are UTF-8.
///
/// # Safety
///
/// `ptr` and `len` are bytes in memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_utf8(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: as the caller promises.
    i32::from(core::str::from_utf8(unsafe { bytes(ptr, len) }).is_ok())
}

/// A string quoted as source text ([`text::quote`]): at most `6 * len + 2`
/// bytes.
///
/// # Safety
///
/// `ptr` and `len` are UTF-8 text; `out` has room for `6 * len + 2`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_debug_str(ptr: *const u8, len: usize, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let (s, mut out) = unsafe { (bytes(ptr, len), self::out(out, 6 * len + 2)) };
    text::quote(s, &mut out);
    out.len
}

/// A character quoted as source text ([`text::quote_char`]): at most 16
/// bytes.
///
/// # Safety
///
/// `out` has room for 16 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_debug_char(c: u32, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let mut out = unsafe { self::out(out, 16) };
    text::quote_char(c, &mut out);
    out.len
}

/// Parse an Int as `int(s)` does (around spaces); 1 if it is one.
///
/// # Safety
///
/// `ptr` and `len` are UTF-8 text; `out` has room for an i64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_parse_int(ptr: *const u8, len: usize, out: *mut i64) -> i32 {
    // SAFETY: as the caller promises.
    match text::parse_int(unsafe { bytes(ptr, len) }) {
        Some(n) => {
            // SAFETY: as the caller promises.
            unsafe { out.write(n) };
            1
        }
        None => 0,
    }
}

/// Parse a Float as `float(s)` does; 1 if it is one.
///
/// # Safety
///
/// `ptr` and `len` are UTF-8 text; `out` has room for an f64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_parse_float(ptr: *const u8, len: usize, out: *mut f64) -> i32 {
    // SAFETY: as the caller promises.
    match text::parse_float(unsafe { bytes(ptr, len) }) {
        Some(x) => {
            // SAFETY: as the caller promises.
            unsafe { out.write(x) };
            1
        }
        None => 0,
    }
}
