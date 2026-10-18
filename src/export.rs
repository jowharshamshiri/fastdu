//! Streaming JSON export of scan results.

use std::io::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cli::{PROGRAM, VERSION};
use crate::model::Flags;
use crate::scan::Item;

/// Writes items in the JSON export format as they arrive.
pub struct Exporter<W: Write> {
    out: W,
    extended: bool,
    /// Device of every open directory, outermost first.
    devs: Vec<u64>,
    items: u64,
    closed: bool,
}

impl<W: Write> Exporter<W> {
    /// `extended` includes uid, gid, mode and mtime of every item.
    pub fn new(out: W, extended: bool) -> Exporter<W> {
        Exporter {
            out,
            extended,
            devs: Vec::new(),
            items: 0,
            closed: false,
        }
    }

    /// Number of items written so far.
    pub fn items(&self) -> u64 {
        self.items
    }

    pub fn item(&mut self, item: &Item<'_>) -> io::Result<()> {
        assert!(!self.closed, "item after the root directory was closed");
        if self.items == 0 {
            let timestamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            write!(
                self.out,
                "[1,1,{{\"progname\":\"{PROGRAM}\",\"progver\":\"{VERSION}\",\"timestamp\":{timestamp}}}"
            )?;
        }
        self.items += 1;
        self.out.write_all(b",\n")?;
        let is_dir = item.flags.contains(Flags::DIR);
        if is_dir {
            self.out.write_all(b"[")?;
        }
        self.write_info(item)?;
        if is_dir {
            self.devs.push(item.dev);
        }
        Ok(())
    }

    pub fn leave(&mut self) -> io::Result<()> {
        self.devs.pop().expect("leave without an open directory");
        if self.devs.is_empty() {
            self.closed = true;
            self.out.write_all(b"]]")?;
            self.out.flush()
        } else {
            self.out.write_all(b"]")
        }
    }

    /// Flushes and returns the writer. Fails if the export is incomplete.
    pub fn into_inner(mut self) -> io::Result<W> {
        assert!(
            self.closed,
            "export finished before the root directory was closed"
        );
        self.out.flush()?;
        Ok(self.out)
    }

    fn write_info(&mut self, item: &Item<'_>) -> io::Result<()> {
        let out = &mut self.out;
        out.write_all(b"{\"name\":\"")?;
        write_escaped(out, item.name)?;
        out.write_all(b"\"")?;
        if item.asize != 0 {
            write!(out, ",\"asize\":{}", item.asize)?;
        }
        if item.size != 0 {
            write!(out, ",\"dsize\":{}", item.size)?;
        }
        if item.dev != self.devs.last().copied().unwrap_or(0) {
            write!(out, ",\"dev\":{}", item.dev)?;
        }
        write!(out, ",\"ino\":{}", item.ino)?;
        if let Some(e) = item.ext.filter(|_| self.extended) {
            write!(
                out,
                ",\"uid\":{},\"gid\":{},\"mode\":{},\"mtime\":{}",
                e.uid, e.gid, e.mode, e.mtime
            )?;
        }
        let f = item.flags;
        if f.contains(Flags::HLNKC) {
            out.write_all(b",\"hlnkc\":true")?;
        }
        if f.contains(Flags::ERR) {
            out.write_all(b",\"read_error\":true")?;
        }
        // Excluded and unreadable items are of unknown type.
        if !f.intersects(Flags::DIR | Flags::FILE | Flags::ERR | Flags::EXCLUDED_ANY) {
            out.write_all(b",\"notreg\":true")?;
        }
        if f.contains(Flags::EXL) {
            out.write_all(b",\"excluded\":\"pattern\"")?;
        } else if f.contains(Flags::OTHFS) {
            out.write_all(b",\"excluded\":\"otherfs\"")?;
        } else if f.contains(Flags::KERNFS) {
            out.write_all(b",\"excluded\":\"kernfs\"")?;
        } else if f.contains(Flags::FRMLNK) {
            out.write_all(b",\"excluded\":\"frmlnk\"")?;
        }
        out.write_all(b"}")
    }
}

/// Writes a JSON string body. Bytes that are not control characters are
/// copied as-is, so names that are not valid UTF-8 survive a round trip.
fn write_escaped(out: &mut impl Write, s: &[u8]) -> io::Result<()> {
    let mut start = 0;
    for (i, &b) in s.iter().enumerate() {
        let esc: &[u8] = match b {
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            0x08 => b"\\b",
            b'\t' => b"\\t",
            0x0c => b"\\f",
            b'\\' => b"\\\\",
            b'"' => b"\\\"",
            0..=0x1f | 0x7f => b"",
            _ => continue,
        };
        out.write_all(&s[start..i])?;
        if esc.is_empty() {
            write!(out, "\\u00{b:02x}")?;
        } else {
            out.write_all(esc)?;
        }
        start = i + 1;
    }
    out.write_all(&s[start..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Ext;

    fn item(name: &'static [u8], flags: Flags) -> Item<'static> {
        Item {
            name,
            flags,
            size: 0,
            asize: 0,
            ino: 1,
            dev: 5,
            ext: None,
        }
    }

    fn body(out: &[u8]) -> String {
        let s = String::from_utf8_lossy(out).into_owned();
        s.split_once(",\n")
            .map(|(_, rest)| format!(",\n{rest}"))
            .unwrap()
    }

    #[test]
    fn escapes_control_characters_and_keeps_raw_bytes() {
        let mut out = Vec::new();
        write_escaped(&mut out, b"a\"b\\c\nd\x01\x7f\xff").unwrap();
        assert_eq!(out, b"a\\\"b\\\\c\\nd\\u0001\\u007f\xff");
    }

    #[test]
    fn writes_nested_structure_and_elides_defaults() {
        let mut e = Exporter::new(Vec::new(), false);
        let mut root = item(b"/r", Flags::DIR);
        root.size = 4096;
        root.asize = 4096;
        e.item(&root).unwrap();
        let mut f = item(b"f", Flags::FILE | Flags::HLNKC);
        f.asize = 3;
        f.ext = Some(Ext::default());
        e.item(&f).unwrap();
        let mut sub = item(b"other", Flags::DIR | Flags::OTHFS);
        sub.dev = 9;
        e.item(&sub).unwrap();
        e.leave().unwrap();
        e.item(&item(b"lnk", Flags::NONE)).unwrap();
        e.item(&item(b"bad", Flags::ERR)).unwrap();
        e.item(&item(b"x", Flags::EXL)).unwrap();
        e.leave().unwrap();
        assert_eq!(e.items(), 6);
        let out = e.into_inner().unwrap();
        assert!(out.starts_with(b"[1,1,{\"progname\":\"fastdu\",\"progver\":\""));
        assert_eq!(
            body(&out),
            ",\n[{\"name\":\"/r\",\"asize\":4096,\"dsize\":4096,\"dev\":5,\"ino\":1}\
             ,\n{\"name\":\"f\",\"asize\":3,\"ino\":1,\"hlnkc\":true}\
             ,\n[{\"name\":\"other\",\"dev\":9,\"ino\":1,\"excluded\":\"otherfs\"}]\
             ,\n{\"name\":\"lnk\",\"ino\":1,\"notreg\":true}\
             ,\n{\"name\":\"bad\",\"ino\":1,\"read_error\":true}\
             ,\n{\"name\":\"x\",\"ino\":1,\"excluded\":\"pattern\"}]]"
        );
    }

    #[test]
    fn extended_fields_only_when_enabled() {
        let mut e = Exporter::new(Vec::new(), true);
        let mut root = item(b"/", Flags::DIR);
        root.ext = Some(Ext {
            mtime: 77,
            uid: 1000,
            gid: 100,
            mode: 0o40755,
        });
        e.item(&root).unwrap();
        e.leave().unwrap();
        let out = e.into_inner().unwrap();
        assert!(
            body(&out)
                .ends_with("\"ino\":1,\"uid\":1000,\"gid\":100,\"mode\":16877,\"mtime\":77}]]")
        );
    }
}
