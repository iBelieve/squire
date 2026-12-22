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

- Read and write a part of a file. It is all or nothing now, so changing one byte of a large file saves all of it again.
- Save the contents of large files without the journal. They go to the disk twice now, but nothing uses them before the last step, so only that has to be in it.
- Run components larger than 1 MiB from the disk. The shell reads them whole, because the launcher takes a component as Bytes.
- Remove versions of files that nobody wants any more. Every version stays now, and so do the contents of removed files.
- Make SHA-256 (`lib/sha256`) faster. It takes about 30 ms for 1 MiB, 8 times what Rust takes.
- Give files the time they changed. The disk says 1970 for all of them.

## Language

- Bug: a frozen list put in another list can be changed there. After `let xs = [1]` and `out.push(xs)`, `out[0].push(2)` changes `xs` too.
- Let a function change Bytes that are lent to it. Today it has to take them with `own` and give them back.
- Allow `return` and `break` as a match arm without braces.
- Give Option and Result the usual methods, such as `is_err` and `is_some`, and lists `sort_by`.
- Let a resource and an enum's case have the same name in a service. An interface can have both, but no service can then provide it.
- Let a line start with an operator, such as `&&`.
- Add an escape for any byte in Bytes literals, such as `b"\x00"`.
- Order tuples and records with `<`, and sort by them.
- Let a trait require another, so that its default methods can use `==` on `Self`.
- Let trait methods suspend, and take or make an `Iter`.
- Pass resources to generic functions.
- Let a library use WIT interfaces that the package using it allows.
- Cancel a call to another component that is under way.
- Let the interpreter pass Streams between components. Only compiled ones can.
- Let a Stream between components hold any type, not only bytes, and end with any error, not only a Str or none. Records and resources need a patch to Wasmtime.
- Drop resources that a component's globals replaced while a Stream it gave away is open. They wait for the oldest such Stream to end, so a service with one endless Stream keeps them all.

## System

- Egress: check the labels of the data a program sends. The check has a place for them, but gets none yet.
- Drivers: match them to devices at boot. The image build wires them now.
- Services: start them when first used, instead of all at boot.
