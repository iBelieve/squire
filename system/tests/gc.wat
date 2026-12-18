;; A component that uses the WebAssembly GC proposal, written by hand: no
;; toolchain Squire builds with emits GC code yet. tools/qemu-test.sh puts it
;; in the boot image as system/tests/gc.wasm (tools/mkimage assembles `.wat`
;; files) and system/tests/gc.graph runs it.
;;
;; Winch cannot compile GC code, so the kernel has Cranelift compile it from
;; the start. `run gc` checks, printing what it found:
;;
;; - structs and arrays of references: lists of cons cells, kept alive
;;   through a million cells of garbage, so the copying collector runs and
;;   moves them, and they still add up;
;; - subtyping, casts and typed function references: shapes, whose area is
;;   a method called with `call_ref`, mixed in an `anyref` array with an
;;   `i31ref`, a null and a list;
;; - exceptions, which Wasmtime builds on its GC: a tag carries a value out
;;   of a call to a `try_table`.
;;
;; `run gc exhaust` (any second argument) keeps 64 KiB arrays alive until the
;; GC heap may not grow any more: it traps, as its store's memory limit
;; allows no more, and the kernel carries on.
(component
  (import "squire:console/console@0.1.0" (instance $console
    (export "print" (func (param "line" string)))))

  ;; The linear memory, for strings, and the allocator that lifting `run`'s
  ;; arguments needs. A module of its own, as `print` has to be lowered with
  ;; the memory before the main module can import it.
  (core module $libc
    (memory (export "memory") 1)
    (global $next (mut i32) (i32.const 0x4000))
    ;; A bump allocator: nothing is freed, and only the arguments of the one
    ;; call to `run` are allocated (`old` is always 0).
    (func (export "realloc") (param $old i32) (param $old_size i32) (param $align i32) (param $size i32) (result i32)
      (local $at i32)
      (local.set $at
        (i32.and
          (i32.add (global.get $next) (i32.sub (local.get $align) (i32.const 1)))
          (i32.sub (i32.const 0) (local.get $align))))
      (global.set $next (i32.add (local.get $at) (local.get $size)))
      (if (i32.gt_u (global.get $next) (i32.shl (memory.size) (i32.const 16)))
        (then
          (drop (memory.grow
            (i32.add
              (i32.shr_u
                (i32.sub (global.get $next) (i32.shl (memory.size) (i32.const 16)))
                (i32.const 16))
              (i32.const 1))))))
      (local.get $at)))
  (core instance $libc (instantiate $libc))
  (alias core export $libc "memory" (core memory $memory))
  (alias core export $libc "realloc" (core func $realloc))

  (alias export $console "print" (func $print))
  (core func $print (canon lower (func $print) (memory $memory) string-encoding=utf8))

  (core module $main
    (import "libc" "memory" (memory 1))
    (import "console" "print" (func $print (param i32 i32)))

    ;; A list of numbers: cons cells.
    (type $cell (struct (field $head i32) (field $tail (ref null $cell))))
    ;; An array of lists.
    (type $lists (array (mut (ref null $cell))))
    ;; A shape knows its area: a method, as a typed function reference.
    (rec
      (type $area (func (param (ref $shape)) (result i32)))
      (type $shape (sub (struct (field $area (ref $area))))))
    (type $circle (sub final $shape (struct (field $area (ref $area)) (field $r i32))))
    (type $rect (sub final $shape (struct (field $area (ref $area)) (field $w i32) (field $h i32))))
    ;; Anything at all.
    (type $things (array (mut anyref)))
    ;; 64 KiB at a time, chained: what `exhaust` keeps alive.
    (type $bytes (array (mut i8)))
    (type $chunk (struct (field $data (ref $bytes)) (field $next (ref null $chunk))))

    (tag $negative (param i32))

    ;; Text: NUL-terminated strings at 0x1000, a line being built at 0x2000,
    ;; `run`'s return area at 0x10.
    (data (i32.const 0x1000) "kept the list 1..1000 through a million cells of garbage: it sums to \00")
    (data (i32.const 0x1100) "and 256 lists of up to 255 cells, in an array: they sum to \00")
    (data (i32.const 0x1200) "shapes: \00")
    (data (i32.const 0x1300) ", areas by call_ref: \00")
    (data (i32.const 0x1400) ", circles: \00")
    (data (i32.const 0x1500) "; i31ref: \00")
    (data (i32.const 0x1600) "; nulls: \00")
    (data (i32.const 0x1700) "; others: \00")
    (data (i32.const 0x1800) "exceptions: check(5) returned \00")
    (data (i32.const 0x1900) ", check(-7) threw \00")
    (data (i32.const 0x1a00) "keeping 64 KiB arrays alive until the GC heap is full\00")
    (data (i32.const 0x1b00) "the GC heap never filled up\00")

    (global $out (mut i32) (i32.const 0x2000))

    ;; Append the string at `at` to the line.
    (func $text (param $at i32)
      (local $byte i32)
      (block $done
        (loop $next
          (local.set $byte (i32.load8_u (local.get $at)))
          (br_if $done (i32.eqz (local.get $byte)))
          (i32.store8 (global.get $out) (local.get $byte))
          (global.set $out (i32.add (global.get $out) (i32.const 1)))
          (local.set $at (i32.add (local.get $at) (i32.const 1)))
          (br $next))))

    ;; Append `n` in decimal to the line.
    (func $num (param $n i32)
      (local $start i32) (local $end i32) (local $byte i32)
      (if (i32.lt_s (local.get $n) (i32.const 0))
        (then
          (i32.store8 (global.get $out) (i32.const 0x2d))
          (global.set $out (i32.add (global.get $out) (i32.const 1)))
          (local.set $n (i32.sub (i32.const 0) (local.get $n)))))
      ;; The digits, last first, then reversed.
      (local.set $start (global.get $out))
      (loop $digit
        (i32.store8 (global.get $out)
          (i32.add (i32.const 0x30) (i32.rem_u (local.get $n) (i32.const 10))))
        (global.set $out (i32.add (global.get $out) (i32.const 1)))
        (local.set $n (i32.div_u (local.get $n) (i32.const 10)))
        (br_if $digit (local.get $n)))
      (local.set $end (i32.sub (global.get $out) (i32.const 1)))
      (block $done
        (loop $swap
          (br_if $done (i32.ge_u (local.get $start) (local.get $end)))
          (local.set $byte (i32.load8_u (local.get $start)))
          (i32.store8 (local.get $start) (i32.load8_u (local.get $end)))
          (i32.store8 (local.get $end) (local.get $byte))
          (local.set $start (i32.add (local.get $start) (i32.const 1)))
          (local.set $end (i32.sub (local.get $end) (i32.const 1)))
          (br $swap))))

    ;; Print the line, and start a new one.
    (func $flush
      (call $print (i32.const 0x2000) (i32.sub (global.get $out) (i32.const 0x2000)))
      (global.set $out (i32.const 0x2000)))

    ;; The list 1, 2, ..., n.
    (func $range (param $n i32) (result (ref null $cell))
      (local $list (ref null $cell))
      (block $done
        (loop $next
          (br_if $done (i32.eqz (local.get $n)))
          (local.set $list (struct.new $cell (local.get $n) (local.get $list)))
          (local.set $n (i32.sub (local.get $n) (i32.const 1)))
          (br $next)))
      (local.get $list))

    ;; The sum of a list.
    (func $sum (param $list (ref null $cell)) (result i32)
      (local $sum i32) (local $cell (ref $cell))
      (block $done
        (loop $next
          (local.set $cell (br_on_null $done (local.get $list)))
          (local.set $sum (i32.add (local.get $sum) (struct.get $cell $head (local.get $cell))))
          (local.set $list (struct.get $cell $tail (local.get $cell)))
          (br $next)))
      (local.get $sum))

    ;; Lists that live through garbage: the collector has to find them (in
    ;; a local and in an array) and move them, and they still add up.
    (func $lists
      (local $kept (ref null $cell)) (local $lists (ref $lists)) (local $i i32) (local $sum i32)
      (local.set $kept (call $range (i32.const 1000)))
      (local.set $lists (array.new_default $lists (i32.const 256)))
      (loop $fill
        (array.set $lists (local.get $lists) (local.get $i) (call $range (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $fill (i32.lt_u (local.get $i) (i32.const 256))))
      (local.set $i (i32.const 0))
      (loop $churn
        (drop (call $range (i32.const 1000)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $churn (i32.lt_u (local.get $i) (i32.const 1000))))
      (call $text (i32.const 0x1000))
      (call $num (call $sum (local.get $kept)))
      (call $flush)
      (local.set $i (i32.const 0))
      (loop $total
        (local.set $sum
          (i32.add (local.get $sum) (call $sum (array.get $lists (local.get $lists) (local.get $i)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $total (i32.lt_u (local.get $i) (array.len (local.get $lists)))))
      (call $text (i32.const 0x1100))
      (call $num (local.get $sum))
      (call $flush))

    (elem declare func $circle_area $rect_area)

    (func $circle_area (type $area) (param $shape (ref $shape)) (result i32)
      (local $circle (ref $circle))
      (local.set $circle (ref.cast (ref $circle) (local.get $shape)))
      (i32.mul
        (i32.const 3)
        (i32.mul
          (struct.get $circle $r (local.get $circle))
          (struct.get $circle $r (local.get $circle)))))

    (func $rect_area (type $area) (param $shape (ref $shape)) (result i32)
      (local $rect (ref $rect))
      (local.set $rect (ref.cast (ref $rect) (local.get $shape)))
      (i32.mul
        (struct.get $rect $w (local.get $rect))
        (struct.get $rect $h (local.get $rect))))

    ;; Things of every kind in one array, told apart by casts.
    (func $shapes
      (local $things (ref $things)) (local $thing anyref) (local $shape (ref $shape)) (local $i i32)
      (local $shapes i32) (local $area i32) (local $circles i32) (local $i31 i32) (local $nulls i32)
      (local $others i32)
      (local.set $things
        (array.new_fixed $things 6
          (struct.new $circle (ref.func $circle_area) (i32.const 2))
          (struct.new $rect (ref.func $rect_area) (i32.const 3) (i32.const 4))
          (ref.i31 (i32.const -42))
          (ref.null any)
          (struct.new $rect (ref.func $rect_area) (i32.const 5) (i32.const 6))
          (call $range (i32.const 3))))
      (loop $next
        (local.set $thing (array.get $things (local.get $things) (local.get $i)))
        (if (ref.test (ref $shape) (local.get $thing))
          (then
            (local.set $shape (ref.cast (ref $shape) (local.get $thing)))
            (local.set $shapes (i32.add (local.get $shapes) (i32.const 1)))
            (local.set $area
              (i32.add
                (local.get $area)
                (call_ref $area
                  (local.get $shape)
                  (struct.get $shape $area (local.get $shape)))))
            (if (ref.test (ref $circle) (local.get $thing))
              (then (local.set $circles (i32.add (local.get $circles) (i32.const 1))))))
          (else
            (if (ref.test (ref i31) (local.get $thing))
              (then
                (local.set $i31
                  (i31.get_s (ref.cast (ref i31) (local.get $thing)))))
              (else
                (if (ref.is_null (local.get $thing))
                  (then (local.set $nulls (i32.add (local.get $nulls) (i32.const 1))))
                  (else (local.set $others (i32.add (local.get $others) (i32.const 1)))))))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.lt_u (local.get $i) (array.len (local.get $things)))))
      (call $text (i32.const 0x1200))
      (call $num (local.get $shapes))
      (call $text (i32.const 0x1300))
      (call $num (local.get $area))
      (call $text (i32.const 0x1400))
      (call $num (local.get $circles))
      (call $text (i32.const 0x1500))
      (call $num (local.get $i31))
      (call $text (i32.const 0x1600))
      (call $num (local.get $nulls))
      (call $text (i32.const 0x1700))
      (call $num (local.get $others))
      (call $flush))

    ;; `n`, unless it is negative: then it throws.
    (func $check (param $n i32) (result i32)
      (if (i32.lt_s (local.get $n) (i32.const 0))
        (then (throw $negative (local.get $n))))
      (local.get $n))

    ;; What `check(n)` returns, or what it throws.
    (func $try_check (param $n i32) (result i32)
      (block $caught (result i32)
        (try_table (catch $negative $caught)
          (return (call $check (local.get $n))))
        (unreachable)))

    (func $exceptions
      (call $text (i32.const 0x1800))
      (call $num (call $try_check (i32.const 5)))
      (call $text (i32.const 0x1900))
      (call $num (call $try_check (i32.const -7)))
      (call $flush))

    ;; Keep everything alive until allocating traps.
    (func $exhaust
      (local $kept (ref null $chunk))
      (call $text (i32.const 0x1a00))
      (call $flush)
      (loop $more
        (local.set $kept
          (struct.new $chunk
            (array.new_default $bytes (i32.const 65536))
            (local.get $kept)))
        (br_if $more (i32.eqz (ref.is_null (local.get $kept)))))
      (call $text (i32.const 0x1b00))
      (call $flush))

    ;; `run(args)`: `args` is a list of strings at `args`, `count` long.
    (func (export "run") (param $args i32) (param $count i32) (result i32)
      (if (i32.ge_u (local.get $count) (i32.const 2))
        (then (call $exhaust))
        (else
          (call $lists)
          (call $shapes)
          (call $exceptions)))
      ;; Ok(()): the discriminant 0, in the return area.
      (i32.store (i32.const 0x10) (i32.const 0))
      (i32.const 0x10)))

  (core instance $main (instantiate $main
    (with "libc" (instance $libc))
    (with "console" (instance (export "print" (func $print))))))

  (type $run (func async (param "args" (list string)) (result (result (error string)))))
  (func $run (type $run)
    (canon lift (core func $main "run") (memory $memory) (realloc $realloc) string-encoding=utf8))
  (export "run" (func $run)))
