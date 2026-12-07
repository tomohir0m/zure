//! Extract numbers from text output, independent of Fortran formatting.

use regex::Regex;

#[derive(Debug, Clone)]
pub struct Line {
    pub no: usize,
    pub nums: Vec<f64>,
    /// Text with numbers replaced by `#`, whitespace collapsed.
    pub skel: String,
}

pub fn parse_text(text: &str, ignore: &[Regex]) -> Vec<Line> {
    let mut out = Vec::new();
    for (i, l) in text.lines().enumerate() {
        if ignore.iter().any(|r| r.is_match(l)) {
            continue;
        }
        let (nums, skel) = scan_line(l);
        if nums.is_empty() && skel.is_empty() {
            continue;
        }
        out.push(Line { no: i + 1, nums, skel });
    }
    out
}

fn ident(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

pub fn scan_line(s: &str) -> (Vec<f64>, String) {
    let b = s.as_bytes();
    let n = b.len();
    let mut nums = Vec::new();
    let mut skel = String::new();
    let mut i = 0;
    while i < n {
        let prev = if i > 0 { Some(b[i - 1]) } else { None };
        let boundary = prev.map_or(true, |p| !(ident(p) || p == b'.'));
        let sign_ok = prev.map_or(true, |p| !(ident(p) || p == b'.' || p == b')'));
        let c = b[i];
        if boundary && (c.is_ascii_digit() || c == b'.' || ((c == b'-' || c == b'+') && sign_ok))
        {
            if let Some((v, end)) = parse_num(b, i) {
                if end >= n || !ident(b[end]) {
                    nums.push(v);
                    skel.push('#');
                    i = end;
                    continue;
                }
            }
        }
        if boundary {
            if let Some((v, end)) = parse_special(b, i) {
                nums.push(v);
                skel.push('#');
                i = end;
                continue;
            }
        }
        if c.is_ascii_whitespace() {
            if !skel.is_empty() && !skel.ends_with(' ') {
                skel.push(' ');
            }
            i += 1;
            continue;
        }
        // copy one UTF-8 char
        let len = utf8_len(c);
        skel.push_str(&String::from_utf8_lossy(&b[i..(i + len).min(n)]));
        i += len;
    }
    let skel = skel.trim_end().to_string();
    (nums, skel)
}

fn utf8_len(c: u8) -> usize {
    match c {
        0xF0..=0xFF => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// Parse a Fortran-style number at `i`. Returns value and end offset.
pub fn parse_num(b: &[u8], mut i: usize) -> Option<(f64, usize)> {
    let n = b.len();
    let mut s = String::new();
    if i < n && (b[i] == b'-' || b[i] == b'+') {
        s.push(b[i] as char);
        i += 1;
    }
    let mut digits = 0;
    while i < n && b[i].is_ascii_digit() {
        s.push(b[i] as char);
        i += 1;
        digits += 1;
    }
    let mut dot = false;
    if i < n && b[i] == b'.' {
        // avoid swallowing Fortran operators like 1.EQ.
        if i + 1 < n && b[i + 1].is_ascii_alphabetic() && !matches!(b[i + 1], b'e' | b'E' | b'd' | b'D')
        {
            return if digits > 0 { s.parse().ok().map(|v| (v, i)) } else { None };
        }
        dot = true;
        s.push('.');
        i += 1;
        while i < n && b[i].is_ascii_digit() {
            s.push(b[i] as char);
            i += 1;
            digits += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    // exponent with letter
    if i < n && matches!(b[i], b'e' | b'E' | b'd' | b'D' | b'q' | b'Q') {
        let mut j = i + 1;
        let mut e = String::from("e");
        if j < n && (b[j] == b'-' || b[j] == b'+') {
            e.push(b[j] as char);
            j += 1;
        }
        let st = j;
        while j < n && b[j].is_ascii_digit() {
            e.push(b[j] as char);
            j += 1;
        }
        if j > st {
            s.push_str(&e);
            i = j;
        }
    } else if dot && i < n && (b[i] == b'-' || b[i] == b'+') {
        // Fortran 0.123-100 (3-digit exponent without letter)
        let mut j = i + 1;
        while j < n && b[j].is_ascii_digit() {
            j += 1;
        }
        if j - i - 1 >= 3 {
            s.push('e');
            s.push_str(std::str::from_utf8(&b[i..j]).ok()?);
            i = j;
        }
    }
    s.parse::<f64>().ok().map(|v| (v, i))
}

fn parse_special(b: &[u8], i: usize) -> Option<(f64, usize)> {
    let rest = &b[i..];
    let (neg, off) = match rest.first() {
        Some(b'-') => (true, 1),
        Some(b'+') => (false, 1),
        _ => (false, 0),
    };
    let r = &rest[off..];
    let lower: Vec<u8> = r.iter().take(8).map(|c| c.to_ascii_lowercase()).collect();
    let (v, len) = if lower.starts_with(b"nan") {
        (f64::NAN, 3)
    } else if lower.starts_with(b"infinity") {
        (f64::INFINITY, 8)
    } else if lower.starts_with(b"inf") {
        (f64::INFINITY, 3)
    } else {
        return None;
    };
    let end = i + off + len;
    if end < b.len() && ident(b[end]) {
        return None;
    }
    Some((if neg { -v } else { v }, end))
}

/// Parse a single token (trace values).
pub fn parse_token(t: &str) -> Option<f64> {
    let b = t.as_bytes();
    if let Some((v, end)) = parse_num(b, 0) {
        if end == b.len() {
            return Some(v);
        }
    }
    parse_special(b, 0).filter(|&(_, e)| e == b.len()).map(|(v, _)| v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let (n, s) = scan_line("  T=  1.5D+02 x -0.0 3.0-100 NaN  12 U37 -Infinity");
        assert_eq!(n.len(), 6);
        assert_eq!(n[0], 150.0);
        assert!(n[1] == 0.0 && n[1].is_sign_negative());
        assert_eq!(n[2], 3.0e-100);
        assert!(n[3].is_nan());
        assert_eq!(n[4], 12.0);
        assert_eq!(n[5], f64::NEG_INFINITY);
        assert_eq!(s, "T= # x # # # # U37 #");
    }

    #[test]
    fn signs_and_ops() {
        let (n, s) = scan_line("step 10: x=-1.25E-3, y=+.5");
        assert_eq!(n, vec![10.0, -1.25e-3, 0.5]);
        assert_eq!(s, "step #: x=#, y=#");
    }

    #[test]
    fn tokens() {
        assert_eq!(parse_token("1.0000000000000000E+003"), Some(1000.0));
        assert_eq!(parse_token("-7"), Some(-7.0));
        assert!(parse_token("NaN").unwrap().is_nan());
        assert_eq!(parse_token("abc"), None);
    }
}
