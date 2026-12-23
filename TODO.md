# To do

Known limits and bugs that we want to fix later. Each is one line that says what is missing, and why it matters if that is not plain. Delete a line in the pull request that fixes it, and add one in the pull request that leaves something out. Larger plans have their own design docs.

## ext4 in Squire (`lib/ext4`)

- Write to disks with metadata checksums. `mke2fs` turns them on by default, so most disks from Linux can only be read. When reading, check them.
- Make symbolic links. They can only be read.
- Keep a folder's hash index when the folder changes. It is dropped now, so finding a name in a large folder goes through all of them.
- Handle names that are not UTF-8. One such name makes its folder unreadable.
- Read a block without copying it. Each read copies 4 KiB out of the cache, because the language cannot lend out part of a value.
- Test with disks that the Linux kernel's own driver wrote. The tests only use e2fsprogs.

## FAT in Squire (`lib/fat`)

- Use it: nothing in the system does yet. The Pi's boot partition is first, so that Squire can update its own kernel there, then USB sticks. The driver of the disk has to let a program have that partition.
- Repair a disk that a crash left out of order, or that was pulled out while something else wrote to it. Squire only reads it then, until another system has checked it.
- Rename in one step. A crash in the middle of it can leave a file with both names.
- Change part of a file, or add to its end. Files are written whole now.
- Fill the gaps in a root folder of fixed size (FAT12 and FAT16) with long names that cross a sector. It can be full too early.
- Tell more letters' small and large forms apart from different ones. Only those of Western European languages, Greek and Russian count as the same name.
- Read exFAT, which SD cards and USB sticks larger than 32 GB have.
- Say how much room is free.
- Test with disks that Windows, macOS and the Linux kernel wrote. The tests only use mtools and dosfstools.

## Partitions (`lib/disk`)

- List the partitions inside an extended one: those after the fourth of an old partition table (MBR).
- Use the second copy of a GPT when the first is damaged. It is an error now.
- Make and change partition tables. They can only be read.
- Use disks with sectors other than 512 bytes.

## The store (`system/store`)

- Read and write a part of a file. It is all or nothing now, so changing one byte of a large file saves all of it again. `sftp` needs it too, to read a file over 1 MiB out of order or change a part of it.
- Save the contents of large files without the journal. They go to the disk twice now, but nothing uses them before the last step, so only that has to be in it.
- Run components larger than 1 MiB from the disk. The shell reads them whole, because the launcher takes a component as Bytes.
- Remove versions of files that nobody wants any more. Every version stays now, and so do the contents of removed files.
- Use the processor's SHA-256 instructions, where it has them (the Raspberry Pi 4 does not). With them, 1 MiB would take less than 1 ms on x86 instead of about 7.
- Let a Folder or File lead to the same folder or file after it moved. Now it is a path, so after a move it leads to whatever has that path, or nothing.
- Check what is in a folder that moves: with a long new path, that can end up with paths too long to open (3,000 bytes) until the folder moves back.

## Language

- Bug: a frozen list put in another list can be changed there. After `let xs = [1]` and `out.push(xs)`, `out[0].push(2)` changes `xs` too.
- Let a trait's methods say what they require and ensure, which then holds for every impl. Only an impl's own `ensures` is checked now.
- Compile small functions that have contracts into their callers, as other small functions are. A call of one with a contract stays a call.
- Use contracts in `lang/parser` and the prelude, once the seed is made from a parser that knows them.
- Let a component's exports have `requires`, giving the caller an error rather than stopping the component.
- Let a function change Bytes that are lent to it. Today it has to take them with `own` and give them back.
- Allow `return` and `break` as a match arm without braces.
- Give Option and Result the usual methods, such as `map` and `ok_or`, and lists `sort_by`.
- Give Bytes `insert`. Only lists have it.
- Let a file name its own function `insert` or `push`. The names of built-in methods are taken everywhere, though `insert(x)` and `xs.insert(0, x)` cannot be confused.
- Use `first` and `use` lists over several lines in `lang/parser`, once its seed is made by a compiler that has them.
- Let `.Red` get its enum from what comes after it, as in `.Red == color`, `assert_eq(.Red, color)` or `[.Red, Color.Green]`. Today the first one has to be `Color.Red`.
- Let a line start with an operator, such as `&&`.
- Give an error for one expression with thousands of operators, such as a sum of 5,000 numbers. The parser runs out of stack and crashes.
- Add an escape for any byte in Bytes literals, such as `b"\x00"`.
- Order tuples and records with `<`, and sort by them.
- Let a trait require another, so that its default methods can use `==` on `Self`.
- Let trait methods suspend, and take or make an `Iter`.
- Give a function that takes or makes an `Iter` a resource, so a driver's Iter could be given its queue.
- Implement traits for generic types that hold a resource, such as `Box<File>`.
- Give a trait's method a resource for a type parameter of its own, such as the `U` of `trait Dup { fn dup<U>(self, x: U) -> U }`.
- Let a library use WIT interfaces that the package using it allows.
- Cancel a call to another component that is under way.
- See that a function is pure when a closure of its changes only what the function made and passes to it, as in `xs.iter().reduce(StrBuilder(), fn(b, x) { b.push(x); b })`. It counts as not pure now.
- See what a function in a global `let` does. A call of one counts as not pure now, whatever it does.
- Let `drop` count only where it can run. A function that makes a resource and gives it back counts as running its `drop`.
- Say which functions are pure outside the REPL too (`:pure NAME`), such as in `squire check --json`.
- Make reading and writing a list's items cheaper. Each time, Wasmtime works out how big the whole array is, with three checks for overflow. That needs a patch in our fork.
- Let the interpreter pass Streams between components. Only compiled ones can.
- Let a Stream between components hold any type, not only bytes, and end with any error, not only a Str or none. Records and resources need a patch to Wasmtime.
- Drop resources that a component's globals replaced while a Stream it gave away is open. They wait for the oldest such Stream to end, so a service with one endless Stream keeps them all.

## System

- Learn the time from the network on machines without a real-time clock, such as the Raspberry Pi. Files saved there have no dates.
- Show times in the user's time zone. `ls` shows UTC.
- Egress: check the labels of the data a program sends. The check has a place for them, but gets none yet.
- Drivers: match them to devices at boot. The image build wires them now.
- Services: start them when first used, instead of all at boot.
- Tell programs that the machine is about to stop, and give them a short, fixed time to save. `shutdown` and `reboot` cut them off now.

## The shell and SSH

- Stop a program with Ctrl-C on the serial port, as over SSH. Reading the port blocks the terminal while a command runs.
- Restart the SSH server if it traps. It stays stopped now.
- Copy files from and to the apps' zones with `scp` and `sftp`. They reach only the user's and the system's.
- Show when files changed over `sftp`, which the store knows.
- Keep the times and permissions of copied files (`scp -p`). The store cannot be told a time, and has no permissions.
- Compile a program that one login runs without holding up the shells of the others.
- Release versions of the SSH library, `sunset`: it is pinned to a commit that its author has not merged.
