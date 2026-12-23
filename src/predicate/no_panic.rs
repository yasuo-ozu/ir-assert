use std::{collections::HashMap, fmt};

use crate::env::EnvSpec;
use crate::predicate::combinators::get_ir;
use crate::{FunctionIr, Predicate};

/// Predicate that asserts no panic-related functions are reachable from the target.
pub struct NoPanic;

fn is_panic_function(name: &str) -> bool {
    // Both Itanium and v0 mangling contain these substrings:
    // "core::panicking::*" -> contains "4core9panicking"
    // "std::panicking::*"  -> contains "3std9panicking"
    //
    // Some panic sinks can also appear as external symbols without bodies in
    // the current crate IR (for example, Option::unwrap failure paths).
    // Match those by symbol fragments as well.
    name.contains("4core9panicking")
        || name.contains("3std9panicking")
        || name.contains("unwrap_failed")
        || name.contains("expect_failed")
        || name.contains("assert_failed")
        || name.contains("slice_error_fail")
        || name.contains("panic_fmt")
        || name.contains("begin_panic")
}

/// External symbols that are only declared in the IR (no body) but are known
/// not to panic. These are runtime/libc helpers emitted by the compiler for
/// memory operations; following them is impossible (they have no body) and
/// unnecessary (they cannot panic).
fn is_known_nonpanic_external(name: &str) -> bool {
    // The allocation-error handler is NOT safe: by default it aborts, but a
    // user-defined `#[alloc_error_handler]` may panic. Never whitelist it, even
    // though its name contains the `__rust_alloc` fragment matched below.
    if name.contains("__rust_alloc_error_handler") {
        return false;
    }

    // libc memory helpers are emitted as unmangled C symbols.
    matches!(name, "bcmp" | "memcmp" | "memcpy" | "memmove" | "memset")
        // Rust's allocator shims. Under legacy mangling they appear verbatim
        // (e.g. `__rust_dealloc`); under v0 mangling they are encoded inside a
        // symbol such as `_RNvCs..._7___rustc14___rust_dealloc`, so match as a
        // substring (as `is_panic_function` does for panic sinks).
        // `__rust_alloc` also covers `__rust_alloc_zeroed`.
        || name.contains("__rust_alloc")
        || name.contains("__rust_realloc")
        || name.contains("__rust_dealloc")
}

fn find_panic_chain(
    fn_name: &str,
    functions: &HashMap<String, FunctionIr>,
    visited: &mut std::collections::HashSet<String>,
) -> Option<(Vec<String>, &'static str)> {
    if !visited.insert(fn_name.to_string()) {
        return None;
    }
    let Some(ir) = functions.get(fn_name) else {
        // The callee is only declared in this IR (no body), so it cannot be
        // followed. Treat it as a leaf instead of panicking: known-safe
        // runtime/libc helpers are accepted, anything else is reported as
        // unverifiable so the predicate fails with a message.
        if is_known_nonpanic_external(fn_name) {
            return None;
        } else {
            return Some((
                vec![fn_name.to_string()],
                "call to a function without a body; cannot verify it does not panic",
            ));
        }
    };
    for block in &ir.blocks {
        for call in &block.calls {
            if is_panic_function(call) {
                return Some((
                    vec![fn_name.to_string(), call.clone()],
                    "panic function reachable",
                ));
            }
            if let Some((mut chain, reason)) = find_panic_chain(call, functions, visited) {
                chain.insert(0, fn_name.to_string());
                return Some((chain, reason));
            }
        }
    }
    None
}

impl Predicate for NoPanic {
    fn collect_environments(&self, envs: &mut Vec<EnvSpec>) {
        envs.push(EnvSpec::release());
    }

    fn evaluate(
        &self,
        fn_name: &str,
        functions: &HashMap<String, FunctionIr>,
        _env: &EnvSpec,
    ) -> Result<(), String> {
        let mut visited = std::collections::HashSet::new();
        visited.insert(fn_name.to_string());
        let ir = get_ir(fn_name, functions);
        for block in &ir.blocks {
            for call in &block.calls {
                if is_panic_function(call) {
                    return Err(format!(
                        "no_panic: {}\n  call chain: {} → {}",
                        "panic function reachable", fn_name, call
                    ));
                }
                if let Some((chain, reason)) = find_panic_chain(call, functions, &mut visited) {
                    return Err(format!(
                        "no_panic: {}\n  call chain: {} → {}",
                        reason,
                        fn_name,
                        chain.join(" → ")
                    ));
                }
            }
        }
        Ok(())
    }
}

impl fmt::Display for NoPanic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no_panic")
    }
}

#[allow(non_upper_case_globals)]
pub const no_panic: NoPanic = NoPanic;

impl<Rhs: crate::Predicate> ::std::ops::BitAnd<Rhs> for NoPanic {
    type Output = crate::predicate::combinators::And<NoPanic, Rhs>;
    fn bitand(self, rhs: Rhs) -> Self::Output {
        crate::predicate::combinators::And(self, rhs)
    }
}

impl<Rhs: crate::Predicate> ::std::ops::BitOr<Rhs> for NoPanic {
    type Output = crate::predicate::combinators::Or<NoPanic, Rhs>;
    fn bitor(self, rhs: Rhs) -> Self::Output {
        crate::predicate::combinators::Or(self, rhs)
    }
}

impl ::std::ops::Not for NoPanic {
    type Output = crate::predicate::combinators::Not<NoPanic>;
    fn not(self) -> Self::Output {
        crate::predicate::combinators::Not(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::BasicBlockIr;
    use crate::Predicate;

    fn func(name: &str, calls: &[&str]) -> FunctionIr {
        FunctionIr {
            name: name.to_string(),
            blocks: vec![BasicBlockIr {
                calls: calls.iter().map(|s| s.to_string()).collect(),
                instructions: calls.len(),
                allocas: 0,
                branches: 0,
                phi_nodes: 0,
            }],
            raw: String::new(),
        }
    }

    fn map(fns: Vec<FunctionIr>) -> HashMap<String, FunctionIr> {
        fns.into_iter().map(|f| (f.name.clone(), f)).collect()
    }

    // Regression for issue 2: a call to a bodyless, known-safe runtime helper
    // (here `bcmp`, as emitted for a long array comparison) must not panic the
    // library; `no_panic` holds.
    #[test]
    fn known_safe_bodyless_external_passes() {
        let m = map(vec![func("eq64", &["bcmp"])]);
        assert!(NoPanic.evaluate("eq64", &m, &EnvSpec::DEFAULT).is_ok());
    }

    // The v0-mangled allocator shim emitted when a `Box` is freed.
    #[test]
    fn mangled_dealloc_bodyless_external_passes() {
        let m = map(vec![func("free_box", &["_RNvCs1_7___rustc14___rust_dealloc"])]);
        assert!(NoPanic.evaluate("free_box", &m, &EnvSpec::DEFAULT).is_ok());
    }

    // An unknown bodyless callee cannot be verified: the predicate must fail with
    // a message rather than panicking inside the library.
    #[test]
    fn unknown_bodyless_callee_is_reported_not_panicked() {
        let m = map(vec![func("f", &["mystery_extern"])]);
        let r = NoPanic.evaluate("f", &m, &EnvSpec::DEFAULT);
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("without a body"));
    }

    // A real panic reachable through a call chain is still detected.
    #[test]
    fn reachable_panic_still_detected() {
        let m = map(vec![
            func("f", &["g"]),
            func("g", &["_ZN4core9panicking5panic17habcE"]),
        ]);
        assert!(NoPanic.evaluate("f", &m, &EnvSpec::DEFAULT).is_err());
    }

    #[test]
    fn whitelist_covers_memory_helpers_and_allocator_shims() {
        for name in ["bcmp", "memcmp", "memcpy", "memmove", "memset"] {
            assert!(is_known_nonpanic_external(name), "{name}");
        }
        assert!(is_known_nonpanic_external("__rust_alloc"));
        assert!(is_known_nonpanic_external("__rust_alloc_zeroed"));
        assert!(is_known_nonpanic_external("__rust_realloc"));
        assert!(is_known_nonpanic_external("__rust_dealloc"));
        assert!(is_known_nonpanic_external(
            "_RNvCs1_7___rustc14___rust_dealloc"
        ));
        assert!(!is_known_nonpanic_external("my_function"));
        // The allocation-error handler must not be whitelisted even though its
        // name contains the `__rust_alloc` fragment: a custom handler may panic.
        assert!(!is_known_nonpanic_external("__rust_alloc_error_handler"));
    }
}
