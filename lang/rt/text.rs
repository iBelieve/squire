//! Numbers and strings as text, and text as numbers, as both engines do
//! it: the interpreter includes this file (`crate::text`), and so does the
//! runtime of compiled programs (`fmt.rs`), so the two cannot differ.
//!
//! It is written for that runtime: no `core::fmt` (whose float printing,
//! parsing and Unicode tables were nine tenths of every compiled program)
//! and nothing that can panic (a panic's message pulls `core::fmt` back
//! in): no indexing that is not checked by `get`, no division by
//! anything but a constant.
//!
//! Floats print and parse exactly as Rust's `{}`, `{:e}` and `str::parse`
//! do; the tests compare them with Rust's on many values. Strings are
//! quoted by this file's own rule (`quote`), not Rust's `{:?}`.

#![allow(dead_code)]

use core::cmp::Ordering;

/// Text written into a buffer. A full buffer drops what does not fit:
/// callers size their buffers for the most each function writes.
pub struct Out<'a> {
    pub bytes: &'a mut [u8],
    pub len: usize,
}

impl<'a> Out<'a> {
    pub fn new(bytes: &'a mut [u8]) -> Out<'a> {
        Out { bytes, len: 0 }
    }

    pub fn push(&mut self, byte: u8) {
        if let Some(slot) = self.bytes.get_mut(self.len) {
            *slot = byte;
            self.len += 1;
        }
    }

    pub fn push_all(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push(b);
        }
    }

    fn zeros(&mut self, n: usize) {
        for _ in 0..n {
            self.push(b'0');
        }
    }
}

/// `n` in decimal: at most 20 bytes.
pub fn uint(n: u64, out: &mut Out) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    let mut n = n;
    loop {
        at -= 1;
        if let Some(d) = digits.get_mut(at) {
            *d = b'0' + (n % 10) as u8;
        }
        n /= 10;
        if n == 0 {
            break;
        }
    }
    out.push_all(digits.get(at..).unwrap_or(&[]));
}

/// `n` in decimal: at most 20 bytes.
pub fn int(n: i64, out: &mut Out) {
    if n < 0 {
        out.push(b'-');
    }
    uint(n.unsigned_abs(), out);
}

/// `bits` in lowercase hex, with at least `digits` digits (zeros first).
pub fn hex(bits: u64, digits: usize, out: &mut Out) {
    let len = (16 - bits.leading_zeros() as usize / 4).max(1);
    out.zeros(digits.saturating_sub(len));
    for i in (0..len).rev() {
        let d = (bits >> (4 * i)) as u8 & 0xf;
        out.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
    }
}

// Floats as text.

/// A Float as Squire shows it: always with a point or an exponent, so it
/// reads back as a Float. At most 32 bytes.
pub fn float(x: f64, out: &mut Out) {
    let magnitude = x.abs();
    if !x.is_finite() {
        float_plain(x, out);
    } else if magnitude != 0.0 && !(1e-6..1e16).contains(&magnitude) {
        // Rust's `{:e}`.
        if x < 0.0 {
            out.push(b'-');
        }
        let mut digits = [0u8; 18];
        let (n, k) = shortest(magnitude, &mut digits);
        let digits = digits.get(..n).unwrap_or(&[]);
        let (first, rest) = digits.split_at(1.min(n));
        out.push_all(first);
        if !rest.is_empty() {
            out.push(b'.');
            out.push_all(rest);
        }
        out.push(b'e');
        int(i64::from(k) - 1, out);
    } else if x == (x as i64) as f64 {
        // Rust's `{:.1}`: whole, below 1e16.
        if x.is_sign_negative() {
            out.push(b'-');
        }
        uint(magnitude as u64, out);
        out.push_all(b".0");
    } else {
        float_plain(x, out);
    }
}

/// A Float as Rust's `{}` shows it: at most 330 bytes (`f64::MAX` in
/// full, or the smallest one).
pub fn float_plain(x: f64, out: &mut Out) {
    if x.is_nan() {
        return out.push_all(b"NaN");
    }
    if x.is_sign_negative() {
        out.push(b'-');
    }
    let magnitude = x.abs();
    if magnitude.is_infinite() {
        return out.push_all(b"inf");
    }
    if magnitude == 0.0 {
        return out.push(b'0');
    }
    let mut digits = [0u8; 18];
    let (n, k) = shortest(magnitude, &mut digits);
    let digits = digits.get(..n).unwrap_or(&[]);
    if k <= 0 {
        out.push_all(b"0.");
        out.zeros(k.unsigned_abs() as usize);
        out.push_all(digits);
    } else if (k as usize) < n {
        let (whole, frac) = digits.split_at(k as usize);
        out.push_all(whole);
        out.push(b'.');
        out.push_all(frac);
    } else {
        out.push_all(digits);
        out.zeros(k as usize - n);
    }
}

/// `x` (positive and finite) as `m / 10^places`, if it is a decimal of at
/// most 15 digits: most Floats that people write are, and this takes a
/// fraction of the time.
///
/// Up to 15 digits, no two decimals are the same Float, so if one reads back
/// as `x` it is the only one, and that with the fewest places has the fewest
/// digits. `x * 10^places` is off by less than a quarter then, so rounding
/// it finds `m`; and dividing `m` by the power, both of which a Float holds
/// exactly, is how it reads back.
fn decimal(x: f64) -> Option<(u64, i32)> {
    let mut power = 1.0;
    for places in 0..=22 {
        let m = x * power + 0.5;
        if m >= 1e15 {
            return None;
        }
        let m = m as u64;
        if m != 0 && m as f64 / power == x {
            return Some((m, places));
        }
        power *= 10.0;
    }
    None
}

/// The fewest digits that read back as `x` (positive and finite), the
/// closest to it of those, as Rust's `flt2dec` picks them (its Dragon
/// algorithm, which its faster Grisu agrees with): `0.d1d2... * 10^k`.
/// Returns how many digits, and `k`.
fn shortest(x: f64, digits: &mut [u8; 18]) -> (usize, i32) {
    if let Some((mut m, mut places)) = decimal(x) {
        while m % 10 == 0 {
            m /= 10;
            places -= 1;
        }
        let mut out = Out::new(digits);
        uint(m, &mut out);
        return (out.len, out.len as i32 - places);
    }
    let bits = x.to_bits();
    let frac = bits & ((1 << 52) - 1);
    let biased = (bits >> 52) as i32;
    // x = mant * 2^exp, and the numbers that read back as x are those
    // from (mant - minus) * 2^exp to (mant + plus) * 2^exp, the ends
    // included if `inclusive`.
    let (mant, minus, plus, exp, inclusive) = if biased == 0 {
        (frac << 1, 1, 1, -1075, true)
    } else {
        let m = frac | (1 << 52);
        let exp = biased - 1075;
        if m == 1 << 52 {
            (m << 2, 1, 2, exp - 2, true)
        } else {
            (m << 1, 1, 1, exp - 1, m & 1 == 0)
        }
    };
    // a < b, or a <= b if the ends count.
    let before = |a: &Big<PRINT_LIMBS>, b: &Big<PRINT_LIMBS>| match a.cmp(b) {
        Ordering::Less => true,
        Ordering::Equal => inclusive,
        Ordering::Greater => false,
    };
    // An estimate of k, low by at most one.
    let top = mant + plus;
    let nbits = 64 - i64::from((top - 1).leading_zeros());
    let mut k = (((nbits + i64::from(exp)) * 1_292_913_986) >> 32) as i32;

    let mut mant = Big::<PRINT_LIMBS>::from(mant);
    let mut minus = Big::from(minus);
    let mut plus = Big::from(plus);
    let mut scale = Big::from(1);
    if exp < 0 {
        scale.shl(exp.unsigned_abs() as usize);
    } else {
        mant.shl(exp as usize);
        minus.shl(exp as usize);
        plus.shl(exp as usize);
    }
    if k >= 0 {
        scale.mul_pow10(k as usize);
    } else {
        mant.mul_pow10(k.unsigned_abs() as usize);
        minus.mul_pow10(k.unsigned_abs() as usize);
        plus.mul_pow10(k.unsigned_abs() as usize);
    }
    let mut high = mant;
    high.add(&plus);
    if before(&scale, &high) {
        k += 1;
    } else {
        mant.mul_small(10);
        minus.mul_small(10);
        plus.mul_small(10);
    }

    let mut n = 0;
    let (mut down, mut up);
    loop {
        let mut d = b'0';
        while mant.cmp(&scale) != Ordering::Less {
            mant.sub(&scale);
            d += 1;
        }
        if let Some(slot) = digits.get_mut(n) {
            *slot = d;
        }
        n += 1;
        down = before(&mant, &minus);
        let mut high = mant;
        high.add(&plus);
        up = before(&scale, &high);
        if down || up || n >= 17 {
            break;
        }
        mant.mul_small(10);
        minus.mul_small(10);
        plus.mul_small(10);
    }
    if up
        && (!down || {
            mant.shl(1);
            mant.cmp(&scale) != Ordering::Less
        })
    {
        // Round the digits up: 1299 -> 1300, 999 -> 1000 (one more digit).
        let mut i = n;
        loop {
            if i == 0 {
                if let Some(first) = digits.get_mut(0) {
                    *first = b'1';
                }
                if let Some(slot) = digits.get_mut(n) {
                    *slot = b'0';
                }
                n += 1;
                k += 1;
                break;
            }
            i -= 1;
            let Some(d) = digits.get_mut(i) else { break };
            if *d == b'9' {
                *d = b'0';
            } else {
                *d += 1;
                break;
            }
        }
    }
    (n.min(digits.len()), k)
}

/// Enough 32-bit limbs for the numbers [`shortest`] makes: up to about
/// 2^1077 * 10^17 (1134 bits).
const PRINT_LIMBS: usize = 40;

/// Enough 32-bit limbs for the numbers [`parse_decimal`] makes: it
/// divides by up to 10^1125 (3738 bits), shifted by up to 55 bits.
const PARSE_LIMBS: usize = 128;

/// An unsigned integer of up to `N * 32` bits, least significant limb
/// first. `len` is at least the number of limbs in use.
#[derive(Clone, Copy)]
struct Big<const N: usize> {
    len: usize,
    d: [u32; N],
}

impl<const N: usize> Big<N> {
    fn from(v: u64) -> Self {
        let mut big = Big { len: 2, d: [0; N] };
        big.d[0] = v as u32;
        big.d[1] = (v >> 32) as u32;
        big
    }

    fn limb(&self, i: usize) -> u32 {
        self.d.get(i).copied().unwrap_or(0)
    }

    fn is_zero(&self) -> bool {
        self.d.iter().take(self.len).all(|&x| x == 0)
    }

    fn mul_small(&mut self, m: u32) {
        let mut carry = 0u64;
        for x in self.d.iter_mut().take(self.len) {
            let v = u64::from(*x) * u64::from(m) + carry;
            *x = v as u32;
            carry = v >> 32;
        }
        if carry != 0
            && let Some(x) = self.d.get_mut(self.len)
        {
            *x = carry as u32;
            self.len += 1;
        }
    }

    fn mul_pow10(&mut self, mut n: usize) {
        while n >= 9 {
            self.mul_small(1_000_000_000);
            n -= 9;
        }
        let mut m = 1;
        for _ in 0..n {
            m *= 10;
        }
        self.mul_small(m);
    }

    fn add_small(&mut self, v: u32) {
        let mut carry = u64::from(v);
        for (i, x) in self.d.iter_mut().enumerate() {
            if carry == 0 {
                break;
            }
            let sum = u64::from(*x) + carry;
            *x = sum as u32;
            carry = sum >> 32;
            self.len = self.len.max(i + 1);
        }
    }

    fn add(&mut self, other: &Self) {
        let n = self.len.max(other.len);
        let mut carry = 0u64;
        for (x, y) in self.d.iter_mut().zip(other.d.iter()).take(n) {
            let sum = u64::from(*x) + u64::from(*y) + carry;
            *x = sum as u32;
            carry = sum >> 32;
        }
        self.len = n;
        if carry != 0
            && let Some(x) = self.d.get_mut(n)
        {
            *x = carry as u32;
            self.len += 1;
        }
    }

    /// `self - other`, for `self >= other`.
    fn sub(&mut self, other: &Self) {
        let mut borrow = 0u64;
        for (x, y) in self.d.iter_mut().zip(other.d.iter()).take(self.len) {
            let (v, b1) = x.overflowing_sub(*y);
            let (v, b2) = v.overflowing_sub(borrow as u32);
            *x = v;
            borrow = u64::from(b1 || b2);
        }
        self.trim_len();
    }

    /// Shrink `len` past zero limbs at the top.
    fn trim_len(&mut self) {
        while self.len > 0 && self.limb(self.len - 1) == 0 {
            self.len -= 1;
        }
    }

    fn shl(&mut self, bits: usize) {
        let limbs = bits / 32;
        let b = (bits % 32) as u32;
        let n = (self.len + limbs + 1).min(N);
        for i in (0..n).rev() {
            let hi = if i >= limbs { self.limb(i - limbs) } else { 0 };
            let lo = if i > limbs { self.limb(i - limbs - 1) } else { 0 };
            let v = if b == 0 { hi } else { (hi << b) | (lo >> (32 - b)) };
            if let Some(x) = self.d.get_mut(i) {
                *x = v;
            }
        }
        self.len = n;
        self.trim_len();
    }

    /// How many bits: the top one set is bit `bits() - 1`.
    fn bits(&self) -> usize {
        let mut i = self.len;
        while i > 0 {
            i -= 1;
            let x = self.limb(i);
            if x != 0 {
                return 32 * i + 32 - x.leading_zeros() as usize;
            }
        }
        0
    }

    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.len.max(other.len);
        let mut i = n;
        while i > 0 {
            i -= 1;
            match self.limb(i).cmp(&other.limb(i)) {
                Ordering::Equal => {}
                unequal => return unequal,
            }
        }
        Ordering::Equal
    }
}

// Text as numbers.

/// Rust's `char::is_whitespace`.
fn is_space(c: u32) -> bool {
    matches!(
        c,
        0x09..=0x0d | 0x20 | 0x85 | 0xa0 | 0x1680 | 0x2000..=0x200a | 0x2028 | 0x2029 | 0x202f | 0x205f | 0x3000
    )
}

/// The character at the start of UTF-8 `s`, and its length in bytes.
fn first_char(s: &[u8]) -> Option<(u32, usize)> {
    let b0 = u32::from(*s.first()?);
    let (len, init) = match b0 {
        0x00..=0x7f => return Some((b0, 1)),
        0xc0..=0xdf => (2, b0 & 0x1f),
        0xe0..=0xef => (3, b0 & 0x0f),
        _ => (4, b0 & 0x07),
    };
    let mut c = init;
    for i in 1..len {
        c = (c << 6) | (u32::from(*s.get(i)?) & 0x3f);
    }
    Some((c, len))
}

/// The character at the end of UTF-8 `s`, and its length in bytes.
fn last_char(s: &[u8]) -> Option<(u32, usize)> {
    let mut start = s.len().checked_sub(1)?;
    while start > 0 && s.get(start).is_some_and(|b| b & 0xc0 == 0x80) {
        start -= 1;
    }
    first_char(s.get(start..)?)
}

/// UTF-8 `s` without white space around it (Rust's `str::trim`).
pub fn trim(s: &[u8]) -> &[u8] {
    let mut s = s;
    while let Some((c, len)) = first_char(s)
        && is_space(c)
    {
        s = s.get(len..).unwrap_or(&[]);
    }
    while let Some((c, len)) = last_char(s)
        && is_space(c)
    {
        s = s.get(..s.len() - len).unwrap_or(&[]);
    }
    s
}

/// An Int as `int(s)` reads it: around white space, an optional sign and
/// digits (Rust's `str::parse` after `trim`).
pub fn parse_int(s: &[u8]) -> Option<i64> {
    let s = trim(s);
    let (negative, digits) = match s.first() {
        Some(b'-') => (true, s.get(1..)?),
        Some(b'+') => (false, s.get(1..)?),
        _ => (false, s),
    };
    if digits.is_empty() {
        return None;
    }
    let mut n: i64 = 0;
    for &b in digits {
        let d = i64::from(b.wrapping_sub(b'0'));
        if d > 9 {
            return None;
        }
        n = n.checked_mul(10)?;
        n = if negative {
            n.checked_sub(d)?
        } else {
            n.checked_add(d)?
        };
    }
    Some(n)
}

/// Significant digits kept when parsing a float: past them only whether
/// any is not zero counts. A float's halfway points have at most 767.
const MAX_DIGITS: usize = 800;

/// A Float as `float(s)` reads it: around white space, as Rust's
/// `str::parse` reads one (correctly rounded; `inf`, `infinity` and
/// `nan` in any case).
pub fn parse_float(s: &[u8]) -> Option<f64> {
    let s = trim(s);
    let (negative, s) = match s.first() {
        Some(b'-') => (true, s.get(1..)?),
        Some(b'+') => (false, s.get(1..)?),
        _ => (false, s),
    };
    if s.is_empty() {
        return None;
    }
    let sign = |x: f64| if negative { -x } else { x };
    let Some(x) = parse_decimal(s) else {
        let lower = |word: &[u8]| {
            s.len() == word.len() && s.iter().zip(word).all(|(a, b)| a.to_ascii_lowercase() == *b)
        };
        if lower(b"inf") || lower(b"infinity") {
            return Some(sign(f64::INFINITY));
        }
        if lower(b"nan") {
            return Some(sign(f64::NAN));
        }
        return None;
    };
    Some(sign(x))
}

/// Digits with an optional point and exponent, as a positive float.
fn parse_decimal(s: &[u8]) -> Option<f64> {
    let mut num = Big::<PARSE_LIMBS>::from(0);
    // The digits kept, as num and then chunk: num * 10^chunk_len + chunk.
    let mut chunk = 0u32;
    let mut chunk_len = 0;
    // The first 19 of them.
    let mut first = 0u64;
    // That times 10^exp is the number (but for digits past MAX_DIGITS).
    let mut kept = 0usize;
    let mut digits = 0usize;
    let mut exp: i64 = 0;
    let mut dropped = false;
    let mut point = false;
    let mut rest = s;
    while let Some((&b, after)) = rest.split_first() {
        match b {
            b'0'..=b'9' => {
                digits += 1;
                if kept == 0 && b == b'0' {
                    // A leading zero.
                } else if kept < MAX_DIGITS {
                    let d = b - b'0';
                    chunk = chunk * 10 + u32::from(d);
                    chunk_len += 1;
                    if chunk_len == 9 {
                        num.mul_small(1_000_000_000);
                        num.add_small(chunk);
                        (chunk, chunk_len) = (0, 0);
                    }
                    if kept < 19 {
                        first = first * 10 + u64::from(d);
                    }
                    kept += 1;
                } else {
                    dropped |= b != b'0';
                    if !point {
                        exp += 1;
                    }
                    rest = after;
                    continue;
                }
                if point {
                    exp -= 1;
                }
            }
            b'.' if !point => point = true,
            _ => break,
        }
        rest = after;
    }
    if digits == 0 {
        return None;
    }
    if let Some((&b, after)) = rest.split_first()
        && (b == b'e' || b == b'E')
    {
        let (negative, after) = match after.first() {
            Some(b'-') => (true, after.get(1..)?),
            Some(b'+') => (false, after.get(1..)?),
            _ => (false, after),
        };
        if after.is_empty() {
            return None;
        }
        let mut e: i64 = 0;
        for &b in after {
            if !b.is_ascii_digit() {
                return None;
            }
            // Past this, every number is 0 or infinite anyway.
            if e < 1 << 32 {
                e = e * 10 + i64::from(b - b'0');
            }
        }
        exp += if negative { -e } else { e };
        rest = &[];
    }
    if !rest.is_empty() {
        return None;
    }
    if kept == 0 {
        return Some(0.0);
    }
    // Few digits and a small exponent: both exact as floats, so one
    // multiplication or division rounds correctly (Clinger's fast path).
    if !dropped && kept <= 15 && (-22..=22).contains(&exp) {
        let mut scale = 1.0;
        for _ in 0..exp.unsigned_abs() {
            scale *= 10.0;
        }
        let x = first as f64;
        return Some(if exp < 0 { x / scale } else { x * scale });
    }
    num.mul_pow10(chunk_len);
    num.add_small(chunk);
    if dropped {
        // Past the digits kept, something: as if one more digit, 1.
        num.mul_small(10);
        num.add_small(1);
        kept += 1;
        exp -= 1;
    }
    // The number is below 10^magnitude, and at least a tenth of that.
    let magnitude = kept as i64 + exp;
    if magnitude > 310 {
        return Some(f64::INFINITY);
    }
    if magnitude < -324 {
        return Some(0.0);
    }
    // num / den, scaled by 2^b to a quotient of 54 or 55 bits.
    let mut den = Big::<PARSE_LIMBS>::from(1);
    if exp >= 0 {
        num.mul_pow10(exp as usize);
    } else {
        den.mul_pow10(exp.unsigned_abs() as usize);
    }
    let b = num.bits() as i64 - den.bits() as i64 - 54;
    if b < 0 {
        num.shl(b.unsigned_abs() as usize);
    } else {
        den.shl(b as usize);
    }
    let mut q: u64 = 0;
    for i in (0..55).rev() {
        let mut t = den;
        t.shl(i);
        if num.cmp(&t) != Ordering::Less {
            num.sub(&t);
            q |= 1 << i;
        }
    }
    let inexact = !num.is_zero();
    // q * 2^b, and a bit more if inexact: round it to 53 bits, or fewer
    // for the smallest numbers.
    let mut shift = (64 - q.leading_zeros()) as i64 - 53;
    let mut e2 = b + shift;
    if e2 < -1074 {
        shift += -1074 - e2;
        e2 = -1074;
    }
    if shift >= 64 {
        return Some(0.0);
    }
    let mut m = q >> shift;
    let rem = q & ((1u64 << shift) - 1);
    let half = 1u64 << (shift - 1);
    if rem > half || (rem == half && (inexact || m & 1 == 1)) {
        m += 1;
    }
    if m == 1 << 53 {
        m >>= 1;
        e2 += 1;
    }
    if m < 1 << 52 {
        // Subnormal (e2 is -1074), or zero.
        return Some(f64::from_bits(m));
    }
    let biased = e2 + 1075;
    if biased >= 2047 {
        return Some(f64::INFINITY);
    }
    Some(f64::from_bits(((biased as u64) << 52) | (m - (1 << 52))))
}

// Strings as source text.

/// Characters shown as `\u{..}` when quoted: control characters, and
/// ones that show nothing or change how text around them shows (zero
/// width, direction marks and overrides, the byte order mark).
fn hidden(c: u32) -> bool {
    matches!(
        c,
        0x00..=0x1f
            | 0x7f..=0x9f
            | 0xad
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x206f
            | 0xfeff
            | 0xfff9..=0xfffb
    )
}

/// Character `c` (of UTF-8 bytes `bytes`) as it shows inside a literal
/// quoted by `quote_byte` (`"` or `'`).
fn escape(c: u32, bytes: &[u8], quote_byte: u8, out: &mut Out) {
    match c {
        0 => out.push_all(b"\\0"),
        0x09 => out.push_all(b"\\t"),
        0x0a => out.push_all(b"\\n"),
        0x0d => out.push_all(b"\\r"),
        0x5c => out.push_all(b"\\\\"),
        c if c == u32::from(quote_byte) => {
            out.push(b'\\');
            out.push(quote_byte);
        }
        c if hidden(c) => {
            out.push_all(b"\\u{");
            hex(u64::from(c), 0, out);
            out.push(b'}');
        }
        _ => out.push_all(bytes),
    }
}

/// UTF-8 `s` as a Squire string literal: in double quotes, with `\0`,
/// `\t`, `\n`, `\r`, `\\` and `\"`, and `\u{..}` (lowercase hex) for the
/// `hidden` characters. At most `6 * s.len() + 2` bytes.
pub fn quote(s: &[u8], out: &mut Out) {
    out.push(b'"');
    let mut rest = s;
    while let Some((c, len)) = first_char(rest) {
        escape(c, rest.get(..len).unwrap_or(&[]), b'"', out);
        rest = rest.get(len..).unwrap_or(&[]);
    }
    out.push(b'"');
}

/// A character as a Squire literal: in single quotes, escaped as
/// [`quote`] escapes it but for `\'` in place of `\"`. At most 12 bytes.
pub fn quote_char(c: u32, out: &mut Out) {
    // Its UTF-8 bytes (a Char is a scalar value).
    let mut bytes = [0u8; 4];
    let len = match c {
        0..=0x7f => {
            bytes[0] = c as u8;
            1
        }
        0x80..=0x7ff => {
            bytes[0] = 0xc0 | (c >> 6) as u8;
            bytes[1] = 0x80 | (c & 0x3f) as u8;
            2
        }
        0x800..=0xffff => {
            bytes[0] = 0xe0 | (c >> 12) as u8;
            bytes[1] = 0x80 | ((c >> 6) & 0x3f) as u8;
            bytes[2] = 0x80 | (c & 0x3f) as u8;
            3
        }
        _ => {
            bytes[0] = 0xf0 | ((c >> 18) & 0x07) as u8;
            bytes[1] = 0x80 | ((c >> 12) & 0x3f) as u8;
            bytes[2] = 0x80 | ((c >> 6) & 0x3f) as u8;
            bytes[3] = 0x80 | (c & 0x3f) as u8;
            4
        }
    };
    out.push(b'\'');
    escape(c, bytes.get(..len).unwrap_or(&[]), b'\'', out);
    out.push(b'\'');
}
