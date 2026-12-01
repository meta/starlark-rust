/*
 * Copyright 2018 The Starlark in Rust Authors.
 * Copyright (c) Facebook, Inc. and its affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::cmp::Ordering;
use std::convert::Infallible;
use std::fmt;
use std::fmt::Display;
use std::fmt::Write;
use std::hash::Hasher;

use allocative::Allocative;
use dupe::Dupe;
use either::Either;
use serde::Serialize;
use starlark_derive::StarlarkPagable;
use starlark_derive::starlark_value;
use starlark_map::StarlarkHashValue;

use crate as starlark;
use crate::any::ProvidesStaticType;
use crate::collections::StarlarkHasher;
use crate::private::Private;
use crate::typing::OperatorSignature;
use crate::typing::TypingBinOp;
use crate::values::AllocFrozenValue;
use crate::values::AllocValue;
use crate::values::FrozenHeap;
use crate::values::Heap;
use crate::values::StarlarkValue;
use crate::values::UnpackValue;
use crate::values::Value;
use crate::values::ValueError;
use crate::values::ValueOf;
use crate::values::ValueTyped;
use crate::values::string::repr::string_repr;
use crate::values::types::num::typecheck::NumTy;
use crate::values::types::num::typecheck::num_bin_op_signatures;
use crate::values::types::num::value::NumRef;

const WRITE_PRECISION: usize = 6;

/// `write_compact` uses scientific notation for a float whose decimal exponent is at least
/// `WRITE_PRECISION`, that is, for one at least this large. `10^6` is exactly a float.
const COMPACT_SCIENTIFIC_FROM: f64 = 1e6;
/// `write_compact` also uses scientific notation for a float whose decimal exponent is at most
/// `-WRITE_PRECISION`, that is, for one below `10^-5`. The float nearest to `10^-5` is above it,
/// so the floats below this constant are exactly the floats below `10^-5`.
const COMPACT_SCIENTIFIC_BELOW: f64 = 1e-5;

fn write_non_finite<W: fmt::Write>(output: &mut W, f: f64) -> fmt::Result {
    debug_assert!(f.is_nan() || f.is_infinite());
    if f.is_nan() {
        write!(output, "nan")
    } else {
        write!(
            output,
            "{}inf",
            if f.is_sign_positive() { "+" } else { "-" }
        )
    }
}

pub(crate) fn write_decimal<W: fmt::Write>(output: &mut W, f: f64) -> fmt::Result {
    if !f.is_finite() {
        write_non_finite(output, f)
    } else {
        write!(output, "{f:.WRITE_PRECISION$}")
    }
}

pub(crate) fn write_scientific<W: fmt::Write>(
    output: &mut W,
    f: f64,
    exponent_char: char,
    strip_trailing_zeros: bool,
) -> fmt::Result {
    if !f.is_finite() {
        write_non_finite(output, f)
    } else {
        // Rust's own formatting rounds the exact value of the float correctly (ties to even) and
        // does not call the platform's `log10` or `pow`, so the digits are the same everywhere.
        // It writes `d.dddddde<exponent>`, e.g. `1.234568e6`; the exponent needs the `+06` form.
        let rust = format!("{:.WRITE_PRECISION$e}", f.abs());
        let (mantissa, exponent) = rust.split_once('e').expect("`{:e}` always has an exponent");
        let exponent: i32 = exponent.parse().expect("`{:e}` writes a decimal exponent");
        let mantissa = if strip_trailing_zeros {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };

        // start with "-" for a negative number
        if f.is_sign_negative() {
            output.write_char('-')?
        }

        output.write_str(mantissa)?;

        // add exponent part
        output.write_char(exponent_char)?;
        output.write_fmt(format_args!("{exponent:+03}"))
    }
}

/// Scientific notation with the shortest mantissa that round trips, as `str` and `%g` in
/// starlark-go print it.
fn write_compact_scientific<W: fmt::Write>(
    output: &mut W,
    f: f64,
    exponent_char: char,
) -> fmt::Result {
    debug_assert!(f.is_finite());
    // Rust's `{:e}` is the shortest round-trip representation, e.g. `1.2345678e7`; only the
    // exponent needs the `+07` form.
    let rust = format!("{f:e}");
    let (mantissa, exponent) = rust.split_once('e').expect("`{:e}` always has an exponent");
    let exponent: i32 = exponent.parse().expect("`{:e}` writes a decimal exponent");
    output.write_str(mantissa)?;
    output.write_char(exponent_char)?;
    output.write_fmt(format_args!("{exponent:+03}"))
}

pub(crate) fn write_compact<W: fmt::Write>(
    output: &mut W,
    f: f64,
    exponent_char: char,
) -> fmt::Result {
    if !f.is_finite() {
        write_non_finite(output, f)
    } else {
        let abs = f.abs();
        // Both comparisons are exact, so the choice of notation does not depend on the platform.
        if abs >= COMPACT_SCIENTIFIC_FROM || (abs < COMPACT_SCIENTIFIC_BELOW && abs != 0.0) {
            write_compact_scientific(output, f, exponent_char)
        } else if f as i64 as f64 == f {
            // make sure there's a fractional part even if the number doesn't have it
            output.write_fmt(format_args!("{f:.1}"))
        } else {
            // rely on the built-in formatting otherwise
            output.write_fmt(format_args!("{f}"))
        }
    }
}

/// Runtime representation of Starlark `float` type.
#[derive(
    Clone,
    Dupe,
    Copy,
    Debug,
    ProvidesStaticType,
    Serialize,
    Allocative,
    StarlarkPagable
)]
#[serde(transparent)]
pub struct StarlarkFloat(pub f64);

impl StarlarkFloat {
    /// The result of calling `type()` on floats.
    pub const TYPE: &'static str = "float";

    pub(crate) fn compare_impl(a: f64, b: f64) -> Ordering {
        // According to the spec (https://github.com/bazelbuild/starlark/blob/689f54426951638ef5b7c41a14d8fc48e65c5f77/spec.md#floating-point-numbers)
        // All NaN values compare equal to each other, but greater than any non-NaN float value.
        if let Some(ord) = a.partial_cmp(&b) {
            ord
        } else {
            a.is_nan().cmp(&b.is_nan())
        }
    }

    pub(crate) fn floor_div_impl(a: f64, b: f64) -> anyhow::Result<f64> {
        if b == 0.0 {
            Err(ValueError::DivisionByZero.into())
        } else {
            Ok((a / b).floor())
        }
    }

    pub(crate) fn percent_impl(a: f64, b: f64) -> anyhow::Result<f64> {
        if b == 0.0 {
            Err(ValueError::DivisionByZero.into())
        } else {
            let r = a % b;
            if r.is_nan() {
                // The sign of this NaN is the platform `fmod`'s choice (`inf % 1.0` has the sign
                // bit set on Linux and clear on Windows). Return the same NaN everywhere.
                Ok(f64::NAN)
            } else if r == 0.0 {
                Ok(0.0)
            } else {
                Ok(if b.signum() != r.signum() { r + b } else { r })
            }
        }
    }
}

impl<'v> AllocValue<'v> for f64 {
    type Type = StarlarkFloat;

    fn alloc_value(self, heap: Heap<'v>) -> ValueOf<'v, Self::Type> {
        ValueOf::alloc(heap, StarlarkFloat(self))
    }
}

impl<'fv> AllocFrozenValue<'fv> for f64 {
    type Type = StarlarkFloat;

    fn alloc_frozen_value(self, heap: FrozenHeap<'fv>) -> ValueOf<'fv, Self::Type> {
        ValueOf::alloc_frozen(heap, StarlarkFloat(self))
    }
}

/// Allows only a float - an int will not be accepted.
impl<'v> UnpackValue<'v> for StarlarkFloat {
    type Type = Self;
    type Error = Infallible;

    #[inline]
    fn unpack(_value: ValueOf<'v, Self>, get: ValueTyped<'v, Self>) -> Result<Self, Infallible> {
        Ok(*get.as_ref())
    }
}

impl Display for StarlarkFloat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_compact(f, self.0, 'e')
    }
}

#[starlark_value(type = StarlarkFloat::TYPE)]
impl<'v> StarlarkValue<'v> for StarlarkFloat {
    /// [float](
    /// https://github.com/bazelbuild/starlark/blob/master/spec.md#float
    /// ): interprets its argument as a floating-point number.
    ///
    /// If x is a `float`, the result is x.
    /// if x is an `int`, the result is the nearest floating point value to x.
    /// If x is a string, the string is interpreted as a floating-point literal.
    /// With no arguments, `float()` returns `0.0`.
    ///
    /// ```
    /// # starlark::assert::all_true(r#"
    /// float() == 0.0
    /// float(1) == 1.0
    /// float('1') == 1.0
    /// float('1.0') == 1.0
    /// float('.25') == 0.25
    /// float('1e2') == 100.0
    /// float(False) == 0.0
    /// float(True) == 1.0
    /// # "#);
    /// # starlark::assert::fail(r#"
    /// float("hello")   # error: not a valid number
    /// # "#, "not a valid number");
    /// # starlark::assert::fail(r#"
    /// float([])   # error
    /// # "#, "doesn't match, expected");
    /// ```
    #[starlark(constructor, speculative_exec_safe)]
    fn float(
        #[starlark(require = pos, default = 0)] a: Either<Either<NumRef, bool>, &str>,
    ) -> anyhow::Result<f64> {
        match a {
            Either::Left(Either::Left(f)) => f.as_finite_float(),
            Either::Left(Either::Right(b)) => Ok(if b { 1.0 } else { 0.0 }),
            Either::Right(s) => {
                match s.parse::<f64>() {
                    Ok(f) => {
                        if f.is_infinite() && !s.to_lowercase().contains("inf") {
                            // if a resulting float is infinite but the parsed string is not explicitly infinity then we should fail with an error
                            Err(anyhow::anyhow!(
                                "float() floating-point number too large: {}",
                                s
                            ))
                        } else {
                            Ok(f)
                        }
                    }
                    Err(x) => {
                        let mut repr = String::new();
                        string_repr(s, &mut repr);
                        Err(anyhow::anyhow!("{} is not a valid number: {}", repr, x,))
                    }
                }
            }
        }
    }

    fn equals(this: &Self, other: Value) -> crate::Result<bool> {
        Ok(Some(NumRef::Float(StarlarkFloat(this.0))) == other.unpack_num())
    }

    fn collect_repr(this: &Self, s: &mut String) {
        write!(s, "{}", this).unwrap()
    }

    fn to_bool(this: &Self) -> bool {
        this.0 != 0.0
    }

    fn write_hash(this: &Self, hasher: &mut StarlarkHasher) -> crate::Result<()> {
        hasher.write_u64(NumRef::from(this.0).get_hash_64());
        Ok(())
    }

    fn get_hash(this: &Self, _private: Private) -> crate::Result<StarlarkHashValue> {
        Ok(NumRef::Float(*this).get_hash())
    }

    fn plus(this: &Self, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        Ok(heap.alloc(*this).to_value())
    }

    fn minus(this: &Self, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        Ok(heap.alloc(StarlarkFloat(-this.0)).to_value())
    }

    fn add(this: &Self, other: Value, heap: Heap<'v>) -> Option<crate::Result<Value<'v>>> {
        Some(
            (NumRef::Float(*this) + other.unpack_num()?)
                .map(|x| heap.alloc(x).to_value())
                .map_err(Into::into),
        )
    }

    fn sub(this: &Self, other: Value, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        match other.unpack_num() {
            None => ValueError::unsupported_with(this, "-", other),
            Some(other) => Ok(heap.alloc((NumRef::Float(*this) - other)?).to_value()),
        }
    }

    fn mul(this: &Self, other: Value<'v>, heap: Heap<'v>) -> Option<crate::Result<Value<'v>>> {
        Some(
            (NumRef::Float(*this) * other.unpack_num()?)
                .map(|x| heap.alloc(x).to_value())
                .map_err(Into::into),
        )
    }

    fn div(this: &Self, other: Value, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        match other.unpack_num() {
            None => ValueError::unsupported_with(this, "/", other),
            Some(other) => Ok(heap.alloc(NumRef::Float(*this).div(other)?).to_value()),
        }
    }

    fn percent(this: &Self, other: Value, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        match other.unpack_num() {
            Some(other) => Ok(heap.alloc(NumRef::Float(*this).percent(other)?).to_value()),
            None => ValueError::unsupported_with(this, "%", other),
        }
    }

    fn floor_div(this: &Self, other: Value, heap: Heap<'v>) -> crate::Result<Value<'v>> {
        match other.unpack_num() {
            None => ValueError::unsupported_with(this, "//", other),
            Some(other) => Ok(heap
                .alloc(NumRef::Float(*this).floor_div(other)?)
                .to_value()),
        }
    }

    fn bin_op_signatures(op: TypingBinOp) -> Vec<OperatorSignature> {
        num_bin_op_signatures(NumTy::Float, op)
    }

    fn compare(this: &Self, other: Value) -> crate::Result<Ordering> {
        match other.unpack_num() {
            None => ValueError::unsupported_with(this, "compare", other),
            Some(other) => Ok(NumRef::Float(*this).cmp(&other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert;
    use crate::assert::Assert;

    fn non_finite(f: f64) -> String {
        let mut buf = String::new();
        write_non_finite(&mut buf, f).unwrap();
        buf
    }

    #[test]
    fn test_write_non_finite() {
        assert_eq!(non_finite(f64::NAN), "nan");
        assert_eq!(non_finite(f64::INFINITY), "+inf");
        assert_eq!(non_finite(f64::NEG_INFINITY), "-inf");
    }

    fn decimal(f: f64) -> String {
        let mut buf = String::new();
        write_decimal(&mut buf, f).unwrap();
        buf
    }

    #[test]
    fn test_write_decimal() {
        assert_eq!(decimal(f64::NAN), "nan");
        assert_eq!(decimal(f64::INFINITY), "+inf");
        assert_eq!(decimal(f64::NEG_INFINITY), "-inf");

        assert_eq!(decimal(0f64), "0.000000");
        assert_eq!(decimal(std::f64::consts::PI), "3.141593");
        assert_eq!(decimal(-std::f64::consts::E), "-2.718282");
        assert_eq!(decimal(1e10), "10000000000.000000");
    }

    fn scientific(f: f64) -> String {
        let mut buf = String::new();
        write_scientific(&mut buf, f, 'e', false).unwrap();
        buf
    }

    #[test]
    fn test_write_scientific() {
        assert_eq!(scientific(f64::NAN), "nan");
        assert_eq!(scientific(f64::INFINITY), "+inf");
        assert_eq!(scientific(f64::NEG_INFINITY), "-inf");

        assert_eq!(scientific(0f64), "0.000000e+00");
        assert_eq!(scientific(-0f64), "-0.000000e+00");
        assert_eq!(scientific(1.23e45), "1.230000e+45");
        assert_eq!(scientific(-3.14e-145), "-3.140000e-145");
        assert_eq!(scientific(1e300), "1.000000e+300");
        assert_eq!(scientific(9.9999999e10), "1.000000e+11");
        assert_eq!(scientific(f64::from_bits(1)), "4.940656e-324");
    }

    fn compact(f: f64) -> String {
        let mut buf = String::new();
        write_compact(&mut buf, f, 'e').unwrap();
        buf
    }

    #[test]
    fn test_write_compact() {
        assert_eq!(compact(f64::NAN), "nan");
        assert_eq!(compact(f64::INFINITY), "+inf");
        assert_eq!(compact(f64::NEG_INFINITY), "-inf");

        assert_eq!(compact(0f64), "0.0");
        assert_eq!(compact(std::f64::consts::PI), "3.141592653589793");
        assert_eq!(compact(-std::f64::consts::E), "-2.718281828459045");
        assert_eq!(compact(1e-5), "0.00001");
        assert_eq!(compact(9e-6), "9e-06");
        assert_eq!(compact(1e6), "1e+06");
        assert_eq!(compact(1e10), "1e+10");
        assert_eq!(compact(1.23e45), "1.23e+45");
        assert_eq!(compact(-3.14e-145), "-3.14e-145");
        assert_eq!(compact(1e300), "1e+300");
    }

    /// In scientific notation `write_compact` prints the shortest mantissa that round trips
    /// through `str`, `repr` and `%g`.
    #[test]
    fn test_write_compact_scientific_round_trips() {
        assert_eq!(compact(12345678.0), "1.2345678e+07");
        assert_eq!(compact(-12345678.0), "-1.2345678e+07");
        assert_eq!(compact(9007199254740992.0), "9.007199254740992e+15");
        assert_eq!(compact(1.2345678901234567e-30), "1.2345678901234567e-30");
        assert_eq!(compact(f64::from_bits(1)), "5e-324");
        assert_eq!(compact(f64::MAX), "1.7976931348623157e+308");
        assert::eq("str(12345678.0)", "'1.2345678e+07'");
        assert::eq("repr(float(1 << 53))", "'9.007199254740992e+15'");
        assert::eq("'%g' % 12345678.0", "'1.2345678e+07'");
        assert::eq("'%G' % 12345678.0", "'1.2345678E+07'");
        assert::is_true("float(str(12345678.0)) == 12345678.0");
        assert::is_true("float(repr(1.2345678901234567e-30)) == 1.2345678901234567e-30");
    }

    /// The float `ulps` representable steps above `f` (below, if negative).
    fn step(f: f64, ulps: i64) -> f64 {
        f64::from_bits((f.to_bits() as i64 + ulps) as u64)
    }

    #[test]
    fn test_write_scientific_digits() {
        // Just below a power of ten: the mantissa rounds up and the exponent follows.
        assert_eq!(scientific(1e23), "1.000000e+23");
        assert_eq!(scientific(9.999999999999998), "1.000000e+01");
        assert_eq!(scientific(0.9999999999999999), "1.000000e+00");
        assert_eq!(scientific(999.9999999999999), "1.000000e+03");
        assert_eq!(scientific(999999.999999999), "1.000000e+06");
        assert_eq!(scientific(-9.999999999999998), "-1.000000e+01");
        assert_eq!(scientific(0.3), "3.000000e-01");
        // Powers of ten whose `pow` differs between C libraries.
        assert_eq!(scientific(1e126), "1.000000e+126");
        assert_eq!(scientific(1e210), "1.000000e+210");
        // Every power of ten and the floats next to it.
        for exponent in -307..=308 {
            let power: f64 = format!("1e{exponent}").parse().unwrap();
            for ulps in -2..=2 {
                assert_eq!(
                    scientific(step(power, ulps)),
                    format!("1.000000e{exponent:+03}"),
                    "1e{exponent} {ulps:+} ulps"
                );
            }
        }
        // Subnormals, and the smallest and largest finite floats.
        assert_eq!(scientific(step(f64::MIN_POSITIVE, -1)), "2.225074e-308");
        assert_eq!(scientific(f64::MIN_POSITIVE), "2.225074e-308");
        assert_eq!(scientific(f64::MAX), "1.797693e+308");
        assert_eq!(scientific(f64::MIN), "-1.797693e+308");
        // The digits are those of the exact value of the float (724399.85 is the float just below
        // that decimal), not of a product that has already been rounded once.
        assert_eq!(scientific(724399.85), "7.243998e+05");
        assert_eq!(scientific(0.059357185), "5.935718e-02");
        // A float exactly half way between two results goes to the even one, as in C and Go.
        assert_eq!(scientific(12345665.0), "1.234566e+07");
        assert_eq!(scientific(12345675.0), "1.234568e+07");
        assert_eq!(scientific(10000005.0), "1.000000e+07");
        assert_eq!(scientific(10045015.0), "1.004502e+07");
        assert_eq!(scientific(9999999.5), "1.000000e+07");
        assert_eq!(scientific(0.5), "5.000000e-01");

        let mut upper = String::new();
        write_scientific(&mut upper, 1e23, 'E', false).unwrap();
        assert_eq!(upper, "1.000000E+23");
        let mut stripped = String::new();
        write_scientific(&mut stripped, 1.25e10, 'e', true).unwrap();
        assert_eq!(stripped, "1.25e+10");

        assert::eq("'%e' % 1e23", "'1.000000e+23'");
        assert::eq("'%E' % 999.9999999999999", "'1.000000E+03'");
    }

    /// Scientific notation starts at `10^6` and below `10^-5`, exactly.
    #[test]
    fn test_write_compact_notation_boundaries() {
        assert_eq!(compact(-0f64), "-0.0");
        assert_eq!(compact(999999.999999999), "999999.999999999");
        assert_eq!(compact(step(1e6, -1)), "999999.9999999999");
        assert_eq!(compact(step(1e6, 1)), "1.0000000000000001e+06");
        assert_eq!(compact(-step(1e6, -1)), "-999999.9999999999");
        assert_eq!(compact(-1e6), "-1e+06");

        assert_eq!(compact(1.5e-5), "0.000015");
        assert_eq!(compact(step(1e-5, 1)), "0.000010000000000000003");
        assert_eq!(compact(step(1e-5, -1)), "9.999999999999999e-06");
        assert_eq!(compact(1e-6), "1e-06");
        assert_eq!(compact(-1e-5), "-0.00001");
        assert_eq!(compact(-step(1e-5, -1)), "-9.999999999999999e-06");

        // Floats whose `log10` rounds to a whole number, or differs between C libraries.
        assert_eq!(compact(1e23), "1e+23");
        assert_eq!(compact(9999999.999999998), "9.999999999999998e+06");
        assert_eq!(compact(1e126), "1e+126");
        assert_eq!(compact(1e210), "1e+210");
        assert_eq!(compact(f64::MIN_POSITIVE), "2.2250738585072014e-308");

        // The constants are the powers of ten that `WRITE_PRECISION` asks for.
        assert_eq!(
            format!("{COMPACT_SCIENTIFIC_FROM:e}"),
            format!("1e{WRITE_PRECISION}")
        );
        assert_eq!(COMPACT_SCIENTIFIC_BELOW, 1e-5);
        // The float nearest to 10^-5 is above it, and the float before that one is below it.
        assert!(format!("{COMPACT_SCIENTIFIC_BELOW:.30}").as_str() > "0.00001");
        assert!(format!("{:.30}", step(COMPACT_SCIENTIFIC_BELOW, -1)).as_str() < "0.00001");

        assert::eq("str(999999.999999999)", "'999999.999999999'");
        assert::eq("repr([1e23])", "'[1e+23]'");
    }

    /// `write_compact` round trips for every float.
    #[test]
    fn test_write_compact_round_trips_at_boundaries() {
        let mut floats = vec![
            0.0,
            0.1 + 0.2,
            f64::MAX,
            f64::MIN_POSITIVE,
            f64::from_bits(1),
        ];
        for exponent in -307..=308 {
            let power: f64 = format!("1e{exponent}").parse().unwrap();
            floats.extend((-3..=3).map(|ulps| step(power, ulps)));
        }
        for f in floats {
            for f in [f, -f] {
                let text = compact(f);
                assert_eq!(
                    text.parse::<f64>().unwrap().to_bits(),
                    f.to_bits(),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn test_percent_nan() {
        let nan = f64::NAN.to_bits();
        for (a, b) in [
            (f64::INFINITY, 1.0),
            (f64::NEG_INFINITY, 1.0),
            (f64::INFINITY, -2.5),
            (f64::INFINITY, f64::INFINITY),
            (f64::NAN, 1.0),
            (-f64::NAN, 1.0),
            (1.0, f64::NAN),
            (1.0, -f64::NAN),
        ] {
            let r = StarlarkFloat::percent_impl(a, b).unwrap();
            assert_eq!(r.to_bits(), nan, "{a} % {b}");
        }
        assert_eq!(StarlarkFloat::percent_impl(5.0, 3.0).unwrap(), 2.0);
        assert_eq!(StarlarkFloat::percent_impl(-5.0, 3.0).unwrap(), 1.0);
        assert_eq!(StarlarkFloat::percent_impl(5.0, -3.0).unwrap(), -1.0);
        assert_eq!(
            StarlarkFloat::percent_impl(5.0, f64::INFINITY).unwrap(),
            5.0
        );
        assert_eq!(
            StarlarkFloat::percent_impl(-5.0, f64::INFINITY).unwrap(),
            f64::INFINITY
        );
        assert_eq!(StarlarkFloat::percent_impl(-0.0, 3.0).unwrap().to_bits(), 0);
    }

    #[test]
    fn test_arithmetic_operators() {
        assert::all_true(
            r#"
+1.0 == 1.0
-1.0 == 0. - 1.
1.0 + 2.0 == 3.0
1.0 - 2.0 == -1.0
2.0 * 3.0 == 6.0
5.0 / 2.0 == 2.5
5.0 % 3.0 == 2.0
5.0 // 2.0 == 2.0
"#,
        );
    }

    #[test]
    fn test_dictionary_key() {
        assert::pass(
            r#"
x = {0: 123}
assert_eq(x[0], 123)
# TODO(nga): fix typechecker, and remove `noop`.
assert_eq(x[noop(0.0)], 123)
assert_eq(x[noop(-0.0)], 123)
assert_eq(1 in x, False)
        "#,
        );
    }

    #[test]
    fn test_comparisons() {
        let mut a = Assert::new();
        // TODO(nga): fix and enable.
        a.disable_static_typechecking();
        a.all_true(
            r#"
+0.0 == -0.0
0.0 == 0
0 == 0.0
0 < 1.0
0.0 < 1
1 > 0.0
1.0 > 0
0.0 < float("nan")
float("+inf") < float("nan")
"#,
        );
    }

    #[test]
    fn test_comparisons_by_sorting() {
        assert::eq(
            "sorted([float('inf'), float('-inf'), float('nan'), 1e300, -1e300, 1.0, -1.0, 1, -1, 1e-300, -1e-300, 0, 0.0, float('-0.0'), 1e-300, -1e-300])",
            "[float('-inf'), -1e+300, -1.0, -1, -1e-300, -1e-300, 0, 0.0, -0.0, 1e-300, 1e-300, 1.0, 1, 1e+300, float('+inf'), float('nan')]",
        );
    }
}
