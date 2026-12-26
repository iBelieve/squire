# The system's data files

What the kinds of `.sqd` file that the compiler knows by name hold (`lang/src/data.rs` has the format's rules). The schema of a data file is a record, the one its name says: `package.sqd` is read as `package.sq`'s `Package`, wherever it is. In a list's record, the field `name` is what follows the item's word: `library http`.

The schemas of `system/init.sqd` and of each service's `service.sqd` are in the package that reads them, `tools/wiring`.
