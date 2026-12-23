use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::env::{EnvSpec, OptLevel};
use crate::ir::{parse_ir_functions, FunctionIr};

/// Compute a unique target-dir for a given environment.
///
/// Target triples are already isolated by cargo into `<triple>/release/deps/`
/// subdirectories, so only `rustc` and `opt_level` need additional separation.
///
/// Examples (given base `/tmp/ir-assert-target`):
///   - default env          → `/tmp/ir-assert-target`
///   - opt_level("2")       → `/tmp/ir-assert-target-opt2`
///   - rustc("1.86")        → `/tmp/ir-assert-target-rustc_1.86`
///   - rustc("1.86")+opt(2) → `/tmp/ir-assert-target-rustc_1.86-opt2`
fn env_target_dir(base: &Path, env: &EnvSpec) -> PathBuf {
    let mut suffix = String::new();
    if let Some(version) = env.rustc {
        suffix.push_str(&format!("-rustc_{}", version));
    }
    match &env.opt_level {
        OptLevel::None | OptLevel::Release => {}
        OptLevel::Debug => suffix.push_str("-debug"),
        OptLevel::OptLevel(level) => suffix.push_str(&format!("-opt{}", level)),
    }
    if suffix.is_empty() {
        base.to_path_buf()
    } else {
        let mut s = base.as_os_str().to_os_string();
        s.push(&suffix);
        PathBuf::from(s)
    }
}

/// Cache key: (manifest_dir, crate_name, is_test, env).
type CacheKey = (String, String, bool, EnvSpec);

type BuildCache = std::sync::Mutex<HashMap<CacheKey, Result<Vec<FunctionIr>, String>>>;

/// Process-global IR cache.
///
/// The Mutex serialises concurrent builds (only one thread compiles at a time)
/// and protects the cache.  When the result for an env is already present, the
/// compiler is not re-invoked — even when a second `assert_ir!` call in the same
/// test binary requests the same (crate, env) combination.
pub(crate) static BUILD_LOCK: std::sync::OnceLock<BuildCache> = std::sync::OnceLock::new();

/// Shared build parameters that are constant for one `assert_ir!` invocation.
pub(crate) struct BuildContext<'a> {
    pub cargo: &'a str,
    pub rustup: &'a str,
    pub manifest_dir: &'a str,
    pub crate_name: &'a str,
    pub is_test: bool,
    /// The cargo features active in the outer build, discovered by the proc-macro
    /// from rustc's `--cfg feature="..."` flags. The nested IR build is given the
    /// same set so its IR (and container-function name) matches the outer build.
    pub features: &'a [&'a str],
}

/// Check if a rustc toolchain is available via cargo.
/// Uses "cargo" from PATH (the rustup proxy) since `+version` syntax
/// is handled by the proxy, not the toolchain-specific binary.
fn check_toolchain_available(rustup: &str, version: &str) -> bool {
    Command::new(rustup)
        .args(["run", version, "cargo"])
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Assemble (but do not run) the `cargo rustc` command that regenerates the IR
/// for `env`. Kept separate from `build_ir_for_env` so the argument and
/// environment assembly can be unit-tested. The only side effect is creating the
/// Windows no-op linker script under `ir_target_dir`.
fn build_cargo_command(ctx: &BuildContext<'_>, env: &EnvSpec, ir_target_dir: &Path) -> Command {
    // Use "cargo" from PATH (rustup proxy) for non-default toolchains
    // since `+version` syntax requires the proxy, not the toolchain binary.
    // Use `$CARGO` for the default toolchain for exact compatibility.
    let mut cmd = if let Some(rustc) = &env.rustc {
        let mut c = Command::new(ctx.rustup);
        c.args(["run", rustc, "cargo"]);
        c
    } else {
        Command::new(ctx.cargo)
    };

    // A pinned toolchain is launched via `rustup run <version> cargo`, which may
    // resolve to a *stable* cargo. Unstable cargo settings meant for the outer
    // (possibly nightly) build must not leak into it — e.g. with
    // `CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT` inherited from the environment a
    // stable cargo aborts the `--target-dir` build with
    // `error: missing config key `unstable.build-dir``. ir-assert locates the
    // generated `.ll` under whichever layout the nested build happens to use
    // (see `find_ll_file`), so the nested build never needs these flags. Strip
    // every `CARGO_UNSTABLE_*` for a pinned toolchain; the default-toolchain
    // build (same channel as the outer build) keeps them, so a nightly outer
    // build still exercises the new layout.
    if env.rustc.is_some() {
        for key in std::env::vars_os().map(|(k, _)| k) {
            if key.to_str().is_some_and(|k| k.starts_with("CARGO_UNSTABLE_")) {
                cmd.env_remove(&key);
            }
        }
    }

    cmd.arg("rustc");
    cmd.args(["--manifest-path", &format!("{}/Cargo.toml", ctx.manifest_dir)]);
    if ctx.is_test {
        cmd.args(["--test", ctx.crate_name]);
    } else {
        cmd.arg("--lib");
    }

    // Reproduce the outer build's exact feature set. We disable defaults and list
    // every active feature explicitly so the resolved set matches regardless of
    // whether the outer build used default features or `--no-default-features`.
    // Without this the nested build always used the default features, which could
    // change macro expansions (and therefore the container-function name) when the
    // outer build was run with a different feature set.
    cmd.arg("--no-default-features");
    if !ctx.features.is_empty() {
        cmd.args(["--features", &ctx.features.join(",")]);
    }

    let is_debug = matches!(env.opt_level, OptLevel::Debug);
    if !is_debug {
        cmd.arg("--release");
    }
    if let Some(target) = env.target {
        cmd.args(["--target", target]);
    }
    cmd.args(["--target-dir", ir_target_dir.to_str().unwrap()]);
    if let OptLevel::OptLevel(level) = &env.opt_level {
        cmd.args(["--config", &format!("profile.release.opt-level={}", level)]);
    }
    cmd.arg("--");
    cmd.arg("--emit=llvm-ir");
    cmd.args(["-C", "strip=debuginfo", "-C", "codegen-units=1"]);

    // Use a no-op linker: we only need the .ll file, not a linked binary.
    // cargo always adds --emit=link which triggers linking; suppress it by
    // replacing the linker with a command that immediately returns success.
    if cfg!(windows) {
        let noop_linker = ir_target_dir.join("noop_linker.bat");
        if !noop_linker.exists() {
            let _ = std::fs::create_dir_all(ir_target_dir);
            let _ = std::fs::write(&noop_linker, "@exit /b 0\r\n");
        }
        cmd.arg("-C");
        cmd.arg(format!("linker={}", noop_linker.display()));
    } else {
        cmd.args(["-C", "linker=true"]);
    }

    // Signal to the proc-macro that this is an internal IR-generation invocation so that
    // debug_assert_ir! with multiple targets does not abort during this sub-compilation.
    cmd.env("IR_ASSERT_IR_GEN", "1");

    // In wasm32-unknown-unknown, inline assembly is unstable
    cmd.env("RUSTC_BOOTSTRAP", "1");
    cmd.arg("-Zcrate-attr=feature(asm_experimental_arch)");

    cmd
}

/// Build IR for a specific environment using `cargo rustc`.
pub(crate) fn build_ir_for_env(
    ctx: &BuildContext<'_>,
    env: &EnvSpec,
    ir_target_dir: &Path,
) -> Result<(), String> {
    if let Some(version) = env.rustc {
        if !check_toolchain_available(ctx.rustup, version) {
            return Err(format!("toolchain {} is not available", version));
        }
    }

    // Assemble the nested `cargo rustc` invocation. Extracted into
    // `build_cargo_command` so the argument/environment assembly is unit-testable
    // without executing cargo.
    let mut cmd = build_cargo_command(ctx, env, ir_target_dir);

    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let output = cmd
        .output()
        .map_err(|e| format!("cannot execute cargo: {}", e))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "build for {} failed with status: {}\n{}",
            env, output.status, stderr
        ));
    }

    Ok(())
}

/// Find the `.ll` file produced by `cargo rustc`.
///
/// The search is scoped to the `<ir_target_dir>/[<triple>/]<profile>/` subtree —
/// the same target-triple and profile the build used — and that subtree is walked
/// recursively. Scoping keeps a cross-target build (`<triple>/release/...`) from
/// being confused with the host build (`release/...`), which share `ir_target_dir`
/// because the triple does not get its own target dir. Walking the subtree (rather
/// than looking only in `deps/`) covers both the old layout (`.../deps/`) and
/// cargo's new build-dir layout (`.../build/<pkg>/<hash>/out/`).
///
/// Returns the most recently modified file whose name starts with the crate's
/// prefix. Only prefix matches are considered: we never fall back to another
/// crate's file, so a genuinely missing file is reported as not found rather than
/// silently reading unrelated IR.
///
/// Limitation: the search assumes the build directory lives under
/// `ir_target_dir`. If cargo's build directory is relocated away from the target
/// directory (e.g. `build.build-dir` / `CARGO_BUILD_BUILD_DIR`), the emitted
/// `.ll` lands outside this subtree and is not found.
fn find_ll_file(
    ir_target_dir: &Path,
    crate_name: &str,
    target: Option<&str>,
    is_debug: bool,
) -> Option<PathBuf> {
    let profile_dir = if is_debug { "debug" } else { "release" };
    let root = if let Some(triple) = target {
        ir_target_dir.join(triple).join(profile_dir)
    } else {
        ir_target_dir.join(profile_dir)
    };
    // TODO: use exe name instead of crate name to make prefix.
    let prefix = format!("{}-", crate_name.replace('-', "_"));
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    collect_ll_files(&root, &prefix, 0, &mut best);
    best.map(|(path, _)| path)
}

/// Recursively collect the newest `.ll` file whose name starts with `prefix`.
fn collect_ll_files(
    dir: &Path,
    prefix: &str,
    depth: usize,
    best: &mut Option<(PathBuf, std::time::SystemTime)>,
) {
    // Bound the recursion to guard against unexpectedly deep trees or symlink loops.
    const MAX_DEPTH: usize = 16;
    if depth > MAX_DEPTH {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(ft) => ft,
            Err(_) => continue,
        };
        if file_type.is_dir() {
            collect_ll_files(&path, prefix, depth + 1, best);
        } else if path.extension().and_then(|e| e.to_str()) == Some("ll") {
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                if name.starts_with(prefix) {
                    let mtime = entry
                        .metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().map_or(true, |(_, t)| mtime > *t) {
                        *best = Some((path, mtime));
                    }
                }
            }
        }
    }
}

/// Load and parse an IR file. Returns parsed functions.
pub(crate) fn load_ir(path: &Path, _allow_debug: bool) -> Option<Vec<FunctionIr>> {
    if !path.exists() {
        return None;
    }
    let content =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("Cannot read file: {}", e));

    let functions = parse_ir_functions(&content);
    Some(functions)
}

/// Find function references within a container function's IR.
/// The container uses inline asm with `ptrtoint (ptr @symbol to i64)` patterns
/// to reference the target functions. We extract all `@symbol` references from
/// the container's IR body, excluding the function definition line itself.
pub(crate) fn find_referenced_functions(container: &FunctionIr) -> Vec<String> {
    let mut refs = Vec::new();
    let mut first_line = true;
    for line in container.raw.lines() {
        // Skip the `define ... @container_name(...) {` line
        if first_line {
            first_line = false;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        // Skip the closing brace
        if trimmed == "}" {
            continue;
        }
        // Look for all @symbol references in any instruction
        for (i, _) in trimmed.match_indices('@') {
            let after_at = &trimmed[i + 1..];
            // Handle quoted names: @"..."
            let name = if let Some(stripped) = after_at.strip_prefix('"') {
                if let Some(end) = stripped.find('"') {
                    &stripped[..end]
                } else {
                    continue;
                }
            } else {
                // Unquoted: ends at ( or space or , or ) or end
                let end = after_at
                    .find(['(', ' ', ',', ')', '\n'])
                    .unwrap_or(after_at.len());
                &after_at[..end]
            };
            if !name.is_empty()
                && !name.starts_with("llvm.")
                && !name.starts_with("ir_assert_container_")
            {
                refs.push(name.to_string());
            }
        }
    }
    refs
}

/// Load IR for all environments, using `cache` to skip already-built envs.
///
/// Returns `Ok` with the per-env function map when every requested environment
/// built successfully, or `Err` with per-env error strings otherwise.
pub(crate) fn load_all_envs(
    ctx: &BuildContext<'_>,
    envs: &[EnvSpec],
    ir_target_dir: &Path,
    cache: &mut HashMap<CacheKey, Result<Vec<FunctionIr>, String>>,
) -> Result<HashMap<EnvSpec, Vec<FunctionIr>>, HashMap<EnvSpec, String>> {
    let mut result = HashMap::new();
    let mut errors = HashMap::new();

    for env in envs {
        let key: CacheKey = (
            ctx.manifest_dir.to_owned(),
            ctx.crate_name.to_owned(),
            ctx.is_test,
            env.clone(),
        );

        // Build only if not already cached (hit or error).
        if !cache.contains_key(&key) {
            let target_dir = env_target_dir(ir_target_dir, env);
            let entry = build_ir_for_env(ctx, env, &target_dir)
            .and_then(|()| {
                let is_debug = matches!(env.opt_level, OptLevel::Debug);
                find_ll_file(&target_dir, ctx.crate_name, env.target, is_debug)
                    .and_then(|ll_path| load_ir(&ll_path, is_debug))
                    .ok_or_else(|| "IR file not found after build".to_string())
            });
            cache.insert(key.clone(), entry);
        }

        match cache[&key].clone() {
            Ok(funcs) => {
                result.insert(env.clone(), funcs);
            }
            Err(e) => {
                errors.insert(env.clone(), e);
            }
        }
    }

    if !errors.is_empty() {
        Err(errors)
    } else {
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::{build_cargo_command, find_ll_file, BuildContext};
    use crate::env::EnvSpec;
    use std::path::{Path, PathBuf};

    fn ctx_with<'a>(features: &'a [&'a str]) -> BuildContext<'a> {
        BuildContext {
            cargo: "cargo",
            rustup: "rustup",
            manifest_dir: "/workspace/demo",
            crate_name: "demo",
            is_test: true,
            features,
        }
    }

    fn args_of(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    // Issue 4: the nested build must reproduce the outer build's exact feature
    // set, so it disables defaults and lists every active feature explicitly.
    #[test]
    fn nested_build_reproduces_feature_set() {
        let ctx = ctx_with(&["alloc", "serde"]);
        let cmd = build_cargo_command(&ctx, &EnvSpec::DEFAULT, Path::new("/tmp/ir"));
        let args = args_of(&cmd);
        assert!(
            args.iter().any(|a| a == "--no-default-features"),
            "{args:?}"
        );
        let i = args
            .iter()
            .position(|a| a == "--features")
            .expect("--features present");
        assert_eq!(args[i + 1], "alloc,serde");
    }

    #[test]
    fn nested_build_without_features_omits_features_flag() {
        let ctx = ctx_with(&[]);
        let cmd = build_cargo_command(&ctx, &EnvSpec::DEFAULT, Path::new("/tmp/ir"));
        let args = args_of(&cmd);
        assert!(args.iter().any(|a| a == "--no-default-features"));
        assert!(!args.iter().any(|a| a == "--features"), "{args:?}");
    }

    // Issue 3 fallout: a pinned (possibly stable) toolchain must not inherit the
    // outer build's unstable cargo flags, which a stable cargo rejects. The
    // default-toolchain build (same channel as the outer build) must keep them.
    #[test]
    fn pinned_toolchain_strips_unstable_cargo_env() {
        let key = "CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT";
        std::env::set_var(key, "true");

        let ctx = ctx_with(&[]);
        let pinned = build_cargo_command(&ctx, &EnvSpec::rustc("1.80"), Path::new("/tmp/ir"));
        let stripped = pinned
            .get_envs()
            .any(|(k, v)| k == std::ffi::OsStr::new(key) && v.is_none());
        assert!(stripped, "pinned build should clear {key}");

        let default = build_cargo_command(&ctx, &EnvSpec::DEFAULT, Path::new("/tmp/ir"));
        let touched = default
            .get_envs()
            .any(|(k, _)| k == std::ffi::OsStr::new(key));
        assert!(!touched, "default build should not touch {key}");

        std::env::remove_var(key);
    }

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ir-assert-test-{}-{}-{}", tag, std::process::id(), nanos));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "; ir\n").unwrap();
    }

    // Regression for issue 3: the IR file must be found in cargo's new build-dir
    // layout (under `<profile>/build/<pkg>/<hash>/out/`), not only the old
    // `<profile>/deps/` location.
    #[test]
    fn finds_ll_in_new_build_dir_layout() {
        let root = temp_root("new");
        let ll = root.join("release/build/demo/abcdef/out/demo_test-1234.ll");
        touch(&ll);
        assert_eq!(find_ll_file(&root, "demo_test", None, false), Some(ll));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finds_ll_in_old_deps_layout() {
        let root = temp_root("old");
        let ll = root.join("release/deps/demo_test-1234.ll");
        touch(&ll);
        assert_eq!(find_ll_file(&root, "demo_test", None, false), Some(ll));
        let _ = std::fs::remove_dir_all(&root);
    }

    // The crate name is normalised (`-` → `_`) when forming the prefix.
    #[test]
    fn matches_crate_name_with_dashes() {
        let root = temp_root("dash");
        let ll = root.join("release/deps/my_crate-9.ll");
        touch(&ll);
        assert_eq!(find_ll_file(&root, "my-crate", None, false), Some(ll));
        let _ = std::fs::remove_dir_all(&root);
    }

    // Regression for issue 3: never fall back to another crate's IR file. A
    // missing file for this crate must be reported as not found.
    #[test]
    fn does_not_fall_back_to_another_crate() {
        let root = temp_root("fallback");
        touch(&root.join("release/deps/other_crate-1.ll"));
        assert_eq!(find_ll_file(&root, "demo_test", None, false), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    // A `target(...)` env and the host env share `ir_target_dir` (the triple does
    // not get its own target dir), so the search must stay scoped to the right
    // `<triple>/<profile>/` subtree. Here the cross-target file is newer, yet the
    // host lookup must not pick it up, and vice versa.
    #[test]
    fn isolates_host_from_cross_target_subtree() {
        let root = temp_root("triple");
        let host = root.join("release/deps/demo_test-1.ll");
        let wasm = root.join("wasm32-unknown-unknown/release/deps/demo_test-2.ll");
        touch(&host);
        touch(&wasm);
        assert_eq!(find_ll_file(&root, "demo_test", None, false), Some(host));
        assert_eq!(
            find_ll_file(&root, "demo_test", Some("wasm32-unknown-unknown"), false),
            Some(wasm)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // The debug profile is searched under `debug/`, not `release/`.
    #[test]
    fn respects_debug_profile() {
        let root = temp_root("debug");
        let dbg = root.join("debug/deps/demo_test-1.ll");
        touch(&dbg);
        touch(&root.join("release/deps/demo_test-2.ll"));
        assert_eq!(find_ll_file(&root, "demo_test", None, true), Some(dbg));
        let _ = std::fs::remove_dir_all(&root);
    }
}
