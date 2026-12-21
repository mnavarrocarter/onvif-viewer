//! Checks that `include/viewer.h` is what cbindgen generates from the current
//! source, so the committed header cannot drift from the exported functions.
//!
//! To refresh the header after changing the C API, run
//! `crates/ffi/scripts/header.sh update`.

use std::fs;
use std::path::PathBuf;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn generate() -> String {
    let dir = crate_dir();
    let config = cbindgen::Config::from_file(dir.join("cbindgen.toml")).unwrap();
    let mut bytes = Vec::new();
    cbindgen::Builder::new()
        .with_config(config)
        .with_src(dir.join("src/lib.rs"))
        .generate()
        .expect("cbindgen could not generate the header")
        .write(&mut bytes);
    String::from_utf8(bytes).unwrap()
}

#[test]
fn the_committed_header_matches_the_source() {
    let path = crate_dir().join("include/viewer.h");
    let generated = generate();
    // Only the exact value "1" rewrites the header, so an empty or unrelated
    // value in the environment cannot turn the check into a no-op.
    if std::env::var("VIEWER_UPDATE_HEADER").as_deref() == Ok("1") {
        fs::write(&path, &generated).unwrap();
        return;
    }
    let committed = fs::read_to_string(&path).unwrap_or_default();
    assert!(
        committed == generated,
        "crates/ffi/include/viewer.h is out of date; run crates/ffi/scripts/header.sh update \
         and commit the result"
    );
}
