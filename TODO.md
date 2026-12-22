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

## Raspberry Pi

- Ethernet: receive multicast. The controller drops it now, which IPv6 and finding machines by name (mDNS) need.
- The log over the network: say who may read it and restart the machine. With `log-to-network` and `restart-from-network`, anyone on the same network can.
- Keep the end of the log over a restart. After a crash or a hang it is lost, unless `tools/pi-log.py` was running.
- SD card: let Squire's partition fill the card. It has the size of the image it came in, 256 MiB.
- SD card: use a card that is put in after the driver started. It only looks once.
- SD card: run the card's clock at more than 25 MHz, and have the controller move the data (DMA) with the kernel in charge of the memory. The driver copies every byte now.
- Keep what is typed on a USB keyboard while the shell waits for the card. The keyboard's driver only listens when it is asked, so keys typed right after a `write` can get lost.
- SD card: try a transfer again when it fails. A bad contact can spoil one now and then.
