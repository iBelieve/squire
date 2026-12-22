# To do

Known limits and bugs that we want to fix later. Each is one line that says what is missing, and why it matters if that is not plain. Delete a line in the pull request that fixes it, and add one in the pull request that leaves something out. Larger plans have their own design docs.

## ext4 in Squire (`lib/ext4`)

- Replace the Rust store (`crates/store`) with a store service on top of the library, once it passes the same tests and is fast enough.
- Write to disks with metadata checksums. `mke2fs` turns them on by default, so most disks from Linux can only be read. When reading, check them.
- Move a folder into another folder. (The Rust store cannot either.)
- Rename over a name that exists, replacing it in one step.
- Make symbolic links. They can only be read.
- Keep a folder's hash index when the folder changes. It is dropped now, so finding a name in a large folder goes through all of them.
- Handle names that are not UTF-8. One such name makes its folder unreadable.
- Read a block without copying it. Each read copies 4 KiB out of the cache, because the language cannot lend out part of a value.
- Test with disks that the Linux kernel's own driver wrote. The tests only use e2fsprogs.

## Language

- Bug: a frozen list put in another list can be changed there. After `let xs = [1]` and `out.push(xs)`, `out[0].push(2)` changes `xs` too.
- Let a function change Bytes that are lent to it. Today it has to take them with `own` and give them back.
- Allow `return` and `break` as a match arm without braces.
- Let a line start with an operator, such as `&&`.
- Add an escape for any byte in Bytes literals, such as `b"\x00"`.
- Order tuples and records with `<`, and sort by them.
- Let a trait require another, so that its default methods can use `==` on `Self`.
- Let trait methods suspend, and take or make an `Iter`.
- Pass resources to generic functions.
- Pass tuples between components. A record is needed now.
- Let a library use WIT interfaces that the package using it allows.
- Cancel a call to another component that is under way.

## System

- Egress: check the labels of the data a program sends. The check has a place for them, but gets none yet.
- Drivers: match them to devices at boot. The image build wires them now.
- Services: start them when first used, instead of all at boot.

## The Raspberry Pi 4's SD card (`drivers/pi-sd-card`)

- Let Squire's partition fill the card. It has the size of the image it came in, 256 MiB.
- Use a card that is put in after the driver started. It only looks once.
- Run the card's clock at more than 25 MHz, and have the controller move the data (DMA) with the kernel in charge of the memory. The driver copies every byte now.
- Try a transfer again when it fails. A bad contact can spoil one now and then.
