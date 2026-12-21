//! Compiles `smoke.c` against the committed header and links the library both
//! ways a native app can, as the shared library and as the static library, to
//! prove a C program can use it.
//!
//! Unix only: the Windows job builds and tests the crate but does not compile
//! C, because that needs the MSVC environment (`cl`, `link`) on the path, which
//! `cargo test` does not set up.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

/// The tests rebuild the library in the shared target directory, so they run
/// one at a time; one must not replace the library while another links it.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The C compiler, or `None` where there is none (and it does not matter).
fn c_compiler() -> Option<String> {
    let candidate = std::env::var("CC").unwrap_or_else(|_| "cc".into());
    Command::new(&candidate)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|_| candidate)
}

/// Where the library is built: the `debug` or `release` directory of the
/// target directory, matching how `cargo test` itself was built.
struct Build {
    target_dir: PathBuf,
    profile_dir: PathBuf,
    profile: String,
}

impl Build {
    fn locate() -> Self {
        // Cargo gives integration tests a scratch directory inside the target
        // directory. The test executable itself is no guide: newer Cargo
        // keeps it in a separate build directory (`target/debug/build/...`)
        // that is not the profile directory.
        let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .parent()
            .unwrap()
            .to_path_buf();
        // `cargo test` builds with the `test` profile, which inherits from
        // `dev`, or from `release` for `cargo test --release`. Both put their
        // output in `debug` and `release`.
        let (profile, dir) = if cfg!(debug_assertions) {
            ("dev", "debug")
        } else {
            ("release", "release")
        };
        let profile_dir = target_dir.join(dir);
        Self {
            target_dir,
            profile_dir,
            profile: profile.to_owned(),
        }
    }

    fn cargo(&self, subcommand: &str) -> Command {
        let mut cargo = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
        cargo
            .args([subcommand, "--package", "viewer-ffi", "--locked"])
            .arg("--target-dir")
            .arg(&self.target_dir)
            .args(["--profile", &self.profile]);
        cargo
    }

    /// `cargo test` builds only the rlib, so build the cdylib and staticlib
    /// into the same target directory and profile the test itself runs from.
    fn libraries(&self) {
        assert!(
            self.cargo("build").status().unwrap().success(),
            "cargo build failed"
        );
    }

    /// The system libraries the static library needs at link time (SQLite on
    /// Linux, frameworks on macOS), as the Rust compiler reports them.
    fn native_static_libs(&self) -> Vec<String> {
        // No colour: CI sets `CARGO_TERM_COLOR=always`, and the escape code
        // after the last flag would become part of it.
        let output = self
            .cargo("rustc")
            .args(["--color", "never"])
            .args(["--lib", "--", "--print=native-static-libs"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "cargo rustc failed:\n{stderr}");
        let flags = stderr
            .lines()
            .find_map(|line| line.split_once("native-static-libs:").map(|(_, rest)| rest))
            .unwrap_or_else(|| panic!("rustc listed no native libraries:\n{stderr}"));
        flags.split_whitespace().map(str::to_owned).collect()
    }
}

/// Compiles `smoke.c` with `link_args` and runs the program.
fn compile_and_run(cc: &str, build: &Build, name: &str, link_args: &[String]) {
    let crate_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let work = build.profile_dir.join("c_smoke");
    std::fs::create_dir_all(&work).unwrap();
    let program = work.join(name);
    let compile = Command::new(cc)
        .args(["-std=c99", "-Wall", "-Wextra", "-Werror", "-o"])
        .arg(&program)
        .arg(crate_dir.join("tests/smoke.c"))
        .arg("-I")
        .arg(crate_dir.join("include"))
        .args(link_args)
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "C compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );

    // The program keeps its camera library in a directory of its own.
    let library_dir = tempfile::tempdir().unwrap();
    let run = Command::new(&program)
        .arg(library_dir.path())
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "C smoke test failed:\n{}",
        String::from_utf8_lossy(&run.stderr)
    );
}

fn require_c_compiler() -> Option<String> {
    let cc = c_compiler();
    if cc.is_none() {
        // Locally a missing compiler is no reason to fail; in CI it would
        // hide that the test never ran.
        assert!(
            std::env::var_os("CI").is_none(),
            "no C compiler found (set CC to a single executable)"
        );
        eprintln!("skipping: no C compiler found (set CC to choose one)");
    }
    cc
}

#[test]
fn a_c_program_can_link_the_shared_library() {
    let Some(cc) = require_c_compiler() else {
        return;
    };
    let _guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let build = Build::locate();
    build.libraries();
    let link_args = [
        "-L".to_owned(),
        build.profile_dir.display().to_string(),
        "-lviewer_ffi".to_owned(),
        format!("-Wl,-rpath,{}", build.profile_dir.display()),
    ];
    compile_and_run(&cc, &build, "smoke_shared", &link_args);
}

#[test]
fn a_c_program_can_link_the_static_library() {
    let Some(cc) = require_c_compiler() else {
        return;
    };
    let _guard = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let build = Build::locate();
    build.libraries();
    // Naming the archive keeps the linker from picking the shared library that
    // sits next to it.
    let archive: &Path = &build.profile_dir.join("libviewer_ffi.a");
    assert!(archive.exists(), "{} was not built", archive.display());
    let mut link_args = vec![archive.display().to_string()];
    link_args.extend(build.native_static_libs());
    compile_and_run(&cc, &build, "smoke_static", &link_args);
}
