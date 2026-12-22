# To do

Known limits and bugs that we want to fix later. Each is one line that says what is missing, and why it matters if that is not plain. Delete a line in the pull request that fixes it, and add one in the pull request that leaves something out. Larger plans have their own design docs.

## ext4 in Squire (`lib/ext4`)

- Write to disks with metadata checksums. `mke2fs` turns them on by default, so most disks from Linux can only be read. When reading, check them.
- Move a folder into another folder.
- Rename over a name that exists, replacing it in one step.
- Make symbolic links. They can only be read.
- Keep a folder's hash index when the folder changes. It is dropped now, so finding a name in a large folder goes through all of them.
- Handle names that are not UTF-8. One such name makes its folder unreadable.
- Read a block without copying it. Each read copies 4 KiB out of the cache, because the language cannot lend out part of a value.
- Test with disks that the Linux kernel's own driver wrote. The tests only use e2fsprogs.

## The store (`system/store`)

- Files larger than 1 MiB, the most that Bytes can hold. Reading and writing them as streams would do it.
- Remove versions of files that nobody wants any more. Every version stays now, and so do the contents of removed files.
- Make SHA-256 (`lib/sha256`) faster. It takes about 30 ms for 1 MiB, 8 times what Rust takes.
- Give files the time they changed. The disk says 1970 for all of them.

## SQLite in Squire (`lib/sqlite`)

- Write to databases, with transactions and SQLite's own journal. It can only read them.
- Read a database that has a journal next to it. It is refused, even when what is in the journal no longer counts.
- Query more than one table: joins, subqueries, `WITH`, `UNION`, and `GROUP BY` with `HAVING`.
- Use indexes, and read only a range for `rowid > 5`. Only `rowid = 5` avoids going through the whole table.
- Go through a table faster. 100,000 rows take about 55 ms to count and 115 ms to filter and add up, roughly 25 times what SQLite takes.
- Views, virtual tables, and tables with generated columns.
- The functions for dates, JSON and windows, and `printf` and `random`.
- Text in UTF-16. Such databases are refused.
- Read a value larger than 1 MiB, the most that Bytes can hold.
- Allow expressions of 1000 levels, as SQLite does. It is 200 now.
- Text that is not UTF-8, which SQLite lets through. It gives an error, because the language's Str cannot hold it.
- Check it with SQLite's public sqllogictest files. The tests make up their own queries now.

## Language

- Bug: a frozen list put in another list can be changed there. After `let xs = [1]` and `out.push(xs)`, `out[0].push(2)` changes `xs` too.
- Let a function change Bytes that are lent to it. Today it has to take them with `own` and give them back.
- Allow `return` and `break` as a match arm without braces.
- Give Option and Result the usual methods, such as `is_err` and `is_some`, and lists `sort_by`.
- Let `.Red` get its enum from what comes after it, as in `.Red == color`, `assert_eq(.Red, color)` or `[.Red, Color.Green]`. Today the first one has to be `Color.Red`.
- Let a line start with an operator, such as `&&`.
- Add an escape for any byte in Bytes literals, such as `b"\x00"`.
- Make a Float of its 8 bytes. `lib/sqlite` works it out with arithmetic.
- Order tuples and records with `<`, and sort by them.
- Let a trait require another, so that its default methods can use `==` on `Self`.
- Let trait methods suspend, and take or make an `Iter`.
- Give a function that takes or makes an `Iter` a resource, so a driver's Iter could be given its queue.
- Implement traits for generic types that hold a resource, such as `Box<File>`.
- Give a trait's method a resource for a type parameter of its own, such as the `U` of `trait Dup { fn dup<U>(self, x: U) -> U }`.
- Let a library use WIT interfaces that the package using it allows.
- Cancel a call to another component that is under way.

## System

- Egress: check the labels of the data a program sends. The check has a place for them, but gets none yet.
- Drivers: match them to devices at boot. The image build wires them now.
- Services: start them when first used, instead of all at boot.
- Tell programs that the machine is about to stop, and give them a short, fixed time to save. `shutdown` and `reboot` cut them off now.

## The shell and SSH

- Stop a program with Ctrl-C on the serial port, as over SSH. Reading the port blocks the terminal while a command runs.
- Restart the SSH server if it traps. It stays stopped now.
- Copy files from and to the apps' zones with `scp` and `sftp`. They reach only the user's and the system's.
- Keep the times and permissions of copied files (`scp -p`). The store has neither.
- Compile a program that one login runs without holding up the shells of the others.
- Release versions of the SSH library, `sunset`: it is pinned to a commit that its author has not merged.
