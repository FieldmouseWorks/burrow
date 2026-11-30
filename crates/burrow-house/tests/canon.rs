//! I8 on this repo: every crate in `crates/` is in docs/CANON.md's crate
//! map (src/canon.rs says what counts). A crate added without a line there,
//! or a line taken out while its crate stays, fails here.

use std::fs;

use burrow_house::canon::{self, CANON};

#[test]
fn every_crate_is_in_the_canon() {
    let root = burrow_test::manifest_dir!().join("../..");
    let text = fs::read_to_string(root.join(CANON))
        .unwrap_or_else(|e| panic!("{CANON}: {e}: the crate map is where I8 is held"));
    let crates = canon::crates(&root.join("crates")).unwrap();
    assert_eq!(
        canon::unregistered(&text, &crates),
        Ok(vec![]),
        "each crate needs its line in {CANON} §1: the subsystem that owns it, and what it folds into or why it's deleted"
    );
}
