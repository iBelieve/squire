//! Serves `test:upper/upper` to the Squire package around it
//! (`rust "crate"` in package.sqd).

wit_bindgen::generate!({ path: "../wit", world: "joined" });

struct Upper;

impl exports::test::upper::upper::Guest for Upper {
    fn upper(text: String) -> Result<String, String> {
        match text.is_empty() {
            true => Err("no text".into()),
            false => Ok(text.to_uppercase()),
        }
    }
}

export!(Upper);
