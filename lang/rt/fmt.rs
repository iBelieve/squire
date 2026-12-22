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

/// Where the heap ends so far: 0 until first used. Everything after it is
/// unused ([`sq_scratch`]'s).
static mut TOP: usize = 0;

/// A free block of the heap, in the list of them, which is in the order of
/// their addresses. No two touch, and the last does not end at `TOP`.
struct Free {
    next: *mut Free,
    size: usize,
}

static mut FREE: *mut Free = core::ptr::null_mut();

/// What comes before each block [`sq_alloc`] hands out: the blocks of a
/// region are a list, the last one made first.
struct Block {
    next: *mut Block,
    /// Its size, with this header.
    size: usize,
}

/// The open region ([`sq_region`]).
static mut REGION: *mut Block = core::ptr::null_mut();

/// Every block's size is a multiple of this, and so is its address: the
/// canonical ABI aligns nothing to more.
const ALIGN: usize = 8;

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

/// Where the heap ends so far.
fn top() -> usize {
    // SAFETY: one thread, here and wherever else these functions read or
    // write a static.
    unsafe { TOP }.max(heap_base().next_multiple_of(ALIGN))
}

/// A buffer of `len` bytes that the runtime may use until its next call:
/// past the end of the heap.
#[unsafe(no_mangle)]
pub extern "C" fn sq_scratch(len: usize) -> *mut u8 {
    let start = top();
    reserve(start + len);
    start as *mut u8
}

/// A block of `size` bytes (a multiple of [`ALIGN`], not 0): the end of
/// the first free one with room, or else a new one at the heap's end.
fn take(size: usize) -> *mut u8 {
    // SAFETY: the list holds only free blocks, which are the heap's.
    unsafe {
        let mut link = &raw mut FREE;
        while !(*link).is_null() {
            let block = *link;
            if (*block).size == size {
                *link = (*block).next;
                return block.cast();
            }
            if (*block).size > size {
                (*block).size -= size;
                return block.cast::<u8>().add((*block).size);
            }
            link = &raw mut (*block).next;
        }
        let start = top();
        reserve(start + size);
        TOP = start + size;
        start as *mut u8
    }
}

/// Free the `size` bytes at `ptr`, which [`take`] gave: join them with the
/// free blocks they touch, and with what is past the heap's end.
///
/// # Safety
///
/// Nothing uses them any more.
unsafe fn give(ptr: *mut u8, size: usize) {
    // SAFETY: as in `take`, and the block is free now.
    unsafe {
        let mut before: *mut Free = core::ptr::null_mut();
        let mut before_link = &raw mut FREE;
        let mut link = &raw mut FREE;
        while !(*link).is_null() && (*link).cast::<u8>() < ptr {
            before = *link;
            before_link = link;
            link = &raw mut (*before).next;
        }
        let mut block: *mut Free = ptr.cast();
        block.write(Free { next: *link, size });
        let after = *link;
        if !after.is_null() && ptr.add(size) == after.cast() {
            (*block).size += (*after).size;
            (*block).next = (*after).next;
        }
        if !before.is_null() && before.cast::<u8>().add((*before).size) == ptr {
            (*before).size += (*block).size;
            (*before).next = (*block).next;
            block = before;
            link = before_link;
        } else {
            *link = block;
        }
        if block as usize + (*block).size == TOP {
            *link = core::ptr::null_mut();
            TOP = block as usize;
        }
    }
}

/// The canonical ABI's allocator, which the host calls for what it hands
/// over: a program's arguments, an export's, an import's result. The glue
/// frees each buffer once it has copied it into a GC value ([`sq_free`]).
/// While a component waits for several calls, their results arrive in any
/// order, so nothing can be freed by where the heap ended before a call.
///
/// # Safety
///
/// The component model calls it as its ABI says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cabi_realloc(old: *mut u8, old_len: usize, align: usize, len: usize) -> *mut u8 {
    let new = match len {
        0 => align as *mut u8,
        len => take(len.next_multiple_of(ALIGN)),
    };
    if old_len > 0 {
        // SAFETY: the old block and the new one are both in memory, and
        // apart, as the old one is not free yet; then it is.
        unsafe {
            core::ptr::copy_nonoverlapping(old, new, old_len.min(len));
            sq_free(old, old_len);
        }
    }
    new
}

/// Free the `len` bytes at `ptr`, which `cabi_realloc` gave.
///
/// # Safety
///
/// Nothing uses them any more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_free(ptr: *mut u8, len: usize) {
    if len > 0 {
        // SAFETY: as the caller promises.
        unsafe { give(ptr, len.next_multiple_of(ALIGN)) };
    }
}

/// Open a region: what [`sq_alloc`] hands out from now on is in it, until
/// [`sq_region_end`], given what this returns (the region open before).
///
/// What the glue lowers for one call (an import's arguments, an export's
/// result) is a region, freed as one when the call is over.
#[unsafe(no_mangle)]
pub extern "C" fn sq_region() -> *mut Block {
    // SAFETY: one thread.
    unsafe { core::mem::replace(&mut *&raw mut REGION, core::ptr::null_mut()) }
}

/// `len` bytes in the open region.
#[unsafe(no_mangle)]
pub extern "C" fn sq_alloc(len: usize) -> *mut u8 {
    let size = (len + size_of::<Block>()).next_multiple_of(ALIGN);
    let block: *mut Block = take(size).cast();
    // SAFETY: the block is new, and has room for its header.
    unsafe {
        block.write(Block { next: REGION, size });
        REGION = block;
        block.add(1).cast()
    }
}

/// End the open region, and open `before` (from [`sq_region`]) again: the
/// region, to free with [`sq_region_free`], as the address of the last
/// buffer in it (0 if there is none).
#[unsafe(no_mangle)]
pub extern "C" fn sq_region_end(before: *mut Block) -> *mut u8 {
    // SAFETY: one thread, and each block has a header.
    unsafe {
        let region = core::mem::replace(&mut *&raw mut REGION, before);
        match region.is_null() {
            true => core::ptr::null_mut(),
            false => region.add(1).cast(),
        }
    }
}

/// Free every buffer of the region `last` (from [`sq_region_end`]).
///
/// # Safety
///
/// Nothing uses them any more.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sq_region_free(last: *mut u8) {
    if last.is_null() {
        return;
    }
    // SAFETY: the region's blocks, which the caller is done with.
    unsafe {
        let mut block = last.cast::<Block>().sub(1);
        while !block.is_null() {
            let Block { next, size } = block.read();
            give(block.cast(), size);
            block = next;
        }
    }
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
