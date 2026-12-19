# Squire test programs

Each `.sq` file here holds test programs, separated by lines of `---`.
`cargo test -p lang` runs every one through the interpreter and through
the compiler (as WebAssembly, in Wasmtime): both must print what the
`.out` file beside it says, and stop with the same error, if any (its last
line, `error: ...`).

The programs together must also cover the language: every form of syntax,
every integer type's literals, and every operator, built-in, index, loop
and integer pattern with every kind of value the type checker lets it
take. `programs_cover_the_language` lists what none of them uses yet.
So a feature added to the interpreter and not the compiler (or the other
way around) fails the tests until both have it.

After changing a program, or what the language prints, write the new
expected output with

    SQUIRE_BLESS=1 cargo test -p lang programs_run

and read the diff of the `.out` files: they are what the interpreter
printed.
