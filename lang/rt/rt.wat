;; The runtime of compiled Squire programs: what every program needs that is
;; the same for every program. The compiler (`src/compile`) puts its own
;; types, functions and globals after these, and calls these by the indices
;; `build.rs` finds for their names (`rt::func::concat` and so on).
;;
;; Strings are GC arrays of UTF-8 bytes ($bytes), never changed once made.
;; Bytes ($buf) are a struct of their length and such an array, like lists.
;; Sized integers are i64s holding their value (a U64 its bits).
;; A list is a struct of its length and a GC array with room for more; the
;; lists of Str, Int and Float are defined here because the runtime makes
;; them (split, ranges), and the compiler uses these types for them.
;;
;; Errors a program can hit at run time (an index out of range, an Int
;; overflowing) throw $fail with the message the interpreter would give.
;; `run` catches it and returns it as its error.
;;
;; Number formatting and parsing are `fmt.rs`, in linear memory: these
;; functions copy bytes there and back.
(module
  (type $bytes (array (mut i8)))
  (type $arr_str (array (mut (ref null $bytes))))
  (type $list_str (struct (field $len (mut i32)) (field $items (mut (ref null $arr_str))) (field $walkers (mut i32))))
  (type $arr_int (array (mut i64)))
  (type $list_int (struct (field $len (mut i32)) (field $items (mut (ref null $arr_int))) (field $walkers (mut i32))))
  (type $arr_float (array (mut f64)))
  (type $list_float (struct (field $len (mut i32)) (field $items (mut (ref null $arr_float))) (field $walkers (mut i32))))
  ;; Lists of small integers hold them at their own size, signed or not;
  ;; a U8's or S8's array is $bytes. A Char is its code point.
  (type $list_8 (struct (field $len (mut i32)) (field $items (mut (ref null $bytes))) (field $walkers (mut i32))))
  (type $arr_16 (array (mut i16)))
  (type $list_16 (struct (field $len (mut i32)) (field $items (mut (ref null $arr_16))) (field $walkers (mut i32))))
  (type $arr_32 (array (mut i32)))
  (type $list_32 (struct (field $len (mut i32)) (field $items (mut (ref null $arr_32))) (field $walkers (mut i32))))
  (type $range (struct (field $start i64) (field $end i64)))
  ;; A list: its length, an array with room for more, and how many loops
  ;; are walking it (while any is, it cannot change).
  ;; Bytes: like a list, its length and an array with room for more; and
  ;; whether other Bytes may have the same array.
  (type $buf (struct (field $len (mut i32)) (field $items (mut (ref null $bytes))) (field $shared (mut i32))))
  ;; What a program owes a drop to later: a resource (or a value holding
  ;; one), and the function that drops it. Kept in lists the compiler makes.
  (type $drop_fn (func (param anyref)))
  (type $owed (struct (field $value anyref) (field $drop (ref $drop_fn))))
  (type $owed_list (array (mut (ref null $owed))))
  ;; Tasks (see `../parser/tasks.sq`): the program, and each call
  ;; `at_once` starts. Each keeps the frames of its functions while it is
  ;; suspended, the last saved (the outermost) on top.
  (type $frames (array (mut anyref)))
  (type $task (struct
    (field $frames (mut (ref null $frames)))
    (field $n (mut i32))
    ;; The next task in the run queue.
    (field $next (mut (ref null $task)))
    ;; The task whose `at_once` started it (none: the program), the place
    ;; of its result there, its function, and how to run it (a $task_fn,
    ;; made for each type of result).
    (field $parent (mut (ref null $task)))
    (field $index (mut i32))
    (field $f (mut anyref))
    (field $run (mut funcref))
    ;; As it waits in `at_once`: how many of its tasks are still running,
    ;; their results (an array), and the first one's failure.
    (field $left (mut i32))
    (field $results (mut anyref))
    (field $failed (mut (ref null $bytes)))
    ;; As it waits for a call of the host's: what the call uses of linear
    ;; memory (a region, see `fmt.rs`), where its result goes too.
    (field $memory (mut i32))
    ;; As it waited for a read or write of a stream: how that went.
    (field $copied (mut i32))
    ;; Whether it did not start yet, though it is in the run queue ($spawn).
    (field $fresh (mut i32))
    ;; The $call it is of; the tasks its `at_once` started, in order, and the
    ;; next of those its parent started.
    (field $call (mut eqref))
    (field $kids (mut (ref null $task)))
    (field $last_kid (mut (ref null $task)))
    (field $sibling (mut (ref null $task)))
    ;; What it waits for, unless that is its turn or its tasks: to look again
    ;; ($look), or the host's call (or read or write) of this handle.
    (field $looks (mut i32))
    (field $handle (mut i32))
    ;; Whether it is to stop where it waits next; how many things it is to
    ;; finish first ($finish); and whether it waited since, so it stops now.
    (field $asked (mut i32))
    (field $finishing (mut i32))
    (field $stopping (mut i32))
    ;; How it is to stop ($stops), and how many `defer`s that can wait it is
    ;; in; and for the task that ends the cleanup of others, how those stop.
    (field $stops (mut eqref))
    (field $cleaning (mut i32))
    (field $limits (mut eqref))
    ;; Whether it is in the run queue without what it waits for.
    (field $hopes (mut i32))
    ;; Whether it is done, and for one that `start` started, what it gave (a
    ;; number in a box).
    (field $ended (mut i32))
    (field $given (mut anyref))
    ;; As it waits for a call of the host's: the resources in the lists that
    ;; the call was lent, which stay until it is over ($keep_items).
    (field $items (mut eqref))))
  (type $tasks (array (mut (ref null $task))))
  ;; How a task, and those it waits for, are to stop: the first that was
  ;; asked; how many nanoseconds their `defer`s can take; the task that ends
  ;; them then, once one of them runs; and whether it did.
  ;;
  ;; Or how only the code of a `within` in the task is to stop, which may
  ;; never happen ($within): how many nanoseconds that has (-1 for a whole
  ;; task), how much the task was finishing and cleaning as it started, the
  ;; task that waits until its time is up, once this one waits, whether it
  ;; is up, and whether the code ended. Until something waits, the `within`
  ;; that started before it.
  (type $stop (struct
    (field $root (ref null $task))
    (field $cleanup i64)
    (field $limiter (mut (ref null $task)))
    (field $is_over (mut i32))
    (field $limit i64)
    (field $finishing i32)
    (field $cleaning i32)
    (field $timer (mut (ref null $task)))
    (field $is_up (mut i32))
    (field $ended (mut i32))
    (field $before (mut (ref null $stop)))))
  ;; Those of one task, in order: one that stops can be asked again.
  (type $stops (struct
    (field $stop (mut (ref null $stop)))
    (field $next (mut (ref null $stops)))))
  (type $task_fn (func (param (ref null $task))))
  (type $main_fn (func))
  ;; One run of `main` as tasks: a program's, or a call of an async export.
  ;; A component can have many calls open at once, each with its own tasks.
  (type $call (struct
    (field $main (ref $main_fn))
    ;; The task running `main`, and the run queue.
    (field $program (ref $task))
    (field $head (mut (ref null $task)))
    (field $tail (mut (ref null $task)))
    ;; An export's: in the run queue from when it first suspends, where the
    ;; host and the component's other calls get their turn ($go_on).
    (field $turn (mut (ref null $task)))
    ;; The waitable set of its calls to the host that are under way (0: not
    ;; made yet), and how many there are.
    (field $set (mut i32))
    (field $under_way (mut i32))
    ;; An export's arguments, for its glue to drop those lent to it.
    (field $args (ref null $frames))
    ;; Whether its result is given, and how many streams that it gave away
    ;; are still written ($spawn): it is done once none is.
    (field $done (mut i32))
    (field $spawned (mut i32))
    ;; Its tasks that look again once something may have changed ($look), in
    ;; order; and as it waits with any, the ends of the future that wakes it
    ;; when another call changed something: the one it reads, and the one
    ;; that is not written yet ($ring).
    (field $looking (mut (ref null $task)))
    (field $last_looking (mut (ref null $task)))
    (field $bell (mut i32))
    (field $ringer (mut i32))
    ;; How many tasks that `start` started are not done: another call may ask
    ;; one of them to stop.
    (field $works (mut i32))))
  ;; What writes a Stream (`../parser/streams.sq`): how to run its code,
  ;; until it is done, and what that was passed.
  (type $writer (struct
    (field $run (mut funcref))
    (field $args (mut anyref))
    ;; What it gave last: an item (a number in a box), or as it ended, its
    ;; Result.
    (field $given (mut anyref))
    ;; Whether its reader left: then it returns where it yielded.
    (field $stopped (mut i32))
    ;; Whether it started, and whether it suspended to yield an item.
    (field $started (mut i32))
    (field $yielded (mut i32))
    ;; Its frames, while its code does not run: it has the running task's
    ;; place for them as it does.
    (field $frames (mut (ref null $frames)))
    (field $n (mut i32))
    ;; Whether a task reads it: from when it asks for an item until it has it.
    (field $reading (mut i32))))
  (type $writer_fn (func (param (ref null $writer))))
  (type $open_calls (array (mut (ref null $call))))
  ;; What is in use, so that it stays as it was (`run_owners.sq`):
  ;; resources and lists of them; and a loop that may wait as it walks a
  ;; list. Its task; the list's items as they were, once another task
  ;; changed it, and the resources among them; and the loop noted before it.
  (type $used (array (mut eqref)))
  (type $walk (struct
    (field $list eqref)
    (field $task (ref null $task))
    (field $was (mut anyref))
    (field $held (mut (ref null $used)))
    (field $next (mut (ref null $walk)))))
  ;; The type of the `run` export, which the component model lifts: it must
  ;; be in a recursion group of its own (the program's types share one).
  (type $run (func (param i32 i32) (result i32)))

  (import "squire:console/console@0.1.0" "print" (func $console_print (param i32 i32)))
  (import "fmt" "memory" (memory 0))
  (import "fmt" "sq_scratch" (func $scratch (param i32) (result i32)))
  (import "fmt" "sq_fmt_float" (func $sq_fmt_float (param f64 i32) (result i32)))
  (import "fmt" "sq_fmt_float_plain" (func $sq_fmt_float_plain (param f64 i32) (result i32)))
  (import "fmt" "sq_fmt_int" (func $sq_fmt_int (param i64 i32) (result i32)))
  (import "fmt" "sq_fmt_u64" (func $sq_fmt_u64 (param i64 i32) (result i32)))
  (import "fmt" "sq_fmt_hex" (func $sq_fmt_hex (param i64 i32 i32) (result i32)))
  (import "fmt" "sq_utf8" (func $sq_utf8 (param i32 i32) (result i32)))
  (import "fmt" "sq_debug_str" (func $sq_debug_str (param i32 i32 i32) (result i32)))
  (import "fmt" "sq_debug_char" (func $sq_debug_char (param i32 i32) (result i32)))
  (import "fmt" "sq_parse_int" (func $sq_parse_int (param i32 i32 i32) (result i32)))
  (import "fmt" "sq_parse_float" (func $sq_parse_float (param i32 i32 i32) (result i32)))
  (import "fmt" "sq_fmod" (func $fmod (param f64 f64) (result f64)))
  (import "fmt" "cabi_realloc" (func $cabi_realloc (param i32 i32 i32 i32) (result i32)))
  (import "fmt" "sq_free" (func $free (param i32 i32)))
  (import "fmt" "sq_region" (func $region (result i32)))
  (import "fmt" "sq_alloc" (func $alloc (param i32) (result i32)))
  (import "fmt" "sq_region_end" (func $region_end (param i32) (result i32)))
  (import "fmt" "sq_region_free" (func $region_free (param i32)))

  ;; A run-time error, and its message.
  (tag $fail (param (ref null $bytes)))

  ;; What the program owes a drop to later (`../parser/dropping.sq`,
  ;; `OwedList`): each list and its length. What its owner is done with
  ;; while something still uses it, and what a drop has left to drop; and
  ;; the first failure of that drop.
  (global $owed_new (mut (ref null $owed_list)) (ref.null $owed_list))
  (global $owed_new_len (mut i32) (i32.const 0))
  (global $owed_unowned (mut (ref null $owed_list)) (ref.null $owed_list))
  (global $owed_unowned_len (mut i32) (i32.const 0))
  ;; Only the seed (`../parser/seed.wasm`) uses these two: it is from when
  ;; what globals held dropped at the end. They go with the next seed.
  (global $owed_retired (mut (ref null $owed_list)) (ref.null $owed_list))
  (global $owed_retired_len (mut i32) (i32.const 0))
  (global $owed_work (mut (ref null $owed_list)) (ref.null $owed_list))
  (global $owed_work_len (mut i32) (i32.const 0))
  (global $drop_error (mut (ref null $bytes)) (ref.null $bytes))

  (data $d_hex_prefix "0x")
  (data $d_not_char " is not a character")
  (data $d_not_code_point " is not a character's code point")
  (data $d_char "char: ")
  (data $d_push_str "push_str")
  (data $d_push_bytes "push_bytes")
  (data $d_byte "byte ")
  (data $d_byte_at "byte_at")
  (data $d_byte_slice "byte_slice")
  (data $d_substring "substring")
  (data $d_char_at_byte "char_at_byte")
  (data $d_char_at "char_at")
  (data $d_inside " is inside a character")
  (data $d_overflow "Int overflow")
  (data $d_reading "this Stream is being read")
  (data $d_writer_failed "this Stream's writer failed")
  (data $d_waiting "every task is waiting, and nothing will wake them")
  (data $d_no_start "a task cannot start here: only a call of an async export can start one")
  (data $d_limit "a time limit is 0 or more")
  (data $d_in " in ")
  (data $d_div0 "division by zero")
  (data $d_index "index ")
  (data $d_out_of_range " is out of range (the length is ")
  (data $d_close ")")
  (data $d_pop "pop: the list is empty")
  (data $d_push_long "push: lists and strings can hold at most 268435456 items")
  (data $d_list_long "lists can hold at most 268435456 items")
  (data $d_str_long "strings can be at most 256 MiB")
  (data $d_not_int " is not an Int")
  (data $d_not_float " is not a Float")
  (data $d_int "int: ")
  (data $d_float "float: ")
  (data $d_no_fit " does not fit in an Int")
  (data $d_split "split: the separator is empty")
  (data $d_slice "slice: ")
  (data $d_dots "..")
  (data $d_within " is not within 0..")
  (data $d_assert "assert: ")
  (data $d_todo "todo: not written yet")
  (data $d_ops "+-*/%")
  (data $d_colon ": ")
  (data $d_make "cannot make ")
  (data $d_bytes " bytes")
  (data $d_bytes_empty "pop: the Bytes are empty")
  (data $d_pop_first "pop_first")
  (data $d_bytes_long "Bytes can hold at most 256 MiB")
  (data $d_bytes_at " bytes at ")
  (data $d_not_within " are not within the ")
  (data $d_there_are " there are")
  (data $d_hex "0123456789abcdef")
  (data $d_hex_name "hex")
  (data $d_join "join")
  (data $d_walked "push: pop: the list cannot change while a loop walks it")

  ;; Strings and linear memory.

  ;; WebAssembly has no instruction that copies between an array and linear
  ;; memory, so these two loop. They load and store the array's bytes 16 at a
  ;; time (the multibyte-array-access proposal, which Squire's Wasmtime fork
  ;; compiles). What is left over is one more load and store, of the last 16
  ;; bytes or, in a short copy, of the first and the last 8: they may overlap
  ;; bytes already copied. Only a copy of less than 8 goes byte by byte.

  ;; A string of the `len` bytes at `ptr`.
  (func $from_mem (param $ptr i32) (param $len i32) (result (ref null $bytes))
    (local $s (ref null $bytes)) (local $i i32) (local $last i32)
    (local.set $s (array.new_default $bytes (local.get $len)))
    (if (i32.ge_u (local.get $len) (i32.const 16))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const 16)))
        (loop $next
          (v128.store (type $bytes) align=1 (local.get $s) (local.get $i)
            (v128.load align=1 (i32.add (local.get $ptr) (local.get $i))))
          (local.set $i (i32.add (local.get $i) (i32.const 16)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        (v128.store (type $bytes) align=1 (local.get $s) (local.get $last)
          (v128.load align=1 (i32.add (local.get $ptr) (local.get $last))))
        (return (local.get $s))))
    (if (i32.ge_u (local.get $len) (i32.const 8))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const 8)))
        (i64.store (type $bytes) align=1 (local.get $s) (i32.const 0)
          (i64.load align=1 (local.get $ptr)))
        (i64.store (type $bytes) align=1 (local.get $s) (local.get $last)
          (i64.load align=1 (i32.add (local.get $ptr) (local.get $last))))
        (return (local.get $s))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (array.set $bytes (local.get $s) (local.get $i)
          (i32.load8_u (i32.add (local.get $ptr) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $s))

  ;; Copy the bytes of `s` to `ptr`.
  (func $to_mem (param $s (ref null $bytes)) (param $ptr i32)
    (call $start_to_mem (local.get $s) (array.len (local.get $s)) (local.get $ptr)))

  ;; Copy the first `len` bytes of `s` to `ptr`.
  (func $start_to_mem (param $s (ref null $bytes)) (param $len i32) (param $ptr i32)
    (call $part_to_mem (local.get $s) (i32.const 0) (local.get $len) (local.get $ptr)))

  ;; Copy the `len` bytes at `from` of `s` to `ptr`.
  (func $part_to_mem (param $s (ref null $bytes)) (param $from i32) (param $len i32) (param $ptr i32)
    (local $i i32) (local $last i32)
    (if (i32.ge_u (local.get $len) (i32.const 16))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const 16)))
        (loop $next
          (v128.store align=1 (i32.add (local.get $ptr) (local.get $i))
            (v128.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $i))))
          (local.set $i (i32.add (local.get $i) (i32.const 16)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        (v128.store align=1 (i32.add (local.get $ptr) (local.get $last))
          (v128.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $last))))
        (return)))
    (if (i32.ge_u (local.get $len) (i32.const 8))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const 8)))
        (i64.store align=1 (local.get $ptr)
          (i64.load (type $bytes) align=1 (local.get $s) (local.get $from)))
        (i64.store align=1 (i32.add (local.get $ptr) (local.get $last))
          (i64.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $last))))
        (return)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (i32.store8 (i32.add (local.get $ptr) (local.get $i))
          (array.get_u $bytes (local.get $s) (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))

  ;; Copy `s` into scratch memory, for its address (its length is its own).
  (func $scratch_str (param $s (ref null $bytes)) (result i32)
    (local $ptr i32)
    (local.set $ptr (call $scratch (array.len (local.get $s))))
    (call $to_mem (local.get $s) (local.get $ptr))
    (local.get $ptr))

  ;; Print a line.
  (func $print (param $s (ref null $bytes))
    (call $console_print (call $scratch_str (local.get $s)) (array.len (local.get $s))))

  ;; `run`'s result, `result<_, string>`, in memory: Ok.
  (func $ok_result (result i32)
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 12)))
    (i32.store8 (local.get $ptr) (i32.const 0))
    (local.get $ptr))

  ;; `run`'s result: Err(message).
  (func $err_result (param $message (ref null $bytes)) (result i32)
    (local $ptr i32) (local $text i32)
    (local.set $ptr (call $scratch (i32.add (array.len (local.get $message)) (i32.const 16))))
    (local.set $text (i32.add (local.get $ptr) (i32.const 16)))
    (call $to_mem (local.get $message) (local.get $text))
    (i32.store8 (local.get $ptr) (i32.const 1))
    (i32.store offset=4 (local.get $ptr) (local.get $text))
    (i32.store offset=8 (local.get $ptr) (array.len (local.get $message)))
    (local.get $ptr))

  ;; `run`'s arguments, `list<string>` at `ptr`, as a List<Str>.
  (func $args (param $ptr i32) (param $len i32) (result (ref null $list_str))
    (local $items (ref null $arr_str)) (local $i i32) (local $at i32)
    (local.set $items (array.new_default $arr_str (local.get $len)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (local.set $at (i32.add (local.get $ptr) (i32.mul (local.get $i) (i32.const 8))))
        (array.set $arr_str (local.get $items) (local.get $i)
          (call $from_mem (i32.load (local.get $at)) (i32.load offset=4 (local.get $at))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (struct.new $list_str (local.get $len) (local.get $items) (i32.const 0)))

;; The canonical ABI, for a file's world (`../parser/crossing.sq`): what its
  ;; glue copies between GC values and linear memory. Nothing a program
  ;; keeps lives there: what the glue makes for a call is a region, freed
  ;; when the call is over, and what the host hands over (allocated with
  ;; `cabi_realloc`) is freed as it is copied into a GC value.

  ;; Where the result of the export call that last returned is, for its
  ;; post-return to free: a region.
  (global $returned (mut i32) (i32.const 0))
  (func $post_return
    (call $region_free (global.get $returned))
    (global.set $returned (i32.const 0)))

  ;; A string the host handed over, its memory then free.
  (func $str_given (param $ptr i32) (param $len i32) (result (ref null $bytes))
    (call $from_mem (local.get $ptr) (local.get $len))
    (call $free (local.get $ptr) (local.get $len)))

  ;; A copy of `s` in memory, for its address (its length is its own).
  (func $str_to_mem (param $s (ref null $bytes)) (result i32)
    (local $ptr i32)
    (local.set $ptr (call $alloc (array.len (local.get $s))))
    (call $to_mem (local.get $s) (local.get $ptr))
    (local.get $ptr))

  ;; Bytes the host handed over, as `$str_given`.
  (func $bytes_given (param $ptr i32) (param $len i32) (result (ref null $buf))
    (struct.new $buf (local.get $len) (call $str_given (local.get $ptr) (local.get $len)) (i32.const 0)))

  ;; A copy of `b` in memory, for its address (its length is its own).
  (func $bytes_to_mem (param $b (ref null $buf)) (result i32)
    (local $ptr i32)
    (local.set $ptr (call $alloc (struct.get $buf $len (local.get $b))))
    (call $start_to_mem (struct.get $buf $items (local.get $b)) (struct.get $buf $len (local.get $b)) (local.get $ptr))
    (local.get $ptr))

  ;; A WIT `char` lifted: `c`, if it is a character; or fail, as the
  ;; interpreter: "0xd800 is not a character".
  (func $check_char (param $c i32) (result i32)
    (if (i32.or
          (i32.gt_u (local.get $c) (i32.const 0x10ffff))
          (i32.and (i32.ge_u (local.get $c) (i32.const 0xd800))
                   (i32.le_u (local.get $c) (i32.const 0xdfff))))
      (then
        (throw $fail
          (call $concat
            (call $concat (array.new_data $bytes $d_hex_prefix (i32.const 0) (i32.const 2))
              (call $hex_str (i64.extend_i32_u (local.get $c)) (i32.const 1)))
            (array.new_data $bytes $d_not_char (i32.const 0) (i32.const 19))))))
    (local.get $c))

  ;; `char(n)`: the character with code point `n`; or fail, as the
  ;; interpreter: "char: 55296 is not a character's code point".
  (func $to_char (param $n i64) (result i32)
    (if (i32.or
          (i64.gt_u (local.get $n) (i64.const 0x10ffff))
          (i32.and (i64.ge_u (local.get $n) (i64.const 0xd800))
                   (i64.le_u (local.get $n) (i64.const 0xdfff))))
      (then
        (throw $fail
          (call $concat
            (call $concat (array.new_data $bytes $d_char (i32.const 0) (i32.const 6))
              (call $int_to_str (local.get $n)))
            (array.new_data $bytes $d_not_code_point (i32.const 0) (i32.const 32))))))
    (i32.wrap_i64 (local.get $n)))

  ;; `str(c)`: the string of the character `c`, as UTF-8.
  (func $char_str (param $c i32) (result (ref null $bytes))
    (if (i32.lt_u (local.get $c) (i32.const 0x80))
      (then (return (array.new_fixed $bytes 1 (local.get $c)))))
    (if (i32.lt_u (local.get $c) (i32.const 0x800))
      (then
        (return (array.new_fixed $bytes 2
          (i32.or (i32.const 0xc0) (i32.shr_u (local.get $c) (i32.const 6)))
          (i32.or (i32.const 0x80) (i32.and (local.get $c) (i32.const 0x3f)))))))
    (if (i32.lt_u (local.get $c) (i32.const 0x10000))
      (then
        (return (array.new_fixed $bytes 3
          (i32.or (i32.const 0xe0) (i32.shr_u (local.get $c) (i32.const 12)))
          (i32.or (i32.const 0x80) (i32.and (i32.shr_u (local.get $c) (i32.const 6)) (i32.const 0x3f)))
          (i32.or (i32.const 0x80) (i32.and (local.get $c) (i32.const 0x3f)))))))
    (array.new_fixed $bytes 4
      (i32.or (i32.const 0xf0) (i32.shr_u (local.get $c) (i32.const 18)))
      (i32.or (i32.const 0x80) (i32.and (i32.shr_u (local.get $c) (i32.const 12)) (i32.const 0x3f)))
      (i32.or (i32.const 0x80) (i32.and (i32.shr_u (local.get $c) (i32.const 6)) (i32.const 0x3f)))
      (i32.or (i32.const 0x80) (i32.and (local.get $c) (i32.const 0x3f)))))

  ;; Failing.

  (func $fail (param $message (ref null $bytes))
    (throw $fail (local.get $message)))

  (func $fail_assert (param $why (ref null $bytes))
    (throw $fail (call $concat (array.new_data $bytes $d_assert (i32.const 0) (i32.const 8)) (local.get $why))))

  ;; "todo: " and the note, or "todo: not written yet" for none.
  (func $fail_todo (param $note (ref null $bytes))
    (if (ref.is_null (local.get $note))
      (then (throw $fail (array.new_data $bytes $d_todo (i32.const 0) (i32.const 21)))))
    (throw $fail (call $concat (array.new_data $bytes $d_todo (i32.const 0) (i32.const 6)) (local.get $note))))

  ;; "Int overflow in +": `op` is the operator's place in "+-*/%", or -1
  ;; for none (negation).
  (func $fail_overflow (param $op i32)
    (local $message (ref null $bytes))
    (local.set $message (array.new_data $bytes $d_overflow (i32.const 0) (i32.const 12)))
    (if (i32.ge_s (local.get $op) (i32.const 0))
      (then
        (local.set $message
          (call $concat
            (call $concat (local.get $message) (array.new_data $bytes $d_in (i32.const 0) (i32.const 4)))
            (array.new_data $bytes $d_ops (local.get $op) (i32.const 1))))))
    (throw $fail (local.get $message)))

  (func $fail_div0
    (throw $fail (array.new_data $bytes $d_div0 (i32.const 0) (i32.const 16))))

  ;; "index 5 is out of range (the length is 3)".
  (func $fail_index (param $i i64) (param $len i64)
    (throw $fail
      (call $concat
        (call $concat
          (call $concat
            (call $concat
              (array.new_data $bytes $d_index (i32.const 0) (i32.const 6))
              (call $int_to_str (local.get $i)))
            (array.new_data $bytes $d_out_of_range (i32.const 0) (i32.const 32)))
          (call $int_to_str (local.get $len)))
        (array.new_data $bytes $d_close (i32.const 0) (i32.const 1)))))

;; "push: the list cannot change while a loop walks it" for `what` 0,
  ;; "pop: ..." for 1, and without a name for 2 (`xs[i] = x`).
  (func $fail_walked (param $what i32)
    (if (i32.eqz (local.get $what))
      (then (throw $fail
        (call $concat
          (array.new_data $bytes $d_walked (i32.const 0) (i32.const 6))
          (array.new_data $bytes $d_walked (i32.const 11) (i32.const 44))))))
    (if (i32.eq (local.get $what) (i32.const 1))
      (then (throw $fail (array.new_data $bytes $d_walked (i32.const 6) (i32.const 49)))))
    (throw $fail (array.new_data $bytes $d_walked (i32.const 11) (i32.const 44))))

  ;; "{who}: the list cannot change while a loop walks it".
  (func $fail_walked_in (param $who (ref null $bytes))
    (throw $fail
      (call $concat (local.get $who) (array.new_data $bytes $d_walked (i32.const 9) (i32.const 46)))))

  (func $fail_pop
    (throw $fail (array.new_data $bytes $d_pop (i32.const 0) (i32.const 22))))

  ;; "{who}: the list is empty".
  (func $fail_empty_in (param $who (ref null $bytes))
    (throw $fail
      (call $concat (local.get $who) (array.new_data $bytes $d_pop (i32.const 3) (i32.const 19)))))

  ;; A list or string grew too long: 0 for push, 1 for joining lists, 2
  ;; for joining strings.
  (func $fail_too_long (param $what i32)
    (if (i32.eqz (local.get $what))
      (then (throw $fail (array.new_data $bytes $d_push_long (i32.const 0) (i32.const 56)))))
    (if (i32.eq (local.get $what) (i32.const 1))
      (then (throw $fail (array.new_data $bytes $d_list_long (i32.const 0) (i32.const 38)))))
    (throw $fail (array.new_data $bytes $d_str_long (i32.const 0) (i32.const 30))))

  ;; "{who}: lists and strings can hold at most 268435456 items", as the
  ;; interpreter's built-ins say it.
  (func $fail_too_long_in (param $who (ref null $bytes))
    (throw $fail
      (call $concat
        (call $concat (local.get $who) (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
        (array.new_data $bytes $d_push_long (i32.const 6) (i32.const 50)))))

  ;; "slice: 2..9 is not within 0..4".
  (func $fail_slice (param $start i64) (param $end i64) (param $len i64)
    (call $fail_slice_in (array.new_data $bytes $d_slice (i32.const 0) (i32.const 5))
      (local.get $start) (local.get $end) (local.get $len)))

  ;; "{who}: 2..9 is not within 0..4".
  (func $fail_slice_in (param $who (ref null $bytes)) (param $start i64) (param $end i64) (param $len i64)
    (throw $fail
      (call $concat
        (call $concat
          (call $concat
            (call $concat
              (call $concat
                (call $concat (local.get $who) (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
                (call $int_to_str (local.get $start)))
              (array.new_data $bytes $d_dots (i32.const 0) (i32.const 2)))
            (call $int_to_str (local.get $end)))
          (array.new_data $bytes $d_within (i32.const 0) (i32.const 18)))
        (call $int_to_str (local.get $len)))))

  ;; Checked Int arithmetic.

  (func $add (param $a i64) (param $b i64) (result i64)
    (local $sum i64)
    (local.set $sum (i64.add (local.get $a) (local.get $b)))
    ;; Overflow: both operands' signs differ from the sum's.
    (if (i64.lt_s
          (i64.and
            (i64.xor (local.get $a) (local.get $sum))
            (i64.xor (local.get $b) (local.get $sum)))
          (i64.const 0))
      (then (call $fail_overflow (i32.const 0))))
    (local.get $sum))

  (func $sub (param $a i64) (param $b i64) (result i64)
    (local $diff i64)
    (local.set $diff (i64.sub (local.get $a) (local.get $b)))
    ;; Overflow: the operands' signs differ, and the result's is b's.
    (if (i64.lt_s
          (i64.and
            (i64.xor (local.get $a) (local.get $b))
            (i64.xor (local.get $a) (local.get $diff)))
          (i64.const 0))
      (then (call $fail_overflow (i32.const 1))))
    (local.get $diff))

  (func $mul (param $a i64) (param $b i64) (result i64)
    (local $product i64)
    (local.set $product (i64.mul (local.get $a) (local.get $b)))
    ;; -1 * MIN overflows, and dividing by -1 below would trap on it.
    (if (i32.and
          (i64.eq (local.get $a) (i64.const -1))
          (i64.eq (local.get $b) (i64.const 0x8000000000000000)))
      (then (call $fail_overflow (i32.const 2))))
    (if (i64.ne (local.get $a) (i64.const 0))
      (then
        (if (i64.ne (i64.div_s (local.get $product) (local.get $a)) (local.get $b))
          (then (call $fail_overflow (i32.const 2))))))
    (local.get $product))

  (func $div (param $a i64) (param $b i64) (result i64)
    (if (i64.eqz (local.get $b)) (then (call $fail_div0)))
    (if (i32.and
          (i64.eq (local.get $a) (i64.const 0x8000000000000000))
          (i64.eq (local.get $b) (i64.const -1)))
      (then (call $fail_overflow (i32.const 3))))
    (i64.div_s (local.get $a) (local.get $b)))

  (func $rem (param $a i64) (param $b i64) (result i64)
    (if (i64.eqz (local.get $b)) (then (call $fail_div0)))
    ;; MIN % -1 is 0 (and i64.rem_s gives it).
    (i64.rem_s (local.get $a) (local.get $b)))

  ;; Strings.

  (func $concat (param $a (ref null $bytes)) (param $b (ref null $bytes)) (result (ref null $bytes))
    (local $out (ref null $bytes)) (local $len i32)
    (local.set $len (i32.add (array.len (local.get $a)) (array.len (local.get $b))))
    (if (i32.gt_u (local.get $len) (i32.const 268435456))
      (then (call $fail_too_long (i32.const 2))))
    (local.set $out (array.new_default $bytes (local.get $len)))
    (call $copy (local.get $out) (i32.const 0)
      (local.get $a) (i32.const 0) (array.len (local.get $a)))
    (call $copy (local.get $out) (array.len (local.get $a))
      (local.get $b) (i32.const 0) (array.len (local.get $b)))
    (local.get $out))

  ;; Whether `a` and `b` hold the same bytes.
  (func $str_eq (param $a (ref null $bytes)) (param $b (ref null $bytes)) (result i32)
    (if (ref.eq (local.get $a) (local.get $b)) (then (return (i32.const 1))))
    (if (i32.ne (array.len (local.get $a)) (array.len (local.get $b))) (then (return (i32.const 0))))
    (call $same_at (local.get $a) (i32.const 0) (local.get $b)))

  ;; Whether `s` holds the bytes of `part` at byte `at`, where it has room
  ;; for them: 8 bytes at a time, the last 8 perhaps some of them again.
  (func $same_at (param $s (ref null $bytes)) (param $at i32) (param $part (ref null $bytes)) (result i32)
    (local $i i32) (local $len i32) (local $last i32)
    (local.set $len (array.len (local.get $part)))
    (if (i32.ge_u (local.get $len) (i32.const 8))
      (then
        (local.set $last (i32.sub (local.get $len) (i32.const 8)))
        (loop $next
          (if (i64.ne
                (i64.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $at) (local.get $i)))
                (i64.load (type $bytes) align=1 (local.get $part) (local.get $i)))
            (then (return (i32.const 0))))
          (local.set $i (i32.add (local.get $i) (i32.const 8)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        (return (i64.eq
          (i64.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $at) (local.get $last)))
          (i64.load (type $bytes) align=1 (local.get $part) (local.get $last))))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (if (i32.ne
              (array.get_u $bytes (local.get $s) (i32.add (local.get $at) (local.get $i)))
              (array.get_u $bytes (local.get $part) (local.get $i)))
          (then (return (i32.const 0))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.const 1))

  ;; -1, 0 or 1 as `a` sorts before, with or after `b`: byte by byte, as
  ;; Rust compares strings.
  (func $str_cmp (param $a (ref null $bytes)) (param $b (ref null $bytes)) (result i32)
    (local $i i32) (local $len i32) (local $x i32) (local $y i32)
    (local.set $len (array.len (local.get $a)))
    (if (i32.lt_u (array.len (local.get $b)) (local.get $len))
      (then (local.set $len (array.len (local.get $b)))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (local.set $x (array.get_u $bytes (local.get $a) (local.get $i)))
        (local.set $y (array.get_u $bytes (local.get $b) (local.get $i)))
        (if (i32.lt_u (local.get $x) (local.get $y)) (then (return (i32.const -1))))
        (if (i32.gt_u (local.get $x) (local.get $y)) (then (return (i32.const 1))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.sub
      (i32.gt_u (array.len (local.get $a)) (array.len (local.get $b)))
      (i32.lt_u (array.len (local.get $a)) (array.len (local.get $b)))))

;; `s.char_len()`: how many characters `s` holds.
  (func $char_len (param $s (ref null $bytes)) (result i64)
    (local $i i32) (local $count i32) (local $len i32)
    (local.set $len (array.len (local.get $s)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        ;; Every byte but a continuation byte (10xxxxxx) starts one.
        (if (i32.ne
              (i32.and (array.get_u $bytes (local.get $s) (local.get $i)) (i32.const 0xc0))
              (i32.const 0x80))
          (then (local.set $count (i32.add (local.get $count) (i32.const 1)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i64.extend_i32_u (local.get $count)))

  ;; Where the `n`th character of `s` starts, in bytes (its length if `n`
  ;; is its number of characters).
  (func $char_offset (param $s (ref null $bytes)) (param $n i32) (result i32)
    (local $i i32) (local $len i32)
    (local.set $len (array.len (local.get $s)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (if (i32.ne
              (i32.and (array.get_u $bytes (local.get $s) (local.get $i)) (i32.const 0xc0))
              (i32.const 0x80))
          (then
            (br_if $done (i32.eqz (local.get $n)))
            (local.set $n (i32.sub (local.get $n) (i32.const 1)))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $i))

  ;; "{who}: index 5 is out of range (the length is 2)".
  (func $fail_index_in (param $i i64) (param $len i64) (param $who (ref null $bytes))
    (throw $fail
      (call $concat
        (call $concat (local.get $who) (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
        (call $concat
          (call $concat
            (call $concat
              (array.new_data $bytes $d_index (i32.const 0) (i32.const 6))
              (call $int_to_str (local.get $i)))
            (array.new_data $bytes $d_out_of_range (i32.const 0) (i32.const 32)))
          (call $concat
            (call $int_to_str (local.get $len))
            (array.new_data $bytes $d_close (i32.const 0) (i32.const 1)))))))

  ;; Copy the `n` bytes at `from` of `s` to `at` of `to`, another array. Few
  ;; bytes are copied here, as a call of the engine costs more than they do.
  (func $copy (param $to (ref null $bytes)) (param $at i32) (param $s (ref null $bytes)) (param $from i32) (param $n i32)
    (local $i i32) (local $last i32)
    (if (i32.gt_u (local.get $n) (i32.const 128))
      (then
        (array.copy $bytes $bytes (local.get $to) (local.get $at) (local.get $s) (local.get $from) (local.get $n))
        (return)))
    (if (i32.ge_u (local.get $n) (i32.const 16))
      (then
        (local.set $last (i32.sub (local.get $n) (i32.const 16)))
        (loop $next
          (v128.store (type $bytes) align=1 (local.get $to) (i32.add (local.get $at) (local.get $i))
            (v128.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $i))))
          (local.set $i (i32.add (local.get $i) (i32.const 16)))
          (br_if $next (i32.lt_u (local.get $i) (local.get $last))))
        (v128.store (type $bytes) align=1 (local.get $to) (i32.add (local.get $at) (local.get $last))
          (v128.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $last))))
        (return)))
    (if (i32.ge_u (local.get $n) (i32.const 8))
      (then
        (local.set $last (i32.sub (local.get $n) (i32.const 8)))
        (i64.store (type $bytes) align=1 (local.get $to) (local.get $at)
          (i64.load (type $bytes) align=1 (local.get $s) (local.get $from)))
        (i64.store (type $bytes) align=1 (local.get $to) (i32.add (local.get $at) (local.get $last))
          (i64.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $last))))
        (return)))
    (if (i32.ge_u (local.get $n) (i32.const 4))
      (then
        (local.set $last (i32.sub (local.get $n) (i32.const 4)))
        (i32.store (type $bytes) align=1 (local.get $to) (local.get $at)
          (i32.load (type $bytes) align=1 (local.get $s) (local.get $from)))
        (i32.store (type $bytes) align=1 (local.get $to) (i32.add (local.get $at) (local.get $last))
          (i32.load (type $bytes) align=1 (local.get $s) (i32.add (local.get $from) (local.get $last))))
        (return)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
        (array.set $bytes (local.get $to) (i32.add (local.get $at) (local.get $i))
          (array.get_u $bytes (local.get $s) (i32.add (local.get $from) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))

  ;; The bytes from `start` to `end` of `s`.
  (func $substr (param $s (ref null $bytes)) (param $start i32) (param $end i32) (result (ref null $bytes))
    (local $out (ref null $bytes))
    (local.set $out (array.new_default $bytes (i32.sub (local.get $end) (local.get $start))))
    (call $copy (local.get $out) (i32.const 0)
      (local.get $s) (local.get $start) (i32.sub (local.get $end) (local.get $start)))
    (local.get $out))

  ;; `s.byte_at(i)` with no byte `i`. (The compiler reads the byte in
  ;; place: `builtins::byte_at`.)
  (func $fail_byte_at (param $s (ref null $bytes)) (param $i i64)
    (call $fail_index_in (local.get $i) (i64.extend_i32_u (array.len (local.get $s)))
      (array.new_data $bytes $d_byte_at (i32.const 0) (i32.const 7))))

  ;; What can fail below makes the text of its failure only once it has
  ;; failed: these run for every character of what a program reads.

  ;; `s.char_at(i)`: character `i`.
  (func $str_char_at (param $s (ref null $bytes)) (param $i i64) (result i32)
    (local $len i64)
    (local.set $len (call $char_len (local.get $s)))
    (if (i64.ge_u (local.get $i) (local.get $len))
      (then (call $fail_index_in (local.get $i) (local.get $len)
        (array.new_data $bytes $d_char_at (i32.const 0) (i32.const 7)))))
    (i32.shr_u
      (call $decode (local.get $s) (call $char_offset (local.get $s) (i32.wrap_i64 (local.get $i))))
      (i32.const 3)))

  ;; `s.char_at_byte(i)`: the character that starts at byte `i`.
  (func $str_char_at_byte (param $s (ref null $bytes)) (param $i i64) (result i32)
    (local $byte i32)
    (if (i64.ge_u (local.get $i) (i64.extend_i32_u (array.len (local.get $s))))
      (then (call $fail_index_in (local.get $i) (i64.extend_i32_u (array.len (local.get $s)))
        (array.new_data $bytes $d_char_at_byte (i32.const 0) (i32.const 12)))))
    (local.set $byte (array.get_u $bytes (local.get $s) (i32.wrap_i64 (local.get $i))))
    (if (i32.lt_u (local.get $byte) (i32.const 0x80))
      (then (return (local.get $byte))))
    (if (i32.lt_u (local.get $byte) (i32.const 0xc0))
      (then (call $fail_inside (i32.wrap_i64 (local.get $i))
        (array.new_data $bytes $d_char_at_byte (i32.const 0) (i32.const 12)))))
    (i32.shr_u (call $decode (local.get $s) (i32.wrap_i64 (local.get $i))) (i32.const 3)))

  ;; Whether `start..end` is not within `0..len`.
  (func $not_within (param $start i64) (param $end i64) (param $len i64) (result i32)
    ;; Unsigned, so a negative start is past every end that fits.
    (i32.or
      (i64.gt_u (local.get $start) (local.get $end))
      (i64.gt_u (local.get $end) (local.get $len))))

  ;; Whether byte `at` of `s` is inside a character: a continuation byte
  ;; (10xxxxxx). Its end is not.
  (func $inside_char (param $s (ref null $bytes)) (param $at i32) (result i32)
    (if (i32.ge_u (local.get $at) (array.len (local.get $s)))
      (then (return (i32.const 0))))
    (i32.eq
      (i32.and (array.get_u $bytes (local.get $s) (local.get $at)) (i32.const 0xc0))
      (i32.const 0x80)))

  ;; "{who}: byte 2 is inside a character".
  (func $fail_inside (param $at i32) (param $who (ref null $bytes))
    (throw $fail
      (call $concat
        (call $concat
          (call $concat (local.get $who) (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
          (call $concat (array.new_data $bytes $d_byte (i32.const 0) (i32.const 5))
            (call $int_to_str (i64.extend_i32_u (local.get $at)))))
        (array.new_data $bytes $d_inside (i32.const 0) (i32.const 22)))))

  ;; `s.byte_slice(start, end)`.
  (func $str_byte_slice (param $s (ref null $bytes)) (param $start i64) (param $end i64) (result (ref null $bytes))
    (call $check_byte_slice (local.get $s) (local.get $start) (local.get $end))
    (call $substr (local.get $s) (i32.wrap_i64 (local.get $start)) (i32.wrap_i64 (local.get $end))))

  ;; `start..end` must be in `s`, and must not cut a character.
  (func $check_byte_slice (param $s (ref null $bytes)) (param $start i64) (param $end i64)
    (local $len i64)
    (local.set $len (i64.extend_i32_u (array.len (local.get $s))))
    (if (call $not_within (local.get $start) (local.get $end) (local.get $len))
      (then (call $fail_slice_in (array.new_data $bytes $d_byte_slice (i32.const 0) (i32.const 10))
        (local.get $start) (local.get $end) (local.get $len))))
    (if (call $inside_char (local.get $s) (i32.wrap_i64 (local.get $start)))
      (then (call $fail_inside (i32.wrap_i64 (local.get $start))
        (array.new_data $bytes $d_byte_slice (i32.const 0) (i32.const 10)))))
    (if (call $inside_char (local.get $s) (i32.wrap_i64 (local.get $end)))
      (then (call $fail_inside (i32.wrap_i64 (local.get $end))
        (array.new_data $bytes $d_byte_slice (i32.const 0) (i32.const 10))))))

  ;; `s.substring(start, end)`, in characters.
  (func $str_substring (param $s (ref null $bytes)) (param $start i64) (param $end i64) (result (ref null $bytes))
    (local $len i64)
    (local.set $len (call $char_len (local.get $s)))
    (if (call $not_within (local.get $start) (local.get $end) (local.get $len))
      (then (call $fail_slice_in (array.new_data $bytes $d_substring (i32.const 0) (i32.const 9))
        (local.get $start) (local.get $end) (local.get $len))))
    (call $substr (local.get $s)
      (call $char_offset (local.get $s) (i32.wrap_i64 (local.get $start)))
      (call $char_offset (local.get $s) (i32.wrap_i64 (local.get $end)))))

  ;; Add `item` to the end of `list`.
  (func $push_str (param $list (ref null $list_str)) (param $item (ref null $bytes))
    (local $items (ref null $arr_str)) (local $len i32) (local $grown (ref null $arr_str))
    (local.set $items (struct.get $list_str $items (local.get $list)))
    (local.set $len (struct.get $list_str $len (local.get $list)))
    (if (i32.ge_u (local.get $len) (array.len (local.get $items)))
      (then
        (local.set $grown (array.new_default $arr_str
          (i32.add (i32.mul (local.get $len) (i32.const 2)) (i32.const 4))))
        (array.copy $arr_str $arr_str (local.get $grown) (i32.const 0)
          (local.get $items) (i32.const 0) (local.get $len))
        (local.set $items (local.get $grown))
        (struct.set $list_str $items (local.get $list) (local.get $items))))
    (array.set $arr_str (local.get $items) (local.get $len) (local.get $item))
    (struct.set $list_str $len (local.get $list) (i32.add (local.get $len) (i32.const 1))))

  (func $empty_strs (result (ref null $list_str))
    (struct.new $list_str (i32.const 0) (array.new_default $arr_str (i32.const 4)) (i32.const 0)))

;; The character whose UTF-8 starts at byte `at` of `s` (which is
  ;; UTF-8, and has one there), and its length in bytes: (c << 3) | len.
  (func $decode (param $s (ref null $bytes)) (param $at i32) (result i32)
    (local $b0 i32) (local $n i32) (local $c i32) (local $i i32)
    (local.set $b0 (array.get_u $bytes (local.get $s) (local.get $at)))
    (if (i32.lt_u (local.get $b0) (i32.const 0x80))
      (then (return (i32.or (i32.shl (local.get $b0) (i32.const 3)) (i32.const 1)))))
    (if (i32.lt_u (local.get $b0) (i32.const 0xe0))
      (then (local.set $n (i32.const 2)) (local.set $c (i32.and (local.get $b0) (i32.const 0x1f))))
      (else (if (i32.lt_u (local.get $b0) (i32.const 0xf0))
        (then (local.set $n (i32.const 3)) (local.set $c (i32.and (local.get $b0) (i32.const 0x0f))))
        (else (local.set $n (i32.const 4)) (local.set $c (i32.and (local.get $b0) (i32.const 0x07)))))))
    (local.set $i (i32.const 1))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
        (local.set $c (i32.or (i32.shl (local.get $c) (i32.const 6))
          (i32.and (array.get_u $bytes (local.get $s) (i32.add (local.get $at) (local.get $i)))
            (i32.const 0x3f))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.or (i32.shl (local.get $c) (i32.const 3)) (local.get $n)))

  ;; `list(s)`: its characters.
  (func $chars (param $s (ref null $bytes)) (result (ref null $list_32))
    (local $out (ref null $arr_32)) (local $n i32) (local $at i32) (local $len i32) (local $d i32)
    (local.set $len (array.len (local.get $s)))
    ;; No more characters than bytes.
    (local.set $out (array.new_default $arr_32 (local.get $len)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $at) (local.get $len)))
        (local.set $d (call $decode (local.get $s) (local.get $at)))
        (array.set $arr_32 (local.get $out) (local.get $n) (i32.shr_u (local.get $d) (i32.const 3)))
        (local.set $n (i32.add (local.get $n) (i32.const 1)))
        (local.set $at (i32.add (local.get $at) (i32.and (local.get $d) (i32.const 7))))
        (br $next)))
    (struct.new $list_32 (local.get $n) (local.get $out) (i32.const 0)))

  ;; Whether `s` holds `sep` at byte `at`.
  (func $holds_at (param $s (ref null $bytes)) (param $at i32) (param $sep (ref null $bytes)) (result i32)
    (if (i32.gt_u (i32.add (local.get $at) (array.len (local.get $sep))) (array.len (local.get $s)))
      (then (return (i32.const 0))))
    (call $same_at (local.get $s) (local.get $at) (local.get $sep)))

  ;; `s.split(sep)`, as Rust's `str::split` does it.
  (func $split (param $s (ref null $bytes)) (param $sep (ref null $bytes)) (result (ref null $list_str))
    (local $out (ref null $list_str)) (local $at i32) (local $start i32)
    (if (i32.eqz (array.len (local.get $sep)))
      (then (throw $fail (array.new_data $bytes $d_split (i32.const 0) (i32.const 29)))))
    (local.set $out (call $empty_strs))
    (block $done
      (loop $next
        (br_if $done (i32.gt_u
          (i32.add (local.get $at) (array.len (local.get $sep)))
          (array.len (local.get $s))))
        (if (call $holds_at (local.get $s) (local.get $at) (local.get $sep))
          (then
            (call $push_str (local.get $out)
              (call $substr (local.get $s) (local.get $start) (local.get $at)))
            (local.set $at (i32.add (local.get $at) (array.len (local.get $sep))))
            (local.set $start (local.get $at)))
          (else (local.set $at (i32.add (local.get $at) (i32.const 1)))))
        (br $next)))
    (call $push_str (local.get $out)
      (call $substr (local.get $s) (local.get $start) (array.len (local.get $s))))
    (local.get $out))

  ;; `xs.join(sep)`. Measures first, then copies each piece once, so it
  ;; takes time in proportion to the result, not its square.
  (func $join (param $list (ref null $list_str)) (param $sep (ref null $bytes)) (result (ref null $bytes))
    (local $out (ref null $bytes)) (local $i i32) (local $len i32) (local $items (ref null $arr_str))
    (local $total i64) (local $at i32) (local $piece (ref null $bytes))
    (local.set $len (struct.get $list_str $len (local.get $list)))
    (local.set $items (struct.get $list_str $items (local.get $list)))
    (if (i32.gt_u (local.get $len) (i32.const 1))
      (then (local.set $total
        (i64.mul (i64.extend_i32_u (i32.sub (local.get $len) (i32.const 1)))
          (i64.extend_i32_u (array.len (local.get $sep)))))))
    (block $measured
      (loop $measure
        (br_if $measured (i32.ge_u (local.get $i) (local.get $len)))
        (local.set $total (i64.add (local.get $total)
          (i64.extend_i32_u (array.len (array.get $arr_str (local.get $items) (local.get $i))))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $measure)))
    (if (i64.gt_u (local.get $total) (i64.const 268435456))
      (then (call $fail_too_long_in (array.new_data $bytes $d_join (i32.const 0) (i32.const 4)))))
    (local.set $out (array.new_default $bytes (i32.wrap_i64 (local.get $total))))
    (local.set $i (i32.const 0))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (if (i32.gt_u (local.get $i) (i32.const 0))
          (then
            (array.copy $bytes $bytes (local.get $out) (local.get $at)
              (local.get $sep) (i32.const 0) (array.len (local.get $sep)))
            (local.set $at (i32.add (local.get $at) (array.len (local.get $sep))))))
        (local.set $piece (array.get $arr_str (local.get $items) (local.get $i)))
        (array.copy $bytes $bytes (local.get $out) (local.get $at)
          (local.get $piece) (i32.const 0) (array.len (local.get $piece)))
        (local.set $at (i32.add (local.get $at) (array.len (local.get $piece))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $out))

  ;; Numbers as text, and text as numbers.

  (func $int_to_str (param $n i64) (result (ref null $bytes))
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 24)))
    (call $from_mem (local.get $ptr) (call $sq_fmt_int (local.get $n) (local.get $ptr))))

  (func $u64_to_str (param $n i64) (result (ref null $bytes))
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 24)))
    (call $from_mem (local.get $ptr) (call $sq_fmt_u64 (local.get $n) (local.get $ptr))))

  ;; `bits` in hex, with at least `digits` digits.
  (func $hex_str (param $bits i64) (param $digits i32) (result (ref null $bytes))
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 24)))
    (call $from_mem (local.get $ptr)
      (call $sq_fmt_hex (local.get $bits) (local.get $digits) (local.get $ptr))))

  (func $float_to_str (param $x f64) (result (ref null $bytes))
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 32)))
    (call $from_mem (local.get $ptr) (call $sq_fmt_float (local.get $x) (local.get $ptr))))

  ;; A string as source text: quoted, with escapes. A long one is quoted in
  ;; parts, as that needs memory for seven times the length.
  (func $debug_str (param $s (ref null $bytes)) (result (ref null $bytes))
    (local $ptr i32) (local $len i32)
    (local.set $len (array.len (local.get $s)))
    (if (i32.gt_u (local.get $len) (i32.const 4096))
      (then (return (call $debug_long (local.get $s)))))
    (local.set $ptr (call $scratch
      (i32.add (i32.mul (local.get $len) (i32.const 7)) (i32.const 2))))
    (call $to_mem (local.get $s) (local.get $ptr))
    (call $from_mem
      (i32.add (local.get $ptr) (local.get $len))
      (call $sq_debug_str (local.get $ptr) (local.get $len) (i32.add (local.get $ptr) (local.get $len)))))

  ;; $debug_str for more than 4096 bytes: that many at a time, or up to three
  ;; fewer to end with a character.
  (func $debug_long (param $s (ref null $bytes)) (result (ref null $bytes))
    (local $out (ref null $buf)) (local $start i32) (local $end i32) (local $len i32)
    (local $part (ref null $bytes))
    (local.set $len (array.len (local.get $s)))
    (local.set $out (call $buf_new (i32.add (local.get $len) (i32.const 2))))
    (struct.set $buf $len (local.get $out) (i32.const 0))
    (call $add_short (local.get $out) (i64.const 34) (i32.const 1))
    (loop $next
      (local.set $end (i32.add (local.get $start) (i32.const 4096)))
      (if (i32.lt_u (local.get $end) (local.get $len))
        (then
          (loop $back
            (if (i32.eq
                  (i32.and (array.get_u $bytes (local.get $s) (local.get $end)) (i32.const 0xc0))
                  (i32.const 0x80))
              (then
                (local.set $end (i32.sub (local.get $end) (i32.const 1)))
                (br $back)))))
        (else (local.set $end (local.get $len))))
      ;; The part's own quotes stay out.
      (local.set $part
        (call $debug_str (call $substr (local.get $s) (local.get $start) (local.get $end))))
      (call $add_part (local.get $out) (local.get $part) (i32.const 1)
        (i32.sub (array.len (local.get $part)) (i32.const 2)))
      (local.set $start (local.get $end))
      (br_if $next (i32.lt_u (local.get $start) (local.get $len))))
    (call $add_short (local.get $out) (i64.const 34) (i32.const 1))
    (call $substr (struct.get $buf $items (local.get $out)) (i32.const 0) (struct.get $buf $len (local.get $out))))

  ;; `text` as a contract's failure shows it: cut after 200 bytes (on a
  ;; character's edge) and ending in "..." if it is longer (MAX_SHOWN in
  ;; lang/src/ast.rs).
  (func $clip (param $text (ref null $bytes)) (result (ref null $bytes))
    (local $end i32) (local $part (ref null $bytes))
    (if (i32.le_u (array.len (local.get $text)) (i32.const 200))
      (then (return (local.get $text))))
    (local.set $end (i32.const 200))
    (loop $back
      (if (i32.eq
            (i32.and (array.get_u $bytes (local.get $text) (local.get $end)) (i32.const 0xc0))
            (i32.const 0x80))
        (then
          (local.set $end (i32.sub (local.get $end) (i32.const 1)))
          (br $back))))
    (local.set $part (array.new_default $bytes (local.get $end)))
    (array.copy $bytes $bytes
      (local.get $part) (i32.const 0) (local.get $text) (i32.const 0) (local.get $end))
    (call $concat (local.get $part)
      (array.new_fixed $bytes 3 (i32.const 46) (i32.const 46) (i32.const 46))))

  ;; A Char as source text: quoted, with escapes.
  (func $debug_char (param $c i32) (result (ref null $bytes))
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 16)))
    (call $from_mem (local.get $ptr) (call $sq_debug_char (local.get $c) (local.get $ptr))))

  ;; `int(s)`.
  (func $parse_int (param $s (ref null $bytes)) (result i64)
    (local $ptr i32) (local $len i32)
    (local.set $len (array.len (local.get $s)))
    (local.set $ptr (call $scratch (i32.add (local.get $len) (i32.const 8))))
    (call $to_mem (local.get $s) (i32.add (local.get $ptr) (i32.const 8)))
    (if (i32.eqz (call $sq_parse_int
          (i32.add (local.get $ptr) (i32.const 8)) (local.get $len) (local.get $ptr)))
      (then
        (throw $fail
          (call $concat
            (call $concat
              (array.new_data $bytes $d_int (i32.const 0) (i32.const 5))
              (call $debug_str (local.get $s)))
            (array.new_data $bytes $d_not_int (i32.const 0) (i32.const 14))))))
    (i64.load (local.get $ptr)))

  ;; `float(s)`.
  (func $parse_float (param $s (ref null $bytes)) (result f64)
    (local $ptr i32) (local $len i32)
    (local.set $len (array.len (local.get $s)))
    (local.set $ptr (call $scratch (i32.add (local.get $len) (i32.const 8))))
    (call $to_mem (local.get $s) (i32.add (local.get $ptr) (i32.const 8)))
    (if (i32.eqz (call $sq_parse_float
          (i32.add (local.get $ptr) (i32.const 8)) (local.get $len) (local.get $ptr)))
      (then
        (throw $fail
          (call $concat
            (call $concat
              (array.new_data $bytes $d_float (i32.const 0) (i32.const 7))
              (call $debug_str (local.get $s)))
            (array.new_data $bytes $d_not_float (i32.const 0) (i32.const 15))))))
    (f64.load (local.get $ptr)))

  ;; `int(x)` for a Float: rounded toward zero.
  (func $float_to_int (param $x f64) (result i64)
    (local $ptr i32)
    (if (i32.eqz (i32.and
          (f64.ge (local.get $x) (f64.const -9223372036854775808))
          (f64.lt (local.get $x) (f64.const 9223372036854775808))))
      (then
        (local.set $ptr (call $scratch (i32.const 336)))
        (throw $fail
          (call $concat
            (call $concat
              (array.new_data $bytes $d_int (i32.const 0) (i32.const 5))
              (call $from_mem (local.get $ptr)
                (call $sq_fmt_float_plain (local.get $x) (local.get $ptr))))
            (array.new_data $bytes $d_no_fit (i32.const 0) (i32.const 23))))))
    (i64.trunc_f64_s (local.get $x)))

  ;; Lists the runtime makes.

  ;; Put entry `number` in a Map's tree (`Map.search` in the prelude), at
  ;; the end of `path`, in the part with entry `top` on top, whose nodes are
  ;; in `t`: the entry on top of that part now. The interpreter's is
  ;; `value::graft`.
  ;;
  ;; It is an AA tree: a node is one level above the one before it, and
  ;; above or level with the one after it, but never level with two in a
  ;; row. Nothing (0) has level 0.
  (func $graft_at (param $t (ref null $arr_int)) (param $top i32) (param $path i64) (param $number i32) (result i32)
    (local $node i64) (local $level i64) (local $next i32) (local $other i64)
    (if (i32.eqz (local.get $top))
      (then
        (array.set $arr_int (local.get $t) (local.get $number) (i64.const 0x10000000000))
        (return (local.get $number))))
    (local.set $node (array.get $arr_int (local.get $t) (local.get $top)))
    (local.set $level (i64.shr_u (local.get $node) (i64.const 40)))
    (if (i64.eqz (i64.and (local.get $path) (i64.const 1)))
      (then
        (local.set $next (call $graft_at (local.get $t)
          (i32.and (i32.wrap_i64 (local.get $node)) (i32.const 0xfffff))
          (i64.shr_u (local.get $path) (i64.const 1)) (local.get $number)))
        (local.set $node (i64.or
          (i64.and (local.get $node) (i64.const -0x100000)) (i64.extend_i32_u (local.get $next))))
        (local.set $other (array.get $arr_int (local.get $t) (local.get $next)))
        (if (i64.eq (i64.shr_u (local.get $other) (i64.const 40)) (local.get $level))
          (then
            ;; The one before it is level with it, so goes on top of it.
            (array.set $arr_int (local.get $t) (local.get $top) (i64.or
              (i64.and (local.get $node) (i64.const -0x100000))
              (i64.and (i64.shr_u (local.get $other) (i64.const 20)) (i64.const 0xfffff))))
            (local.set $node (i64.or
              (i64.and (local.get $other) (i64.const -0xfffff00001))
              (i64.shl (i64.extend_i32_u (local.get $top)) (i64.const 20))))
            (local.set $top (local.get $next)))))
      (else
        (local.set $next (call $graft_at (local.get $t)
          (i32.and (i32.wrap_i64 (i64.shr_u (local.get $node) (i64.const 20))) (i32.const 0xfffff))
          (i64.shr_u (local.get $path) (i64.const 1)) (local.get $number)))
        (local.set $node (i64.or
          (i64.and (local.get $node) (i64.const -0xfffff00001))
          (i64.shl (i64.extend_i32_u (local.get $next)) (i64.const 20))))))
    (local.set $next
      (i32.and (i32.wrap_i64 (i64.shr_u (local.get $node) (i64.const 20))) (i32.const 0xfffff)))
    (local.set $other (array.get $arr_int (local.get $t) (local.get $next)))
    (if (i64.eq (local.get $level) (i64.shr_u
          (array.get $arr_int (local.get $t)
            (i32.and (i32.wrap_i64 (i64.shr_u (local.get $other) (i64.const 20))) (i32.const 0xfffff)))
          (i64.const 40)))
      (then
        ;; Of three level in a row, the middle one goes on top, a level up.
        (array.set $arr_int (local.get $t) (local.get $next) (i64.add
          (i64.or (i64.and (local.get $other) (i64.const -0x100000)) (i64.extend_i32_u (local.get $top)))
          (i64.const 0x10000000000)))
        (local.set $node (i64.or
          (i64.and (local.get $node) (i64.const -0xfffff00001))
          (i64.shl (i64.and (local.get $other) (i64.const 0xfffff)) (i64.const 20))))
        (array.set $arr_int (local.get $t) (local.get $top) (local.get $node))
        (return (local.get $next))))
    (array.set $arr_int (local.get $t) (local.get $top) (local.get $node))
    (local.get $top))

  ;; `__graft(tree, path, number)`.
  (func $graft (param $tree (ref null $list_int)) (param $path i64) (param $number i64)
    (local $t (ref null $arr_int))
    (local.set $t (struct.get $list_int $items (local.get $tree)))
    (array.set $arr_int (local.get $t) (i32.const 0) (i64.extend_i32_u
      (call $graft_at (local.get $t)
        (i32.wrap_i64 (array.get $arr_int (local.get $t) (i32.const 0)))
        (local.get $path) (i32.wrap_i64 (local.get $number))))))

  ;; `list(start..end)`.
  (func $range_list (param $start i64) (param $end i64) (result (ref null $list_int))
    (local $len i64) (local $items (ref null $arr_int)) (local $i i32)
    (local.set $len (call $range_len (local.get $start) (local.get $end)))
    (if (i64.gt_u (local.get $len) (i64.const 268435456))
      (then (call $fail_too_long_in (array.new_data $bytes $d_list_long (i32.const 0) (i32.const 4)))))
    (local.set $items (array.new_default $arr_int (i32.wrap_i64 (local.get $len))))
    (block $done
      (loop $next
        (br_if $done (i64.ge_u (i64.extend_i32_u (local.get $i)) (local.get $len)))
        (array.set $arr_int (local.get $items) (local.get $i)
          (i64.add (local.get $start) (i64.extend_i32_u (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (struct.new $list_int (i32.wrap_i64 (local.get $len)) (local.get $items) (i32.const 0)))

  ;; `r[i]` for a range.
  (func $range_index (param $r (ref null $range)) (param $i i64) (result i64)
    (local $len i64)
    (local.set $len (call $range_len
      (struct.get $range $start (local.get $r)) (struct.get $range $end (local.get $r))))
    (if (i32.or (i64.lt_s (local.get $i) (i64.const 0)) (i64.ge_s (local.get $i) (local.get $len)))
      (then (call $fail_index (local.get $i) (local.get $len))))
    (i64.add (struct.get $range $start (local.get $r)) (local.get $i)))

  ;; How many Ints `start..end` holds (at most the largest Int).
  (func $range_len (param $start i64) (param $end i64) (result i64)
    (local $len i64)
    (if (i64.le_s (local.get $end) (local.get $start)) (then (return (i64.const 0))))
    (local.set $len (i64.sub (local.get $end) (local.get $start)))
    (if (i64.lt_s (local.get $len) (i64.const 0))
      (then (return (i64.const 0x7fffffffffffffff))))
    (local.get $len))

  ;; A Float's place in Rust's `total_cmp` order, as an Int to compare, but
  ;; that each NaN is the last: which sign one has depends on the processor.
  (func $total_key (param $x f64) (result i64)
    (local $bits i64)
    (if (f64.ne (local.get $x) (local.get $x)) (then (return (i64.const 0x7ff8000000000000))))
    (local.set $bits (i64.reinterpret_f64 (local.get $x)))
    (i64.xor (local.get $bits)
      (i64.shr_u (i64.shr_s (local.get $bits) (i64.const 63)) (i64.const 1))))

  ;; Bytes.

  ;; Bytes `len` long, all zeros.
  (func $buf_new (param $len i32) (result (ref null $buf))
    (struct.new $buf (local.get $len) (array.new_default $bytes (local.get $len)) (i32.const 0)))

  ;; A second name for `b`: Bytes of its own on the same array. Both know
  ;; it, and the first to change copies the array.
  (func $buf_share (param $b (ref null $buf)) (result (ref null $buf))
    (call $buf_hold (local.get $b))
    (struct.new $buf (struct.get $buf $len (local.get $b)) (struct.get $buf $items (local.get $b)) (i32.const 1)))

  ;; Something else has `b` too, in a value with two names.
  (func $buf_hold (param $b (ref null $buf))
    (struct.set $buf $shared (local.get $b)
      (i32.or (struct.get $buf $shared (local.get $b)) (i32.const 1))))

  ;; Another name for `b` that only reads it: the count of those, in the
  ;; bits from 1 on, goes up. (With as many as fit, it is as any name.)
  (func $buf_lend (param $b (ref null $buf)) (result (ref null $buf))
    (if (i32.ge_u (struct.get $buf $shared (local.get $b)) (i32.const 0x7ffffffe))
      (then (return (call $buf_share (local.get $b)))))
    (struct.set $buf $shared (local.get $b)
      (i32.add (struct.get $buf $shared (local.get $b)) (i32.const 2)))
    (struct.new $buf (struct.get $buf $len (local.get $b)) (struct.get $buf $items (local.get $b)) (i32.const 2)))

  ;; `name`, which `$buf_lend` made for `b`, is done with. If nothing has
  ;; the bytes through it, and `b` has not got an array of its own since,
  ;; `b` can change without a copy as before.
  (func $buf_give_back (param $b (ref null $buf)) (param $name (ref null $buf))
    (if (i32.and
          (i32.eq (struct.get $buf $shared (local.get $name)) (i32.const 2))
          (i32.and
            (i32.ge_u (struct.get $buf $shared (local.get $b)) (i32.const 2))
            (ref.eq (struct.get $buf $items (local.get $b)) (struct.get $buf $items (local.get $name)))))
      (then
        (struct.set $buf $shared (local.get $b)
          (i32.sub (struct.get $buf $shared (local.get $b)) (i32.const 2))))))

  ;; `b`, out of a value that may have two names: shared if it has.
  (func $buf_out (param $b (ref null $buf)) (result (ref null $buf))
    (if (result (ref null $buf)) (i32.and (struct.get $buf $shared (local.get $b)) (i32.const 1))
      (then (call $buf_share (local.get $b)))
      (else (local.get $b))))

  ;; Copy the array of `b`, which is shared, as `b` is about to change.
  (func $buf_own (param $b (ref null $buf))
    (local $new (ref null $bytes)) (local $len i32)
    (local.set $len (struct.get $buf $len (local.get $b)))
    (local.set $new (array.new_default $bytes (local.get $len)))
    (array.copy $bytes $bytes (local.get $new) (i32.const 0)
      (struct.get $buf $items (local.get $b)) (i32.const 0) (local.get $len))
    (struct.set $buf $items (local.get $b) (local.get $new))
    (struct.set $buf $shared (local.get $b) (i32.const 0)))

  ;; `bytes(n)`: n zeros.
  (func $bytes_zeros (param $n i64) (result (ref null $buf))
    (if (i64.lt_s (local.get $n) (i64.const 0))
      (then
        (throw $fail
          (call $concat
            (call $concat
              (call $concat
                ;; "bytes", from " bytes".
                (call $concat (array.new_data $bytes $d_bytes (i32.const 1) (i32.const 5))
                  (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
                (array.new_data $bytes $d_make (i32.const 0) (i32.const 12)))
              (call $int_to_str (local.get $n)))
            (array.new_data $bytes $d_bytes (i32.const 0) (i32.const 6))))))
    (if (i64.gt_s (local.get $n) (i64.const 268435456))
      (then (call $fail_too_long_in (array.new_data $bytes $d_bytes (i32.const 1) (i32.const 5)))))
    (call $buf_new (i32.wrap_i64 (local.get $n))))

  ;; `bytes(s)`: a string's UTF-8.
  (func $bytes_of_str (param $s (ref null $bytes)) (result (ref null $buf))
    (local $out (ref null $buf))
    (local.set $out (call $buf_new (array.len (local.get $s))))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (i32.const 0)
      (local.get $s) (i32.const 0) (array.len (local.get $s)))
    (local.get $out))

  ;; `bytes(b)`: a copy.
  (func $bytes_copy (param $b (ref null $buf)) (result (ref null $buf))
    (local $out (ref null $buf))
    (local.set $out (call $buf_new (struct.get $buf $len (local.get $b))))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (i32.const 0)
      (struct.get $buf $items (local.get $b)) (i32.const 0) (struct.get $buf $len (local.get $b)))
    (local.get $out))

  ;; `bytes(xs)` for a List<U8>.
  (func $bytes_of_list (param $list (ref null $list_8)) (result (ref null $buf))
    (local $out (ref null $buf)) (local $len i32)
    (local.set $len (struct.get $list_8 $len (local.get $list)))
    (local.set $out (call $buf_new (local.get $len)))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (i32.const 0)
      (struct.get $list_8 $items (local.get $list)) (i32.const 0) (local.get $len))
    (local.get $out))

  ;; A copy of the bytes, as an array of just their length.
  (func $bytes_items (param $b (ref null $buf)) (result (ref null $bytes))
    (local $out (ref null $bytes))
    (local.set $out (array.new_default $bytes (struct.get $buf $len (local.get $b))))
    (array.copy $bytes $bytes (local.get $out) (i32.const 0)
      (struct.get $buf $items (local.get $b)) (i32.const 0) (struct.get $buf $len (local.get $b)))
    (local.get $out))

  ;; `list(b)`: a List<U8>.
  (func $bytes_list (param $b (ref null $buf)) (result (ref null $list_8))
    (struct.new $list_8 (struct.get $buf $len (local.get $b)) (call $bytes_items (local.get $b)) (i32.const 0)))

  ;; `b.push(x)`: in place, growing the array when it is full.
  (func $bytes_push (param $b (ref null $buf)) (param $x i64)
    (local $len i32) (local $grown (ref null $bytes))
    (if (struct.get $buf $shared (local.get $b)) (then (call $buf_own (local.get $b))))
    (local.set $len (struct.get $buf $len (local.get $b)))
    (if (i32.ge_u (local.get $len) (i32.const 268435456))
      (then (call $fail_too_long (i32.const 0))))
    (if (i32.ge_u (local.get $len) (array.len (struct.get $buf $items (local.get $b))))
      (then
        (local.set $grown (array.new_default $bytes
          (select
            (i32.mul (local.get $len) (i32.const 2))
            (i32.const 8)
            (i32.gt_u (local.get $len) (i32.const 4)))))
        (array.copy $bytes $bytes (local.get $grown) (i32.const 0)
          (struct.get $buf $items (local.get $b)) (i32.const 0) (local.get $len))
        (struct.set $buf $items (local.get $b) (local.get $grown))))
    (array.set $bytes (struct.get $buf $items (local.get $b)) (local.get $len) (i32.wrap_i64 (local.get $x)))
    (struct.set $buf $len (local.get $b) (i32.add (local.get $len) (i32.const 1))))

  ;; `b.push_str(s)`.
  (func $bytes_push_str (param $b (ref null $buf)) (param $s (ref null $bytes))
    (if (call $bytes_append (local.get $b) (local.get $s) (array.len (local.get $s)))
      (then (call $fail_too_long_in (array.new_data $bytes $d_push_str (i32.const 0) (i32.const 8))))))

  ;; `b.push_bytes(more)`. `more` can be `b`.
  (func $bytes_push_bytes (param $b (ref null $buf)) (param $more (ref null $buf))
    (if (call $bytes_append (local.get $b)
          (struct.get $buf $items (local.get $more)) (struct.get $buf $len (local.get $more)))
      (then (call $fail_too_long_in (array.new_data $bytes $d_push_bytes (i32.const 0) (i32.const 10))))))

  ;; Add the first `n` bytes of `s` to `b`: 1 if it would be too long.
  (func $bytes_append (param $b (ref null $buf)) (param $s (ref null $bytes)) (param $n i32) (result i32)
    (if (i32.gt_u (i32.add (struct.get $buf $len (local.get $b)) (local.get $n)) (i32.const 268435456))
      (then (return (i32.const 1))))
    (call $add_part (local.get $b) (local.get $s) (i32.const 0) (local.get $n))
    (i32.const 0))

  ;; Building text. `b.push_str("{n}, {s}")` adds each part to `b` as it is,
  ;; with no string made of it first (`compile/func/text.rs`). `b` may get
  ;; longer than Bytes can be on the way: the compiled code checks at the end
  ;; ($fail_added).

  ;; Get `b` ready for `n` more bytes, in an array of its own of at least
  ;; twice the length when it grows. Gives its length, where they go. What
  ;; is in the array after that means nothing, so an add may write there.
  (func $room (param $b (ref null $buf)) (param $n i32) (result i32)
    (local $len i32) (local $need i32) (local $grown (ref null $bytes))
    (if (struct.get $buf $shared (local.get $b)) (then (call $buf_own (local.get $b))))
    (local.set $len (struct.get $buf $len (local.get $b)))
    (local.set $need (i32.add (local.get $len) (local.get $n)))
    (if (i32.gt_u (local.get $need) (array.len (struct.get $buf $items (local.get $b))))
      (then
        (local.set $grown (array.new_default $bytes
          (select
            (i32.mul (local.get $len) (i32.const 2))
            (i32.add (local.get $need) (i32.const 8))
            (i32.gt_u (i32.mul (local.get $len) (i32.const 2)) (i32.add (local.get $need) (i32.const 8))))))
        (array.copy $bytes $bytes (local.get $grown) (i32.const 0)
          (struct.get $buf $items (local.get $b)) (i32.const 0) (local.get $len))
        (struct.set $buf $items (local.get $b) (local.get $grown))))
    (local.get $len))

  ;; Add the `n` bytes at `from` of `s`, which has them.
  (func $add_part (param $b (ref null $buf)) (param $s (ref null $bytes)) (param $from i32) (param $n i32)
    (local $at i32)
    (local.set $at (call $room (local.get $b) (local.get $n)))
    (call $copy (struct.get $buf $items (local.get $b)) (local.get $at)
      (local.get $s) (local.get $from) (local.get $n))
    (struct.set $buf $len (local.get $b) (i32.add (local.get $at) (local.get $n))))

  ;; Add a string.
  (func $add_str (param $b (ref null $buf)) (param $s (ref null $bytes))
    (call $add_part (local.get $b) (local.get $s) (i32.const 0) (array.len (local.get $s))))

  ;; Add the first `n` (at most 8) bytes of `text`, the lowest first.
  (func $add_short (param $b (ref null $buf)) (param $text i64) (param $n i32)
    (local $at i32) (local $items (ref null $bytes))
    (local.set $at (struct.get $buf $len (local.get $b)))
    (local.set $items (struct.get $buf $items (local.get $b)))
    ;; Most often there is room: a call less.
    (if (i32.or (struct.get $buf $shared (local.get $b))
          (i32.gt_u (i32.add (local.get $at) (i32.const 8)) (array.len (local.get $items))))
      (then
        (drop (call $room (local.get $b) (i32.const 8)))
        (local.set $items (struct.get $buf $items (local.get $b)))))
    (i64.store (type $bytes) align=1 (local.get $items) (local.get $at) (local.get $text))
    (struct.set $buf $len (local.get $b) (i32.add (local.get $at) (local.get $n))))

  ;; Add the first `n` (at most 32) bytes at `ptr`, where 32 can be read.
  (func $add_mem (param $b (ref null $buf)) (param $ptr i32) (param $n i32)
    (local $at i32)
    (local.set $at (call $room (local.get $b) (i32.const 32)))
    (v128.store (type $bytes) align=1 (struct.get $buf $items (local.get $b)) (local.get $at)
      (v128.load align=1 (local.get $ptr)))
    (v128.store (type $bytes) align=1 (struct.get $buf $items (local.get $b)) (i32.add (local.get $at) (i32.const 16))
      (v128.load offset=16 align=1 (local.get $ptr)))
    (struct.set $buf $len (local.get $b) (i32.add (local.get $at) (local.get $n))))

  (func $add_int (param $b (ref null $buf)) (param $n i64)
    (local $ptr i32)
    ;; One digit is most common.
    (if (i64.lt_u (local.get $n) (i64.const 10))
      (then
        (call $add_short (local.get $b) (i64.add (local.get $n) (i64.const 48)) (i32.const 1))
        (return)))
    (local.set $ptr (call $scratch (i32.const 32)))
    (call $add_mem (local.get $b) (local.get $ptr) (call $sq_fmt_int (local.get $n) (local.get $ptr))))

  (func $add_u64 (param $b (ref null $buf)) (param $n i64)
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 32)))
    (call $add_mem (local.get $b) (local.get $ptr) (call $sq_fmt_u64 (local.get $n) (local.get $ptr))))

  (func $add_float (param $b (ref null $buf)) (param $x f64)
    (local $ptr i32)
    (local.set $ptr (call $scratch (i32.const 32)))
    (call $add_mem (local.get $b) (local.get $ptr) (call $sq_fmt_float (local.get $x) (local.get $ptr))))

  (func $add_char (param $b (ref null $buf)) (param $c i32)
    (if (i32.lt_u (local.get $c) (i32.const 0x80))
      (then (call $add_short (local.get $b) (i64.extend_i32_u (local.get $c)) (i32.const 1)))
      (else (call $add_str (local.get $b) (call $char_str (local.get $c))))))

  ;; `b.push_str(...)` has added its parts to `b`, which was `was` bytes
  ;; long and now is longer than Bytes can be. Fails as if it had made the
  ;; string first.
  (func $fail_added (param $b (ref null $buf)) (param $was i32)
    (local $added i32)
    (local.set $added (i32.sub (struct.get $buf $len (local.get $b)) (local.get $was)))
    (struct.set $buf $len (local.get $b) (local.get $was))
    (if (i32.gt_u (local.get $added) (i32.const 268435456))
      (then (call $fail_too_long (i32.const 2))))
    (call $fail_too_long_in (array.new_data $bytes $d_push_str (i32.const 0) (i32.const 8))))

  ;; Where a string of several parts is made: empty again. Nothing else runs
  ;; from here to $text_made.
  (global $text (mut (ref null $buf)) (ref.null $buf))
  (func $text_start (result (ref null $buf))
    (if (ref.is_null (global.get $text))
      (then (global.set $text (call $buf_new (i32.const 256)))))
    (struct.set $buf $len (global.get $text) (i32.const 0))
    (global.get $text))

  ;; The string that $text_start's Bytes hold.
  (func $text_made (result (ref null $bytes))
    (local $b (ref null $buf))
    (local.set $b (global.get $text))
    (if (i32.gt_u (struct.get $buf $len (local.get $b)) (i32.const 268435456))
      (then (call $fail_too_long (i32.const 2))))
    ;; A long one is not worth its memory until the next.
    (if (i32.gt_u (array.len (struct.get $buf $items (local.get $b))) (i32.const 4096))
      (then (global.set $text (ref.null $buf))))
    (call $substr (struct.get $buf $items (local.get $b)) (i32.const 0) (struct.get $buf $len (local.get $b))))

  ;; `b.pop()`.
  (func $bytes_pop (param $b (ref null $buf)) (result i64)
    (local $len i32)
    (local.set $len (struct.get $buf $len (local.get $b)))
    (if (i32.eqz (local.get $len))
      (then (throw $fail (array.new_data $bytes $d_bytes_empty (i32.const 0) (i32.const 24)))))
    (local.set $len (i32.sub (local.get $len) (i32.const 1)))
    (struct.set $buf $len (local.get $b) (local.get $len))
    (i64.extend_i32_u (array.get_u $bytes (struct.get $buf $items (local.get $b)) (local.get $len))))

  ;; `b.pop_first()`: in place, moving the other bytes down by one.
  (func $bytes_pop_first (param $b (ref null $buf)) (result i64)
    (local $len i32) (local $items (ref null $bytes)) (local $first i32)
    (local.set $len (struct.get $buf $len (local.get $b)))
    (if (i32.eqz (local.get $len))
      (then (throw $fail
        (call $concat
          (array.new_data $bytes $d_pop_first (i32.const 0) (i32.const 9))
          (array.new_data $bytes $d_bytes_empty (i32.const 3) (i32.const 21))))))
    (if (struct.get $buf $shared (local.get $b)) (then (call $buf_own (local.get $b))))
    (local.set $items (struct.get $buf $items (local.get $b)))
    (local.set $first (array.get_u $bytes (local.get $items) (i32.const 0)))
    (local.set $len (i32.sub (local.get $len) (i32.const 1)))
    (array.copy $bytes $bytes (local.get $items) (i32.const 0)
      (local.get $items) (i32.const 1) (local.get $len))
    (struct.set $buf $len (local.get $b) (local.get $len))
    (i64.extend_i32_u (local.get $first)))

  ;; `b.slice(start, end)`.
  (func $bytes_slice (param $b (ref null $buf)) (param $start i64) (param $end i64) (result (ref null $buf))
    (local $len i64) (local $out (ref null $buf))
    (local.set $len (i64.extend_i32_u (struct.get $buf $len (local.get $b))))
    (if (i32.or
          (i64.lt_s (local.get $start) (i64.const 0))
          (i32.or
            (i64.gt_s (local.get $start) (local.get $end))
            (i64.gt_s (local.get $end) (local.get $len))))
      (then (call $fail_slice (local.get $start) (local.get $end) (local.get $len))))
    (local.set $out (call $buf_new (i32.wrap_i64 (i64.sub (local.get $end) (local.get $start)))))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (i32.const 0)
      (struct.get $buf $items (local.get $b)) (i32.wrap_i64 (local.get $start))
      (i32.wrap_i64 (i64.sub (local.get $end) (local.get $start))))
    (local.get $out))

  ;; `a + b`.
  (func $bytes_concat (param $a (ref null $buf)) (param $b (ref null $buf)) (result (ref null $buf))
    (local $la i32) (local $lb i32) (local $out (ref null $buf))
    (local.set $la (struct.get $buf $len (local.get $a)))
    (local.set $lb (struct.get $buf $len (local.get $b)))
    (if (i32.gt_u (i32.add (local.get $la) (local.get $lb)) (i32.const 268435456))
      (then (throw $fail (array.new_data $bytes $d_bytes_long (i32.const 0) (i32.const 30)))))
    (local.set $out (call $buf_new (i32.add (local.get $la) (local.get $lb))))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (i32.const 0)
      (struct.get $buf $items (local.get $a)) (i32.const 0) (local.get $la))
    (array.copy $bytes $bytes (struct.get $buf $items (local.get $out)) (local.get $la)
      (struct.get $buf $items (local.get $b)) (i32.const 0) (local.get $lb))
    (local.get $out))

  ;; Hashing, as the interpreter's `value::hash`: mix `x` into the hash
  ;; `h`.
  (func $hash_mix (param $h i64) (param $x i64) (result i64)
    (local.set $h (i64.xor (local.get $h) (local.get $x)))
    (local.set $h
      (i64.mul
        (i64.xor (local.get $h) (i64.shr_u (local.get $h) (i64.const 33)))
        (i64.const 0xff51afd7ed558ccd)))
    (local.set $h
      (i64.mul
        (i64.xor (local.get $h) (i64.shr_u (local.get $h) (i64.const 33)))
        (i64.const 0xc4ceb9fe1a85ec53)))
    (i64.xor (local.get $h) (i64.shr_u (local.get $h) (i64.const 33))))

  ;; Mix the bytes of `s` into the hash `h`, and how many there are.
  (func $hash_str (param $h i64) (param $s (ref null $bytes)) (result i64)
    (local $i i32)
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (array.len (local.get $s))))
        (local.set $h
          (i64.mul
            (i64.xor (local.get $h)
              (i64.extend_i32_u (array.get_u $bytes (local.get $s) (local.get $i))))
            (i64.const 0x100000001b3)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (call $hash_mix (local.get $h) (i64.extend_i32_u (array.len (local.get $s)))))

  ;; The same for Bytes.
  (func $hash_buf (param $h i64) (param $b (ref null $buf)) (result i64)
    (local $i i32) (local $len i32) (local $items (ref null $bytes))
    (local.set $len (struct.get $buf $len (local.get $b)))
    (local.set $items (struct.get $buf $items (local.get $b)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (local.set $h
          (i64.mul
            (i64.xor (local.get $h)
              (i64.extend_i32_u (array.get_u $bytes (local.get $items) (local.get $i))))
            (i64.const 0x100000001b3)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (call $hash_mix (local.get $h) (i64.extend_i32_u (local.get $len))))

  ;; `a == b`: the same bytes.
  (func $bytes_eq (param $a (ref null $buf)) (param $b (ref null $buf)) (result i32)
    (local $i i32) (local $len i32)
    (if (ref.eq (local.get $a) (local.get $b)) (then (return (i32.const 1))))
    (local.set $len (struct.get $buf $len (local.get $a)))
    (if (i32.ne (local.get $len) (struct.get $buf $len (local.get $b)))
      (then (return (i32.const 0))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (if (i32.ne
              (array.get_u $bytes (struct.get $buf $items (local.get $a)) (local.get $i))
              (array.get_u $bytes (struct.get $buf $items (local.get $b)) (local.get $i)))
          (then (return (i32.const 0))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.const 1))

  ;; Which of two Bytes comes first, by the first byte that differs, as
  ;; `$str_cmp` says it.
  (func $buf_cmp (param $a (ref null $buf)) (param $b (ref null $buf)) (result i32)
    (local $i i32) (local $x i32) (local $y i32) (local $n i32) (local $m i32)
    (local.set $n (struct.get $buf $len (local.get $a)))
    (local.set $m (struct.get $buf $len (local.get $b)))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
        (br_if $done (i32.ge_u (local.get $i) (local.get $m)))
        (local.set $x (array.get_u $bytes (struct.get $buf $items (local.get $a)) (local.get $i)))
        (local.set $y (array.get_u $bytes (struct.get $buf $items (local.get $b)) (local.get $i)))
        (if (i32.lt_u (local.get $x) (local.get $y)) (then (return (i32.const -1))))
        (if (i32.gt_u (local.get $x) (local.get $y)) (then (return (i32.const 1))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (i32.sub
      (i32.gt_u (local.get $n) (local.get $m))
      (i32.lt_u (local.get $n) (local.get $m))))

  ;; Put the two hex digits of `byte` at `at` of `s`.
  (func $put_hex (param $s (ref null $bytes)) (param $at i32) (param $byte i32)
    (array.set $bytes (local.get $s) (local.get $at)
      (array.get_u $bytes (array.new_data $bytes $d_hex (i32.shr_u (local.get $byte) (i32.const 4)) (i32.const 1)) (i32.const 0)))
    (array.set $bytes (local.get $s) (i32.add (local.get $at) (i32.const 1))
      (array.get_u $bytes (array.new_data $bytes $d_hex (i32.and (local.get $byte) (i32.const 15)) (i32.const 1)) (i32.const 0))))

  ;; `b.hex()`: two digits a byte.
  (func $bytes_hex (param $b (ref null $buf)) (result (ref null $bytes))
    (local $i i32) (local $len i32) (local $out (ref null $bytes))
    (local.set $len (struct.get $buf $len (local.get $b)))
    (if (i32.gt_u (local.get $len) (i32.const 134217728))
      (then (call $fail_too_long_in (array.new_data $bytes $d_hex_name (i32.const 0) (i32.const 3)))))
    (local.set $out (array.new_default $bytes (i32.mul (local.get $len) (i32.const 2))))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
        (call $put_hex (local.get $out) (i32.mul (local.get $i) (i32.const 2))
          (array.get_u $bytes (struct.get $buf $items (local.get $b)) (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next)))
    (local.get $out))

  ;; A byte as Bytes show it: "0x1f".
  (func $byte_text (param $byte i32) (result (ref null $bytes))
    (local $out (ref null $bytes))
    (local.set $out (array.new_fixed $bytes 4 (i32.const 48) (i32.const 120) (i32.const 0) (i32.const 0)))
    (call $put_hex (local.get $out) (i32.const 2) (local.get $byte))
    (local.get $out))

  ;; `b.utf8()`: the text, or null if it is not UTF-8.
  (func $bytes_utf8 (param $b (ref null $buf)) (result (ref null $bytes))
    (local $s (ref null $bytes)) (local $len i32) (local $ascii i32)
    (local.set $len (struct.get $buf $len (local.get $b)))
    (local.set $s (array.new_default $bytes (local.get $len)))
    (call $copy (local.get $s) (i32.const 0)
      (struct.get $buf $items (local.get $b)) (i32.const 0) (local.get $len))
    ;; Most text is ASCII, all or most of it: 16 bytes at a time while it is.
    (block $other
      (loop $next
        (br_if $other (i32.gt_u (i32.add (local.get $ascii) (i32.const 16)) (local.get $len)))
        (br_if $other (i8x16.bitmask (v128.load (type $bytes) align=1 (local.get $s) (local.get $ascii))))
        (local.set $ascii (i32.add (local.get $ascii) (i32.const 16)))
        (br $next)))
    (if (i32.eqz (call $rest_is_utf8 (local.get $s) (local.get $ascii)))
      (then (return (ref.null $bytes))))
    (local.get $s))

  ;; Whether `s` is UTF-8 from byte `at`, where a character starts.
  (func $rest_is_utf8 (param $s (ref null $bytes)) (param $at i32) (result i32)
    (local $ptr i32) (local $len i32)
    (local.set $len (i32.sub (array.len (local.get $s)) (local.get $at)))
    (if (i32.eqz (local.get $len)) (then (return (i32.const 1))))
    (local.set $ptr (call $scratch (local.get $len)))
    (call $part_to_mem (local.get $s) (local.get $at) (local.get $len) (local.get $ptr))
    (call $sq_utf8 (local.get $ptr) (local.get $len)))

  ;; Fail as `who`, which was to read or write the `size` bytes at `at` of the
  ;; `len` there are: "u16_be: 2 bytes at 7 are not within the 8 there are".
  (func $fail_place (param $len i32) (param $at i64) (param $size i32) (param $who (ref null $bytes))
    (throw $fail
      (call $concat
        (call $concat
          (call $concat
            (call $concat
              (call $concat
                (call $concat
                  (call $concat (local.get $who) (array.new_data $bytes $d_colon (i32.const 0) (i32.const 2)))
                  (call $int_to_str (i64.extend_i32_u (local.get $size))))
                (array.new_data $bytes $d_bytes_at (i32.const 0) (i32.const 10)))
              (call $int_to_str (local.get $at)))
            (array.new_data $bytes $d_not_within (i32.const 0) (i32.const 20)))
          (call $int_to_str (i64.extend_i32_u (local.get $len))))
        (array.new_data $bytes $d_there_are (i32.const 0) (i32.const 10)))))

  ;; `b.set_bytes(at, from)`. `from` can be `b`.
  (func $bytes_set_bytes (param $b (ref null $buf)) (param $at i64) (param $from (ref null $buf)) (param $who (ref null $bytes))
    (local $size i32) (local $len i64)
    (if (struct.get $buf $shared (local.get $b)) (then (call $buf_own (local.get $b))))
    (local.set $size (struct.get $buf $len (local.get $from)))
    (local.set $len (i64.extend_i32_u (struct.get $buf $len (local.get $b))))
    (if (i32.or
          (i64.lt_s (local.get $at) (i64.const 0))
          (i64.lt_s (i64.sub (local.get $len) (local.get $at)) (i64.extend_i32_u (local.get $size))))
      (then (call $fail_place (struct.get $buf $len (local.get $b)) (local.get $at) (local.get $size) (local.get $who))))
    (array.copy $bytes $bytes
      (struct.get $buf $items (local.get $b))
      (i32.wrap_i64 (local.get $at))
      (struct.get $buf $items (local.get $from)) (i32.const 0) (struct.get $buf $len (local.get $from))))


  ;; Tasks. A function that can suspend runs in one of three modes:
  ;; running (0); unwinding (1), as its task suspends: it saves its locals
  ;; in a frame on the task's stack and returns at once, as its callers
  ;; do; or rewinding (2), as its task resumes: it takes its frame back
  ;; and goes straight to the call it suspended in, which rewinds too,
  ;; until the place that suspended sees mode 2 and goes on running. If its
  ;; task is to stop, that is mode 3 instead: it returns at once, as its
  ;; callers do, each after it dropped what it holds.
  (global $mode (mut i32) (i32.const 0))
  ;; The running task (none in a call of an export that cannot wait), and
  ;; the call it is part of (or was: the last that ran).
  (global $current (mut (ref null $task)) (ref.null $task))
  (global $call (mut (ref null $call)) (ref.null $call))
  ;; Which part of `main` runs (see `Compiler::main`).
  (global $main_part (mut i32) (i32.const 0))
  ;; 1 while a task that will never run again (`dead`) rewinds: the place
  ;; it suspended in fails instead of going on, so what the task's code
  ;; does as a failure passes ends (as a loop's walk of a list).
  (global $cancel (mut i32) (i32.const 0))

  (func $task_new (param $parent (ref null $task)) (param $index i32) (param $f anyref) (param $run funcref)
    (result (ref $task))
    (local $t (ref $task))
    (local.set $t (struct.new $task
      (ref.null $frames) (i32.const 0) (ref.null $task)
      (local.get $parent) (local.get $index) (local.get $f) (local.get $run)
      (i32.const 0) (ref.null any) (ref.null $bytes)
      (i32.const 0) (i32.const 0) (i32.const 0)
      (global.get $call) (ref.null $task) (ref.null $task) (ref.null $task)
      (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0) (i32.const 0)
      (ref.null eq) (i32.const 0) (ref.null eq) (i32.const 0) (i32.const 0)
      (ref.null any) (ref.null eq)))
    (if (i32.eqz (ref.is_null (local.get $parent)))
      (then
        (if (ref.is_null (struct.get $task $kids (local.get $parent)))
          (then (struct.set $task $kids (local.get $parent) (local.get $t)))
          (else (struct.set $task $sibling (struct.get $task $last_kid (local.get $parent)) (local.get $t))))
        (struct.set $task $last_kid (local.get $parent) (local.get $t))))
    (local.get $t))

  ;; What is lent now, in no order that matters: of what code that cannot
  ;; wait lends, the last lent is last, so a failure caught cuts the rest off.
  (global $lent (mut (ref null $used)) (ref.null $used))
  (global $lent_len (mut i32) (i32.const 0))
  (global $walks (mut (ref null $walk)) (ref.null $walk))
  ;; Whether something that waits to drop (`$owed_unowned`) may do so now.
  (global $may_drop (mut i32) (i32.const 0))

  (func $lend (param $x eqref)
    (local $bigger (ref null $used))
    (if (if (result i32) (ref.is_null (global.get $lent))
          (then (i32.const 1))
          (else (i32.eq (global.get $lent_len) (array.len (global.get $lent)))))
      (then
        (local.set $bigger (array.new_default $used
          (i32.add (i32.mul (global.get $lent_len) (i32.const 2)) (i32.const 8))))
        (if (global.get $lent_len)
          (then (array.copy $used $used (local.get $bigger) (i32.const 0)
            (global.get $lent) (i32.const 0) (global.get $lent_len))))
        (global.set $lent (local.get $bigger))))
    (array.set $used (global.get $lent) (global.get $lent_len) (local.get $x))
    (global.set $lent_len (i32.add (global.get $lent_len) (i32.const 1))))

  ;; What was lent is no more: it is the last, unless other tasks lent more
  ;; since. The last takes its place.
  (func $unlend (param $x eqref)
    (local $i i32)
    (local.set $i (i32.sub (global.get $lent_len) (i32.const 1)))
    (block $found
      (loop $look
        (br_if $found (ref.eq (array.get $used (global.get $lent) (local.get $i)) (local.get $x)))
        (local.set $i (i32.sub (local.get $i) (i32.const 1)))
        (br $look)))
    (global.set $lent_len (i32.sub (global.get $lent_len) (i32.const 1)))
    (array.set $used (global.get $lent) (local.get $i)
      (array.get $used (global.get $lent) (global.get $lent_len)))
    (array.set $used (global.get $lent) (global.get $lent_len) (ref.null eq))
    (call $given_up (local.get $x)))

  ;; What was lent since `$lent_len` was `n`, the running task's call of the
  ;; host's uses: the lists that has them can change before it is over.
  (func $keep_items (param $n i32)
    (local $items (ref null $used))
    (local.set $items (array.new_default $used (i32.sub (global.get $lent_len) (local.get $n))))
    (array.copy $used $used (local.get $items) (i32.const 0)
      (global.get $lent) (local.get $n) (array.len (local.get $items)))
    (struct.set $task $items (global.get $current) (local.get $items)))

  ;; That call is over.
  (func $end_items
    (local $items (ref null $used)) (local $i i32)
    (local.set $items (ref.cast (ref null $used) (struct.get $task $items (global.get $current))))
    (if (ref.is_null (local.get $items)) (then (return)))
    (struct.set $task $items (global.get $current) (ref.null eq))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (array.len (local.get $items))))
        (call $unlend (array.get $used (local.get $items) (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $next))))

  ;; A failure is caught: what the code that failed lent, it uses no more.
  ;; `n` is `$lent_len` from before it, but it may have ended a loan from then.
  (func $caught (param $n i32)
    (if (i32.lt_u (local.get $n) (global.get $lent_len))
      (then (global.set $lent_len (local.get $n))))
    (call $forget_new)
    (global.set $may_drop (i32.const 1)))

  ;; Code failed. What it made to lend never drops, like all that it had.
  (func $forget_new
    (local $i i32) (local $kept i32) (local $one (ref null $owed))
    (block $done
      (loop $next
        (br_if $done (i32.ge_u (local.get $i) (global.get $owed_new_len)))
        (local.set $one (array.get $owed_list (global.get $owed_new) (local.get $i)))
        (array.set $owed_list (global.get $owed_new) (local.get $i) (ref.null $owed))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $next (i32.eqz (call $is_used (ref.cast eqref (struct.get $owed $value (local.get $one))))))
        (array.set $owed_list (global.get $owed_new) (local.get $kept) (local.get $one))
        (local.set $kept (i32.add (local.get $kept) (i32.const 1)))
        (br $next)))
    (global.set $owed_new_len (local.get $kept)))

  ;; Where `x` is in the first `n` of a list of what is owed; or -1.
  (func $owed_at (param $x eqref) (param $all (ref null $owed_list)) (param $n i32) (result i32)
    (block $none
      (loop $look
        (br_if $none (i32.eqz (local.get $n)))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (br_if $look
          (i32.eqz (ref.eq
            (ref.cast eqref (struct.get $owed $value
              (array.get $owed_list (local.get $all) (local.get $n))))
            (local.get $x))))
        (return (local.get $n))))
    (i32.const -1))

  ;; Something is done with the resource, or list of them, `x`: note it if
  ;; that waits to drop, or was made to be lent, and nothing else uses it.
  (func $given_up (param $x eqref)
    (local $new i32)
    (local.set $new (call $owed_at (local.get $x) (global.get $owed_new) (global.get $owed_new_len)))
    (if (i32.eq (local.get $new) (i32.const -1))
      (then (if (i32.eq (i32.const -1)
            (call $owed_at (local.get $x) (global.get $owed_unowned) (global.get $owed_unowned_len)))
          (then (return)))))
    (if (call $is_used (local.get $x))
      (then (return)))
    (global.set $may_drop (i32.const 1))
    (if (i32.ne (local.get $new) (i32.const -1))
      (then (call $new_waits (local.get $new)))))

  ;; Nothing uses the one at `i` of what was made to be lent: it waits to drop.
  (func $new_waits (param $i i32)
    (local $one (ref null $owed)) (local $bigger (ref null $owed_list))
    (local.set $one (array.get $owed_list (global.get $owed_new) (local.get $i)))
    (global.set $owed_new_len (i32.sub (global.get $owed_new_len) (i32.const 1)))
    (array.set $owed_list (global.get $owed_new) (local.get $i)
      (array.get $owed_list (global.get $owed_new) (global.get $owed_new_len)))
    (array.set $owed_list (global.get $owed_new) (global.get $owed_new_len) (ref.null $owed))
    (if (if (result i32) (ref.is_null (global.get $owed_unowned))
          (then (i32.const 1))
          (else (i32.eq (global.get $owed_unowned_len) (array.len (global.get $owed_unowned)))))
      (then
        (local.set $bigger (array.new_default $owed_list
          (i32.add (i32.mul (global.get $owed_unowned_len) (i32.const 2)) (i32.const 4))))
        (if (global.get $owed_unowned_len)
          (then (array.copy $owed_list $owed_list (local.get $bigger) (i32.const 0)
            (global.get $owed_unowned) (i32.const 0) (global.get $owed_unowned_len))))
        (global.set $owed_unowned (local.get $bigger))))
    (array.set $owed_list (global.get $owed_unowned) (global.get $owed_unowned_len) (local.get $one))
    (global.set $owed_unowned_len (i32.add (global.get $owed_unowned_len) (i32.const 1))))

  ;; Whether something uses the resource, or list of them, `x`.
  (func $is_used (param $x eqref) (result i32)
    (local $w (ref null $walk))
    (if (call $among (local.get $x) (global.get $lent) (global.get $lent_len))
      (then (return (i32.const 1))))
    (local.set $w (global.get $walks))
    (block $none
      (loop $next
        (br_if $none (ref.is_null (local.get $w)))
        (if (i32.eqz (ref.is_null (struct.get $walk $held (local.get $w))))
          (then (if (call $among (local.get $x) (struct.get $walk $held (local.get $w))
                (array.len (struct.get $walk $held (local.get $w))))
            (then (return (i32.const 1))))))
        (local.set $w (struct.get $walk $next (local.get $w)))
        (br $next)))
    (i32.const 0))

  ;; Whether `x` is one of the first `n` of `all`.
  (func $among (param $x eqref) (param $all (ref null $used)) (param $n i32) (result i32)
    (block $none
      (loop $look
        (br_if $none (i32.eqz (local.get $n)))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (br_if $look
          (i32.eqz (ref.eq (array.get $used (local.get $all) (local.get $n)) (local.get $x)))))
      (return (i32.const 1)))
    (i32.const 0))

  ;; Take what was lent past the first `n` off that, as an array.
  (func $lent_past (param $n i32) (result (ref null $used))
    (local $held (ref null $used))
    (local.set $held (array.new_default $used (i32.sub (global.get $lent_len) (local.get $n))))
    (if (array.len (local.get $held))
      (then (array.copy $used $used (local.get $held) (i32.const 0)
        (global.get $lent) (local.get $n) (array.len (local.get $held)))))
    (global.set $lent_len (local.get $n))
    (local.get $held))

  ;; The running task walks `list` in a loop that may wait.
  (func $walk_on (param $list eqref) (result (ref null $walk))
    (global.set $walks (struct.new $walk (local.get $list) (global.get $current)
      (ref.null any) (ref.null $used) (global.get $walks)))
    (global.get $walks))

  ;; The loop ended.
  (func $walk_off (param $walk (ref null $walk))
    (local $w (ref null $walk))
    (if (ref.eq (global.get $walks) (local.get $walk))
      (then (global.set $walks (struct.get $walk $next (local.get $walk))))
      (else
        (local.set $w (global.get $walks))
        (block $found
          (loop $look
            (br_if $found (ref.eq (struct.get $walk $next (local.get $w)) (local.get $walk)))
            (local.set $w (struct.get $walk $next (local.get $w)))
            (br $look)))
        (struct.set $walk $next (local.get $w) (struct.get $walk $next (local.get $walk)))))
    (if (i32.eqz (ref.is_null (struct.get $walk $held (local.get $walk))))
      (then (global.set $may_drop (i32.const 1)))))

  ;; Whether `walk` is a loop of another task (not the running one, or one
  ;; that waits for it) that walks `list`, or did until that changed.
  (func $walked_by_other (param $walk (ref null $walk)) (param $list eqref) (result i32)
    (local $t (ref null $task))
    (if (i32.eqz (ref.eq (struct.get $walk $list (local.get $walk)) (local.get $list)))
      (then (return (i32.const 0))))
    (local.set $t (global.get $current))
    (block $other
      (loop $up
        (br_if $other (ref.is_null (local.get $t)))
        (if (ref.eq (local.get $t) (struct.get $walk $task (local.get $walk)))
          (then (return (i32.const 0))))
        (local.set $t (struct.get $task $parent (local.get $t)))
        (br $up)))
    (i32.const 1))

  ;; How many loops of other tasks walk `list`, or did until it changed; or,
  ;; if `now`, only those that do.
  (func $walks_of_others (param $list eqref) (param $now i32) (result i32)
    (local $w (ref null $walk)) (local $n i32)
    (local.set $w (global.get $walks))
    (block $done
      (loop $next
        (br_if $done (ref.is_null (local.get $w)))
        (local.set $n (i32.add (local.get $n)
          (i32.and
            (call $walked_by_other (local.get $w) (local.get $list))
            (i32.or
              (i32.eqz (local.get $now))
              (ref.is_null (struct.get $walk $was (local.get $w)))))))
        (local.set $w (struct.get $walk $next (local.get $w)))
        (br $next)))
    (local.get $n))

  ;; Leave those loops its items as they were, with the resources among them.
  (func $leave_walks (param $list eqref) (param $was anyref) (param $held (ref null $used))
    (local $w (ref null $walk))
    (local.set $w (global.get $walks))
    (block $done
      (loop $next
        (br_if $done (ref.is_null (local.get $w)))
        (if (i32.and
              (call $walked_by_other (local.get $w) (local.get $list))
              (ref.is_null (struct.get $walk $was (local.get $w))))
          (then
            (struct.set $walk $was (local.get $w) (local.get $was))
            (struct.set $walk $held (local.get $w) (local.get $held))))
        (local.set $w (struct.get $walk $next (local.get $w)))
        (br $next))))

  ;; Make `task` the running one.
  (func $switch_to (param $task (ref null $task))
    (global.set $current (local.get $task)))

  (func $push_frame (param $frame anyref)
    (local $t (ref null $task)) (local $a (ref null $frames)) (local $b (ref null $frames)) (local $n i32)
    (local.set $t (global.get $current))
    (local.set $a (struct.get $task $frames (local.get $t)))
    (local.set $n (struct.get $task $n (local.get $t)))
    (if (if (result i32) (ref.is_null (local.get $a))
          (then (i32.const 1))
          (else (i32.eq (local.get $n) (array.len (local.get $a)))))
      (then
        (local.set $b (array.new_default $frames (i32.add (i32.mul (local.get $n) (i32.const 2)) (i32.const 8))))
        (if (i32.eqz (ref.is_null (local.get $a)))
          (then (array.copy $frames $frames (local.get $b) (i32.const 0) (local.get $a) (i32.const 0) (local.get $n))))
        (struct.set $task $frames (local.get $t) (local.get $b))
        (local.set $a (local.get $b))))
    (array.set $frames (local.get $a) (local.get $n) (local.get $frame))
    (struct.set $task $n (local.get $t) (i32.add (local.get $n) (i32.const 1))))

  (func $pop_frame (result anyref)
    (local $t (ref null $task)) (local $a (ref null $frames)) (local $n i32) (local $frame anyref)
    (local.set $t (global.get $current))
    (local.set $a (struct.get $task $frames (local.get $t)))
    (local.set $n (i32.sub (struct.get $task $n (local.get $t)) (i32.const 1)))
    (struct.set $task $n (local.get $t) (local.get $n))
    (local.set $frame (array.get $frames (local.get $a) (local.get $n)))
    (array.set $frames (local.get $a) (local.get $n) (ref.null any))
    (local.get $frame))

  (func $enqueue (param $t (ref null $task))
    (call $enqueue_in (global.get $call) (local.get $t)))

  (func $enqueue_in (param $c (ref null $call)) (param $t (ref null $task))
    (struct.set $task $next (local.get $t) (ref.null $task))
    (if (ref.is_null (struct.get $call $tail (local.get $c)))
      (then (struct.set $call $head (local.get $c) (local.get $t)))
      (else (struct.set $task $next (struct.get $call $tail (local.get $c)) (local.get $t))))
    (struct.set $call $tail (local.get $c) (local.get $t)))

  (func $dequeue (result (ref null $task))
    (local $c (ref null $call)) (local $t (ref null $task))
    (local.set $c (global.get $call))
    (local.set $t (struct.get $call $head (local.get $c)))
    (if (i32.eqz (ref.is_null (local.get $t)))
      (then
        (struct.set $call $head (local.get $c) (struct.get $task $next (local.get $t)))
        (if (ref.is_null (struct.get $call $head (local.get $c)))
          (then (struct.set $call $tail (local.get $c) (ref.null $task))))
        (struct.set $task $next (local.get $t) (ref.null $task))))
    (local.get $t))

  ;; `yield_now()`: as it resumes, go on; else let the tasks queued run
  ;; first (it always suspends: in `at_once`, the next function starts).
  (func $yield_now
    (if (i32.eq (global.get $mode) (i32.const 2))
      (then (call $resumed) (return)))
    (struct.set $task $hopes (global.get $current) (i32.const 1))
    (call $enqueue (global.get $current))
    (global.set $mode (i32.const 1)))

  ;; Waiting until something is true: a task looks, and if it is not, waits
  ;; to look again until another task ran, as only that can have changed it.
  ;; A task that only looked again, in vain, changed nothing.

  ;; Whether a task ran since the last $turn_done, and only looked again; and
  ;; whether the running call may have changed something since the component's
  ;; other calls heard of it ($tell).
  (global $ran (mut i32) (i32.const 0))
  (global $looked (mut i32) (i32.const 0))
  (global $news (mut i32) (i32.const 0))
  ;; How many calls have a $ringer.
  (global $ringers (mut i32) (i32.const 0))

  ;; `__look(is_first)`: wait until another task ran.
  (func $look (param $is_first i32)
    (local $c (ref null $call)) (local $t (ref null $task))
    (if (i32.eq (global.get $mode) (i32.const 2))
      (then (call $resumed) (return)))
    (if (i32.eqz (local.get $is_first)) (then (global.set $looked (i32.const 1))))
    (local.set $c (global.get $call))
    (local.set $t (global.get $current))
    (struct.set $task $next (local.get $t) (ref.null $task))
    (struct.set $task $looks (local.get $t) (i32.const 1))
    (if (ref.is_null (struct.get $call $looking (local.get $c)))
      (then (struct.set $call $looking (local.get $c) (local.get $t)))
      (else (struct.set $task $next (struct.get $call $last_looking (local.get $c)) (local.get $t))))
    (struct.set $call $last_looking (local.get $c) (local.get $t))
    (global.set $mode (i32.const 1)))

  ;; Queue the running call's tasks that wait to look again.
  (func $look_again
    (local $t (ref null $task)) (local $next (ref null $task))
    (local.set $t (struct.get $call $looking (global.get $call)))
    (if (ref.is_null (local.get $t)) (then (return)))
    (struct.set $call $looking (global.get $call) (ref.null $task))
    (struct.set $call $last_looking (global.get $call) (ref.null $task))
    (loop $each
      (local.set $next (struct.get $task $next (local.get $t)))
      (struct.set $task $looks (local.get $t) (i32.const 0))
      (struct.set $task $hopes (local.get $t) (i32.const 1))
      (call $enqueue (local.get $t))
      (local.set $t (local.get $next))
      (br_if $each (i32.eqz (ref.is_null (local.get $t))))))

  ;; A task of the running call's had its turn, if any did.
  (func $turn_done
    (if (i32.eqz (global.get $ran)) (then (return)))
    (global.set $ran (i32.const 0))
    (if (global.get $looked)
      (then (global.set $looked (i32.const 0)))
      (else
        (global.set $news (i32.const 1))
        (call $look_again))))

  ;; The place a task suspended in sees it resume (mode 2): it goes on
  ;; running, unless the task is being cancelled, or is to stop.
  (func $resumed
    (call $goes_on)
    (if (struct.get $task $stopping (global.get $current)) (then (global.set $mode (i32.const 3)))))

  (func $goes_on
    (global.set $mode (i32.const 0))
    (if (global.get $cancel) (then (throw $fail (ref.null $bytes)))))

  ;; The task that has its turn, until that is over.
  (global $turn (mut (ref null $task)) (ref.null $task))

  ;; Work that `start` started: a task that runs `run` with `f` once the
  ;; running one waits.
  (func $start (param $f anyref) (param $run funcref) (result (ref null $task))
    (if (ref.is_null (global.get $current))
      (then (throw $fail (array.new_data $bytes $d_no_start (i32.const 0) (i32.const 70)))))
    (call $start_in (global.get $call) (local.get $f) (local.get $run)))

  ;; `$start`, as a task of the call `c`.
  (func $start_in (param $c (ref null $call)) (param $f anyref) (param $run funcref) (result (ref null $task))
    (struct.set $call $works (local.get $c)
      (i32.add (struct.get $call $works (local.get $c)) (i32.const 1)))
    (call $spawn_in (local.get $c) (local.get $f) (local.get $run)))

  ;; The running task, which $start made, is done, and gave `given`.
  (func $work_done (param $given anyref)
    (local $t (ref null $task))
    (local.set $t (global.get $current))
    (global.set $mode (i32.const 0))
    (struct.set $task $ended (local.get $t) (i32.const 1))
    (struct.set $task $given (local.get $t) (local.get $given))
    (struct.set $task $f (local.get $t) (ref.null any))
    (if (ref.is_null (struct.get $task $limits (local.get $t)))
      (then
        (struct.set $call $works (global.get $call)
          (i32.sub (struct.get $call $works (global.get $call)) (i32.const 1)))))
    (call $spawned_done)
    (call $cleaned_up (local.get $t)))

  ;; `__done(work)`, and `__result(work)`.
  (func $work_ended (param $t (ref null $task)) (result i32)
    (struct.get $task $ended (local.get $t)))

  (func $work_given (param $t (ref null $task)) (result anyref)
    (local $given anyref)
    (local.set $given (struct.get $task $given (local.get $t)))
    (struct.set $task $given (local.get $t) (ref.null any))
    (local.get $given))

  ;; `__end(work)`: ask it to stop. Another call hears of it as of any change.
  (func $end_work (param $t (ref null $task))
    (local $at (ref null $stops))
    (local.set $at (call $stops_of (local.get $t)))
    (block $none
      (loop $each
        (br_if $none (ref.is_null (local.get $at)))
        ;; All of it is to stop already, not only the code of a `within`.
        (if (i64.lt_s (struct.get $stop $limit (struct.get $stops $stop (local.get $at))) (i64.const 0))
          (then (return)))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each)))
    (if (i32.or (ref.is_null (global.get $current))
          (i32.eqz (ref.eq (struct.get $task $call (local.get $t)) (global.get $call))))
      (then (global.set $news (i32.const 1))))
    (call $ask (local.get $t) (call $new_stop (local.get $t) (i64.const 1_000_000_000))))

  (func $new_stop (param $root (ref null $task)) (param $cleanup i64) (result (ref null $stop))
    (struct.new $stop (local.get $root) (local.get $cleanup) (ref.null $task) (i32.const 0)
      (i64.const -1) (i32.const 0) (i32.const 0) (ref.null $task) (i32.const 0) (i32.const 0)
      (ref.null $stop)))

  ;; Ask `t` to stop: at once if it waits, or else where it waits next.
  (func $ask (param $t (ref null $task)) (param $stop (ref null $stop))
    (if (struct.get $task $ended (local.get $t)) (then (return)))
    (if (i32.eqz (call $has_stop (local.get $t) (local.get $stop)))
      (then
        (struct.set $task $asked (local.get $t) (i32.const 1))
        (call $add_stop (local.get $t) (struct.new $stops (local.get $stop) (ref.null $stops)))))
    (call $limit_cleanup (local.get $t))
    ;; What it waits for ends as the earliest of its stops says.
    (if (struct.get $task $stopping (local.get $t))
      (then
        (if (i32.and (i32.ne (struct.get $task $left (local.get $t)) (i32.const 0))
              (call $finished_for (local.get $t) (local.get $stop)))
          (then (call $ask_kids (local.get $t) (local.get $stop))))
        (return)))
    (if (i32.eqz (ref.eq (local.get $t) (global.get $turn)))
      (then (call $stop_waiting (local.get $t)))))

  (func $ask_kids (param $t (ref null $task)) (param $stop (ref null $stop))
    (local $kid (ref null $task))
    (local.set $kid (struct.get $task $kids (local.get $t)))
    (loop $each
      (call $ask (local.get $kid) (local.get $stop))
      (local.set $kid (struct.get $task $sibling (local.get $kid)))
      (br_if $each (i32.eqz (ref.is_null (local.get $kid))))))

  (func $stops_of (param $t (ref null $task)) (result (ref null $stops))
    (ref.cast (ref null $stops) (struct.get $task $stops (local.get $t))))

  (func $has_stop (param $t (ref null $task)) (param $stop (ref null $stop)) (result i32)
    (local $at (ref null $stops))
    (local.set $at (call $stops_of (local.get $t)))
    (block $none
      (loop $each
        (br_if $none (ref.is_null (local.get $at)))
        (if (ref.eq (struct.get $stops $stop (local.get $at)) (local.get $stop))
          (then (return (i32.const 1))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each)))
    (i32.const 0))

  (func $add_stop (param $t (ref null $task)) (param $one (ref null $stops))
    (local $at (ref null $stops))
    (local.set $at (call $stops_of (local.get $t)))
    (if (ref.is_null (local.get $at))
      (then (struct.set $task $stops (local.get $t) (local.get $one)) (return)))
    (block $last
      (loop $each
        (br_if $last (ref.is_null (struct.get $stops $next (local.get $at))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each)))
    (struct.set $stops $next (local.get $at) (local.get $one)))

  ;; Whether `t` is done with all that it finishes before `stop` stops it: not
  ;; what the `within` of that is in.
  (func $finished_for (param $t (ref null $task)) (param $stop (ref null $stop)) (result i32)
    (i32.le_u (struct.get $task $finishing (local.get $t))
      (if (result i32) (ref.eq (struct.get $stop $root (local.get $stop)) (local.get $t))
        (then (struct.get $stop $finishing (local.get $stop)))
        (else (i32.const 0)))))

  ;; Whether `t` is in a `defer` that can wait, which `stop` gives time: not
  ;; one that the `within` of that is in.
  (func $cleans_for (param $t (ref null $task)) (param $stop (ref null $stop)) (result i32)
    (i32.gt_u (struct.get $task $cleaning (local.get $t))
      (if (result i32) (ref.eq (struct.get $stop $root (local.get $stop)) (local.get $t))
        (then (struct.get $stop $cleaning (local.get $stop)))
        (else (i32.const 0)))))

  ;; Whether `t` is to stop where it waits, rather than finish something or
  ;; clean up first.
  (func $can_stop (param $t (ref null $task)) (result i32)
    (local $at (ref null $stops)) (local $stop (ref null $stop))
    (local.set $at (call $stops_of (local.get $t)))
    (block $none
      (loop $each
        (br_if $none (ref.is_null (local.get $at)))
        (local.set $stop (struct.get $stops $stop (local.get $at)))
        (if (i32.and (call $finished_for (local.get $t) (local.get $stop))
              (i32.or (struct.get $stop $is_over (local.get $stop))
                (i32.eqz (call $cleans_for (local.get $t) (local.get $stop)))))
          (then (return (i32.const 1))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each)))
    (i32.const 0))

  ;; `__stop_others(cleanup)`: the running task and others were started by one
  ;; `at_once`. Stop those.
  (func $stop_others (param $cleanup i64)
    (local $kid (ref null $task))
    (local.set $kid (struct.get $task $kids (struct.get $task $parent (global.get $current))))
    (loop $each
      (if (i32.eqz (ref.eq (local.get $kid) (global.get $current)))
        (then (call $ask (local.get $kid) (call $new_stop (local.get $kid) (local.get $cleanup)))))
      (local.set $kid (struct.get $task $sibling (local.get $kid)))
      (br_if $each (i32.eqz (ref.is_null (local.get $kid))))))

  ;; If `t`, which waits, is to stop, and can: the tasks it waits for stop
  ;; first, or else it runs next, to stop. One that has what it waited for
  ;; goes on.
  (func $stop_waiting (param $t (ref null $task))
    (local $kid (ref null $task)) (local $stops (ref null $stops))
    (if (i32.eqz (struct.get $task $asked (local.get $t))) (then (return)))
    (if (struct.get $task $stopping (local.get $t)) (then (return)))
    (if (i32.eqz (call $can_stop (local.get $t))) (then (return)))
    (if (struct.get $task $left (local.get $t))
      (then
        (struct.set $task $stopping (local.get $t) (i32.const 1))
        (local.set $kid (struct.get $task $kids (local.get $t)))
        (loop $each
          (local.set $stops (call $stops_of (local.get $t)))
          (loop $stop
            (if (call $finished_for (local.get $t) (struct.get $stops $stop (local.get $stops)))
              (then (call $ask (local.get $kid) (struct.get $stops $stop (local.get $stops)))))
            (local.set $stops (struct.get $stops $next (local.get $stops)))
            (br_if $stop (i32.eqz (ref.is_null (local.get $stops)))))
          (local.set $kid (struct.get $task $sibling (local.get $kid)))
          (br_if $each (i32.eqz (ref.is_null (local.get $kid)))))
        (return)))
    (if (i32.or (struct.get $task $hopes (local.get $t)) (struct.get $task $fresh (local.get $t)))
      (then (struct.set $task $stopping (local.get $t) (i32.const 1)) (return)))
    (if (struct.get $task $looks (local.get $t))
      (then (call $stop_looking (local.get $t)))
      (else
        (if (i32.eqz (struct.get $task $handle (local.get $t))) (then (return)))))
    (struct.set $task $stopping (local.get $t) (i32.const 1))
    (call $enqueue_in (ref.cast (ref null $call) (struct.get $task $call (local.get $t))) (local.get $t)))

  ;; The running task is to stop: cancel the call it waits for, unless that
  ;; is done by now.
  (func $cancel_call
    (local $handle i32)
    (local.set $handle (struct.get $task $handle (global.get $current)))
    (if (i32.eqz (local.get $handle)) (then (return)))
    (call $waitable_join (local.get $handle) (i32.const 0))
    (drop (call $subtask_cancel (local.get $handle)))
    (call $call_ended (local.get $handle)))

  ;; The call `handle`, which a task of the running one waits for, is over.
  (func $call_ended (param $handle i32)
    (call $subtask_drop (local.get $handle))
    (call $answered (local.get $handle)))

  ;; Cleanup: what a `defer` does as its task stops, which can wait.

  ;; What runs a task that ends the cleanup of others, or the time of a
  ;; `within` (a $task_fn): it calls the prelude's `__limit_cleanup`.
  (global $limiter (mut funcref) (ref.null func))

  ;; The running task `starts` a `defer` that can wait, or ends it.
  (func $clean (param $starts i32) (param $limiter funcref)
    (local $t (ref null $task))
    (local.set $t (global.get $current))
    (if (ref.is_null (local.get $t)) (then (return)))
    (struct.set $task $cleaning (local.get $t)
      (i32.add (struct.get $task $cleaning (local.get $t))
        (select (i32.const 1) (i32.const -1) (local.get $starts))))
    (if (i32.eqz (local.get $starts)) (then (return)))
    (global.set $limiter (local.get $limiter))
    (struct.set $task $stopping (local.get $t) (i32.const 0))
    (call $limit_cleanup (local.get $t)))

  ;; If `t` is to stop, and is in a `defer` that can wait, it can go on for as
  ;; long as its cleanup may take.
  (func $limit_cleanup (param $t (ref null $task))
    (local $at (ref null $stops)) (local $stop (ref null $stop))
    (if (i32.eqz (struct.get $task $cleaning (local.get $t))) (then (return)))
    (local.set $at (call $stops_of (local.get $t)))
    (block $done
      (loop $each
        (br_if $done (ref.is_null (local.get $at)))
        (local.set $stop (struct.get $stops $stop (local.get $at)))
        (if (i32.and (ref.is_null (struct.get $stop $limiter (local.get $stop)))
              (i32.and (call $finished_for (local.get $t) (local.get $stop))
                (call $cleans_for (local.get $t) (local.get $stop))))
          (then (struct.set $stop $limiter (local.get $stop) (call $wait_for (local.get $t) (local.get $stop)))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each))))

  ;; A task that waits for one of the limits of `stop`, which is about `t`.
  (func $wait_for (param $t (ref null $task)) (param $stop (ref null $stop)) (result (ref null $task))
    (local $waits (ref null $task))
    (local.set $waits
      (call $spawn_in (ref.cast (ref null $call) (struct.get $task $call (local.get $t)))
        (ref.null any) (global.get $limiter)))
    (struct.set $task $limits (local.get $waits) (local.get $stop))
    (local.get $waits))

  ;; `__cleanup_limit()`, in the task that $wait_for made: how long that waits.
  (func $cleanup_limit (result i64)
    (local $stop (ref null $stop))
    (local.set $stop (ref.cast (ref null $stop) (struct.get $task $limits (global.get $current))))
    (if (ref.eq (struct.get $stop $timer (local.get $stop)) (global.get $current))
      (then (return (struct.get $stop $limit (local.get $stop)))))
    (struct.get $stop $cleanup (local.get $stop)))

  ;; `__cleanup_over()`: the time that the running task waited for is over.
  (func $cleanup_over
    (local $stop (ref null $stop))
    (local.set $stop (ref.cast (ref null $stop) (struct.get $task $limits (global.get $current))))
    ;; As it heard of that, the code may have come to its end.
    (if (struct.get $stop $ended (local.get $stop)) (then (return)))
    (if (ref.eq (struct.get $stop $timer (local.get $stop)) (global.get $current))
      (then
        (struct.set $stop $is_up (local.get $stop) (i32.const 1))
        (call $ask (struct.get $stop $root (local.get $stop)) (local.get $stop))
        (return)))
    (struct.set $stop $is_over (local.get $stop) (i32.const 1))
    (call $end_cleanup (struct.get $stop $root (local.get $stop)) (local.get $stop)))

  ;; `t`, or the tasks it waits for as it stops, clean up no more.
  (func $end_cleanup (param $t (ref null $task)) (param $stop (ref null $stop))
    (local $kid (ref null $task))
    (if (i32.or (struct.get $task $ended (local.get $t))
          (i32.eqz (call $has_stop (local.get $t) (local.get $stop))))
      (then (return)))
    (if (i32.eqz (struct.get $task $stopping (local.get $t)))
      (then (call $stop_waiting (local.get $t)) (return)))
    (if (i32.eqz (struct.get $task $left (local.get $t))) (then (return)))
    (local.set $kid (struct.get $task $kids (local.get $t)))
    (loop $each
      (call $end_cleanup (local.get $kid) (local.get $stop))
      (local.set $kid (struct.get $task $sibling (local.get $kid)))
      (br_if $each (i32.eqz (ref.is_null (local.get $kid))))))

  ;; Time limits: code of a task that has so many nanoseconds.

  ;; Those that started since a task last waited, each with the one before
  ;; it: no time is measured yet.
  (global $untimed (mut (ref null $stop)) (ref.null $stop))

  (func $check_limits (param $limit i64) (param $cleanup i64)
    (if (i32.or (i64.lt_s (local.get $limit) (i64.const 0)) (i64.lt_s (local.get $cleanup) (i64.const 0)))
      (then (throw $fail (array.new_data $bytes $d_limit (i32.const 0) (i32.const 25))))))

  ;; `within limit { ... }`, in the running task: its code starts. `limiter` is
  ;; as for $clean.
  (func $within (param $limit i64) (param $cleanup i64) (param $limiter funcref) (result (ref null $stop))
    (local $t (ref null $task))
    (call $check_limits (local.get $limit) (local.get $cleanup))
    (local.set $t (global.get $current))
    (global.set $limiter (local.get $limiter))
    (global.set $untimed
      (struct.new $stop (local.get $t) (local.get $cleanup) (ref.null $task) (i32.const 0)
        (local.get $limit) (struct.get $task $finishing (local.get $t)) (struct.get $task $cleaning (local.get $t))
        (ref.null $task) (i32.const 0) (i32.const 0) (global.get $untimed)))
    (global.get $untimed))

  ;; A task had its turn: the time runs for the code that waits now.
  (func $start_timers
    (local $stop (ref null $stop))
    (block $done
      (loop $each
        (br_if $done (ref.is_null (global.get $untimed)))
        (local.set $stop (global.get $untimed))
        (global.set $untimed (struct.get $stop $before (local.get $stop)))
        (struct.set $stop $before (local.get $stop) (ref.null $stop))
        (struct.set $stop $timer (local.get $stop) (call $wait_for (struct.get $stop $root (local.get $stop)) (local.get $stop)))
        (br $each))))

  ;; The code of that `within` ended, or is left, in the running task.
  (func $within_ends (param $stop (ref null $stop))
    (local $t (ref null $task))
    (local.set $t (global.get $current))
    (struct.set $stop $ended (local.get $stop) (i32.const 1))
    ;; What stopped in it did not end what it was finishing and cleaning.
    (struct.set $task $finishing (local.get $t) (struct.get $stop $finishing (local.get $stop)))
    (struct.set $task $cleaning (local.get $t) (struct.get $stop $cleaning (local.get $stop)))
    (if (ref.is_null (struct.get $stop $timer (local.get $stop)))
      ;; It never waited, so it is the last of those.
      (then (global.set $untimed (struct.get $stop $before (local.get $stop))))
      (else (call $not_needed (struct.get $stop $timer (local.get $stop)))))
    (call $not_needed (struct.get $stop $limiter (local.get $stop)))
    (if (struct.get $stop $is_up (local.get $stop))
      (then
        (call $remove_stop (local.get $t) (local.get $stop))
        (struct.set $task $stopping (local.get $t) (i32.const 0)))))

  ;; That code stopped: whether more does than that, which it is in.
  (func $goes_on_stopping (param $stop (ref null $stop)) (result i32)
    (i32.or (i32.eqz (struct.get $stop $is_up (local.get $stop)))
      (call $can_stop (global.get $current))))

  ;; The task `waits`, if any, need not wait for the end of a limit any more.
  (func $not_needed (param $waits (ref null $task))
    (if (i32.eqz (ref.is_null (local.get $waits)))
      (then (call $ask (local.get $waits) (call $new_stop (local.get $waits) (i64.const 0))))))

  (func $remove_stop (param $t (ref null $task)) (param $stop (ref null $stop))
    (local $at (ref null $stops)) (local $before (ref null $stops))
    (local.set $at (call $stops_of (local.get $t)))
    (block $found
      (loop $each
        (br_if $found (ref.eq (struct.get $stops $stop (local.get $at)) (local.get $stop)))
        (local.set $before (local.get $at))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each)))
    (if (ref.is_null (local.get $before))
      (then
        (struct.set $task $stops (local.get $t) (struct.get $stops $next (local.get $at)))
        (struct.set $task $asked (local.get $t) (i32.eqz (ref.is_null (struct.get $stops $next (local.get $at))))))
      (else (struct.set $stops $next (local.get $before) (struct.get $stops $next (local.get $at))))))

  ;; `t` ended: nothing waits for the end of its cleanup any more.
  (func $cleaned_up (param $t (ref null $task))
    (local $at (ref null $stops)) (local $stop (ref null $stop))
    (local.set $at (call $stops_of (local.get $t)))
    (block $done
      (loop $each
        (br_if $done (ref.is_null (local.get $at)))
        (local.set $stop (struct.get $stops $stop (local.get $at)))
        (if (ref.eq (struct.get $stop $root (local.get $stop)) (local.get $t))
          (then (call $not_needed (struct.get $stop $limiter (local.get $stop)))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each))))

  ;; Take `t` from the tasks of its call that look again.
  (func $stop_looking (param $t (ref null $task))
    (local $c (ref null $call)) (local $at (ref null $task)) (local $before (ref null $task))
    (local.set $c (ref.cast (ref null $call) (struct.get $task $call (local.get $t))))
    (local.set $at (struct.get $call $looking (local.get $c)))
    (block $found
      (loop $each
        (br_if $found (ref.eq (local.get $at) (local.get $t)))
        (local.set $before (local.get $at))
        (local.set $at (struct.get $task $next (local.get $at)))
        (br $each)))
    (if (ref.is_null (local.get $before))
      (then (struct.set $call $looking (local.get $c) (struct.get $task $next (local.get $t))))
      (else (struct.set $task $next (local.get $before) (struct.get $task $next (local.get $t)))))
    (if (ref.eq (struct.get $call $last_looking (local.get $c)) (local.get $t))
      (then (struct.set $call $last_looking (local.get $c) (local.get $before))))
    (struct.set $task $looks (local.get $t) (i32.const 0)))

  ;; `t` is done with what it finished first, which its cleanup's limit does
  ;; not count: where the clock of one runs already, for others, it has one of
  ;; its own.
  (func $clean_from_now (param $t (ref null $task))
    (local $at (ref null $stops)) (local $stop (ref null $stop))
    (if (struct.get $task $cleaning (local.get $t)) (then (return)))
    (local.set $at (call $stops_of (local.get $t)))
    (block $done
      (loop $each
        (br_if $done (ref.is_null (local.get $at)))
        (local.set $stop (struct.get $stops $stop (local.get $at)))
        ;; (That of a `within` of its own is its own clock already.)
        (if (i32.and
              (i32.or (i64.lt_s (struct.get $stop $limit (local.get $stop)) (i64.const 0))
                (i32.eqz (ref.eq (struct.get $stop $root (local.get $stop)) (local.get $t))))
              (i32.eqz (ref.is_null (struct.get $stop $limiter (local.get $stop)))))
          (then
            (struct.set $stops $stop (local.get $at)
              (call $new_stop (local.get $t) (struct.get $stop $cleanup (local.get $stop))))))
        (local.set $at (struct.get $stops $next (local.get $at)))
        (br $each))))

  ;; `__finish(starts)`: the running task (none, in a call that cannot wait)
  ;; does not stop until it ends what it starts here. Whether it is to stop
  ;; where it waits next.
  (func $finish (param $starts i32) (result i32)
    (if (ref.is_null (global.get $current)) (then (return (i32.const 0))))
    (struct.set $task $finishing (global.get $current)
      (i32.add (struct.get $task $finishing (global.get $current))
        (select (i32.const 1) (i32.const -1) (local.get $starts))))
    (if (i32.eqz (struct.get $task $finishing (global.get $current)))
      (then (call $clean_from_now (global.get $current))))
    ;; What it finished may have been part of its cleanup.
    (call $limit_cleanup (global.get $current))
    (call $can_stop (global.get $current)))

  ;; The running task stopped as it waited for a call of the host's: that
  ;; goes on, and `run` then runs with `f`, in a task that has what the call
  ;; uses of linear memory.
  (func $leave_call (param $f anyref) (param $run funcref)
    (local $t (ref null $task)) (local $handle i32)
    (local.set $handle (struct.get $task $handle (global.get $current)))
    (local.set $t (call $task_new (ref.null $task) (i32.const 0) (local.get $f) (local.get $run)))
    (struct.set $task $memory (local.get $t) (struct.get $task $memory (global.get $current)))
    (struct.set $task $items (local.get $t) (struct.get $task $items (global.get $current)))
    (struct.set $task $items (global.get $current) (ref.null eq))
    (struct.set $call $spawned (global.get $call)
      (i32.add (struct.get $call $spawned (global.get $call)) (i32.const 1)))
    ;; It may be done by now.
    (if (i32.eqz (local.get $handle)) (then (call $enqueue (local.get $t)) (return)))
    (struct.set $task $handle (local.get $t) (local.get $handle))
    (struct.set $task $handle (global.get $current) (i32.const 0))
    (array.set $tasks (global.get $callers) (local.get $handle) (local.get $t)))

  ;; The running task stopped as it waited for a read or write of a stream:
  ;; its handle, if that is not done, which nobody waits for any more.
  (func $leave_copy (result i32)
    (local $handle i32)
    (local.set $handle (struct.get $task $handle (global.get $current)))
    (if (local.get $handle)
      (then
        (struct.set $task $handle (global.get $current) (i32.const 0))
        (array.set $tasks (global.get $callers) (local.get $handle) (ref.null $task))
        (call $waitable_join (local.get $handle) (i32.const 0))
        (struct.set $call $under_way (global.get $call)
          (i32.sub (struct.get $call $under_way (global.get $call)) (i32.const 1)))))
    (local.get $handle))

  ;; Whether a task failed that `t` runs for: then `t` never runs again.
  (func $dead (param $t (ref null $task)) (result i32)
    (local $p (ref null $task))
    (loop $up
      (local.set $p (struct.get $task $parent (local.get $t)))
      (if (ref.is_null (local.get $p)) (then (return (i32.const 0))))
      (if (i32.eqz (ref.is_null (struct.get $task $failed (local.get $p))))
        (then (return (i32.const 1))))
      (local.set $t (local.get $p))
      (br $up))
    (unreachable))

  ;; A task `at_once` started is done (its result is in place): the last
  ;; one queues the task waiting for them.
  (func $child_done (param $t (ref null $task))
    (local $p (ref null $task))
    (struct.set $task $ended (local.get $t) (i32.const 1))
    (local.set $p (struct.get $task $parent (local.get $t)))
    (struct.set $task $left (local.get $p) (i32.sub (struct.get $task $left (local.get $p)) (i32.const 1)))
    (if (i32.eqz (struct.get $task $left (local.get $p)))
      (then (call $enqueue (local.get $p))))
    (call $cleaned_up (local.get $t)))

  ;; A task `at_once` started failed with `message`: the rest end, and
  ;; the task waiting for them fails with it, before any other task runs.
  (func $child_failed (param $t (ref null $task)) (param $message (ref null $bytes))
    (local $p (ref null $task))
    (local.set $p (struct.get $task $parent (local.get $t)))
    (if (ref.is_null (struct.get $task $failed (local.get $p)))
      (then
        (struct.set $task $failed (local.get $p) (local.get $message))
        (struct.set $task $next (local.get $p) (struct.get $call $head (global.get $call)))
        (struct.set $call $head (global.get $call) (local.get $p))
        (if (ref.is_null (struct.get $call $tail (global.get $call)))
          (then (struct.set $call $tail (global.get $call) (local.get $p)))))))

  ;; Run `main` as tasks, to the end: a program.
  (func $run_program (param $main (ref null $main_fn))
    (global.set $main_part (i32.const 0))
    (call $new_call (local.get $main) (ref.null $frames))
    ;; Nothing outside gets turns: it is done.
    (drop (call $begin))
    ;; What it started goes on, until all of that waits: for nobody.
    (if (struct.get $call $spawned (global.get $call))
      (then
        (struct.set $call $done (global.get $call) (i32.const 1))
        (drop (call $go_on)))))

  ;; A call that runs `main`, as the one running.
  (func $new_call (param $main (ref null $main_fn)) (param $args (ref null $frames))
    (global.set $call (struct.new $call
      (ref.as_non_null (local.get $main))
      (call $task_new (ref.null $task) (i32.const 0) (ref.null any) (ref.null func))
      (ref.null $task) (ref.null $task) (ref.null $task)
      (i32.const 0) (i32.const 0)
      (local.get $args)
      (i32.const 0) (i32.const 0)
      (ref.null $task) (ref.null $task) (i32.const 0) (i32.const 0) (i32.const 0)))
    (struct.set $task $call (struct.get $call $program (global.get $call)) (global.get $call)))

  ;; A task of the running call's that runs `run` with `f`, once the running
  ;; one waits. Nobody waits for it but the end of the call, which it fails
  ;; if it does.
  (func $spawn (param $f anyref) (param $run funcref)
    (drop (call $spawn_in (global.get $call) (local.get $f) (local.get $run))))

  (func $spawn_in (param $c (ref null $call)) (param $f anyref) (param $run funcref) (result (ref null $task))
    (local $t (ref null $task))
    (local.set $t (call $task_new (ref.null $task) (i32.const 0) (local.get $f) (local.get $run)))
    (struct.set $task $call (local.get $t) (local.get $c))
    (struct.set $task $fresh (local.get $t) (i32.const 1))
    (struct.set $call $spawned (local.get $c)
      (i32.add (struct.get $call $spawned (local.get $c)) (i32.const 1)))
    (call $enqueue_in (local.get $c) (local.get $t))
    (local.get $t))

  ;; The task that runs, which $spawn made, is done.
  (func $spawned_done
    (struct.set $call $spawned (global.get $call)
      (i32.sub (struct.get $call $spawned (global.get $call)) (i32.const 1))))

  ;; Go on with a call whose result is given, as $go_on: until what it
  ;; spawned is done.
  (func $go_on_spawned (result i32)
    (local $c (ref null $call)) (local $t (ref null $task))
    (local.set $c (global.get $call))
    (struct.set $call $done (local.get $c) (i32.const 1))
    (if (i32.eqz (struct.get $call $spawned (local.get $c))) (then (return (i32.const 0))))
    ;; The others' turn may be in the queue already.
    (local.set $t (struct.get $call $head (local.get $c)))
    (block $queued
      (loop $look
        (if (ref.is_null (local.get $t))
          (then
            (call $enqueue (struct.get $call $turn (local.get $c)))
            (br $queued)))
        (br_if $queued (ref.eq (local.get $t) (struct.get $call $turn (local.get $c))))
        (local.set $t (struct.get $task $next (local.get $t)))
        (br $look)))
    (call $turn_over (call $go_on)))

  ;; Run the new call's `main` until its task first suspends, then as
  ;; $go_on.
  (func $begin (result i32)
    (local $c (ref null $call))
    (local.set $c (global.get $call))
    (global.set $mode (i32.const 0))
    (global.set $ran (i32.const 1))
    (call $switch_to (struct.get $call $program (local.get $c)))
    (global.set $turn (global.get $current))
    (call_ref $main_fn (struct.get $call $main (local.get $c)))
    (if (i32.ne (global.get $mode) (i32.const 1)) (then (return (i32.const 0))))
    (if (i32.eqz (ref.is_null (struct.get $call $turn (local.get $c))))
      (then (call $enqueue (struct.get $call $turn (local.get $c)))))
    (call $go_on))

  ;; While any of the running call's tasks is suspended, run the ones
  ;; queued, in turn, until its `main` is done (0), or it is the turn of
  ;; the others: then, what the component model is to do before the call
  ;; goes on ($resume), as an async export returns it: go on soon (1), or
  ;; once a call of the set above the lowest 4 bits is done (2).
  (func $go_on (result i32)
    (local $c (ref null $call)) (local $t (ref null $task)) (local $message (ref null $bytes))
    (local.set $c (global.get $call))
    (loop $next
      (if (i32.eqz (ref.is_null (global.get $turn)))
        (then
          (local.set $t (global.get $turn))
          (global.set $turn (ref.null $task))
          (call $start_timers)
          (call $stop_waiting (local.get $t))))
      (call $turn_done)
      (global.set $mode (i32.const 0))
      (local.set $t (call $dequeue))
      (if (ref.is_null (local.get $t))
        (then
          (if (i32.and (struct.get $call $done (local.get $c)) (ref.is_null (struct.get $call $turn (local.get $c))))
            (then (return (i32.const 0))))
          (call $stuck)))
      (if (ref.eq (local.get $t) (struct.get $call $turn (local.get $c)))
        (then
          (if (i32.eqz (ref.is_null (struct.get $call $head (local.get $c))))
            (then (return (i32.const 1))))
          (if (i32.and (ref.is_null (struct.get $call $looking (local.get $c)))
                (i32.eqz (struct.get $call $works (local.get $c))))
            (then
              (if (i32.eqz (struct.get $call $under_way (local.get $c))) (then (call $stuck))))
            (else (call $hang_bell)))
          (return (i32.or (i32.const 2)
            (i32.shl (struct.get $call $set (local.get $c)) (i32.const 4))))))
      (call $switch_to (local.get $t))
      (global.set $turn (local.get $t))
      (global.set $ran (i32.const 1))
      (struct.set $task $hopes (local.get $t) (i32.const 0))
      (if (struct.get $task $fresh (local.get $t))
        (then (struct.set $task $fresh (local.get $t) (i32.const 0)))
        (else (global.set $mode (i32.const 2))))
      (if (call $dead (local.get $t))
        (then
          ;; It ends here: it rewinds and fails where it suspended.
          (global.set $cancel (i32.const 1))
          (block $ended
            (block $cancelled (result (ref null $bytes))
              (try_table (catch $fail $cancelled)
                (call_ref $task_fn (local.get $t)
                  (ref.cast (ref $task_fn) (struct.get $task $run (local.get $t)))))
              (br $ended))
            (drop))
          (global.set $cancel (i32.const 0))
          (br $next)))
      (if (ref.eq (local.get $t) (struct.get $call $program (local.get $c)))
        (then
          (call_ref $main_fn (struct.get $call $main (local.get $c)))
          (if (i32.ne (global.get $mode) (i32.const 1)) (then (return (i32.const 0))))
          (br $next)))
      ;; One that $spawn made: if it is the last, the call may be done.
      (if (ref.is_null (struct.get $task $parent (local.get $t)))
        (then
          (call_ref $task_fn (local.get $t)
            (ref.cast (ref $task_fn) (struct.get $task $run (local.get $t))))
          (br_if $next (struct.get $call $spawned (local.get $c)))
          (br_if $next (i32.eqz (struct.get $call $done (local.get $c))))
          (return (i32.const 0))))
      ;; A task `at_once` started: it ends done, suspended or failed.
      (block $failed (result (ref null $bytes))
        (try_table (catch $fail $failed)
          (call_ref $task_fn (local.get $t)
            (ref.cast (ref $task_fn) (struct.get $task $run (local.get $t)))))
        (br $next))
      (local.set $message)
      (call $child_failed (local.get $t) (local.get $message))
      (br $next))
    (unreachable))

  (func $stuck
    (throw $fail (array.new_data $bytes $d_waiting (i32.const 0) (i32.const 49))))

  ;; Streams that Squire functions write. A writer's code runs as its
  ;; Stream is read, in the task that reads it. It suspends to yield an
  ;; item, and only it unwinds: its reader goes on. When it waits for
  ;; something else, its reader waits with it, and both unwind.
  (func $writer_new (param $run funcref) (param $args anyref) (result (ref null $writer))
    (struct.new $writer (local.get $run) (local.get $args) (ref.null any)
      (i32.const 0) (i32.const 0) (i32.const 0)
      (ref.null $frames) (i32.const 0) (i32.const 0)))

  ;; Exchange what the writer and the running task keep: as its code
  ;; starts to run, and again as it stops.
  (func $swap_writer (param $w (ref null $writer))
    (local $t (ref null $task)) (local $frames (ref null $frames)) (local $n i32)
    (local.set $t (global.get $current))
    (local.set $frames (struct.get $writer $frames (local.get $w)))
    (local.set $n (struct.get $writer $n (local.get $w)))
    (struct.set $writer $frames (local.get $w) (struct.get $task $frames (local.get $t)))
    (struct.set $writer $n (local.get $w) (struct.get $task $n (local.get $t)))
    (struct.set $task $frames (local.get $t) (local.get $frames))
    (struct.set $task $n (local.get $t) (local.get $n)))

  ;; Run the writer until it yields an item (1) or is done (0). If it
  ;; waits, the running task suspends.
  (func $written (param $w (ref null $writer)) (result i32)
    (local $message (ref null $bytes))
    ;; Resuming (mode 2), it was waiting, and resumes too; else it starts,
    ;; or resumes where it yielded. Meanwhile neither another task nor its
    ;; own code can read it.
    (if (i32.ne (global.get $mode) (i32.const 2))
      (then
        (if (struct.get $writer $reading (local.get $w))
          (then (throw $fail (array.new_data $bytes $d_reading (i32.const 0) (i32.const 25)))))
        (if (ref.is_null (struct.get $writer $run (local.get $w)))
          (then (throw $fail (array.new_data $bytes $d_writer_failed (i32.const 0) (i32.const 27)))))
        (struct.set $writer $reading (local.get $w) (i32.const 1))))
    (if (struct.get $writer $started (local.get $w))
      (then (global.set $mode (i32.const 2)))
      (else (struct.set $writer $started (local.get $w) (i32.const 1))))
    (struct.set $writer $yielded (local.get $w) (i32.const 0))
    (call $swap_writer (local.get $w))
    (block $ran
      (block $failed (result (ref null $bytes))
        (try_table (catch $fail $failed)
          (call_ref $writer_fn (local.get $w)
            (ref.cast (ref $writer_fn) (struct.get $writer $run (local.get $w)))))
        (br $ran))
      (local.set $message)
      (call $swap_writer (local.get $w))
      (struct.set $writer $reading (local.get $w) (i32.const 0))
      (struct.set $writer $run (local.get $w) (ref.null func))
      (throw $fail (local.get $message)))
    (call $swap_writer (local.get $w))
    ;; Its reader stops as it waits, and so did it.
    (if (i32.eq (global.get $mode) (i32.const 3))
      (then
        (struct.set $writer $reading (local.get $w) (i32.const 0))
        (struct.set $writer $run (local.get $w) (ref.null func))
        (return (i32.const 0))))
    (if (global.get $mode)
      (then
        (if (struct.get $writer $yielded (local.get $w))
          (then
            (struct.set $writer $reading (local.get $w) (i32.const 0))
            (global.set $mode (i32.const 0))))
        (return (struct.get $writer $yielded (local.get $w)))))
    (struct.set $writer $reading (local.get $w) (i32.const 0))
    (struct.set $writer $run (local.get $w) (ref.null func))
    (struct.set $writer $args (local.get $w) (ref.null any))
    (i32.const 0))

  ;; `yield item`, in the writer's code: it suspends, for its reader to
  ;; take the item, and goes on when that asks for more.
  (func $give (param $w (ref null $writer)) (param $item anyref)
    (if (i32.eq (global.get $mode) (i32.const 2))
      (then (call $goes_on) (return)))
    (struct.set $writer $given (local.get $w) (local.get $item))
    (struct.set $writer $yielded (local.get $w) (i32.const 1))
    (global.set $mode (i32.const 1)))

  ;; What the writer gave last.
  (func $given (param $w (ref null $writer)) (result anyref)
    (local $given anyref)
    (local.set $given (struct.get $writer $given (local.get $w)))
    (struct.set $writer $given (local.get $w) (ref.null any))
    (local.get $given))

  ;; End the writer, whose reader left: its code returns where it yielded,
  ;; or as it starts.
  (func $stop_writer (param $w (ref null $writer))
    (if (ref.is_null (struct.get $writer $run (local.get $w))) (then (return)))
    (struct.set $writer $stopped (local.get $w) (i32.const 1))
    (drop (call $written (local.get $w))))

  ;; Calls of async exports, and waiting for the host. A call of an async
  ;; import that is not done at once is a subtask, whose handle joins the
  ;; waitable set of the export's call it is part of, and the Squire task
  ;; that made it waits, as the call's others run. Each time all of those
  ;; had a turn, the export's call returns to the component model ($go_on),
  ;; and the component's other calls run. It is called back ($resume) with
  ;; what is done: at once if it has tasks that can run, else once one of
  ;; its calls to the host is done.

  ;; The component model's functions for this: stand-ins, which
  ;; `../parser/module.sq` makes imports in a file with async functions
  ;; (no other calls them).
  (func $waitable_set_new (result i32) (unreachable))
  (func $waitable_set_poll (param i32 i32) (result i32) (unreachable))
  (func $waitable_set_drop (param i32) (unreachable))
  (func $waitable_join (param i32 i32) (unreachable))
  (func $subtask_drop (param i32) (unreachable))
  (func $subtask_cancel (param i32) (result i32) (unreachable))
  ;; A number the component model keeps for each call of an async export.
  (func $context_get (result i32) (unreachable))
  (func $context_set (param i32) (unreachable))
  ;; Futures that carry nothing: both ends of one (the one to write above the
  ;; one to read), and what to do with each.
  (func $future_new (result i64) (unreachable))
  (func $future_read (param i32 i32) (result i32) (unreachable))
  (func $future_write (param i32 i32) (result i32) (unreachable))
  (func $future_drop_read (param i32) (unreachable))
  (func $future_drop_write (param i32) (unreachable))

  ;; The calls of async exports that are not done, each where its context
  ;; says.
  (global $open_calls (mut (ref null $open_calls)) (ref.null $open_calls))
  ;; Where an event is written (0: no room made yet), and the task waiting
  ;; for each call of the host's that is under way, by its handle (a small
  ;; number: an index in the component's table of handles).
  (global $event (mut i32) (i32.const 0))
  (global $callers (mut (ref null $tasks)) (ref.null $tasks))

  ;; Begin a call of an async export that runs `main`: as $go_on.
  (func $open_call (param $main (ref null $main_fn)) (param $args (ref null $frames)) (result i32)
    (local $i i32) (local $n i32) (local $bigger (ref null $open_calls))
    (call $new_call (local.get $main) (local.get $args))
    (struct.set $call $turn (global.get $call)
      (call $task_new (ref.null $task) (i32.const 0) (ref.null any) (ref.null func)))
    (if (ref.is_null (global.get $open_calls))
      (then (global.set $open_calls (array.new_default $open_calls (i32.const 4)))))
    ;; The first free place, in an array twice as big if there is none.
    (local.set $n (array.len (global.get $open_calls)))
    (block $free
      (loop $look
        (br_if $free (ref.is_null (array.get $open_calls (global.get $open_calls) (local.get $i))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $look (i32.lt_u (local.get $i) (local.get $n))))
      (local.set $bigger (array.new_default $open_calls (i32.mul (local.get $n) (i32.const 2))))
      (array.copy $open_calls $open_calls (local.get $bigger) (i32.const 0)
        (global.get $open_calls) (i32.const 0) (local.get $n))
      (global.set $open_calls (local.get $bigger)))
    (array.set $open_calls (global.get $open_calls) (local.get $i) (global.get $call))
    (call $context_set (local.get $i))
    (call $turn_over (call $begin)))

  ;; The running call's turn is over with `next` ($go_on): none of its tasks
  ;; runs until its next, if there is one.
  (func $turn_over (param $next i32) (result i32)
    (call $turn_done)
    (global.set $current (ref.null $task))
    (global.set $turn (ref.null $task))
    (local.get $next))

  ;; Go on with a call of an async export, which the component model calls
  ;; back with an event: none (0) as it goes on soon, or (1) that the
  ;; subtask `handle` is in `state`, or (2 to 5) that a read or write of the
  ;; stream or future `handle` went as `state` says.
  (func $resume (param $event i32) (param $handle i32) (param $state i32) (result i32)
    (local $c (ref null $call))
    (local.set $c (array.get $open_calls (global.get $open_calls) (call $context_get)))
    (global.set $call (local.get $c))
    (if (local.get $event)
      (then (call $heard (local.get $event) (local.get $handle) (local.get $state))))
    ;; Hear all else that is done, not just the first of it: that could be done
    ;; again by the next turn, and the rest would never be heard.
    (loop $each
      (if (i32.or (struct.get $call $under_way (local.get $c)) (struct.get $call $bell (local.get $c)))
        (then
          (local.set $event
            (call $waitable_set_poll (struct.get $call $set (local.get $c)) (global.get $event)))
          (if (local.get $event)
            (then
              (call $heard (local.get $event) (i32.load (global.get $event))
                (i32.load offset=4 (global.get $event)))
              (br $each))))))
    ;; Other calls may have run.
    (call $look_again)
    (call $enqueue (struct.get $call $turn (local.get $c)))
    (call $turn_over (call $go_on)))

  ;; The running call hears of an event, as $resume has it.
  (func $heard (param $event i32) (param $handle i32) (param $state i32)
    ;; A subtask returned (its other events say that it started).
    (if (i32.eq (local.get $event) (i32.const 1))
      (then
        (if (i32.eq (local.get $state) (i32.const 2)) (then (call $call_ended (local.get $handle))))
        (return)))
    ;; Its caller wants no answer any more: it goes on all the same.
    (if (i32.eq (local.get $event) (i32.const 6)) (then (return)))
    (if (i32.eq (local.get $handle) (struct.get $call $bell (global.get $call)))
      (then
        (call $take_bell)
        (return)))
    (call $waitable_join (local.get $handle) (i32.const 0))
    (struct.set $task $copied (array.get $tasks (global.get $callers) (local.get $handle))
      (local.get $state))
    (call $answered (local.get $handle)))

  ;; What a task of the running call waits for with `handle` is done.
  (func $answered (param $handle i32)
    (local $t (ref null $task))
    (local.set $t (array.get $tasks (global.get $callers) (local.get $handle)))
    (array.set $tasks (global.get $callers) (local.get $handle) (ref.null $task))
    (struct.set $task $handle (local.get $t) (i32.const 0))
    (struct.set $call $under_way (global.get $call)
      (i32.sub (struct.get $call $under_way (global.get $call)) (i32.const 1)))
    ;; One that is to stop is in the run queue.
    (if (i32.eqz (struct.get $task $stopping (local.get $t))) (then (call $enqueue (local.get $t)))))

  ;; The running call waits, with tasks that look again, or that another call
  ;; can stop: another call that changes something wakes it.
  (func $hang_bell
    (local $c (ref null $call)) (local $ends i64)
    (local.set $c (global.get $call))
    (if (struct.get $call $bell (local.get $c)) (then (return)))
    (call $need_set)
    (local.set $ends (call $future_new))
    (struct.set $call $bell (local.get $c) (i32.wrap_i64 (local.get $ends)))
    (struct.set $call $ringer (local.get $c) (i32.wrap_i64 (i64.shr_u (local.get $ends) (i64.const 32))))
    (global.set $ringers (i32.add (global.get $ringers) (i32.const 1)))
    (drop (call $future_read (struct.get $call $bell (local.get $c)) (i32.const 0)))
    (call $waitable_join (struct.get $call $bell (local.get $c)) (struct.get $call $set (local.get $c))))

  ;; Wake `c`, which has a $ringer.
  (func $ring (param $c (ref null $call))
    (drop (call $future_write (struct.get $call $ringer (local.get $c)) (i32.const 0)))
    (call $future_drop_write (struct.get $call $ringer (local.get $c)))
    (struct.set $call $ringer (local.get $c) (i32.const 0))
    (global.set $ringers (i32.sub (global.get $ringers) (i32.const 1))))

  ;; The running call heard its bell.
  (func $take_bell
    (call $waitable_join (struct.get $call $bell (global.get $call)) (i32.const 0))
    (call $future_drop_read (struct.get $call $bell (global.get $call)))
    (struct.set $call $bell (global.get $call) (i32.const 0)))

  ;; Code of this component ran and gives way to its other calls: those that
  ;; look for something look again. `next` is what $go_on gave, if it was a
  ;; call that goes on: its own tasks know already.
  (func $tell (param $next i32)
    (local $i i32) (local $c (ref null $call))
    (if (i32.and (i32.ne (local.get $next) (i32.const 0)) (i32.eqz (global.get $news))) (then (return)))
    (global.set $news (i32.const 0))
    (if (i32.eqz (global.get $ringers)) (then (return)))
    (loop $each
      (local.set $c (array.get $open_calls (global.get $open_calls) (local.get $i)))
      (block $not
        (br_if $not (ref.is_null (local.get $c)))
        (br_if $not (i32.eqz (struct.get $call $ringer (local.get $c))))
        (br_if $not (i32.and (i32.ne (local.get $next) (i32.const 0)) (ref.eq (local.get $c) (global.get $call))))
        (call $ring (local.get $c)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $each (i32.lt_u (local.get $i) (array.len (global.get $open_calls))))))

  ;; The running call of an async export is done.
  (func $close_call
    ;; Nothing reads a future that is dropped, or drops one that is read: it
    ;; rings first.
    (if (struct.get $call $bell (global.get $call))
      (then
        (if (struct.get $call $ringer (global.get $call)) (then (call $ring (global.get $call))))
        (loop $until_heard
          (drop (call $waitable_set_poll (struct.get $call $set (global.get $call)) (global.get $event)))
          (br_if $until_heard
            (i32.ne (i32.load (global.get $event)) (struct.get $call $bell (global.get $call)))))
        (call $take_bell)))
    (if (struct.get $call $set (global.get $call))
      (then (call $waitable_set_drop (struct.get $call $set (global.get $call)))))
    (array.set $open_calls (global.get $open_calls) (call $context_get) (ref.null $call))
    (global.set $call (ref.null $call)))

  ;; Make the running call's waitable set, and the room for events, if they
  ;; are not there.
  (func $need_set
    (if (i32.eqz (global.get $event))
      (then
        (global.set $event (call $cabi_realloc (i32.const 0) (i32.const 0) (i32.const 4) (i32.const 8)))
        (global.set $callers (array.new_default $tasks (i32.const 8)))))
    (if (i32.eqz (struct.get $call $set (global.get $call)))
      (then (struct.set $call $set (global.get $call) (call $waitable_set_new)))))

  ;; The running task made a call that is not done: `status` holds its
  ;; handle, above its 4-bit state, and `memory` is what it uses. The task
  ;; suspends until the call is done.
  (func $wait_host (param $status i32) (param $memory i32)
    (local $c (ref null $call)) (local $handle i32) (local $bigger (ref null $tasks))
    (local.set $c (global.get $call))
    (local.set $handle (i32.shr_u (local.get $status) (i32.const 4)))
    (struct.set $task $memory (global.get $current) (local.get $memory))
    (struct.set $task $handle (global.get $current) (local.get $handle))
    (call $need_set)
    (call $waitable_join (local.get $handle) (struct.get $call $set (local.get $c)))
    (if (i32.ge_u (local.get $handle) (array.len (global.get $callers)))
      (then
        (local.set $bigger (array.new_default $tasks (i32.mul (local.get $handle) (i32.const 2))))
        (array.copy $tasks $tasks (local.get $bigger) (i32.const 0)
          (global.get $callers) (i32.const 0) (array.len (global.get $callers)))
        (global.set $callers (local.get $bigger))))
    (array.set $tasks (global.get $callers) (local.get $handle) (global.get $current))
    (struct.set $call $under_way (local.get $c)
      (i32.add (struct.get $call $under_way (local.get $c)) (i32.const 1)))
    (global.set $mode (i32.const 1)))

  ;; Reading and writing the component model's streams
  ;; (`../parser/crossing_streams.sq`). How the last read or write went: how many
  ;; bytes it copied, above 4 bits that are not 0 if the other end is gone.
  (global $copied (mut i32) (i32.const 0))

  ;; A read or write of `handle`, with `memory`, gave `status`: either how it
  ;; went, or (-1) that it is not done. Then the running task suspends.
  (func $copying (param $status i32) (param $handle i32) (param $memory i32)
    (global.set $copied (local.get $status))
    (if (i32.eq (local.get $status) (i32.const -1))
      (then (call $wait_host (i32.shl (local.get $handle) (i32.const 4)) (local.get $memory)))))

  ;; The running task resumes, its read or write done: what that used of
  ;; linear memory.
  (func $copy_resumed (result i32)
    (call $resumed)
    (global.set $copied (struct.get $task $copied (global.get $current)))
    (struct.get $task $memory (global.get $current)))

  ;; The bytes that a read copied to `ptr`.
  (func $part_read (param $ptr i32) (result (ref null $buf))
    (local $len i32)
    (local.set $len (i32.shr_u (global.get $copied) (i32.const 4)))
    (struct.new $buf (local.get $len) (call $from_mem (local.get $ptr) (local.get $len)) (i32.const 0)))

  ;; @numbers: build.rs puts the functions of rt_numbers.wat here.
)
