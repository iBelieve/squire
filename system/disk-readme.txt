This is Squire's disk: an ext4 file system with Squire's store on it.

You are in the user's zone. Try:
  ls apps                  the components on the disk
  run apps/hello.wasm      compile one and run it, without rebooting
  spawn apps/spinner.wasm  run one in the background; ps; stop spinner
  cat fib.sq               a program in the Squire language
  squire build fib.sq      compile it to a component; then run fib.wasm
  write note.txt hello     save a file; write it again for a new version
  versions note.txt        its versions; revert note.txt 1
  rm note.txt              deleted lists it; restore note.txt
