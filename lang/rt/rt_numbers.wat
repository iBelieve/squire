  ;; Whole arrays of numbers at once, 16 bytes at a time (as $from_mem and
  ;; $start_to_mem copy bytes). build.rs makes these from the templates here.
  ;; @copy
  ;; A new array of the `len` items at `ptr`, held alike in both. build.rs
  ;; makes this and $to_mem_NAME for each kind of number, replacing (in braces)
  ;; NAME, SIZE (of an item, in bytes), LOAD, STORE and GET.
  (func $from_mem_{NAME} (param $ptr i32) (param $len i32) (result (ref null $arr_{NAME}))
    (local $out (ref null $arr_{NAME})) (local $i i32) (local $last i32) (local $bytes i32)
    (local.set $out (array.new_default $arr_{NAME} (local.get $len)))
    (local.set $bytes (i32.mul (local.get $len) (i32.const {SIZE})))
    (if (i32.ge_u (local.get $bytes) (i32.const 16))
      (then
        (local.set $last (i32.sub (local.get $bytes) (i32.const 16)))
        (loop $next
          (v128.store (type $arr_{NAME}) align=1 (local.get $out) (local.get $i)
            (v128.load align=1 (i32.add (local.get $ptr) (local.get $i))))
          (local.set $i (i32.add (local.get $i) (i32.const 16)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        ;; The last 16 bytes, some of them perhaps again.
        (v128.store (type $arr_{NAME}) align=1 (local.get $out) (local.get $last)
          (v128.load align=1 (i32.add (local.get $ptr) (local.get $last))))
        (return (local.get $out))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (array.set $arr_{NAME} (local.get $out) (local.get $i)
          ({LOAD} (i32.add (local.get $ptr) (i32.mul (local.get $i) (i32.const {SIZE})))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $out))

  ;; Copy the first `len` items of `s` to `ptr`.
  (func $to_mem_{NAME} (param $s (ref null $arr_{NAME})) (param $len i32) (param $ptr i32)
    (local $i i32) (local $last i32) (local $bytes i32)
    (local.set $bytes (i32.mul (local.get $len) (i32.const {SIZE})))
    (if (i32.ge_u (local.get $bytes) (i32.const 16))
      (then
        (local.set $last (i32.sub (local.get $bytes) (i32.const 16)))
        (loop $next
          (v128.store align=1 (i32.add (local.get $ptr) (local.get $i))
            (v128.load (type $arr_{NAME}) align=1 (local.get $s) (local.get $i)))
          (local.set $i (i32.add (local.get $i) (i32.const 16)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        (v128.store align=1 (i32.add (local.get $ptr) (local.get $last))
          (v128.load (type $arr_{NAME}) align=1 (local.get $s) (local.get $last)))
        (return)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        ({STORE} (i32.add (local.get $ptr) (i32.mul (local.get $i) (i32.const {SIZE})))
          ({GET} $arr_{NAME} (local.get $s) (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))
  ;; @widen
  ;; The first `len` integers of `s` in a new array of bigger ones. build.rs
  ;; makes this for each two sizes, signed (s) and not (u), replacing (in braces) NAME
  ;; (as in s8_32), FROM and TO (the arrays), FROM_SIZE (in
  ;; bytes), EACH (how many integers 16 bytes hold), STORES (of those in $v) and
  ;; ITEM (one integer).
  (func $widen_{NAME} (param $s (ref null {FROM})) (param $len i32) (result (ref null {TO}))
    (local $out (ref null {TO})) (local $i i32) (local $last i32) (local $v v128)
    (local.set $out (array.new_default {TO} (local.get $len)))
    (if (i32.ge_u (local.get $len) (i32.const {EACH}))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const {EACH})))
        (loop $next
          (local.set $v (v128.load (type {FROM}) align=1 (local.get $s)
            (i32.mul (local.get $i) (i32.const {FROM_SIZE}))))
{STORES}
          (if (i32.lt_u (local.get $i) (local.get $last))
            (then
              ;; The next ones, or the last ones, some perhaps again.
              (local.set $i (i32.add (local.get $i) (i32.const {EACH})))
              (if (i32.gt_u (local.get $i) (local.get $last)) (then (local.set $i (local.get $last))))
              (br $next))))
        (return (local.get $out))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (array.set {TO} (local.get $out) (local.get $i) {ITEM})
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $out))
