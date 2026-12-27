//! Issue 1: a call to a function with a legacy-mangled name must be followed.
//!
//! LLVM IR quotes a legacy-mangled name both at its definition and at its call
//! sites (e.g. `@"_ZN..S..as..Tr..1f..E"`). The call target's quotes were
//! stripped but the definition's were not, so the map key did not match the
//! lookup and the call could not be followed.
//!
//! On toolchains that default to legacy mangling (such as the MSRV, 1.71) this
//! exercises the fix directly. On v0-mangling toolchains the names are unquoted,
//! so the test still passes — it is a regression guard either way.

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
fn legacy_mangled_call_is_followed() {
    // `g` calls the trait method (a legacy-mangled, quoted symbol); the method
    // only multiplies, so no panic is reachable through it.
    assert_ir!(no_panic, g);
}
