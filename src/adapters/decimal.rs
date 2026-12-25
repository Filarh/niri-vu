//! Fast text for short decimal numbers, such as the rounded values of a border frame. The general
//! float formatter has to search for the shortest digits, which cost more than the whole meter.

use std::io::{self, Write};

/// Decimals the frames are rounded to at most.
const DECIMALS: usize = 4;
const SCALE: u32 = 10u32.pow(DECIMALS as u32);

/// Writes exactly what `write!(out, "{x}")` would.
pub fn write_decimal(out: &mut Vec<u8>, x: f64) -> io::Result<()> {
    let scaled = (x * f64::from(SCALE)).round();
    // The saturating cast also sends NaN, infinities and negative numbers to the formatter.
    let digits = scaled as u32;
    if x.is_sign_negative() || f64::from(digits) / f64::from(SCALE) != x {
        return write!(out, "{x}");
    }

    write_integer(out, digits / SCALE);
    let mut fraction = digits % SCALE;
    if fraction > 0 {
        let mut text = [b'0'; DECIMALS];
        for digit in text.iter_mut().rev() {
            *digit += (fraction % 10) as u8;
            fraction /= 10;
        }
        let len = text.iter().rposition(|d| *d != b'0').map_or(0, |i| i + 1);
        out.push(b'.');
        out.extend_from_slice(&text[..len]);
    }
    Ok(())
}

fn write_integer(out: &mut Vec<u8>, x: u32) {
    if x >= 10 {
        write_integer(out, x / 10);
    }
    out.push(b'0' + (x % 10) as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_same_text_as_the_formatter() {
        let rounded = [1., 10., 100., 1000., 10_000.]
            .iter()
            .flat_map(|k| (0..=45_000).map(move |i| f64::from(i) / k));
        let others = [
            -0.,
            -0.5,
            1. / 3.,
            1e-9,
            1e9,
            f64::MAX,
            f64::MIN_POSITIVE,
            f64::NAN,
            f64::INFINITY,
        ];
        let mut out = Vec::new();
        for x in rounded.chain(others) {
            out.clear();
            write_decimal(&mut out, x).unwrap();
            assert_eq!(String::from_utf8_lossy(&out), x.to_string());
        }
    }
}
