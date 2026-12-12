//! The Python formatting and set ordering the add-on's writers depend on.
//!
//! SVG and EPS output is compared byte for byte against stock Blender, and stock formats numbers
//! with Python's float formatting (":.3f", ":2g", "%.5f", "%3g") and names its EPS colours in the
//! order a Python set of float triples iterates. Both are reproduced here exactly:
//!
//! * py_fixed is "%.[n]f" (correctly rounded, ties to even) -- Rust's own fixed formatting,
//!   which rounds the same way.
//! * py_g is ".[p]g": [p] significant digits, stripped of trailing zeros, fixed notation unless
//!   the decimal exponent is < -4 or >= p, as CPython's format_float_internal decides it.
//! * distinct_colors walks an emulation of CPython's set of colour tuples: the same 64-bit float
//!   and tuple hashes (xxHash-based), the same open-addressing probe sequence, the same table
//!   growth, so the EPUB colour names come out in the same order.

use super::Face;

/// Python's "%.*f" and ":.3f": correctly rounded to the given number of decimals, ties to even.
pub fn py_fixed(value: f64, digits: usize) -> String {
    format!("{value:.digits$}")
}

/// Python's "round(value)": the nearest integer, ties to even.
pub fn py_round(value: f64) -> i64 {
    value.round_ties_even() as i64
}

/// Python's "format(value, '.<precision>g')" and "%<precision>g".
pub fn py_g(value: f64, precision: usize) -> String {
    let precision = precision.max(1);
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    if !value.is_finite() {
        return if value.is_nan() {
            "nan".into()
        } else if value > 0.0 {
            "inf".into()
        } else {
            "-inf".into()
        };
    }
    // Round to `precision` significant digits the way dtoa does: format the value with
    // precision-1 decimals in scientific notation, then read the digits and exponent back.
    let scientific = format!("{:.*e}", precision - 1, value);
    let (mantissa, exponent) = scientific
        .split_once('e')
        .map(|(m, e)| (m, e.parse::<i32>().unwrap_or(0)))
        .unwrap_or((scientific.as_str(), 0));
    let negative = mantissa.starts_with('-');
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    // dtoa's decpt: the decimal point sits decpt digits from the start of the digit string.
    let decpt = exponent + 1;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if decpt <= -4 || decpt > precision as i32 {
        // Exponential: one digit, then the rest, then the exponent with at least two digits.
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        out.push_str(&format!("{:02}", exponent.abs()));
    } else if decpt <= 0 {
        out.push_str("0.");
        for _ in 0..(-decpt) {
            out.push('0');
        }
        out.push_str(digits);
    } else if (decpt as usize) >= digits.len() {
        out.push_str(digits);
        for _ in 0..(decpt as usize - digits.len()) {
            out.push('0');
        }
    } else {
        out.push_str(&digits[..decpt as usize]);
        out.push('.');
        out.push_str(&digits[decpt as usize..]);
    }
    out
}

/// xml.sax.saxutils.escape: &, < and > become entities, nothing else.
pub fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            ch => out.push(ch),
        }
    }
    out
}

/// CPython's float hash (Objects/object.c _Py_HashDouble), modulo its 61-bit hash space.
fn hash_float(value: f64) -> u64 {
    const MODULUS: u64 = (1u64 << 61) - 1;
    const HASH_BITS: u32 = 61;
    if value == 0.0 {
        return 0;
    }
    if !value.is_finite() {
        return if value > 0.0 {
            314159
        } else if value < 0.0 {
            (-314159i64) as u64
        } else {
            0
        };
    }
    let bits = value.to_bits();
    let negative = (bits >> 63) != 0;
    let raw_exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1u64 << 52) - 1);
    let (mut mantissa, mut exponent) = if raw_exponent == 0 {
        // Subnormal: no implicit leading one.
        ((fraction as f64 / (1u64 << 52) as f64) * 0.5, -1021)
    } else {
        (
            (1.0 + fraction as f64 / (1u64 << 52) as f64) * 0.5,
            raw_exponent - 1022,
        )
    };
    if negative {
        mantissa = -mantissa;
    }
    let mut x: u64 = 0;
    while mantissa != 0.0 {
        mantissa *= 268435456.0; // 2**28
        exponent -= 28;
        let y = mantissa as u64; // truncation toward zero of the integer part
        mantissa -= y as f64;
        x = x.wrapping_mul(268435456).wrapping_add(y);
        if x >= MODULUS {
            x %= MODULUS;
        }
    }
    let shift = if exponent >= 0 {
        exponent as u32 % HASH_BITS
    } else {
        HASH_BITS - 1 - ((!exponent as u32) % HASH_BITS)
    };
    let x = ((x << shift) & MODULUS) | (x >> (HASH_BITS - shift));
    let x = if negative { (-(x as i64)) as u64 } else { x };
    if x == u64::MAX { u64::MAX - 1 } else { x }
}

/// CPython's tuple hash of three floats (Objects/tupleobject.c tuplehash).
fn hash_color(color: &[f64; 3]) -> u64 {
    const XXPRIME_1: u64 = 11400714785074694791;
    const XXPRIME_2: u64 = 14029467366897019727;
    const XXPRIME_5: u64 = 2870177450012600261;
    let mut acc = XXPRIME_5;
    for value in color {
        let lane = hash_float(*value);
        acc = acc.wrapping_add(lane.wrapping_mul(XXPRIME_2));
        acc = acc.rotate_left(31);
        acc = acc.wrapping_mul(XXPRIME_1);
    }
    acc = acc.wrapping_add(3 ^ (XXPRIME_5 ^ 3527539));
    if acc == u64::MAX { 1546275798 } else { acc }
}

/// One slot of CPython's set table: a stored colour and its hash, empty otherwise.
#[derive(Clone, Copy)]
struct Slot {
    used: bool,
    key: [f64; 3],
    hash: u64,
}

impl Slot {
    const EMPTY: Self = Self {
        used: false,
        key: [0.0; 3],
        hash: 0,
    };
}

/// CPython's set of colour tuples: the same open-addressed table with LINEAR_PROBES=9, the same
/// growth rule and the same rehash order, so iteration yields colours in the same order.
struct ColorSet {
    table: Vec<Slot>,
    used: usize,
    fill: usize,
}

/// PySet_MINSIZE.
const MINSIZE: usize = 8;
/// setobject.c LINEAR_PROBES.
const LINEAR_PROBES: usize = 9;
/// setobject.c PERTURB_SHIFT.
const PERTURB_SHIFT: u32 = 5;

impl ColorSet {
    fn new() -> Self {
        Self {
            table: vec![Slot::EMPTY; MINSIZE],
            used: 0,
            fill: 0,
        }
    }

    /// set_insert_clean: place a key known to be absent while rehashing.
    fn insert_clean(table: &mut [Slot], color: [f64; 3], hash: u64) {
        let mask = table.len() - 1;
        let mut perturb = hash as usize;
        let mut index = hash as usize & mask;
        loop {
            if !table[index].used {
                table[index] = Slot {
                    used: true,
                    key: color,
                    hash,
                };
                return;
            }
            if index + LINEAR_PROBES <= mask {
                let mut probe = index;
                for _ in 0..LINEAR_PROBES {
                    probe += 1;
                    if !table[probe].used {
                        table[probe] = Slot {
                            used: true,
                            key: color,
                            hash,
                        };
                        return;
                    }
                }
            }
            perturb >>= PERTURB_SHIFT;
            index = (index * 5 + 1 + perturb) & mask;
        }
    }

    /// set_add_entry: insert, or find the same colour already present.
    fn add_entry(&mut self, color: [f64; 3], hash: u64) -> bool {
        let mask = self.table.len() - 1;
        let mut perturb = hash as usize;
        let mut index = hash as usize & mask;
        loop {
            let mut entry = index;
            let mut probes = if index + LINEAR_PROBES <= mask {
                LINEAR_PROBES
            } else {
                0
            };
            loop {
                let slot = self.table[entry];
                if !slot.used {
                    self.table[entry] = Slot {
                        used: true,
                        key: color,
                        hash,
                    };
                    self.used += 1;
                    self.fill += 1;
                    if (self.fill as u64) * 5 < (mask as u64) * 3 {
                        return true;
                    }
                    let target = if self.used > 50000 {
                        self.used * 2
                    } else {
                        self.used * 4
                    };
                    self.resize(target);
                    return true;
                }
                if slot.hash == hash && slot.key == color {
                    return false;
                }
                if probes == 0 {
                    break;
                }
                probes -= 1;
                entry += 1;
            }
            perturb >>= PERTURB_SHIFT;
            index = (index * 5 + 1 + perturb) & mask;
        }
    }

    /// set_table_resize: grow to the smallest power of two above min_used and rehash in slot order.
    fn resize(&mut self, min_used: usize) {
        let mut size = MINSIZE;
        while size <= min_used {
            size <<= 1;
        }
        let mut table = vec![Slot::EMPTY; size];
        for slot in &self.table {
            if slot.used {
                Self::insert_clean(&mut table, slot.key, slot.hash);
            }
        }
        self.table = table;
        self.fill = self.used;
    }
}

/// The distinct fill colours in the order stock's set of colour tuples iterates them.
pub fn distinct_colors(faces: &[Face]) -> Vec<[f64; 3]> {
    let mut set = ColorSet::new();
    for face in faces {
        let hash = hash_color(&face.color);
        set.add_entry(face.color, hash);
    }
    set.table
        .iter()
        .filter(|slot| slot.used)
        .map(|slot| slot.key)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn general_format_matches_python() {
        // Values and expectations produced by CPython 3.11:
        // [(format(v, '.2g'), format(v, '.3g')) for v in ...]
        let cases: &[(f64, &str, &str)] = &[
            (0.0, "0", "0"),
            (0.25, "0.25", "0.25"),
            (1.0, "1", "1"),
            (0.5, "0.5", "0.5"),
            (0.8, "0.8", "0.8"),
            (345.0, "3.4e+02", "345"),
            (1234.5, "1.2e+03", "1.23e+03"),
            (0.001234, "0.0012", "0.00123"),
            (0.0001234, "0.00012", "0.000123"),
            (1e-5, "1e-05", "1e-05"),
            (0.0999999, "0.1", "0.1"),
            (9.999, "10", "10"),
            (1.0 / 3.0, "0.33", "0.333"),
            (204.0 / 255.0, "0.8", "0.8"),
        ];
        for (value, two, three) in cases {
            assert_eq!(&py_g(*value, 2), two, "{value} .2g");
            assert_eq!(&py_g(*value, 3), three, "{value} .3g");
        }
    }

    /// The set order CPython 3.13 (the Blender 5.3 interpreter) iterates for these prefixes:
    /// python3 -c "print([colors.index(c) for c in {c for c in colors[:k]}])".
    #[test]
    fn colour_set_order_matches_python() {
        let values = [
            0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 0.15, 0.25, 0.35,
        ];
        let colors: Vec<[f64; 3]> = values
            .iter()
            .map(|value| {
                let v = *value as f32 as f64;
                [v, 1.0 - v, v / 2.0]
            })
            .collect();
        let expected: [&[usize]; 12] = [
            &[0],
            &[0, 1],
            &[2, 0, 1],
            &[2, 0, 3, 1],
            &[3, 2, 1, 0, 4],
            &[3, 2, 1, 0, 5, 4],
            &[3, 2, 1, 0, 6, 5, 4],
            &[3, 2, 1, 0, 7, 6, 5, 4],
            &[3, 2, 1, 8, 0, 7, 6, 5, 4],
            &[3, 2, 1, 8, 9, 0, 7, 6, 5, 4],
            &[3, 2, 1, 8, 9, 0, 7, 6, 10, 5, 4],
            &[3, 2, 1, 8, 9, 0, 7, 6, 10, 5, 4, 11],
        ];
        for (index, want) in expected.iter().enumerate() {
            let faces: Vec<Face> = colors[..=index]
                .iter()
                .map(|color| Face {
                    uvs: Vec::new(),
                    color: *color,
                })
                .collect();
            let order: Vec<usize> = distinct_colors(&faces)
                .iter()
                .map(|color| {
                    colors
                        .iter()
                        .position(|candidate| candidate == color)
                        .expect("colour came from the input")
                })
                .collect();
            assert_eq!(&order, want, "prefix of {} colours", index + 1);
        }
    }
}
