;; A component that traps on purpose, in optimized (Cranelift) code: what
;; system/tests/crash.wat is to Winch's code. It uses the WebAssembly GC
;; proposal, which Winch cannot compile, so its first code is Cranelift's.
;;
;; Cranelift's code raises a trap by faulting too, and in one more way than
;; Winch's: besides an undefined instruction where the trap is, it reads
;; through null and expects a data abort. The kernel keeps the first page
;; unmapped for that (kernel/src/mmu.rs). tools/qemu-test.sh puts the
;; component in the boot image as system/tests/crash-gc.wasm and
;; system/tests/crash.sqd runs it.
;;
;; `run` prints what it is about to do, then traps, by how many arguments it
;; has after its name: none, `unreachable`; one, a load past the end of its
;; memory; two, an integer division by zero; three, a field of a null
;; struct; four, a call through a null function reference; five, a call
;; through an empty table entry; six, endless recursion; seven, a load in the
;; guard after the 4 GiB of addresses that a memory has; eight, a load half
;; past the end of memory that has grown.
(component
  (import "squire:console/console@0.1.0" (instance $console
    (export "print" (func (param "line" string)))))

  ;; The linear memory, for strings, and the allocator that lifting `run`'s
  ;; arguments needs. A module of its own, as `print` has to be lowered with
  ;; the memory before the main module can import it.
  (core module $libc
    (memory (export "memory") 1)
    (global $next (mut i32) (i32.const 0x1000))
    ;; A bump allocator: nothing is freed, and only the arguments of the one
    ;; call to `run` are allocated (`old` is always 0). They are short.
    (func (export "realloc") (param $old i32) (param $old_size i32) (param $align i32) (param $size i32) (result i32)
      (local $at i32)
      (local.set $at
        (i32.and
          (i32.add (global.get $next) (i32.sub (local.get $align) (i32.const 1)))
          (i32.sub (i32.const 0) (local.get $align))))
      (global.set $next (i32.add (local.get $at) (local.get $size)))
      (if (i32.gt_u (global.get $next) (i32.const 0x10000))
        (then unreachable))
      (local.get $at)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))

  (alias export $console "print" (func $print))
  (core func $print (canon lower (func $print) (memory $memory) string-encoding=utf8))

  (core module $main
    (import "libc" "memory" (memory 1))
    (import "console" "print" (func $print (param i32 i32)))

    (type $box (struct (field i32)))
    (type $nothing (func))
    (table 1 funcref)

    (data (i32.const 0x100) "trapping with unreachable")
    (data (i32.const 0x200) "trapping with a load past the end of memory")
    (data (i32.const 0x300) "trapping with a division by zero")
    (data (i32.const 0x400) "trapping with a field of a null struct")
    (data (i32.const 0x500) "trapping with a call through a null reference")
    (data (i32.const 0x600) "trapping with a call through an empty table entry")
    (data (i32.const 0x700) "trapping with endless recursion")
    (data (i32.const 0x800) "trapping with a load in the guard after 4 GiB")
    (data (i32.const 0x900) "trapping with a load half past the end of grown memory")

    ;; Kept in globals, so that no compiler can see the traps coming.
    (global $zero (mut i32) (i32.const 0))
    (global $no_box (mut (ref null $box)) (ref.null $box))
    (global $no_func (mut (ref null $nothing)) (ref.null $nothing))

    (func $deep (param $n i32) (result i32)
      (i32.add (call $deep (i32.add (local.get $n) (i32.const 1))) (i32.const 1)))

    ;; `run(args)`: `args` is a list of strings at `args`, `count` long.
    (func (export "run") (param $args i32) (param $count i32) (result i32)
      (if (i32.le_u (local.get $count) (i32.const 1))
        (then
          (call $print (i32.const 0x100) (i32.const 25))
          unreachable))
      (if (i32.eq (local.get $count) (i32.const 2))
        (then
          (call $print (i32.const 0x200) (i32.const 43))
          (drop (i32.load (i32.add (i32.const 0x10000) (global.get $zero))))))
      (if (i32.eq (local.get $count) (i32.const 3))
        (then
          (call $print (i32.const 0x300) (i32.const 32))
          (drop (i32.div_s (i32.const 1) (global.get $zero)))))
      (if (i32.eq (local.get $count) (i32.const 4))
        (then
          (call $print (i32.const 0x400) (i32.const 38))
          (drop (struct.get $box 0 (global.get $no_box)))))
      (if (i32.eq (local.get $count) (i32.const 5))
        (then
          (call $print (i32.const 0x500) (i32.const 45))
          (call_ref $nothing (global.get $no_func))))
      (if (i32.eq (local.get $count) (i32.const 6))
        (then
          (call $print (i32.const 0x600) (i32.const 49))
          (call_indirect (type $nothing) (global.get $zero))))
      (if (i32.eq (local.get $count) (i32.const 7))
        (then
          (call $print (i32.const 0x700) (i32.const 31))
          (drop (call $deep (i32.const 0)))))
      (if (i32.eq (local.get $count) (i32.const 8))
        (then
          (call $print (i32.const 0x800) (i32.const 45))
          ;; 16 MiB past the biggest address.
          (drop (i32.load offset=0x1000000 (i32.sub (global.get $zero) (i32.const 1))))))
      (if (i32.eq (local.get $count) (i32.const 9))
        (then
          (call $print (i32.const 0x900) (i32.const 54))
          (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1))
            (then unreachable))
          ;; The new page is there, and zeroed, to its last byte.
          (i32.store (i32.add (i32.const 0xfffe) (global.get $zero)) (i32.const 0x12345678))
          (if (i32.ne (i32.load (i32.add (i32.const 0x10000) (global.get $zero))) (i32.const 0x1234))
            (then unreachable))
          (if (i32.load (i32.add (i32.const 0x1fffc) (global.get $zero)))
            (then unreachable))
          (drop (i32.load (i32.add (i32.const 0x1fffe) (global.get $zero))))))
      ;; Reached only if a trap did not happen. Ok(()): the discriminant 0,
      ;; in the return area.
      (i32.store (i32.const 0x10) (i32.const 0))
      (i32.const 0x10)))

  (core instance $main (instantiate $main
    (with "libc" (instance $libc))
    (with "console" (instance (export "print" (func $print))))))

  (type $run (func async (param "args" (list string)) (result (result (error string)))))
  (func $run (type $run)
    (canon lift (core func $main "run") (memory $memory) (realloc $realloc) string-encoding=utf8))
  (export "run" (func $run)))
