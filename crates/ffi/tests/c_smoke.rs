//! Compiles `smoke.c` against the committed header and links the cdylib, to
//! prove a C program can use the library. Unix only for now; the macOS and
//! Windows CI jobs come with the build jobs for those platforms.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

fn c_compiler() -> Option<String> {
    let candidate = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    Command::new(&candidate)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|_| candidate)
}

#[test]
fn a_c_program_can_link_and_call_the_library() {
    let Some(cc) = c_compiler() else {
        // Locally a missing compiler is no reason to fail; in CI it would
        // hide that the test never ran.
        assert!(
            std::env::var_os("CI").is_none(),
            "no C compiler found (set CC to a single executable)"
        );
        eprintln!("skipping: no C compiler found (set CC to choose one)");
        return;
    };
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // `cargo test` builds only the rlib, so build the cdylib into the same
    // target directory and profile the test itself runs from.
    let exe = std::env::current_exe().unwrap();
    let profile_dir = exe.parent().unwrap().parent().unwrap().to_path_buf();
    let target_dir = profile_dir.parent().unwrap();
    let mut build = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    build
        .args([
            "build",
            "--package",
            "viewer-ffi",
            "--locked",
            "--target-dir",
        ])
        .arg(target_dir);
    // The profile directory is named after the profile, except that `dev`
    // builds go to `debug`.
    let profile = match profile_dir.file_name().and_then(|name| name.to_str()) {
        Some("debug") | None => "dev",
        Some(name) => name,
    };
    build.args(["--profile", profile]);
    assert!(build.status().unwrap().success(), "cargo build failed");

    let work = profile_dir.join("c_smoke");
    std::fs::create_dir_all(&work).unwrap();
    let program = work.join("smoke");
    let compile = Command::new(cc)
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-o"])
        .arg(&program)
        .arg(crate_dir.join("tests/smoke.c"))
        .arg("-I")
        .arg(crate_dir.join("include"))
        .arg("-L")
        .arg(&profile_dir)
        .arg("-lviewer_ffi")
        .arg(format!("-Wl,-rpath,{}", profile_dir.display()))
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "C compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    let run = Command::new(&program).output().unwrap();
    assert!(
        run.status.success(),
        "C smoke test failed:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
}
