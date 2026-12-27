//! Compile-fail (UI) tests for `assert_ir!` / `debug_assert_ir!`.
//!
//! The inference-failure cases are `#[subcrate(should_error = "…")]` modules:
//! [`subcrate`] compiles each body with `rustc` and asserts a failure whose text
//! contains the substring. Matching a substring (not the full `.stderr`, as the
//! old `trybuild` setup did) keeps them stable across rustc versions.
//!
//! The `debug_assert_ir!` multi-target case only errors under
//! `-C debug-assertions=off`, which subcrate's harness can't set, so it uses a
//! direct `rustc` call; its message is our own, so it isn't version-sensitive.
//!
//! Test names start with `ui` so the `test` matrix can skip these slow cases
//! (`-- --skip ui`); `check` runs them once via `cargo test --test ui`.

// subcrate's expansion references `cfg(rust_analyzer)` with no build script to
// declare it, so silence the unknown-cfg warning. `unknown_lints` also keeps 1.71
// (where `unexpected_cfgs` isn't a known lint) quiet.
#![allow(unknown_lints, unexpected_cfgs)]

use subcrate::subcrate;

// Closure parameter with no type annotation: "type annotations needed" (E0282).
#[subcrate(::ir_assert, should_error = "type annotations needed")]
mod ui_closure_missing_arg_type {
    use ir_assert::assert_ir;
    fn check() {
        assert_ir!(basic_blocks.len().ge(1), |x| x);
    }
}

// Multi-parameter closure with no annotations: inference fails the same way.
#[subcrate(::ir_assert, should_error = "type annotations needed")]
mod ui_closure_missing_arg_types_multi {
    use ir_assert::assert_ir;
    fn check() {
        assert_ir!(basic_blocks.len().ge(1), |a, b| a + b);
    }
}

// Generic function by name without turbofish: `T` cannot be inferred (E0282).
#[subcrate(::ir_assert, should_error = "type annotations needed")]
mod ui_generic_fn_missing_type_params {
    use ir_assert::assert_ir;
    fn id<T>(x: T) -> T {
        x
    }
    fn check() {
        assert_ir!(basic_blocks.len().ge(1), id);
    }
}

// `debug_assert_ir!` with multiple targets is rejected at expansion time only
// when debug assertions are off, so compile with `-C debug-assertions=off` and
// assert the macro's own error.
#[test]
fn ui_debug_assert_ir_multi_without_debug_assertions() {
    const CASE: &str = r#"
use ir_assert::debug_assert_ir;

fn add(a: u64, b: u64) -> u64 {
    a + b
}

fn identity(x: u64) -> u64 {
    x
}

fn check() {
    debug_assert_ir!(basic_blocks.len().eq(1) & calls.len().eq(0), add, identity);
}
"#;
    const EXPECTED: &str = "does not support multiple targets when debug_assertions is disabled";

    let stderr = compile_fail_snippet(CASE);
    assert!(
        stderr.contains(EXPECTED),
        "expected the compile to fail with `{EXPECTED}`, but rustc said:\n{stderr}"
    );
}

/// Compiles `source` as a throwaway lib crate with `rustc` (debug assertions off,
/// type-check only), linking this crate's `ir_assert`, and returns stderr. Panics
/// if the compile unexpectedly succeeds or `rustc` could not run.
fn compile_fail_snippet(source: &str) -> String {
    use std::io::Write;
    use std::process::{Command, Stdio};

    // The newest `libir_assert-*` to link, plus every dir with a library artifact
    // so rustc can resolve ir_assert's deps (e.g. the `ir_assert_macro` proc-macro).
    // Cargo spreads these across `deps/` (stable) and `build/<pkg>/<hash>/out/`
    // (recent nightlies), so scan the whole profile root.
    let (ir_assert, lib_dirs) = resolve_artifacts();

    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let out_dir = std::env::temp_dir().join(format!("ir-assert-ui-{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).expect("create scratch out dir");

    let mut cmd = Command::new(&rustc);
    cmd.arg("-") // crate root from stdin
        .arg("--edition")
        .arg("2021")
        .arg("--crate-type")
        .arg("lib")
        .arg("--crate-name")
        .arg("ir_assert_ui_case")
        .arg("-Cdebug-assertions=off")
        .arg("--emit=metadata") // type-check only; the macro aborts before codegen anyway
        .arg("--out-dir")
        .arg(&out_dir);
    for dir in &lib_dirs {
        cmd.arg("-L").arg(format!("dependency={}", dir.display()));
    }
    cmd.arg("--extern")
        .arg(format!("ir_assert={}", ir_assert.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("failed to launch rustc: {e}"));

    child
        .stdin
        .take()
        .expect("rustc stdin")
        .write_all(source.as_bytes())
        .expect("send source to rustc");

    let output = child.wait_with_output().expect("run rustc");
    let _ = std::fs::remove_dir_all(&out_dir);

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        !output.status.success(),
        "expected the snippet to fail compilation, but it compiled successfully.\n{stderr}"
    );
    stderr
}

/// Returns the newest `libir_assert-*.rmeta`/`.rlib` under the profile root and
/// every directory below it that holds a linkable library artifact.
fn resolve_artifacts() -> (std::path::PathBuf, Vec<std::path::PathBuf>) {
    let exe = std::env::current_exe().expect("locate the test binary");
    let root = profile_root(&exe);

    let mut dirs = std::collections::BTreeSet::new();
    let mut ir_assert: Option<(std::time::SystemTime, bool, std::path::PathBuf)> = None;
    collect(&root, &mut dirs, &mut ir_assert, 0);

    let ir_assert = ir_assert
        .map(|(_, _, p)| p)
        .unwrap_or_else(|| panic!("no libir_assert-*.rmeta/.rlib under {}", root.display()));
    (ir_assert, dirs.into_iter().collect())
}

/// The profile root (`target/<profile>`): the parent of the nearest ancestor of
/// `exe` named `deps` or `build`, else the binary's own directory.
fn profile_root(exe: &std::path::Path) -> std::path::PathBuf {
    let mut cur = exe.parent();
    while let Some(dir) = cur {
        if matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("deps") | Some("build")
        ) {
            if let Some(parent) = dir.parent() {
                return parent.to_path_buf();
            }
        }
        cur = dir.parent();
    }
    exe.parent().map(|p| p.to_path_buf()).unwrap_or_default()
}

/// Walks `dir` (bounded depth), recording directories that contain a library
/// artifact and tracking the newest `libir_assert-*` found (preferring `.rmeta`).
fn collect(
    dir: &std::path::Path,
    dirs: &mut std::collections::BTreeSet<std::path::PathBuf>,
    ir_assert: &mut Option<(std::time::SystemTime, bool, std::path::PathBuf)>,
    depth: u32,
) {
    if depth > 8 {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect(&path, dirs, ir_assert, depth + 1);
            continue;
        }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        let is_lib = name.ends_with(".rlib")
            || name.ends_with(".rmeta")
            || name.ends_with(".so")
            || name.ends_with(".dylib")
            || name.ends_with(".dll");
        if is_lib {
            dirs.insert(dir.to_path_buf());
        }
        if name.starts_with("libir_assert-")
            && (name.ends_with(".rmeta") || name.ends_with(".rlib"))
        {
            let is_rmeta = name.ends_with(".rmeta");
            let mtime = path
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            // Prefer `.rmeta` (what `--emit=metadata` resolves against; a `.rlib`
            // may be a pipelined stub rustc rejects); else newest of the same kind.
            let better = match ir_assert {
                None => true,
                Some((t, prev_rmeta, _)) => {
                    if is_rmeta != *prev_rmeta {
                        is_rmeta
                    } else {
                        mtime > *t
                    }
                }
            };
            if better {
                *ir_assert = Some((mtime, is_rmeta, path));
            }
        }
    }
}
