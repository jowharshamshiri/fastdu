//! Streaming reader for the JSON export format.
//!
//! The reader works on bytes, so file names that are not valid UTF-8 are
//! preserved. Nesting is handled with explicit stacks, so arbitrarily deep
//! input cannot exhaust the call stack. Errors carry the line and the byte
//! offset within that line where they were detected.

use std::io::{self, Read};

use super::{Cancel, Item, Outcome, Output, output_error};
use crate::errors::strerror;
use crate::model::{Ext, Flags};

const BUF_SIZE: usize = 64 * 1024;

enum Stop {
    Aborted,
    Failed(String),
}

type Res<T> = Result<T, Stop>;

struct Parser<'h, R> {
    input: R,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    eof: bool,
    line: u64,
    byte: u64,
    out: &'h mut dyn Output,
    cancel: &'h Cancel,
    /// Full path of the current item, for progress and error reporting.
    path: Vec<u8>,
    last_error: Option<Vec<u8>>,
}

/// Information about one item, as read from its JSON object.
struct Info {
    name: Option<Vec<u8>>,
    has_ino: bool,
    flags: Flags,
    size: u64,
    asize: u64,
    dev: u64,
    ino: u64,
    ext: Option<Ext>,
}

/// Reads an export from `input` and writes its items to `out`. `source` is
/// the file name reported until the first item has been read.
pub fn import<R: Read>(input: R, source: &[u8], cancel: &Cancel, out: &mut dyn Output) -> Outcome {
    let mut p = Parser {
        input,
        buf: vec![0; BUF_SIZE].into_boxed_slice(),
        pos: 0,
        len: 0,
        eof: false,
        line: 1,
        byte: 0,
        out,
        cancel,
        path: source.to_vec(),
        last_error: None,
    };
    let result = p
        .header()
        .and_then(|()| p.items())
        .and_then(|()| p.footer());
    match result {
        Ok(()) => Outcome::Complete,
        Err(Stop::Aborted) => Outcome::Aborted,
        Err(Stop::Failed(message)) => Outcome::Failed {
            path: p.path,
            message,
        },
    }
}

fn output_failure(e: io::Error) -> Stop {
    Stop::Failed(output_error(&e))
}

impl<R: Read> Parser<'_, R> {
    fn err<T>(&self, msg: &str) -> Res<T> {
        Err(Stop::Failed(format!(
            "Line {} byte {}: {}",
            self.line, self.byte, msg
        )))
    }

    /// Makes at least `n` unread bytes available unless the input ends first.
    /// Returns whether they are available.
    fn ensure(&mut self, n: usize) -> Res<bool> {
        while self.len - self.pos < n && !self.eof {
            if self.pos > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
                self.len -= self.pos;
                self.pos = 0;
            }
            // Reading may block for a long time (a pipe); pass on what has
            // been delivered so far.
            self.out.flush(&self.path, self.last_error.as_deref());
            let r = match self.input.read(&mut self.buf[self.len..]) {
                Ok(r) => r,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(Stop::Failed(format!("Read error: {}", strerror(&e))));
                }
            };
            if r == 0 {
                self.eof = true;
            } else if self.buf[self.len..self.len + r].contains(&0) {
                return Err(Stop::Failed("Zero-byte found in JSON stream".to_owned()));
            }
            self.len += r;
        }
        Ok(self.len - self.pos >= n)
    }

    fn peek(&mut self) -> Res<Option<u8>> {
        Ok(if self.ensure(1)? {
            Some(self.buf[self.pos])
        } else {
            None
        })
    }

    /// The next byte; the input ending here is an error.
    fn need(&mut self) -> Res<u8> {
        match self.peek()? {
            Some(c) => Ok(c),
            None => self.err("Unexpected EOF"),
        }
    }

    fn con(&mut self, n: usize) {
        self.pos += n;
        self.byte += n as u64;
    }

    /// Skips whitespace.
    fn cons(&mut self) -> Res<()> {
        loop {
            match self.peek()? {
                Some(b'\n') => {
                    self.pos += 1;
                    self.line += 1;
                    self.byte = 0;
                }
                Some(b' ' | b'\t' | b'\r') => self.con(1),
                _ => return Ok(()),
            }
        }
    }

    fn expect(&mut self, c: u8, msg: &str) -> Res<()> {
        if self.peek()? != Some(c) {
            return self.err(msg);
        }
        self.con(1);
        Ok(())
    }

    fn hex4(&mut self) -> Res<u32> {
        // Called with the 'u' still unread.
        if !self.ensure(5)? {
            return self.err("Unexpected EOF");
        }
        let digits = &self.buf[self.pos + 1..self.pos + 5];
        let mut v = 0u32;
        for &d in digits {
            let n = match d {
                b'0'..=b'9' => d - b'0',
                b'a'..=b'f' => d - b'a' + 10,
                b'A'..=b'F' => d - b'A' + 10,
                _ => return self.err("Invalid character in \\u escape"),
            };
            v = v << 4 | u32::from(n);
        }
        Ok(v)
    }

    fn escape(&mut self, dest: &mut Option<&mut Vec<u8>>) -> Res<()> {
        let c = self.need()?;
        let byte = match c {
            b'"' => b'"',
            b'\\' => b'\\',
            b'/' => b'/',
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'u' => {
                let mut cp = self.hex4()?;
                if (0xdc00..0xe000).contains(&cp) || cp == 0 {
                    return self.err("Invalid character in \\u escape");
                }
                if (0xd800..0xdc00).contains(&cp) {
                    self.con(5);
                    if !self.ensure(2)? || &self.buf[self.pos..self.pos + 2] != b"\\u" {
                        return self.err("Invalid character in \\u escape");
                    }
                    self.con(1);
                    let low = self.hex4()?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return self.err("Invalid character in \\u escape");
                    }
                    cp = 0x10000 + ((cp - 0xd800) << 10) + (low - 0xdc00);
                }
                self.con(5);
                if let Some(d) = dest {
                    let ch = char::from_u32(cp).expect("valid scalar value");
                    let mut tmp = [0u8; 4];
                    d.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                }
                return Ok(());
            }
            _ => return self.err("Invalid escape sequence"),
        };
        self.con(1);
        if let Some(d) = dest {
            d.push(byte);
        }
        Ok(())
    }

    /// Reads a string, appending its contents to `dest` if given.
    fn string(&mut self, mut dest: Option<&mut Vec<u8>>) -> Res<()> {
        if self.need()? != b'"' {
            return self.err("Expected string");
        }
        self.con(1);
        loop {
            let c = self.need()?;
            match c {
                b'"' => {
                    self.con(1);
                    return Ok(());
                }
                b'\\' => {
                    self.con(1);
                    self.escape(&mut dest)?;
                }
                0..=0x1f | 0x7f => return self.err("Invalid character"),
                _ => {
                    // Copy the run of plain bytes in one go.
                    let start = self.pos;
                    let end = self.buf[start..self.len]
                        .iter()
                        .position(|&b| matches!(b, b'"' | b'\\' | 0..=0x1f | 0x7f))
                        .map_or(self.len, |i| start + i);
                    if let Some(d) = dest.as_deref_mut() {
                        d.extend_from_slice(&self.buf[start..end]);
                    }
                    self.con(end - start);
                }
            }
        }
    }

    /// Reads a non-negative integer no larger than `max`.
    fn uint(&mut self, max: u64) -> Res<u64> {
        let mut val: u64 = 0;
        let mut has_digits = false;
        loop {
            match self.peek()? {
                Some(b'0') if !has_digits => {
                    self.con(1);
                    break;
                }
                Some(d @ b'0'..=b'9') => {
                    has_digits = true;
                    val = match val
                        .checked_mul(10)
                        .and_then(|v| v.checked_add(u64::from(d - b'0')))
                    {
                        Some(v) => v,
                        None => return self.err("Invalid (positive) integer"),
                    };
                    self.con(1);
                }
                _ if !has_digits => return self.err("Invalid (positive) integer"),
                _ => break,
            }
        }
        if val > max {
            return self.err("Integer out of range");
        }
        Ok(val)
    }

    fn number(&mut self) -> Res<()> {
        self.need()?;
        let mut has_chars = false;
        while let Some(b'e' | b'E' | b'-' | b'+' | b'.' | b'0'..=b'9') = self.peek()? {
            has_chars = true;
            self.con(1);
        }
        if !has_chars {
            return self.err("Invalid JSON value");
        }
        Ok(())
    }

    fn literal(&mut self, lit: &[u8]) -> Res<()> {
        if !self.ensure(lit.len())? {
            return self.err("Unexpected EOF");
        }
        if &self.buf[self.pos..self.pos + lit.len()] != lit {
            return self.err("Invalid JSON value");
        }
        self.con(lit.len());
        Ok(())
    }

    fn boolean(&mut self) -> Res<bool> {
        if self.peek()? == Some(b't') {
            self.literal(b"true")?;
            Ok(true)
        } else {
            self.literal(b"false")?;
            Ok(false)
        }
    }

    /// Reads `"key" :` with surrounding whitespace.
    fn key(&mut self, dest: Option<&mut Vec<u8>>) -> Res<()> {
        self.cons()?;
        self.string(dest)?;
        self.cons()?;
        self.expect(b':', "Expected ':'")?;
        self.cons()
    }

    /// Skips any JSON value.
    fn skip_value(&mut self) -> Res<()> {
        let mut open: Vec<u8> = Vec::new();
        loop {
            match self.need()? {
                b't' => self.literal(b"true")?,
                b'f' => self.literal(b"false")?,
                b'n' => self.literal(b"null")?,
                b'"' => self.string(None)?,
                c @ (b'{' | b'[') => {
                    self.con(1);
                    self.cons()?;
                    let close = if c == b'{' { b'}' } else { b']' };
                    if self.peek()? == Some(close) {
                        self.con(1);
                    } else {
                        if close == b'}' {
                            self.key(None)?;
                        }
                        open.push(close);
                        continue;
                    }
                }
                _ => self.number()?,
            }
            // A value is complete; close finished containers or move on to
            // the next element of the innermost one.
            loop {
                let Some(&close) = open.last() else {
                    return Ok(());
                };
                self.cons()?;
                match self.peek()? {
                    Some(c) if c == close => {
                        self.con(1);
                        open.pop();
                    }
                    Some(b',') => {
                        self.con(1);
                        self.cons()?;
                        if self.peek()? == Some(close) {
                            continue;
                        }
                        if close == b'}' {
                            self.key(None)?;
                        }
                        break;
                    }
                    _ if close == b'}' => return self.err("Expected ',' or '}'"),
                    _ => return self.err("Expected ',' or ']'"),
                }
            }
        }
    }

    /// Everything up to the opening bracket of the top-level directory.
    fn header(&mut self) -> Res<()> {
        self.cons()?;
        self.expect(b'[', "Expected JSON array")?;
        self.cons()?;
        let major = self.uint(10000)?;
        self.cons()?;
        if major != 1 {
            return self.err("Incompatible major format version");
        }
        self.expect(b',', "Expected ','")?;
        self.cons()?;
        // Minor version: newer minor versions only add fields.
        self.uint(10000)?;
        self.cons()?;
        self.expect(b',', "Expected ','")?;
        self.cons()?;
        // The metadata object carries nothing we use.
        self.skip_value()?;
        self.cons()?;
        self.expect(b',', "Expected ','")?;
        self.cons()?;
        if self.peek()? != Some(b'[') {
            return self.err("Top-level item must be a directory");
        }
        Ok(())
    }

    fn info(&mut self, is_dir: bool, parent_dev: u64) -> Res<Info> {
        if self.peek()? != Some(b'{') {
            return self.err("Expected JSON object");
        }
        self.con(1);
        let mut info = Info {
            name: None,
            has_ino: false,
            flags: if is_dir { Flags::DIR } else { Flags::FILE },
            size: 0,
            asize: 0,
            dev: parent_dev,
            ino: 0,
            ext: None,
        };
        let mut key = Vec::new();
        loop {
            key.clear();
            self.key(Some(&mut key))?;
            match key.as_slice() {
                b"name" => {
                    let mut name = Vec::new();
                    self.string(Some(&mut name))?;
                    info.name = Some(name);
                }
                b"asize" => info.asize = self.uint(i64::MAX as u64)?,
                b"dsize" => info.size = self.uint(i64::MAX as u64)?,
                b"dev" => info.dev = self.uint(u64::MAX)?,
                b"ino" => {
                    info.ino = self.uint(u64::MAX)?;
                    info.has_ino = true;
                }
                b"uid" => {
                    let v = self.uint(i32::MAX as u64)?;
                    info.ext.get_or_insert_default().uid = v as u32;
                }
                b"gid" => {
                    let v = self.uint(i32::MAX as u64)?;
                    info.ext.get_or_insert_default().gid = v as u32;
                }
                b"mode" => {
                    let v = self.uint(u64::from(u16::MAX))?;
                    info.ext.get_or_insert_default().mode = v as u16;
                }
                b"mtime" => {
                    let v = self.uint(u64::MAX)?;
                    info.ext.get_or_insert_default().mtime = v;
                }
                b"hlnkc" => {
                    if self.boolean()? {
                        info.flags.insert(Flags::HLNKC);
                    }
                }
                b"read_error" => {
                    if self.boolean()? {
                        info.flags.insert(Flags::ERR);
                    }
                }
                b"notreg" => {
                    if self.boolean()? {
                        info.flags.remove(Flags::FILE);
                    }
                }
                b"excluded" => {
                    let mut v = Vec::new();
                    self.string(Some(&mut v))?;
                    info.flags.insert(match v.as_slice() {
                        b"otherfs" => Flags::OTHFS,
                        b"kernfs" => Flags::KERNFS,
                        b"frmlnk" => Flags::FRMLNK,
                        _ => Flags::EXL,
                    });
                }
                _ => self.skip_value()?,
            }
            self.cons()?;
            if self.peek()? == Some(b'}') {
                break;
            }
            self.expect(b',', "Expected ',' or '}'")?;
        }
        self.con(1);
        // Excluded and unreadable items were never stat'ed, so their type is
        // unknown; the exporter writes no "notreg" for them.
        if !is_dir && info.flags.intersects(Flags::EXL | Flags::ERR) {
            info.flags.remove(Flags::FILE);
        }
        if info.name.as_ref().is_none_or(Vec::is_empty) {
            return self.err("No name field present in item information object");
        }
        // Hard links are identified by device and inode; without the inode,
        // unrelated files would be counted as one.
        if info.flags.contains(Flags::HLNKC) && !info.has_ino {
            return self.err("No inode number for hard link");
        }
        Ok(info)
    }

    /// Reads the top-level directory and everything in it.
    fn items(&mut self) -> Res<()> {
        // (device, length of `path` before entering) of each open directory.
        let mut open: Vec<(u64, usize)> = Vec::new();
        // After a file, `path` keeps naming it (it is the position reported
        // while waiting for input) until the next item or the end of its
        // directory; this is the length to cut it back to.
        let mut after_file: Option<usize> = None;
        loop {
            let is_dir = self.peek()? == Some(b'[');
            if is_dir {
                self.con(1);
                self.cons()?;
            }
            let parent_dev = open.last().map_or(0, |&(dev, _)| dev);
            let info = self.info(is_dir, parent_dev)?;
            let name = info.name.expect("checked by info()");
            if let Some(len) = after_file.take() {
                self.path.truncate(len);
            }
            let before = self.path.len();
            if open.is_empty() {
                self.path.clone_from(&name);
            } else {
                if self.path != b"/" {
                    self.path.push(b'/');
                }
                self.path.extend_from_slice(&name);
            }
            if self.cancel.is_cancelled() {
                return Err(Stop::Aborted);
            }
            if info.flags.contains(Flags::ERR) {
                self.last_error = Some(self.path.clone());
            }
            let item = Item {
                name: name.into_boxed_slice(),
                flags: info.flags,
                size: info.size,
                asize: info.asize,
                ino: info.ino,
                dev: info.dev,
                ext: info.ext,
                stamp: None,
            };
            self.out.item(item).map_err(output_failure)?;
            self.out.progress(&self.path, self.last_error.as_deref());
            if is_dir {
                open.push((info.dev, before));
            } else {
                after_file = Some(before);
            }

            // Close finished directories until the next item starts.
            loop {
                let Some(&(_, before)) = open.last() else {
                    return Ok(());
                };
                self.cons()?;
                match self.peek()? {
                    Some(b']') => {
                        self.con(1);
                        self.cons()?;
                        if open.len() == 1 {
                            // Report the final position before closing the root.
                            self.out.flush(&self.path, self.last_error.as_deref());
                        }
                        self.out.leave().map_err(output_failure)?;
                        open.pop();
                        if !open.is_empty() {
                            after_file = None;
                            self.path.truncate(before);
                        }
                    }
                    Some(b',') => {
                        self.con(1);
                        self.cons()?;
                        break;
                    }
                    _ => return self.err("Expected ',' or ']'"),
                }
            }
        }
    }

    fn footer(&mut self) -> Res<()> {
        self.cons()?;
        self.expect(b']', "Expected ']'")?;
        self.cons()?;
        if self.peek()?.is_some() {
            return self.err("Trailing garbage");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (name, flags, size, asize, dev, ino, ext)
    type Recorded = (Vec<u8>, Flags, u64, u64, u64, u64, Option<Ext>);

    #[derive(Default)]
    struct Recorder {
        events: Vec<String>,
        items: Vec<Recorded>,
        /// Every progress report, (current, last error), when recorded.
        progress: Vec<(String, Option<String>)>,
        keep_progress: bool,
        progress_calls: u64,
    }

    impl Output for Recorder {
        fn item(&mut self, item: Item) -> io::Result<()> {
            self.events
                .push(format!("+{}", String::from_utf8_lossy(&item.name)));
            self.items.push((
                item.name.to_vec(),
                item.flags,
                item.size,
                item.asize,
                item.dev,
                item.ino,
                item.ext,
            ));
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.events.push("-".to_owned());
            Ok(())
        }
        fn progress(&mut self, current: &[u8], last_error: Option<&[u8]>) {
            self.progress_calls += 1;
            if self.keep_progress {
                let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
                self.progress.push((text(current), last_error.map(text)));
            }
        }
        fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
    }

    fn run(input: &[u8]) -> (Outcome, Recorder) {
        let mut rec = Recorder::default();
        let outcome = import(input, b"file.json", &Cancel::new(), &mut rec);
        (outcome, rec)
    }

    fn failure(input: &[u8]) -> String {
        match run(input).0 {
            Outcome::Failed { message, .. } => message,
            other => panic!("expected failure, got {other:?}"),
        }
    }

    const HEAD: &str = r#"[1,0,{"progname":"x","meta":[1,{"a":null},true]},"#;

    #[test]
    fn reads_nested_tree_with_all_fields() {
        let input = format!(
            "{HEAD}\n[{{\"name\":\"/root\",\"asize\":10,\"dsize\":4096,\"dev\":7,\"ino\":1}},\
             \n{{\"name\":\"f\",\"asize\":3,\"dsize\":4096,\"ino\":2,\"hlnkc\":true,\
             \"uid\":1,\"gid\":2,\"mode\":33188,\"mtime\":99,\"unknown\":[{{}},[]]}},\
             \n[{{\"name\":\"d\",\"dev\":8,\"ino\":3,\"excluded\":\"otherfs\"}}],\
             \n[{{\"name\":\"e\",\"ino\":4,\"read_error\":true}},\
             \n{{\"name\":\"l\",\"ino\":5,\"notreg\":true}},\
             \n{{\"name\":\"x\",\"ino\":6,\"excluded\":\"pattern\"}}]]\n]\n"
        );
        let (outcome, rec) = run(input.as_bytes());
        assert_eq!(outcome, Outcome::Complete);
        assert_eq!(
            rec.events,
            ["+/root", "+f", "+d", "-", "+e", "+l", "+x", "-", "-"]
        );
        let f = &rec.items[1];
        assert_eq!(f.1, Flags::FILE | Flags::HLNKC);
        assert_eq!((f.2, f.3, f.4, f.5), (4096, 3, 7, 2));
        assert_eq!(
            f.6,
            Some(Ext {
                mtime: 99,
                uid: 1,
                gid: 2,
                mode: 33188
            })
        );
        assert_eq!(rec.items[2].1, Flags::DIR | Flags::OTHFS);
        assert_eq!(rec.items[2].4, 8);
        // Device numbers are inherited from the parent directory.
        assert_eq!(rec.items[3].4, 7);
        assert_eq!(rec.items[3].1, Flags::DIR | Flags::ERR);
        assert_eq!(rec.items[4].1, Flags::NONE);
        assert_eq!(rec.items[5].1, Flags::EXL);
    }

    #[test]
    fn hard_links_need_an_inode_number() {
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"/r\"},{\"name\":\"h\",\"hlnkc\":true}]]"),
            "Line 1 byte 48: No inode number for hard link"
        );
        let (outcome, _) =
            run(b"[1,0,{},[{\"name\":\"/r\"},{\"name\":\"h\",\"hlnkc\":true,\"ino\":0}]]");
        assert_eq!(outcome, Outcome::Complete);
    }

    #[test]
    fn progress_reports_paths_and_errors() {
        let mut rec = Recorder {
            keep_progress: true,
            ..Recorder::default()
        };
        let input = b"[1,0,{},[{\"name\":\"/r\"},[{\"name\":\"d\"},\
            {\"name\":\"bad\",\"read_error\":true}],{\"name\":\"ok\"}]]";
        import(&input[..], b"-", &Cancel::new(), &mut rec);
        let p = |c: &str, e: Option<&str>| (c.to_owned(), e.map(str::to_owned));
        assert_eq!(
            rec.progress,
            [
                p("/r", None),
                p("/r/d", None),
                p("/r/d/bad", Some("/r/d/bad")),
                p("/r/ok", Some("/r/d/bad")),
            ]
        );
    }

    #[test]
    fn cancelled_import_stops() {
        let cancel = Cancel::new();
        cancel.cancel();
        let mut rec = Recorder::default();
        let outcome = import(
            &b"[1,0,{},[{\"name\":\"/r\"}]]"[..],
            b"-",
            &cancel,
            &mut rec,
        );
        assert_eq!(outcome, Outcome::Aborted);
        assert!(rec.items.is_empty());
    }

    #[test]
    fn excluded_and_unreadable_items_have_no_known_type() {
        let input = b"[1,0,{},[{\"name\":\"/r\"},{\"name\":\"a\",\"read_error\":true},\
            {\"name\":\"b\",\"excluded\":\"otherfs\"},[{\"name\":\"c\",\"excluded\":\"pattern\"}]]]";
        let (outcome, rec) = run(input);
        assert_eq!(outcome, Outcome::Complete);
        assert_eq!(rec.items[1].1, Flags::ERR);
        // A file on another filesystem was stat'ed and is a regular file.
        assert_eq!(rec.items[2].1, Flags::FILE | Flags::OTHFS);
        assert_eq!(rec.items[3].1, Flags::DIR | Flags::EXL);
    }

    #[test]
    fn string_escapes_and_raw_bytes() {
        let input = b"[1,1,{},[{\"name\":\"/\\u00e9\\ud83d\\ude00\\n\\/\xff\"}]]";
        let (outcome, rec) = run(input);
        assert_eq!(outcome, Outcome::Complete);
        assert_eq!(
            rec.items[0].0,
            "/é😀\n/".bytes().chain([0xff]).collect::<Vec<_>>()
        );
    }

    #[test]
    fn error_messages_carry_positions() {
        assert_eq!(failure(b""), "Line 1 byte 0: Expected JSON array");
        assert_eq!(
            failure(b"[2,0"),
            "Line 1 byte 2: Incompatible major format version"
        );
        assert_eq!(
            failure(b"[1,0,{},\n {}]"),
            "Line 2 byte 1: Top-level item must be a directory"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\"}"),
            "Line 1 byte 21: Expected ',' or ']'"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\"},5]]"),
            "Line 1 byte 22: Expected JSON object"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\",\"asize\":-1}]]"),
            "Line 1 byte 29: Invalid (positive) integer"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\",\"uid\":2147483648}]]"),
            "Line 1 byte 37: Integer out of range"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\",\"asize\":99999999999999999999}]]"),
            "Line 1 byte 48: Invalid (positive) integer"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"asize\":1}]]"),
            "Line 1 byte 20: No name field present in item information object"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\"}]] x"),
            "Line 1 byte 24: Trailing garbage"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\"}]"),
            "Line 1 byte 22: Expected ']'"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\\x\"}]]"),
            "Line 1 byte 20: Invalid escape sequence"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\x01\"}]]"),
            "Line 1 byte 19: Invalid character"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"\\udc00\"}]]"),
            "Line 1 byte 19: Invalid character in \\u escape"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"\\ud800x\"}]]"),
            "Line 1 byte 24: Invalid character in \\u escape"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\",\"hlnkc\":nope}]]"),
            "Line 1 byte 29: Invalid JSON value"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a"),
            "Line 1 byte 19: Unexpected EOF"
        );
        assert_eq!(
            failure(b"[1,0,{\"a\":tru"),
            "Line 1 byte 10: Unexpected EOF"
        );
        assert_eq!(
            failure(b"[1,0,{},[{\"name\":\"a\0\"}]]"),
            "Zero-byte found in JSON stream"
        );
    }

    #[test]
    fn failure_reports_current_path() {
        let (outcome, _) =
            run(b"[1,0,{},[{\"name\":\"/r\"},[{\"name\":\"sub\"},{\"name\":\"x\",\"ino\":z}]]]");
        match outcome {
            Outcome::Failed { path, .. } => assert_eq!(path, b"/r/sub"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow_the_stack() {
        let depth = 200_000;
        let mut input = b"[1,0,{\"x\":".to_vec();
        input.extend(std::iter::repeat_n(b'[', depth));
        input.extend(std::iter::repeat_n(b']', depth));
        input.extend_from_slice(b"},[{\"name\":\"/r\"}");
        for _ in 0..depth {
            input.extend_from_slice(b",[{\"name\":\"d\"}");
        }
        input.extend(std::iter::repeat_n(b']', depth + 2));
        let (outcome, rec) = run(&input);
        assert_eq!(outcome, Outcome::Complete);
        assert_eq!(rec.items.len(), depth + 1);
        assert_eq!(rec.progress_calls, depth as u64 + 1);
    }

    #[test]
    fn reads_across_buffer_boundaries() {
        // Names longer than the read buffer, split at arbitrary points.
        let long = "n".repeat(BUF_SIZE * 2 + 17);
        let input = format!("[1,0,{{}},[{{\"name\":\"/r\"}},{{\"name\":\"{long}\\u00e9\"}}]]");
        struct Slow<'a>(&'a [u8]);
        impl Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = buf.len().min(self.0.len()).min(7);
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let mut rec = Recorder::default();
        let outcome = import(Slow(input.as_bytes()), b"-", &Cancel::new(), &mut rec);
        assert_eq!(outcome, Outcome::Complete);
        assert_eq!(rec.items[1].0, format!("{long}é").into_bytes());
    }
}
