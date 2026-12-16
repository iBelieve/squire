//! The first program Squire runs: a plain WebAssembly module (not yet a
//! component) that prints through the kernel's one host function,
//! `squire.log(ptr, len)`.
//!
//! The kernel compiles it on the device with the compiler component, so this
//! crate is shipped in the boot image as raw `.wasm`.

#![cfg_attr(target_arch = "wasm32", no_std)]

use core::fmt::{self, Write};

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "squire")]
unsafe extern "C" {
    /// Print one line of UTF-8 text on the kernel console.
    #[link_name = "log"]
    fn squire_log(ptr: *const u8, len: usize);
}

fn log(message: &str) {
    #[cfg(target_arch = "wasm32")]
    // SAFETY: the kernel only reads `len` bytes at `ptr`, which is `message`.
    unsafe {
        squire_log(message.as_ptr(), message.len())
    };
    #[cfg(not(target_arch = "wasm32"))]
    let _ = message;
}

/// A fixed-size line buffer, so formatting needs no allocator.
struct Line {
    buf: [u8; 128],
    len: usize,
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.len + s.len();
        self.buf
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

fn logf(args: fmt::Arguments) {
    let mut line = Line {
        buf: [0; 128],
        len: 0,
    };
    if line.write_fmt(args).is_ok() {
        // Only whole `str`s were copied in, so this is valid UTF-8.
        log(core::str::from_utf8(&line.buf[..line.len]).unwrap_or("?"));
    }
}

fn fib(n: u32) -> u64 {
    let (mut a, mut b) = (0u64, 1u64);
    for _ in 0..n {
        (a, b) = (b, a + b);
    }
    a
}

/// Entry point, called by the kernel.
#[unsafe(no_mangle)]
pub extern "C" fn run() {
    log("hello from WebAssembly!");
    logf(format_args!("fib(90) = {}", fib(90)));
}

#[cfg(target_arch = "wasm32")]
#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    core::arch::wasm32::unreachable()
}

#[cfg(test)]
mod tests {
    #[test]
    fn fib() {
        assert_eq!(super::fib(0), 0);
        assert_eq!(super::fib(10), 55);
        assert_eq!(super::fib(90), 2_880_067_194_370_816_120);
    }
}
