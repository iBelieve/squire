//! The part of compiled Squire's runtime written in Rust: what `core`
//! already does exactly as the interpreter does it (formatting and parsing
//! numbers, quoting strings), over byte buffers in linear memory.
//!
//! `build.rs` compiles this file with `rustc` alone (no crates, no
//! allocator) to a `wasm32` module and links it with `rt.wat`, which calls
//! these functions with buffers from [`sq_scratch`] and copies the bytes
//! to and from GC arrays. Every function is `unsafe`: its callers there
//! pass pointers to memory that is theirs.

#![no_std]

use core::fmt::{self, Write};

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

/// Text written into a buffer, failing when it is full.
struct Buf {
    ptr: *mut u8,
    cap: usize,
    len: usize,
}

impl Write for Buf {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.cap - self.len {
            return Err(fmt::Error);
        }
        // SAFETY: the buffer has room, as just checked.
        unsafe { core::ptr::copy_nonoverlapping(s.as_ptr(), self.ptr.add(self.len), s.len()) };
        self.len += s.len();
        Ok(())
    }
}

fn write(out: *mut u8, cap: usize, args: fmt::Arguments<'_>) -> usize {
    let mut buf = Buf { ptr: out, cap, len: 0 };
    match buf.write_fmt(args) {
        Ok(()) => buf.len,
        Err(_) => core::arch::wasm32::unreachable(),
    }
}

/// # Safety
///
/// `ptr` and `len` are UTF-8 text in memory.
unsafe fn text<'a>(ptr: *const u8, len: usize) -> &'a str {
    // SAFETY: as the caller promises; Squire's strings are UTF-8.
    unsafe { core::str::from_utf8_unchecked(core::slice::from_raw_parts(ptr, len)) }
}

/// A Float as the interpreter shows it (`value::float_text`): always with
/// a point or an exponent. At most 32 bytes.
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmt_float(x: f64, out: *mut u8) -> usize {
    let magnitude = x.abs();
    if !x.is_finite() {
        write(out, 32, format_args!("{x}"))
    } else if magnitude != 0.0 && !(1e-6..1e16).contains(&magnitude) {
        write(out, 32, format_args!("{x:e}"))
    } else if x == (x as i64) as f64 {
        write(out, 32, format_args!("{x:.1}"))
    } else {
        write(out, 32, format_args!("{x}"))
    }
}

/// A Float as Rust's `{}` shows it (in `int`'s error): at most 330 bytes
/// (`f64::MAX` in full).
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmt_float_plain(x: f64, out: *mut u8) -> usize {
    write(out, 330, format_args!("{x}"))
}

/// `a % b` for Floats, as Rust does it (WebAssembly has no instruction).
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmod(a: f64, b: f64) -> f64 {
    a % b
}

/// An Int in decimal. At most 20 bytes.
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmt_int(n: i64, out: *mut u8) -> usize {
    write(out, 20, format_args!("{n}"))
}

/// A U64 in decimal. At most 20 bytes.
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmt_u64(n: u64, out: *mut u8) -> usize {
    write(out, 20, format_args!("{n}"))
}

/// `bits` in hex, with at least `digits` digits (`x.hex()`). At most 16
/// bytes.
#[unsafe(no_mangle)]
pub extern "C" fn sq_fmt_hex(bits: u64, digits: usize, out: *mut u8) -> usize {
    write(out, 16, format_args!("{bits:0digits$x}"))
}

/// 1 if the `len` bytes at `ptr` are UTF-8.
///
/// # Safety
///
/// `ptr` and `len` are bytes in memory.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_utf8(ptr: *const u8, len: usize) -> i32 {
    // SAFETY: as the caller promises.
    let bytes = unsafe { core::slice::from_raw_parts(ptr, len) };
    i32::from(core::str::from_utf8(bytes).is_ok())
}

/// A string quoted as source text (Rust's `{:?}`): at most `6 * len + 2`
/// bytes.
///
/// # Safety
///
/// `ptr` and `len` are UTF-8 text; `out` has room for `6 * len + 2`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_debug_str(ptr: *const u8, len: usize, out: *mut u8) -> usize {
    // SAFETY: as the caller promises.
    let s = unsafe { text(ptr, len) };
    write(out, 6 * len + 2, format_args!("{s:?}"))
}

/// A character quoted as source text (Rust's `{:?}`): at most 16 bytes.
///
/// # Safety
///
/// `out` has room for 16 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_debug_char(c: u32, out: *mut u8) -> usize {
    // Squire's Chars are scalar values.
    let c = char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER);
    write(out, 16, format_args!("{c:?}"))
}

/// Parse an Int as `int(s)` does (around spaces); 1 if it is one.
///
/// # Safety
///
/// `ptr` and `len` are UTF-8 text; `out` has room for an i64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_parse_int(ptr: *const u8, len: usize, out: *mut i64) -> i32 {
    // SAFETY: as the caller promises.
    match unsafe { text(ptr, len) }.trim().parse() {
        Ok(n) => {
            // SAFETY: as the caller promises.
            unsafe { out.write(n) };
            1
        }
        Err(_) => 0,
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
    match unsafe { text(ptr, len) }.trim().parse() {
        Ok(x) => {
            // SAFETY: as the caller promises.
            unsafe { out.write(x) };
            1
        }
        Err(_) => 0,
    }
}
