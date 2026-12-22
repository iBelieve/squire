  ;; `xs.sort()` for {NAME}s: a sorted copy, by a stable bottom-up merge
  ;; sort. build.rs makes one of these for each of Int, Float, Str and Char,
  ;; replacing {NAME}, {VAL} and {LESS}.
  (func $less_{NAME} (param $x {VAL}) (param $y {VAL}) (result i32)
    {LESS})

  (func $sort_{NAME} (param $list (ref null $list_{NAME})) (result (ref null $list_{NAME}))
    (local $len i32) (local $width i32) (local $lo i32) (local $mid i32) (local $hi i32)
    (local $i i32) (local $j i32) (local $k i32)
    (local $a (ref null $arr_{NAME})) (local $b (ref null $arr_{NAME})) (local $t (ref null $arr_{NAME}))
    (local.set $len (struct.get $list_{NAME} $len (local.get $list)))
    (local.set $a (array.new_default $arr_{NAME} (local.get $len)))
    (array.copy $arr_{NAME} $arr_{NAME} (local.get $a) (i32.const 0)
      (struct.get $list_{NAME} $items (local.get $list)) (i32.const 0) (local.get $len))
    (local.set $b (array.new_default $arr_{NAME} (local.get $len)))
    (local.set $width (i32.const 1))
    (block $sorted
      (loop $pass
        (br_if $sorted (i32.ge_u (local.get $width) (local.get $len)))
        (local.set $lo (i32.const 0))
        (block $merged
          (loop $runs
            (br_if $merged (i32.ge_u (local.get $lo) (local.get $len)))
            (local.set $mid (i32.add (local.get $lo) (local.get $width)))
            (if (i32.gt_u (local.get $mid) (local.get $len)) (then (local.set $mid (local.get $len))))
            (local.set $hi (i32.add (local.get $mid) (local.get $width)))
            (if (i32.gt_u (local.get $hi) (local.get $len)) (then (local.set $hi (local.get $len))))
            (local.set $i (local.get $lo))
            (local.set $j (local.get $mid))
            (local.set $k (local.get $lo))
            (block $done
              (loop $next
                (br_if $done (i32.ge_u (local.get $k) (local.get $hi)))
                ;; Take from the left run unless the right one's next is
                ;; smaller: equal items keep their order.
                (if (i32.and
                      (i32.lt_u (local.get $i) (local.get $mid))
                      (i32.or
                        (i32.ge_u (local.get $j) (local.get $hi))
                        (i32.eqz (call $less_{NAME}
                          (array.get $arr_{NAME} (local.get $a)
                            (select (local.get $j) (local.get $i) (i32.lt_u (local.get $j) (local.get $hi))))
                          (array.get $arr_{NAME} (local.get $a) (local.get $i))))))
                  (then
                    (array.set $arr_{NAME} (local.get $b) (local.get $k)
                      (array.get $arr_{NAME} (local.get $a) (local.get $i)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1))))
                  (else
                    (array.set $arr_{NAME} (local.get $b) (local.get $k)
                      (array.get $arr_{NAME} (local.get $a) (local.get $j)))
                    (local.set $j (i32.add (local.get $j) (i32.const 1)))))
                (local.set $k (i32.add (local.get $k) (i32.const 1)))
                (br $next)))
            (local.set $lo (local.get $hi))
            (br $runs)))
        (local.set $t (local.get $a))
        (local.set $a (local.get $b))
        (local.set $b (local.get $t))
        (local.set $width (i32.shl (local.get $width) (i32.const 1)))
        (br $pass)))
    (struct.new $list_{NAME} (local.get $len) (local.get $a) (i32.const 0)))
