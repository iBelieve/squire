//! The Squire interpreter as a core module for a Squire file to run in
//! (see `lang::module`). `squire-mkimage` packs a file into it: it adds the
//! file's world (the descriptor, which [`descriptor_read`] copies out),
//! an import for each function the world imports, and an export for each
//! function it exports, then makes the component. Its glue moves core
//! values through [`SLOTS`], one `u64` each:
//!
//! - an export's glue stores its parameters in the slots, calls
//!   [`squire_export`] with the export's index, and returns slot 0 as its
//!   result, if it has one. Its post-return function calls [`squire_post`].
//! - [`call`] calls import `import` with the parameters in the slots, and
//!   leaves its result, if it has one, in slot 0.
//!
//! The file loads on the first call of an export. If loading fails, or a
//! call does, the error goes to the console, if the world imports it, and
//! the component traps: a Squire error is a bug, and the kernel's
//! supervisor restarts the component if the graph says so.
//!
//! Only for WebAssembly: on any other target the crate is empty.

#![cfg(target_arch = "wasm32")]

use lang::abi::{Abi, AbiType, Allocs, Memory};
use lang::module::{Descriptor, Module};
use lang::value::Value;
use std::alloc::{Layout, alloc, dealloc, realloc};
use std::cell::RefCell;
use std::rc::Rc;

/// Enough for 16 flat parameters and an import's pointer to its result.
const SLOT_COUNT: usize = 32;

/// The core values the glue passes. Only touched through raw pointers,
/// by one call at a time.
static mut SLOTS: [u64; SLOT_COUNT] = [0; SLOT_COUNT];

#[link(wasm_import_module = "squire:module")]
unsafe extern "C" {
    /// Call import `import` with the parameters in the slots.
    fn call(import: u32, slots: *mut u64);
    /// The descriptor's length in bytes.
    fn descriptor_len() -> u32;
    /// Copy the descriptor to `dst`.
    fn descriptor_read(dst: *mut u8);
}

struct State {
    module: Module,
    desc: Rc<Descriptor>,
    /// What the last export's result took, to free after the caller has
    /// read it.
    post: Allocs,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// This module's own linear memory.
struct Raw;

impl Memory for Raw {
    fn read(&self, ptr: u32, out: &mut [u8]) -> Result<(), String> {
        // SAFETY: the memory is this module's own, and WebAssembly checks
        // every access against its bounds: at worst this traps.
        unsafe { std::ptr::copy_nonoverlapping(ptr as usize as *const u8, out.as_mut_ptr(), out.len()) };
        Ok(())
    }

    fn write(&mut self, ptr: u32, data: &[u8]) -> Result<(), String> {
        // SAFETY: as in `read`; the ABI writes only to memory it
        // allocated for the value it lowers.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as usize as *mut u8, data.len()) };
        Ok(())
    }

    fn alloc(&mut self, size: u32, align: u32) -> Result<u32, String> {
        // SAFETY: an allocation, as `cabi_realloc` makes one.
        Ok(unsafe { cabi_realloc(std::ptr::null_mut(), 0, align as usize, size as usize) } as usize as u32)
    }

    fn free(&mut self, ptr: u32, size: u32, align: u32) {
        if size == 0 {
            return;
        }
        let layout = Layout::from_size_align(size as usize, align as usize).expect("a valid layout");
        // SAFETY: `ptr` came from `cabi_realloc` with this size and
        // alignment (the canonical ABI's rule), and is freed once.
        unsafe { dealloc(ptr as usize as *mut u8, layout) };
    }
}

/// The allocator the canonical ABI calls, as wit-bindgen's.
///
/// # Safety
///
/// `old` must be null with `old_len` 0, or what an earlier call returned
/// for `old_len` bytes at `align`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cabi_realloc(old: *mut u8, old_len: usize, align: usize, new_len: usize) -> *mut u8 {
    let ptr = if old_len == 0 {
        if new_len == 0 {
            return align as *mut u8;
        }
        let layout = Layout::from_size_align(new_len, align).expect("a valid layout");
        // SAFETY: the size is not zero.
        unsafe { alloc(layout) }
    } else {
        let layout = Layout::from_size_align(old_len, align).expect("a valid layout");
        // SAFETY: the caller's promise: `old` came from here with `layout`.
        unsafe { realloc(old, layout, new_len) }
    };
    if ptr.is_null() {
        std::process::abort();
    }
    ptr
}

/// Where the glue puts core values.
#[unsafe(no_mangle)]
pub extern "C" fn squire_slots() -> *mut u64 {
    (&raw mut SLOTS).cast()
}

fn slots() -> [u64; SLOT_COUNT] {
    // SAFETY: one call at a time touches the slots, and this copies them.
    unsafe { (&raw const SLOTS).read() }
}

fn set_slot0(value: u64) {
    // SAFETY: as in `slots`.
    unsafe { (&raw mut SLOTS).cast::<u64>().write(value) };
}

/// Call export `export`, with its parameters in the slots.
#[unsafe(no_mangle)]
pub extern "C" fn squire_export(export: u32) {
    if let Err(e) = STATE.with_borrow_mut(|state| run_export(state, export as usize)) {
        fail(&e);
    }
}

/// Free what the last export's result took, once its caller has read it.
#[unsafe(no_mangle)]
pub extern "C" fn squire_post() {
    let post = STATE.with_borrow_mut(|state| state.as_mut().map(|s| std::mem::take(&mut s.post)));
    for (ptr, size, align) in post.into_iter().flatten() {
        Raw.free(ptr, size, align);
    }
}

fn run_export(state: &mut Option<State>, export: usize) -> Result<(), String> {
    // The parameters first: loading may call imports, which use the slots.
    let slots = slots();
    if state.is_none() {
        *state = Some(load()?);
    }
    let state = state.as_mut().expect("loaded");
    let desc = state.desc.clone();
    let func = desc.exports.get(export).ok_or("no such export")?;
    let abi = Abi { defs: &desc.types };
    let mem = &mut Raw;
    // Lift the parameters: memory they point to was allocated for us.
    let (flat, in_memory) = abi.flat_params(&func.params);
    let args = if in_memory {
        let ptr = slots[0] as u32;
        let args = abi.load_params(mem, &func.params, ptr, true);
        let (size, align) = abi.params_layout(&func.params);
        mem.free(ptr, size, align);
        args?
    } else {
        let mut flat = &slots[..flat.len()];
        let mut args = Vec::with_capacity(func.params.len());
        for ty in &func.params {
            args.push(abi.lift_flat(mem, ty, &mut flat, true)?);
        }
        args
    };
    let value = state.module.call(export, args)?;
    let Some(ty) = &func.result else {
        return Ok(());
    };
    let (_, in_memory) = abi.flat_results(Some(ty));
    let mut post = Vec::new();
    let lowered = if in_memory {
        let (size, align) = abi.layout(ty);
        let ptr = mem.alloc(size, align)?;
        post.push((ptr, size, align));
        abi.store(mem, ty, &value, ptr, &mut post).map(|()| ptr as u64)
    } else {
        let mut out = Vec::new();
        abi.lower_flat(mem, ty, &value, &mut out, &mut post)
            .map(|()| out[0])
    };
    state.post.append(&mut post);
    set_slot0(lowered.map_err(|e| format!("{}: its result: {e}", func.name))?);
    Ok(())
}

/// Read the descriptor, check the file and run its top-level code.
fn load() -> Result<State, String> {
    // SAFETY: imports the glue defines, which take and give plain numbers
    // and write `descriptor_len()` bytes to `dst`.
    let bytes = unsafe {
        let mut bytes = vec![0u8; descriptor_len() as usize];
        descriptor_read(bytes.as_mut_ptr());
        bytes
    };
    let desc = Rc::new(Descriptor::decode(&bytes)?);
    let mut module = Module::check(&desc)?;
    let host = {
        let desc = desc.clone();
        Rc::new(move |import: u32, args: Vec<Value>| call_import(&desc, import as usize, &args))
    };
    let print: Rc<dyn Fn(&str)> = match console(&desc) {
        Some(import) => {
            let desc = desc.clone();
            Rc::new(move |line: &str| {
                _ = call_import(&desc, import, &[Value::str(line)]);
            })
        }
        None => Rc::new(|_: &str| {}),
    };
    module.start(host, print)?;
    Ok(State {
        module,
        desc,
        post: Vec::new(),
    })
}

/// The import that prints a line on the console, if the world has it.
fn console(desc: &Descriptor) -> Option<usize> {
    desc.imports.iter().position(|f| {
        f.interface.as_deref() == Some("console")
            && f.name == "print"
            && f.params == [AbiType::String]
            && f.result.is_none()
    })
}

/// Call import `import` with `args`, of the types the world gives it.
fn call_import(desc: &Descriptor, import: usize, args: &[Value]) -> Result<Value, String> {
    let func = desc.imports.get(import).ok_or("no such import")?;
    let abi = Abi { defs: &desc.types };
    let mem = &mut Raw;
    let mut allocs = Vec::new();
    let result = lower_and_call(abi, mem, func, import, args, &mut allocs);
    for (ptr, size, align) in allocs {
        mem.free(ptr, size, align);
    }
    result.map_err(|e| format!("{}: {e}", func.name))
}

fn lower_and_call(
    abi: Abi,
    mem: &mut Raw,
    func: &lang::module::Func,
    import: usize,
    args: &[Value],
    allocs: &mut Allocs,
) -> Result<Value, String> {
    if args.len() != func.params.len() {
        return Err("the wrong number of arguments".into());
    }
    let mut core = Vec::new();
    let (_, in_memory) = abi.flat_params(&func.params);
    if in_memory {
        let (size, align) = abi.params_layout(&func.params);
        let ptr = mem.alloc(size, align)?;
        allocs.push((ptr, size, align));
        abi.store_params(mem, &func.params, args, ptr, allocs)?;
        core.push(ptr as u64);
    } else {
        for (ty, arg) in func.params.iter().zip(args) {
            abi.lower_flat(mem, ty, arg, &mut core, allocs)?;
        }
    }
    let (_, ret_in_memory) = abi.flat_results(func.result.as_ref());
    let mut ret_area = None;
    if ret_in_memory && let Some(ty) = &func.result {
        let (size, align) = abi.layout(ty);
        let ptr = mem.alloc(size, align)?;
        allocs.push((ptr, size, align));
        ret_area = Some(ptr);
        core.push(ptr as u64);
    }
    let area = squire_slots();
    for (i, value) in core.iter().enumerate() {
        // SAFETY: at most 17 values go in the 32 slots.
        unsafe { *area.add(i) = *value };
    }
    // SAFETY: the glue reads the import's parameters from the slots, as
    // many as its core signature has, which is what was stored above.
    unsafe { call(import as u32, area) };
    match (&func.result, ret_area) {
        (None, _) => Ok(Value::Nil),
        // What the result points to was allocated for us: `owned`.
        (Some(ty), Some(ptr)) => abi.load(mem, ty, ptr, true),
        (Some(ty), None) => abi.lift_flat(mem, ty, &mut &[slots()[0]][..], true),
    }
}

/// Report `error` on the console, if the world imports it, and trap.
fn fail(error: &str) -> ! {
    let printed = STATE.try_with(|state| {
        let Ok(state) = state.try_borrow() else {
            return false;
        };
        let Some(state) = state.as_ref() else {
            return false;
        };
        let Some(import) = console(&state.desc) else {
            return false;
        };
        for line in error.lines() {
            _ = call_import(&state.desc, import, &[Value::str(line)]);
        }
        true
    });
    if printed != Ok(true) {
        report_unloaded(error);
    }
    std::process::abort()
}

/// Report an error from before the module loaded: through the console
/// import if the descriptor has one.
fn report_unloaded(error: &str) {
    // SAFETY: as in `load`.
    let bytes = unsafe {
        let mut bytes = vec![0u8; descriptor_len() as usize];
        descriptor_read(bytes.as_mut_ptr());
        bytes
    };
    if let Ok(desc) = Descriptor::decode(&bytes)
        && let Some(import) = console(&desc)
    {
        for line in error.lines() {
            _ = call_import(&desc, import, &[Value::str(line)]);
        }
    }
}
