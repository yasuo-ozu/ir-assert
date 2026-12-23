# Known issues

Found while writing entype's zero-cost tests (`tests/zero_cost.rs`), December 2026. Checked on
2026-12-22 with ir-assert 0.1.1 from crates.io, whose source is the same as `main` at
`be581d1`, on rustc 1.88.0, 1.99.1 and 1.101.0-nightly (2026-11-01). Each repro is a test file
in a crate that depends on ir-assert 0.1.1.

| # | Issue | Status |
|---|---|---|
| 1 | A call to a function with a legacy-mangled name is not followed | Fixed |
| 2 | `no_panic` panics at a call to a function without a body | Fixed |
| 3 | With nightly cargo's new build-dir layout, the IR file is not found | Fixed |
| 4 | `assert_ir!` in a `macro_rules!` expansion fails when the features differ from the defaults | Fixed |

## 1. A call to a function with a legacy-mangled name is not followed

### Repro

```rust
use ir_assert::assert_ir;

pub trait Tr {
    fn f(x: u32) -> u32;
}
pub struct S<T>(T);
impl<T> Tr for S<T> {
    #[inline(never)]
    fn f(x: u32) -> u32 {
        x.wrapping_mul(3)
    }
}
fn g(x: u32) -> u32 {
    <S<u8> as Tr>::f(x)
}

#[test]
fn legacy_mangling() {
    assert_ir!(no_panic, g);
}
```

### Observed

- 1.88.0: the test panics with
  `function '_ZN59_$LT$audit_repro..S$LT$T$GT$$u20$as$u20$audit_repro..Tr$GT$1f17hbdabb515dbd73e83E' not found in environment IR map`.
- 1.99.1: passes. Its default is v0 mangling (`_R…`).

### Cause

LLVM IR quotes a legacy-mangled name, both where it is defined and where it is called:

```llvm
define noundef i32 @"_ZN39_$LT$m..S$LT$T$GT$$u20$as$u20$m..Tr$GT$1f17h42184d84163c0439E"(i32 noundef %x) ...
  %_0 = tail call noundef i32 @"_ZN39_$LT$m..S$LT$T$GT$$u20$as$u20$m..Tr$GT$1f17h42184d84163c0439E"(i32 noundef %x)
```

`extract_call_target` (`src/ir.rs`) strips the quotes from a call's target. `parse_ir_functions`
takes a definition's name from after `@` up to `(`, so it keeps them. The map key is then
`"_ZN…E"`, and the lookup of `_ZN…E` misses.

### Workaround

Build with v0 mangling: `RUSTFLAGS="-C symbol-mangling-version=v0"` (stable since Rust 1.59).
entype's MSRV workflow sets this.

### Suggested fix

Strip the quotes in `parse_ir_functions` too, as `extract_call_target` does.

### Resolution

`parse_ir_functions` (`src/ir.rs`) now strips the surrounding quotes from a quoted
definition name, so the map key matches the (already-unquoted) call target. Covered by
unit tests in `src/ir.rs` and the integration test `tests/legacy_mangling.rs` (which
exercises the fix directly on legacy-mangling toolchains such as the 1.71 MSRV).

## 2. `no_panic` panics at a call to a function without a body

### Repro

```rust
use ir_assert::assert_ir;

fn eq64(a: &[u32; 64], b: &[u32; 64]) -> bool {
    a == b
}

#[test]
fn function_without_a_body() {
    assert_ir!(no_panic, eq64);
}
```

### Observed

On 1.88.0 and 1.99.1 the test panics with `function 'bcmp' not found in environment IR map`. A
comparison this long is a call to `bcmp`, the C library's memory compare. In entype, a function
that frees a `Box` panics the same way at `__rust_dealloc`.

### Cause

`find_panic_chain` (`src/predicate/no_panic.rs`) follows every call that is not a known panic
function, and panics when the callee is not in the map. A function that is only declared
(`declare … @bcmp`), with no body in this IR, is never in the map. `get_ir`
(`src/predicate/combinators.rs`) panics with the same message.

So `no_panic` cannot be used on code that allocates, frees or compares memory, and the failure is
a panic inside ir-assert, not a predicate result.

### Suggested fix

Treat a callee without a body as a leaf. Either skip it, or report it as unknown, so that the
predicate fails with a message instead of panicking. Well-known ones that cannot panic could be
allowed by name: `bcmp`, `memcmp`, `memcpy`, `memmove`, `memset`, `__rust_alloc`,
`__rust_alloc_zeroed`, `__rust_realloc` and `__rust_dealloc`.

### Resolution

`find_panic_chain` (`src/predicate/no_panic.rs`) now treats a bodyless callee as a leaf
instead of panicking. The listed memory helpers and allocator shims are allowed (via
`is_known_nonpanic_external`), so `no_panic` holds for code that compares, allocates or
frees memory. Any other bodyless callee is reported as unverifiable, so the predicate
fails with a message rather than panicking inside the library. The allocator shims are
matched as substrings so both legacy (`__rust_dealloc`) and v0-mangled
(`_RNv…___rust_dealloc`) forms are recognised. Covered by unit tests in
`src/predicate/no_panic.rs` and integration tests `test_no_panic_bodyless_bcmp` /
`test_no_panic_bodyless_dealloc` in `tests/no_panic.rs`.

## 3. With nightly cargo's new build-dir layout, the IR file is not found

### Repro

Any `assert_ir!` test, run with the new layout:

```sh
CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT=true cargo +nightly test
```

### Observed

On 1.101.0-nightly (cargo 2026-10-27) the test panics with
`ir-assert: container function 'ir_assert_container_…' not found in IR.` The nested build
succeeds. It writes the IR to `<target>/ir-assert/release/build/<package>/<hash>/out/<test>-<hash>.ll`.

### Cause

`find_ll_file` (`src/build.rs`) looks only in `<ir target>/[<triple>/]release/deps/`. When no file
there starts with the crate's name, it falls back to the newest `.ll` file of any crate
(`best_any_match`). So the test reads another crate's IR, and the error names the container, not
the missing file.

### Workaround

Ask the nested cargo for the old layout. In `.cargo/config.toml`:

```toml
[env]
CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT = "false"
```

Cargo 1.88 rejects this file (``missing config key `unstable.build-dir` ``), so entype's MSRV
workflow deletes it before the tests.

### Suggested fix

Look for the file in the new layout too. Do not fall back to another crate's file: report that
the IR file was not found.

### Resolution

`find_ll_file` (`src/build.rs`) now walks the `<ir target>/[<triple>/]<profile>/` subtree
recursively and returns the newest `.ll` whose name starts with the crate's prefix, so it
finds the file in both the old (`.../deps/`) and the new (`.../build/<pkg>/<hash>/out/`)
layouts. The search stays scoped to that target-triple + profile subtree so a cross-target
build (`<triple>/release/...`) is not confused with the host build (`release/...`) — both
share the target dir because the triple gets no dir of its own. The fallback to any crate's
newest `.ll` was removed: a genuinely missing file is now reported as not found. Verified
end-to-end with `CARGO_UNSTABLE_BUILD_DIR_NEW_LAYOUT={true,false}` (host and `--target`) and
covered by unit tests in `src/build.rs`.

## 4. `assert_ir!` in a `macro_rules!` expansion fails when the features differ from the defaults

### Repro

In entype, whose default features are `alloc` and `macros`, and whose `serde` feature adds the
`serde` dependency with its derive macros:

```rust
use entype::algebra::*;
use entype::array::Array;
use ir_assert::assert_ir;

fn push(a: Array<U3, u32>) -> Array<U4, u32> {
    a.push(9)
}

macro_rules! many {
    ($($t:ident: $f:path;)*) => {$(
        #[test]
        fn $t() { assert_ir!(calls.len().eq(0), $f); }
    )*};
}
many! {
    one: push;
}

#[test]
fn direct() {
    assert_ir!(calls.len().eq(0), push);
}
```

### Observed (1.99.1)

| Command | `one` | `direct` |
|---|---|---|
| `cargo test` | passes | passes |
| `cargo test --features std` | passes | passes |
| `cargo test --features serde` | fails | passes |
| `cargo test --all-features` | fails | passes |

`one` fails with `ir-assert: container function 'ir_assert_container_9977641614447973410' not found
in IR.` The IR file holds that container as `ir_assert_container_13606234095142010113`, the same
name as in a run with the default features.

A `macro_rules!` wrapper around a function that uses only `u32` passed with `--all-features`.

### Cause

Confirmed: the nested `cargo rustc` (`build_ir_for_env` in `src/build.rs`) passes no
`--features`, so it always builds with the default features. And the container's name differs
between the two builds.

Likely, not confirmed: the name hashes the `Debug` text of the predicate's spans (`unique_hash` in
`macro/lib.rs`). Inside a macro expansion, that text includes a syntax-context number
(`#N bytes(..)`), which can change when the dependencies change, as they do with `serde`. Outside
a macro, the context is the root and the number stays the same, which is why `direct` passes.

### Workaround

Call `assert_ir!` directly, not from a `macro_rules!`. Or run these tests with the default features
only.

### Suggested fix

- Build the nested crate with the same features as the outer one.
- Name the container from the spans' file, line and column (`Span::local_file`, `line`, `column`,
  stable since Rust 1.88) instead of their `Debug` text.

### Resolution

The first (confirmed) cause is fixed: the proc-macro now discovers the outer build's active
features from rustc's `--cfg feature="..."` flags (`features_from_args` in `macro/lib.rs`)
and the nested `cargo rustc` is invoked with `--no-default-features --features <same set>`
(`build_ir_for_env` in `src/build.rs`). The two builds then share one feature set, so their
macro expansions — and the container-function name — agree. Verified with `cargo test`,
`--features serde`, and `--all-features` on the repro; covered by unit tests for the feature
parsing in `macro/lib.rs`.

The second bullet (naming the container from `Span::local_file`/`line`/`column`) is **not**
applied: those APIs are stable only since Rust 1.88, whereas this crate's MSRV is 1.71 (CI
tests 1.71). On older toolchains `proc_macro2` returns placeholder line/column values, which
would collide across call sites and regress the macro_rules case even in the default-feature
build. Since the feature fix makes the outer and nested builds identical — so the existing
span-based hash agrees between them — the documented failure is resolved without it.
