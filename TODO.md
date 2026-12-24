# To do

Known limits and bugs that we want to fix later. Each is one line that says what is missing, and why it matters if that is not plain. Delete a line in the pull request that fixes it, and add one in the pull request that leaves something out. Larger plans have their own design docs.

## ext4 in Squire (`lib/ext4`)

- Write to disks whose block groups have checksums, but nothing else (`uninit_bg`), which older versions of `mke2fs` made. They can only be read.
- Use a copy of the superblock when the first one is damaged, as `e2fsck` does. Such a disk cannot be opened now.
- Finish the fast commits that Linux left in the journal. Such a disk needs `e2fsck` before Squire can write to it.
- Change files that ext2 or ext3 made, which have no extents. If Linux was removing one when the power failed, the disk needs `e2fsck` before Squire can write to it.
- Give the journal that Squire writes checksums, so that damage to it is noticed after a crash. They would be of all that is written, file contents too, and CRC-32C takes about 25 ms for 1 MiB.
- Make symbolic links. They can only be read.
- Handle names that are not UTF-8. One such name makes its folder unreadable.
- Read a block without copying it. Each read copies 4 KiB out of the cache, because the language cannot lend out part of a value.

## FAT in Squire (`lib/fat`)

- Use it: nothing in the system does yet. The Pi's boot partition is first, so that Squire can update its own kernel there, then USB sticks. The `disks` component has to let a file system have those partitions: it serves only Squire's.
- Repair a disk that a crash left out of order, or that was pulled out while something else wrote to it. Squire only reads it then, until another system has checked it.
- Rename in one step. A crash in the middle of it can leave a file with both names.
- Change part of a file, or add to its end. Files are written whole now.
- Use the room of long names' parts that belong to no file, which a crash can leave. In a root folder of fixed size (FAT12 and FAT16) they take up slots until another system has checked the disk.
- Tell more letters' small and large forms apart from different ones. Only those of Western European languages, Greek and Russian count as the same name.
- Read exFAT, which SD cards and USB sticks larger than 32 GB have.
- Test with disks that Windows, macOS and the Linux kernel wrote. The tests only use mtools and dosfstools.

## Partitions (`lib/disk`)

- Make and change partition tables, and repair a GPT of which one copy is damaged. They can only be read, and a program is not told that a copy is damaged.
- Use the second copy of a GPT when the disk cannot read the sectors of the first. Only a first copy that reads but is damaged leads to it.
- Read extended partitions whose tables use more than one partition and one link, as OS/2 made them, or have leftovers in the other entries. They are an error now.
- Use disks with sectors other than 512 bytes.

## Disks (`system/disks`)

- Use more than one disk. The machine can have only one driver for them now.
- Choose between two partitions for Squire's files. With two, neither is used.
- Notice a disk that is swapped while Squire runs. The partition is found once, and then kept.

## The store (`system/store`)

- Read and write a part of a file. It is all or nothing now, so changing one byte of a large file saves all of it again. `sftp` needs it too, to read a file over 1 MiB out of order or change a part of it.
- Save the contents of large files without the journal. They go to the disk twice now, but nothing uses them before the last step, so only that has to be in it.
- Run components larger than 4 MiB from the disk. The kernel's compiler has memory for about that much code, and the shell reads them whole, because the launcher takes a component as Bytes.
- Erase files in the trash early when the disk is full. Until their 30 days are over, deleting files does not free any space, unless not even a block is left.
- Keep files in the trash when the clock is wrong for a while. If it was behind when a file was deleted, or is ahead later, the file looks older than 30 days and is erased.
- Let a stream of an old version finish when a save drops that version meanwhile. It ends with an error now.
- Use the processor's SHA-256 instructions, where it has them (the Raspberry Pi 4 does not). With them, 1 MiB would take less than 1 ms on x86 instead of about 7.
- Let a Folder or File lead to the same folder or file after it moved. Now it is a path, so after a move it leads to whatever has that path, or nothing.
- Check what is in a folder that moves: with a long new path, that can end up with paths too long to open (3,000 bytes) until the folder moves back.

## SQLite in Squire (`lib/sqlite`)

- Let programs use it: a service that gives each app its own databases, in unversioned files of the store (`Folder.open_unversioned`).
- Let an app save a snapshot of its database: the service keeps one as a version of an ordinary file, made between two transactions. The database itself has no versions.
- Keep the journal's place on the disk between transactions, as `PRAGMA journal_mode = PERSIST` does. Its first write gives it one each time, which costs four flushes of the disk more.
- Make an unversioned file from an ordinary one, such as a database that came over SFTP or a snapshot. `cp` keeps the kind of file, and SFTP only makes ordinary ones.
- Copy an unversioned file as it was at one moment. `cp` and SFTP read it a part at a time, as on Linux, so what is written meanwhile can be in the copy or not. The store could first save what a write is about to change.
- `RETURNING`, `UPDATE .. FROM`, `SET` to what a `SELECT` gives, `CREATE TABLE .. AS`, `ALTER TABLE`, `CREATE TEMP`, triggers, `VACUUM`, `PRAGMA` and `INDEXED BY`.
- Check foreign keys. They are read and kept, as in SQLite, which only checks them after a `PRAGMA`.
- Write to databases in WAL mode or with `auto_vacuum`. They can only be read.
- Finish a journal of a transaction over several databases, or of an SQLite before 3.5.8. Both are an error.
- Undo more than 4 MiB of pages that changed twice in one transaction, for a statement that fails or `ROLLBACK TO`. More is an error that says to commit more often.
- `UPDATE` and `DELETE` of more than about 700,000 rows at once. They first look up which rows, and keep that in 16 MiB of memory; more is an error.
- Row values such as `(a, b) = (1, 2)`, window functions (`OVER`), `ORDER BY` in an aggregate, and functions as tables, such as `json_each(x)`.
- Use indexes to find rows, and read only a range for `rowid > 5`. Only `rowid = 5` avoids going through the whole table, also for `UPDATE` and `DELETE`. Until then, rows without `ORDER BY` can come in another order than SQLite's, which may read an index instead; so can the rowids that `INSERT .. SELECT` gives them, the rows that a `LIMIT` leaves, and `group_concat`.
- Join tables faster. The second table is read whole for each row of the first, unless its rowid is given; SQLite chooses the order of the tables and makes an index for the query if there is none.
- Merge a query in `FROM` into the one around it, as SQLite does. Besides being slower, it shows in one place: `SELECT x, count(*) FROM (SELECT 5 AS x FROM t) WHERE 0` gives 5 for `x` in SQLite, and NULL here.
- Allow more queries in each other than about 100, counting those of the views and `WITH`s they read.
- Allow more than about 20,000 rows of `VALUES` in a query. An `INSERT` can have as many as fit in a statement of 100,000 words and signs.
- Go through a table faster. 100,000 rows take about 50 ms to count and 80 ms to filter and add up, roughly 25 times what SQLite takes.
- Virtual tables, and tables with generated columns.
- The functions for dates, JSON and windows, and `printf` and `random`.
- Text in UTF-16. Such databases are refused.
- Read a value larger than 4 MiB. An app has 64 MiB of memory for all its values, and a function of a value can need several times its size.
- Sort, group, and tell apart for `DISTINCT` or `UNION`, more rows than fit in 16 MiB of memory: about 50,000 small ones. The rows of a query that is read more than once have to fit there too. More is an error, unless a `LIMIT` leaves few.
- Allow expressions of 1000 levels, as SQLite does. It is 200 now.
- Text that is not UTF-8, which SQLite lets through. It gives an error, because the language's Str cannot hold it.
- Check it with SQLite's public sqllogictest files. The tests make up their own queries now.

## Regular expressions (`lib/regex`)

- Use it: nothing in the system does yet. The shell could search files with it.
- Find groups faster. Finding a match takes at most about 7 ns for each byte of text, but its groups about 300 ns for each byte of the match.
- Look for more of a pattern at once than its first byte, or for its rarest byte. A text such as `retry` is slower to find where `r` is common.
- Letters, digits, spaces and words of all of Unicode, `\p{..}`, and `(?i)` for letters that are not ASCII.
- Classes in classes, with `&&`, `--` and `~~`, and the flags `x` and `U`.
- Find all matches in time that grows with the text only. A pattern such as `.*[^A-Z]|[A-Z]` can look through the rest of the text again for each match, as in Rust's crate.
- Allow more than 50 groups in each other, once the interpreter allows deeper calls.

## Language

- Let a Map or a Set be a key of a Map. Equal ones can hold their items in another order, so the hash must not depend on it.
- Decided against, do not build: letting `.Edge` get its enum from the other branches of an `if` or `match`. It took about 180 lines in the checker to save writing `Side.Edge`, which the error already suggests.
- Copy a compiled list less often: once something may have kept it (a record, a result, a `var`), its next change copies it, even if nothing has it any more. A loop that reads `m.get(k)` and then changes `m[k]` copies it each round. Only a `let` name that reads it, as in `let xs = self.xs`, costs no copy.
- Do the same for a `let` name that a function in the code uses, as in `let xs = self.xs` and then `ys.map(fn(y) { xs[y] })`: the next change of `self.xs` copies it.
- Let a class's `var` field, a global `var`, and a `var` that a function in the code uses take a list without a copy if the code never changes it, as other `var`s do.
- Say so when a loop changes a list that a name from before the loop is for, and the next round reads that name. It has the old one. Code after the change, in the loop or after it, is told.
- Say so when a name got its list from an Iter or out of a pattern, as in `for (i, xs) in k.xss.iter().enumerate() { last = xs }`, and `k.xss[0]` then changes: `last` has the old one. A name given by a plain `for xs in k.xss` is told.
- Say so when a record keeps the list of a field, as in `Foo { items: c.xs }`, and the same function then changes `c.xs`: `Foo` has the old one. This is an error for a `var`, and for a `let` name of the field.
- Say so when a function changes a list that the code calling it has a `let` name for. The name has the old one.
- Know that a list came out of an Option with nothing else having it. `take(k.opt)` and `m.remove(key)` say that it may have two names, so its next change copies it once.
- Add text to a StrBuilder with no string made first in more cases: `out.push(if a { "x" } else { s.byte_slice(start: 0, end: n) })` and `out.push(x.hex())` still make one.
- Write Floats that take 16 or 17 digits faster, such as `0.1 + 0.2`. Each takes about 1 µs; one of up to 15 digits takes a tenth of that.
- Let a trait's methods say what they require and ensure, which then holds for every impl. Only an impl's own `ensures` is checked now.
- Compile small functions whose contracts are not proved into their callers, as other small functions are. A call of one that still checks something stays a call.
- Let a `where` or `invariant` say something of each item of a list, such as how long the rows of a matrix are, and the prover count on it. The index in `rows[i][k]` is checked each time now.
- Let a mark on a function or a loop say that nothing in it is checked as it runs, and make it an error if the prover cannot show that.
- Prove a contract at each call by itself. Now one call that may be wrong keeps a `requires` checked for all of them.
- Let the prover follow more: Floats, what is in a list or a `Map` (that all blocks kept are of one size, that a file's pieces are in order), and conditions with a loop in them. Most contracts that ext4, FAT and the store still check are of these kinds.
- Make the prover faster for large programs: it takes 1.3 of the 1.5 seconds that a release build of the store compiles in.
- Show in `squire api` which contracts are proved and which are checked as the program runs.
- Use raw strings (`r"\d{4}"`) in the tests of `lang/parser`, once the seed is made from a parser that knows them. They hold code in ordinary strings now, with each `"`, `{` and `}` escaped.
- Let a string go over several lines. An ordinary one and a raw one both have to end on their line.
- Say so when all a string's `{ }` holds is a number, as in `"a{2}"`. It means `a2`, but was likely a pattern that should be a raw string.
- Use contracts, `where` and `invariant` in `lang/parser` and the prelude. The seed is made by a compiler that knows them now.
- Give `lang/src/rules.rs`, which works out a `where` for data files, one home with `lang/parser/fixed.sq`, which does the same for literals.
- Let a component's exports have `requires`, giving the caller an error rather than stopping the component.
- Let types with a `where` cross a component boundary, giving the caller an error if a value is none of the type's.
- Let `from_sqd` read a type with a `where`, giving an error if what is in the file breaks it. Only data files read before the program runs can hold one now.
- Let records with a byte layout have a `where`, which `from_bytes` checks and gives an error for.
- Know before a program runs whether a literal fits a `where` that calls a function: `let l: Even = 4` has to be `Even(4)` for now. The same for `Port(0)`, which only fails when it runs.
- Let a pattern say which values of a `where` type it leaves out: `match port { 0 => ...` is an arm that never runs, and no error.
- Try functions that have contracts with made-up arguments compiled too. `squire test` only does so in the interpreter.
- Make up functions, Streams and resources as arguments. A function that takes one is not tried with made-up arguments, nor is one that calls another component or changes a global.
- Tell when a made-up argument makes a number overflow. It counts as no failure now, since most functions with a sum in them would have to say how large their numbers can be.
- Let a function change Bytes that are lent to it. Today it has to take them with `own` and give them back.
- Allow `return` and `break` as a match arm without braces.
- Let a `const` hold a Map or a Set, which cannot change once made, so that the keyword sets of `lib/sqlite` are worked out as the program is built. A const holds no class's object now, since its fields could change.
- Let a range in a pattern start or end with a const, as in `LOW..=HIGH`. The parser checks a range's ends now, before it knows what a const is.
- Let a const that a function or a shift works out be a pattern. The checker works out a pattern's const by itself (`lang/parser/const_patterns.sq`), before the consts are run, and a shift drops bits by its type.
- Use consts in the patterns of `lang/parser`, once the seed is made from a parser that knows them.
- Use `const` in `lang/parser` (its keyword list and map, and every top-level `let` of data), once the seed is made from a parser that knows it; then drop `Checker.data_lets` for the package `squire:parser`, which lets its lets of data stay lets.
- Let `embed_bytes` and `embed_text` read files in the REPL and in the web compiler, which read none: there, a const that embeds a file is an error.
- Check record layouts as the program is built: `comptime assert(OnDisk.SIZE == 1024, ...)` needs a way to ask a type its size (reflection, step 2 of the comptime design).
- Reflect on an enum's cases (`comptime for c in T.cases`) and on a type's kind (`T.kind`). A function with a comptime type parameter goes over the fields of a record or a class only; for an enum or a built-in type, `T.fields` is an error.
- Let a function with a comptime type parameter be a method, or be written in an impl, a trait or a block. Only a function at the top level can have one now.
- Let a comptime type parameter have traits (`<comptime T: Show>`), and say a field's type (`f.type`). Each copy is checked with its own type, so neither is needed to be safe, but they would give a clearer error at the call.
- Call a function with a comptime type parameter whose type is not in its arguments, like `field_names<Point>()`: calls give no type arguments yet, so T has to be the type of an argument.
- Show the functions with comptime type parameters in `squire api`, and give them CRAP scores and the test that exports need. The rest of the compiler sees only their copies (`show for Point`), which have none of these, so neither do they now.
- Show a function with a comptime type parameter as the REPL's prompt defines it, when the same input does not call it: only its copies go to the interpreter, so an input with none shows nothing.
- Let a comptime type parameter be a function type, or a type that holds one (`named(fn(x: Int) { x })`). A copy's calls are checked as the function's, whose effects then do not line up with the copy's, so it is an error now.
- Let `break` and `continue` inside a `comptime for` mean the code for one field (`continue` skips to the next field). Each field gets its own copy of the code, with no loop around it, so they are errors now unless a loop inside the `comptime for` holds them.
- At the REPL's prompt, call a copy that can suspend of a function from an earlier input: its calls were checked as the function's, which had no code then, so it is an error now (define the function again in that input).
- Let a comptime parameter be a list or a record, and take its value from what a `const` that calls a function was built to (the checker works out literals, consts of them, and operators on those, as it checks).
- Hold lists of records or tuples in locals, and lists in functions that can suspend (lang/src/compile/split.rs): only numbers and Bools in functions that cannot are now.
- Say which copy an error is in by the call that made it, too: an error in one ends with `(in show for Point)`, at the line of the function's code.
- Fold a call of a pure function whose arguments are all constant, such as `entry(5)` or `bytes("abc")`, into its value as the program is built, within a small step budget and only for a small result; one that fails stays a call. Measure what it saves first: for now a `const` is the way to have it.
- Count the `unwrap_or` calls that fall back to 0, `""` or empty bytes again in a few weeks. If new ones hide mistakes, have `squire check` ask for a comment that says why the default is right.
- Make the message of `ok_or` and `expect` late in more cases. The compiler does it when the message holds only names, fields and lengths, and the value is no resource. One with other calls in it, such as `{b.hex()}`, is made each time. A `lazy` parameter, like Swift's `@autoclosure`, would cover all.
- Let `unwrap_or` take a resource. Its default would have to be `own`, which refuses a list that the caller keeps.
- Give Bytes `insert`. Only lists have it.
- Make `xs.pop_first()` as fast for a long queue as for a short one. It moves all other items up: 20 ns for 16 items, 0.4 µs for 1,000, 70 µs for 200,000. No queue in Squire is long now. A `Queue` type could do it, but classes cannot hold resources, and a program that has a `Queue` of its own, as the drivers do, could not use it.
- Let go of what `xs.pop()` takes off a list at once. The list keeps it in memory until another item takes its place, and clearing that made a `pop` with a `push` 8 ns instead of 6.
- Give Str a `repeat`, as lists have. It is `[" "].repeat(n).join("")` now.
- Let the built-in methods be values by their names, as the ones written in Squire are: `lines.iter().map(Str.byte_len)`. It has to be `fn(s) { s.byte_len() }` now, as for a trait's methods.
- Use functions of types as values, such as `args.iter().map(Expr.again)`, in `lang/parser`, once the seed is made from a parser that knows them.
- Let a file name its own function `insert` or `push`. The names of built-in methods are taken everywhere, though `insert(x)` and `xs.insert(0, x)` cannot be confused.
- Use `repeat`, and `use` lists over several lines, in `lang/parser`.
- Make a new seed (`tools/seed.sh`) once Maps with bounded searches are on master. The compiler's own Maps, compiled into `lang/parser/seed.wasm`, still slow down with keys picked to have one hash.
- Let a Map hold more than 600,000 keys. Its table and its tree number them with 20 bits.
- Send the compiler's tokens and trees as one list, not in parts (`PART` in `lang/parser/wire.sq`), and take source files over 1 MiB (`LONGEST` in `lang/src/front.rs`), once the seed is made by a compiler whose lists can be longer than 1,048,576 items.
- Use types as keys of Maps and Sets in `lang/parser`, once the seed is made from a parser that lets keys hold lists, and remove `Ty.unique`, which makes text of them.
- Let code change a Set or a list of a field through a name of its own. The checker in `lang/parser` writes the whole path.
- Let a `provide` block take a class or a resource from a module, not only records and enums, so that a service's handles and their functions can be in files of their own.
- Let `.Red` get its enum from what comes after it, as in `.Red == color`, `assert_eq(.Red, color)` or `[.Red, Color.Green]`. Today the first one has to be `Color.Red`.
- Let a line start with an operator, such as `&&`.
- Add an escape for any byte in Bytes literals, such as `b"\x00"`.
- Make a Float of its 8 bytes. `lib/sqlite` works it out with arithmetic.
- Let an object of a class be a key of a Map or an item of a Set. An `impl Eq` says when two are equal, but nothing gives them a hash that agrees with it.
- Number the cases of an enum that has some holding values. `side.index()` and `Side.cases()` need all of them to hold nothing.
- Give NaN one place in `sort`. Now it is first or last by its sign, and which sign `0.0 / 0.0` has depends on the CPU.
- Let a trait require another, so that its default methods can use `==` on `Self`.
- Let trait methods suspend, and take or make an `Iter`.
- Let a parameter be a `sync Iter<T>`, which a plain `for` walks. Only functions can be `sync` now.
- Make the fields of a record that hold functions say `sync fn`, or let them hold functions that suspend. They hold only `sync` ones now, and nothing says so where they are written.
- Use `sync fn` in `lang/parser`, for its functions that call what they are passed with an `await` that does nothing, once the seed is made from a parser that knows it.
- Use `flatten` in `lang/parser`, where a loop or a helper drops the `None`s of a list, once the seed is made by a compiler that has it.
- Flatten an Iter of lists or of Iters into one of their items. `flatten` is only for Options, and a type has one method of a name.
- Give a function that takes or makes an `Iter` a resource for good, with `own`. It can only be lent one.
- Implement traits for generic types that hold a resource, such as `Box<File>`.
- Give a trait's method a resource for a type parameter of its own, such as the `U` of `trait Dup { fn dup<U>(self, x: U) -> U }`.
- Let a library use WIT interfaces that the package using it allows.
- Cancel a call to another component that is under way.
- Tell a component with `use every` when a provider comes or goes. It asks again with `providers()` for now, and the providers it can have are those of the graph.
- Let `use every` have a provider in a closure, and two of one list in one call: each is a resource, so a closure cannot use `disks[0]`, and `copy(disks[0], disks[1])` is an error.
- Let a component use an interface that hands out resources and serve it too. Squire cannot tell the two types of one name apart, so no component can stand between a file system and the programs that use it.
- Read data files with `from_sqd` in the REPL, too. Only files and packages can.
- Hold the prelude and the reader of data files (`lang/src/sqd.sq`) to the CRAP limit, as `squire test` holds other code. Rust's tests cover it, and they do not measure which ways it goes.
- Give a program's code outside functions a CRAP score. Tests do not run it, so nothing says that it is risky.
- Add `example` lines, and count one as the test that an export needs.
- See that a function is pure when a closure of its changes only what the function made and passes to it, as in `xs.iter().reduce(StrBuilder(), fn(b, x) { b.push(x); b })`. It counts as not pure now.
- See what a function in a global `let` does. A call of one counts as not pure now, whatever it does.
- Let `drop` count only where it can run. A function that makes a resource and gives it back counts as running its `drop`. `fn wrap<T>(own x: T) -> Option<T> { Some(x) }` counts as pure only if its arguments are, for the same reason.
- Show in `squire api` what `use every` makes of an interface: its functions as methods of a provider, `providers()` and `provider_name()`. `squire api squire:block/BlockDevice` shows it only as a plain `use` line has it.
- Make the tests of the checker in `lang/parser` quicker. Each one checks a small prelude first, which the interpreter takes most of a second for. Tests could share what a `lazy let` makes.
- Make closures cheaper in compiled code. Wasmtime looks a function up in a table of its own each time a closure is made or called, which takes about 7% of `squire check`. A closure could hold the function's number in a table of the module instead, for `call_indirect`.
- Name the functions of components, so that profiles and backtraces show more than numbers. Programs have a name section, but a world's component leaves it out: it would make its WebAssembly 10 to 20% larger. It could be an option of `squire-mkimage`.
- Check whether a generic function can take a resource only once one is given to it. Each is checked again for that now, which is a sixth of the time the checker takes.
- Let a type keep fields to its own file. Every field is for all to use now, so `squire api` shows a class's inner state too.
- Make reading and writing a list's items cheaper. Each time, Wasmtime works out how big the whole array is, with three checks for overflow. That needs a patch in our fork.
- Let the interpreter pass Streams between components. Only compiled ones can.
- Let a Stream between components hold any type, not only bytes, and end with any error, not only a Str or none. Records and resources need a patch to Wasmtime.
- Drop what a global held as soon as it gets a new value. Now a resource waits for the call that replaced it to end, so a call that never ends keeps them all. A field's old value drops at once. The REPL has to keep it until its input is done, to put it back if that fails.
- Wait with giving a resource away to another component until nothing uses it. When one task passes on a handle that another uses in a call, the component model ends the program.
- Give `until` a time limit, which takes a way to cancel a wait. Then use it in `components/http`, which looks for a free place every 10 ms for at most 100 ms.
- Notice code that takes a second lock in a function it was passed as a value or gets from a field. The checker follows only calls it knows by name. Two tasks that do this can wait for each other forever.
- Refuse a condition of `until` that changes something. Other tasks that wait do not hear of the change.
- Wake only the tasks whose condition may have changed. Now each task in `until` or waiting for a `Lock` looks again after each turn of another task.
- Fix more errors with `squire fix`: a `let` that has to be a `var`, a match that misses cases, a function that nothing calls, and a dropped value of one of the program's own functions, once it knows which of them are pure. It leaves those with a choice in them (copy a list or take it with `own`, pass on a dropped `Result` with `?`) to whoever wrote the code.
- Say why a variable of a `fake` cannot use a top-level `let` of the file: it is set before them, since they can call the fake. The error only says that the `let` is not defined, or has no value yet.
- Give `U8x16` more to do, each once some code needs it: writing 16 bytes into Bytes, arithmetic, picking bytes by a table, comparing with another `U8x16`, and wider parts such as four U32s. Checksums, ciphers and drawing need those. It only searches now.
- Use `U8x16` where the prelude and the compiler's lexer search text one byte at a time (`byte_find`, comments, names), once the seed knows the type. Measure it on a Raspberry Pi too: the numbers so far are from x86.

## System

- Get a vendor zone of the NTP Pool for Squire (a form on its site), and ask that: its rules forbid `pool.ntp.org` itself as a system's default. Squire asks `time.cloudflare.com` now.
- Compare several time servers. Squire believes the first that answers, and nothing proves that an answer is the server's (NTS would).
- Correct a real-time clock that is wrong. A machine that has one never asks a time server.
- Keep the last known time on the disk, and start from it on a machine without a real-time clock, as Linux does. Until a time server answers, files have no dates and certificates cannot be checked.
- Correct a clock that is a little off by running it slower or faster for a while, as Linux does. It jumps now, maybe back.
- Show times in the user's time zone. `ls` shows UTC.
- Egress: check the labels of the data a program sends, once there are any. It only checks the host now.
- TLS (`lib/tls`): take up earlier sessions again (tickets). Every connection does a whole handshake now.
- TLS (`lib/x509`): ask whether a certificate was revoked. Nothing does now, so one that its owner reported as stolen counts until it expires.
- Secrets: measure on a Raspberry Pi 4 whether `squire test --timing` misses something: Valgrind sees branches and addresses, but not an instruction that takes longer for some numbers. ARM promises that for multiplication only where the processor has a mode for it (DIT), and the Pi's Cortex-A72 has none.
- Ciphers (`lib/crypto`): use the processor's own AES instructions. AES-GCM takes 20 to 40 ms for 1 MiB on a PC, four times as long as ChaCha20-Poly1305, and WebAssembly has no way to reach them.
- SSH (`components/ssh`): use `lib/crypto`. It still has its ciphers and key math from Rust's crates.
- TLS (`lib/x509`): check signatures in Squire. They have no secrets, but take RSA, P-384 and Ed25519, which are still in Rust (`components/egress/certificates`).
- Drivers: match them to devices at boot. The image build wires them now.
- Services: start them when first used, instead of all at boot.
- Tell programs that the machine is about to stop, and give them a short, fixed time to save. `shutdown` and `reboot` cut them off now.
- Linear memories: put them at addresses of their own too, as garbage-collected heaps are (`kernel/src/gc_heap.rs`), so that programs from Rust and other languages need no check on each access.
- Garbage-collected heaps: there is room for 127 at once, and a program that would need one more does not start.
- Garbage-collected heaps: test in QEMU that a program whose heap is corrupted traps, and leaves the kernel running. No WebAssembly can do that to its own heap, so it was only tried by hand.
- Array accesses in Squire programs check the index twice, once for Squire's error and once for WebAssembly's. Dropping one takes a change to Cranelift, and made tight loops up to 8% faster and the lexer at most 3%.

## The network stack (`components/netstack`)

- Run between calls. The stack only works while a call waits, so what got lost is sent again, and a peer or a ping answered, only then. A program that leaves a connection with bytes still under way depends on someone else's call.
- Wake a waiting call when what it waits for is there, once the language has `until`. Now each one looks again after every frame, and at least every 100 ms (`until` in main.sq).
- Have more than 64 KiB under way on a connection (window scaling). Over a long way that limits its speed: about 0.6 MB/s at 100 ms.
- Use what the peer says it has after a gap (SACK). The stack tells peers, but only counts their repeated acknowledgements itself, so several losses at once take it longer.
- Speak IPv6.

## The shell and SSH

- Stop a program with Ctrl-C on the serial port, as over SSH. Reading the port blocks the terminal while a command runs.
- Restart the SSH server if it traps. It stays stopped now.
- Copy files from and to the apps' zones with `scp` and `sftp`. They reach only the user's and the system's.
- Keep the times and permissions of copied files (`scp -p`). The store cannot be told a time, and has no permissions.
- Compile a program that one login runs without holding up the shells of the others.
- Release versions of the SSH library, `sunset`: it is pinned to a commit that its author has not merged.

## CI

- Record in `lang/parser/seed.txt` which Rust made the seed, and make it with that one again. The check of the seed (`tools/seed.sh --verify`) fails after each new Rust until there is a new seed.
- Make the boot tests in QEMU faster: they are the slowest jobs, with the unit tests.
