//! Number, size, permission and time formatting shared by all front ends.

use std::borrow::Cow;
use std::ffi::CStr;

use unicode_width::UnicodeWidthChar;

/// How sizes and counts are presented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NumberFormat {
    /// Use powers of 1000 (KB, MB, ...) instead of powers of 1024 (KiB, ...).
    pub si: bool,
    /// Thousands separator for full byte counts.
    pub thousands_sep: char,
}

impl NumberFormat {
    /// Reads the thousands separator from the process locale. Must be called
    /// after `setlocale(LC_ALL, "")`. A missing or multi-byte separator falls
    /// back to `.`, which is the documented default.
    pub fn from_locale(si: bool) -> NumberFormat {
        // SAFETY: localeconv() returns a pointer to static storage that stays
        // valid until the next setlocale/localeconv call; we copy out of it
        // immediately on this (the only) thread that changes the locale.
        let sep = unsafe {
            let lc = libc::localeconv();
            if lc.is_null() || (*lc).thousands_sep.is_null() {
                None
            } else {
                let bytes = CStr::from_ptr((*lc).thousands_sep).to_bytes();
                match bytes {
                    [b] if b.is_ascii() => Some(*b as char),
                    _ => None,
                }
            }
        };
        NumberFormat {
            si,
            thousands_sep: sep.unwrap_or('.'),
        }
    }

    /// Converts a byte count into a value below 1000 (or 1024) and a unit.
    pub fn scale(&self, bytes: u64) -> (f32, &'static str) {
        let r = bytes as f32;
        if self.si {
            if r < 1000.0 {
                (r, " B")
            } else if r < 1e6 {
                (r / 1e3, "KB")
            } else if r < 1e9 {
                (r / 1e6, "MB")
            } else if r < 1e12 {
                (r / 1e9, "GB")
            } else if r < 1e15 {
                (r / 1e12, "TB")
            } else if r < 1e18 {
                (r / 1e15, "PB")
            } else {
                (r / 1e18, "EB")
            }
        } else if r < 1000.0 {
            (r, "  B")
        } else if r < 1023e3 {
            (r / 1024.0, "KiB")
        } else if r < 1023e6 {
            (r / 1_048_576.0, "MiB")
        } else if r < 1023e9 {
            (r / 1_073_741_824.0, "GiB")
        } else if r < 1023e12 {
            (r / 1_099_511_627_776.0, "TiB")
        } else if r < 1023e15 {
            (r / 1_125_899_906_842_624.0, "PiB")
        } else {
            (r / 1_152_921_504_606_846_976.0, "EiB")
        }
    }

    /// `xxx.x UNIT`, the compact size representation.
    pub fn size(&self, bytes: u64) -> String {
        let (v, unit) = self.scale(bytes);
        format!("{v:5.1} {unit}")
    }

    /// An integer with thousands separators.
    pub fn full(&self, n: u64) -> String {
        let digits = n.to_string();
        let mut out = String::with_capacity(digits.len() + digits.len() / 3);
        for (i, d) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(self.thousands_sep);
            }
            out.push(d);
        }
        out
    }
}

/// Formats a file mode the way `ls -l` does, e.g. `drwxr-xr-x`.
pub fn fmt_mode(mode: u16) -> String {
    // mode_t is 16 bits wide on some platforms and 32 on others.
    let mode = libc::mode_t::from(mode);
    let kind = match mode & libc::S_IFMT {
        libc::S_IFDIR => 'd',
        libc::S_IFREG => '-',
        libc::S_IFLNK => 'l',
        libc::S_IFIFO => 'p',
        libc::S_IFSOCK => 's',
        libc::S_IFCHR => 'c',
        libc::S_IFBLK => 'b',
        _ => '?',
    };
    let mut s = String::with_capacity(10);
    s.push(kind);
    for (bit, ch) in [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ] {
        s.push(if mode & bit != 0 { ch } else { '-' });
    }
    s
}

unsafe extern "C" {
    fn tzset();
}

/// Loads the local time zone rules (from `TZ` or the system default). Must be
/// called once before [`fmt_mtime`] is used.
pub fn init_timezone() {
    // SAFETY: tzset only reads the environment and updates libc's time zone
    // state; it is called before any time formatting takes place.
    unsafe { tzset() }
}

/// Formats a modification time as `YYYY-MM-DD HH:MM:SS +ZZZZ` in local time.
/// Returns `None` when the value cannot be represented as a local time.
pub fn fmt_mtime(secs: u64) -> Option<String> {
    let t = libc::time_t::try_from(secs).ok()?;
    // SAFETY: `tm` is fully written by localtime_r on success, which we check;
    // strftime writes at most `buf.len()` bytes and returns the length used.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            return None;
        }
        let mut buf = [0u8; 64];
        let n = libc::strftime(
            buf.as_mut_ptr().cast(),
            buf.len(),
            c"%Y-%m-%d %H:%M:%S %z".as_ptr(),
            &tm,
        );
        if n == 0 {
            return None;
        }
        Some(String::from_utf8_lossy(&buf[..n]).into_owned())
    }
}

/// Converts a raw file name or path for display. Invalid UTF-8 sequences are
/// shown as U+FFFD; the raw bytes stay untouched everywhere else.
pub fn display_bytes(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

/// Terminal column width of a character as drawn on screen. Control
/// characters are drawn as a single replacement glyph.
pub fn char_width(c: char) -> usize {
    if c.is_control() {
        1
    } else {
        c.width().unwrap_or(0)
    }
}

/// Terminal column width of a string.
pub fn str_width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// Shortens a string to at most `width` columns by replacing its middle with
/// `...`. Strings that fit are returned unchanged.
pub fn crop(s: &str, width: usize) -> Cow<'_, str> {
    if str_width(s) <= width {
        return Cow::Borrowed(s);
    }
    if width <= 3 {
        return Cow::Owned(take_width(s.chars(), width).into_iter().collect());
    }
    let head_width = (width / 2).saturating_sub(3);
    let head = take_width(s.chars(), head_width);
    let used = head.iter().copied().map(char_width).sum::<usize>() + 3;
    let mut tail = take_width(s.chars().rev(), width - used);
    tail.reverse();
    let mut out: String = head.into_iter().collect();
    out.push_str("...");
    out.extend(tail);
    Cow::Owned(out)
}

/// Collects characters while they fit into `width` columns.
fn take_width(chars: impl Iterator<Item = char>, width: usize) -> Vec<char> {
    let mut used = 0;
    let mut out = Vec::new();
    for c in chars {
        let w = char_width(c);
        if used + w > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// Splits `text` at spaces into lines of at most `width` columns, at most
/// `max` of them; longer words are cropped.
pub fn wrap_words(text: &str, width: usize, max: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match lines.last_mut() {
            Some(line) if str_width(line) + 1 + str_width(word) <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(crop(word, width).into_owned()),
        }
    }
    if lines.len() > max {
        lines.truncate(max);
        let last = lines.last_mut().expect("max is not 0");
        while str_width(last) + 4 > width {
            last.pop();
        }
        last.push_str(" ...");
    }
    lines
}

/// Pads a string with spaces on the right up to `width` columns.
pub fn pad_right(s: &str, width: usize) -> String {
    let w = str_width(s);
    let mut out = s.to_owned();
    out.extend(std::iter::repeat_n(' ', width.saturating_sub(w)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const IEC: NumberFormat = NumberFormat {
        si: false,
        thousands_sep: '.',
    };
    const SI: NumberFormat = NumberFormat {
        si: true,
        thousands_sep: ',',
    };

    #[test]
    fn iec_sizes_switch_units_just_below_1024() {
        assert_eq!(IEC.size(0), "  0.0   B");
        assert_eq!(IEC.size(999), "999.0   B");
        assert_eq!(IEC.size(1000), "  1.0 KiB");
        assert_eq!(IEC.size(4096), "  4.0 KiB");
        assert_eq!(IEC.size(1_022_999), "999.0 KiB");
        assert_eq!(IEC.size(1_023_000), "  1.0 MiB");
        assert_eq!(IEC.size(1_610_612_736), "  1.5 GiB");
        assert_eq!(IEC.size(i64::MAX as u64), "  8.0 EiB");
    }

    #[test]
    fn si_sizes_use_powers_of_ten() {
        assert_eq!(SI.size(999), "999.0  B");
        assert_eq!(SI.size(1000), "  1.0 KB");
        assert_eq!(SI.size(2_500_000), "  2.5 MB");
        assert_eq!(SI.size(1_000_000_000_000_000_000), "  1.0 EB");
    }

    #[test]
    fn full_numbers_have_separators() {
        assert_eq!(IEC.full(0), "0");
        assert_eq!(IEC.full(999), "999");
        assert_eq!(IEC.full(1000), "1.000");
        assert_eq!(SI.full(1_234_567), "1,234,567");
        assert_eq!(IEC.full(i64::MAX as u64), "9.223.372.036.854.775.807");
    }

    #[test]
    fn modes_render_like_ls() {
        assert_eq!(fmt_mode(0o040755), "drwxr-xr-x");
        assert_eq!(fmt_mode(0o100644), "-rw-r--r--");
        assert_eq!(fmt_mode(0o120777), "lrwxrwxrwx");
        assert_eq!(fmt_mode(0o010600), "prw-------");
        assert_eq!(fmt_mode(0o000000), "?---------");
    }

    #[test]
    fn crop_keeps_short_strings_and_splits_long_ones() {
        assert_eq!(crop("abcdef", 6), "abcdef");
        assert_eq!(
            crop("abcdefghijklmnopqrstuvwxyz", 20),
            "abcdefg...qrstuvwxyz"
        );
        assert_eq!(str_width(&crop("abcdefghijklmnopqrstuvwxyz", 20)), 20);
        assert_eq!(crop("abcdefgh", 3), "abc");
    }

    #[test]
    fn crop_respects_double_width_characters() {
        let s = "日本語のファイル名がとても長い場合";
        let c = crop(s, 16);
        assert!(str_width(&c) <= 16, "{c}");
        assert!(c.starts_with("日本"));
        assert!(c.ends_with("場合"));
        assert!(c.contains("..."));
    }

    #[test]
    fn mtime_formats_in_local_time() {
        // SAFETY: no other test reads or writes the environment.
        unsafe { std::env::set_var("TZ", "UTC") };
        init_timezone();
        assert_eq!(fmt_mtime(0).unwrap(), "1970-01-01 00:00:00 +0000");
        assert_eq!(
            fmt_mtime(1_600_000_000).unwrap(),
            "2020-09-13 12:26:40 +0000"
        );
        assert_eq!(fmt_mtime(u64::MAX), None);
    }
}
