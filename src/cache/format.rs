//! The binary scan format, used for the cache and for binary exports.
//!
//! Layout: the magic `FASTDU\0B`, a little-endian `u32` format version, a
//! length-prefixed header, then an LZ4 frame (with block and content
//! checksums) holding a depth-first record stream: item records, leave
//! records closing the most recent directory, and an end record. Numbers
//! are LEB128 varints (zigzag for signed values). Sizes are each item's own
//! sizes, as delivered by a scan; device numbers are only stored where they
//! differ from the parent's.

use std::io::{self, BufRead, Read, Write};

use lz4_flex::frame::{BlockSize, FrameDecoder, FrameEncoder, FrameInfo};

use crate::model::{Ext, Flags, NodeId, Stamp, Tree};
use crate::scan::{Cancel, Item, Outcome, Output, output_error};

pub const MAGIC: &[u8; 8] = b"FASTDU\0B";
const VERSION: u32 = 1;

const TAG_ITEM: u8 = 1;
const TAG_LEAVE: u8 = 2;
const TAG_END: u8 = 3;

const HAS_EXT: u8 = 1;
const HAS_STAMP: u8 = 2;
const HAS_DEV: u8 = 4;

/// Change-history position of a macOS volume when the data was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct History {
    pub event_id: u64,
    pub volume: [u8; 16],
}

/// What is known about the data before its items are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeaderMeta {
    /// Identifies the scan options the data was produced with.
    pub fingerprint: u64,
    /// When the scan started, in seconds since the epoch.
    pub created: u64,
    pub history: Option<History>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    /// Absolute path of the top-level directory.
    pub root: Vec<u8>,
    pub meta: HeaderMeta,
}

fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn put_signed(out: &mut Vec<u8>, v: i64) {
    put_varint(out, ((v << 1) ^ (v >> 63)) as u64);
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

fn encode_header(root: &[u8], meta: &HeaderMeta) -> Vec<u8> {
    let mut b = Vec::new();
    put_bytes(&mut b, root);
    put_varint(&mut b, meta.fingerprint);
    put_varint(&mut b, meta.created);
    match meta.history {
        None => b.push(0),
        Some(hist) => {
            b.push(1);
            put_varint(&mut b, hist.event_id);
            b.extend_from_slice(&hist.volume);
        }
    }
    b
}

enum Stage<W: Write> {
    /// Nothing written yet: the header needs the top-level path.
    Start(W, HeaderMeta),
    Body(FrameEncoder<W>),
    /// Only while switching stages.
    Switching,
}

/// Writes items in the binary format as they arrive. The header is written
/// with the first item, whose name is the top-level path.
pub struct Encoder<W: Write> {
    stage: Stage<W>,
    record: Vec<u8>,
    /// Device of every open directory, outermost first.
    devs: Vec<u64>,
    closed: bool,
}

impl<W: Write> Encoder<W> {
    pub fn new(w: W, meta: HeaderMeta) -> Encoder<W> {
        Encoder {
            stage: Stage::Start(w, meta),
            record: Vec::with_capacity(256),
            devs: Vec::new(),
            closed: false,
        }
    }

    fn body(&mut self, root: &[u8]) -> io::Result<&mut FrameEncoder<W>> {
        if let Stage::Start(..) = self.stage {
            let Stage::Start(mut w, meta) = std::mem::replace(&mut self.stage, Stage::Switching)
            else {
                unreachable!()
            };
            let head = encode_header(root, &meta);
            w.write_all(MAGIC)?;
            w.write_all(&VERSION.to_le_bytes())?;
            w.write_all(
                &u32::try_from(head.len())
                    .expect("header size")
                    .to_le_bytes(),
            )?;
            w.write_all(&head)?;
            let info = FrameInfo::new()
                .block_size(BlockSize::Max1MB)
                .block_checksums(true)
                .content_checksum(true);
            self.stage = Stage::Body(FrameEncoder::with_frame_info(info, w));
        }
        match &mut self.stage {
            Stage::Body(out) => Ok(out),
            _ => unreachable!("the header was just written"),
        }
    }

    pub fn item(&mut self, item: &Item) -> io::Result<()> {
        assert!(
            !self.closed,
            "item after the top-level directory was closed"
        );
        let mut record = std::mem::take(&mut self.record);
        let r = &mut record;
        r.clear();
        r.push(TAG_ITEM);
        put_bytes(r, &item.name);
        put_varint(r, u64::from((item.flags & Flags::ITEM).bits()));
        let parent_dev = self.devs.last().copied();
        let mut has = 0;
        if item.ext.is_some() {
            has |= HAS_EXT;
        }
        if item.stamp.is_some() {
            has |= HAS_STAMP;
        }
        if parent_dev != Some(item.dev) {
            has |= HAS_DEV;
        }
        r.push(has);
        put_varint(r, item.size);
        put_varint(r, item.asize);
        put_varint(r, item.ino);
        if has & HAS_DEV != 0 {
            put_varint(r, item.dev);
        }
        if let Some(e) = item.ext {
            put_varint(r, e.mtime);
            put_varint(r, u64::from(e.uid));
            put_varint(r, u64::from(e.gid));
            put_varint(r, u64::from(e.mode));
        }
        if let Some(s) = item.stamp {
            put_signed(r, s.mtime);
            put_varint(r, u64::from(s.mtime_nsec));
            put_signed(r, s.ctime);
            put_varint(r, u64::from(s.ctime_nsec));
        }
        self.body(&item.name)?.write_all(&record)?;
        self.record = record;
        if item.flags.contains(Flags::DIR) {
            self.devs.push(item.dev);
        }
        Ok(())
    }

    pub fn leave(&mut self) -> io::Result<()> {
        self.devs.pop().expect("leave without an open directory");
        if self.devs.is_empty() {
            self.closed = true;
        }
        match &mut self.stage {
            Stage::Body(out) => out.write_all(&[TAG_LEAVE]),
            _ => unreachable!("leave before any item"),
        }
    }

    /// Completes the data and returns the writer.
    pub fn finish(self) -> io::Result<W> {
        assert!(
            self.closed,
            "binary data finished before the top-level directory was closed"
        );
        let Stage::Body(mut out) = self.stage else {
            unreachable!("a closed encoder has written its header")
        };
        out.write_all(&[TAG_END])?;
        let mut w = out.finish().map_err(io::Error::other)?;
        w.flush()?;
        Ok(w)
    }
}

/// Writes the subtree at `root` of a tree, with own sizes as a scan
/// delivers them, a part at a time (see [`TreeEncoder::step`]). The
/// top-level name is `root`'s full path.
pub struct TreeEncoder<W: Write> {
    enc: Encoder<W>,
    root: NodeId,
    /// Nodes still to write; `true` marks the end of a directory.
    stack: Vec<(NodeId, bool)>,
}

impl<W: Write> TreeEncoder<W> {
    pub fn new(root: NodeId, w: W, meta: HeaderMeta) -> TreeEncoder<W> {
        TreeEncoder {
            enc: Encoder::new(w, meta),
            root,
            stack: vec![(root, false)],
        }
    }

    /// Writes up to `items` more nodes; returns whether all are written.
    /// Between calls the subtree must not change.
    pub fn step(&mut self, tree: &Tree, items: usize) -> io::Result<bool> {
        let mut written = 0;
        while written < items {
            let Some((id, done)) = self.stack.pop() else {
                return Ok(true);
            };
            if done {
                self.enc.leave()?;
                continue;
            }
            let node = &tree[id];
            let (size, asize) = tree.own_sizes(id);
            let name = if id == self.root {
                tree.path_of(id).into_boxed_slice()
            } else {
                node.name().into()
            };
            self.enc.item(&Item {
                name,
                flags: node.flags() & Flags::ITEM,
                size,
                asize,
                ino: node.ino(),
                dev: node.dev(),
                ext: tree.ext(id).copied(),
                stamp: tree.stamp(id),
            })?;
            written += 1;
            if node.is_dir() {
                self.stack.push((id, true));
                self.stack.extend(tree.children(id).map(|c| (c, false)));
            }
        }
        Ok(self.stack.is_empty())
    }

    /// Ends the data once [`TreeEncoder::step`] wrote everything.
    pub fn finish(self) -> io::Result<W> {
        assert!(self.stack.is_empty(), "finishing an incomplete tree");
        self.enc.finish()
    }
}

/// Writes the subtree at `root` of `tree` at once.
pub fn encode_tree<W: Write>(tree: &Tree, root: NodeId, w: W, meta: HeaderMeta) -> io::Result<W> {
    let mut enc = TreeEncoder::new(root, w, meta);
    enc.step(tree, usize::MAX)?;
    enc.finish()
}

/// Why binary data could not be read.
#[derive(Debug)]
pub enum FormatError {
    Io(io::Error),
    Invalid(&'static str),
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::Io(e) => write!(f, "{}", crate::errors::strerror(e)),
            FormatError::Invalid(why) => f.write_str(why),
        }
    }
}

impl From<io::Error> for FormatError {
    fn from(e: io::Error) -> FormatError {
        // The decompressor reports damaged data as I/O errors.
        if e.kind() == io::ErrorKind::InvalidData || e.kind() == io::ErrorKind::Other {
            FormatError::Invalid("damaged data (checksum or compression error)")
        } else if e.kind() == io::ErrorKind::UnexpectedEof {
            FormatError::Invalid("unexpected end of data")
        } else {
            FormatError::Io(e)
        }
    }
}

/// Reads LEB128 numbers and byte strings.
struct Fields<R> {
    r: R,
}

impl<R: Read> Fields<R> {
    fn byte(&mut self) -> Result<u8, FormatError> {
        let mut b = [0u8; 1];
        self.r.read_exact(&mut b)?;
        Ok(b[0])
    }

    fn varint(&mut self) -> Result<u64, FormatError> {
        let mut v: u64 = 0;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            v |= u64::from(b & 0x7f)
                .checked_shl(shift)
                .filter(|_| shift < 63 || b & 0x7f <= 1)
                .ok_or(FormatError::Invalid("number out of range"))?;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(FormatError::Invalid("number out of range"))
    }

    fn signed(&mut self) -> Result<i64, FormatError> {
        let v = self.varint()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }

    fn u32(&mut self) -> Result<u32, FormatError> {
        u32::try_from(self.varint()?).map_err(|_| FormatError::Invalid("number out of range"))
    }

    fn bytes(&mut self, max: usize) -> Result<Vec<u8>, FormatError> {
        let len = usize::try_from(self.varint()?)
            .ok()
            .filter(|&l| l <= max)
            .ok_or(FormatError::Invalid("string too long"))?;
        let mut b = vec![0u8; len];
        self.r.read_exact(&mut b)?;
        Ok(b)
    }
}

/// Longest name or path accepted.
const MAX_NAME: usize = 1 << 20;

/// Whether `data` starts with the binary format's magic.
pub fn is_binary(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

/// Reads the magic, version and header.
pub fn read_header(r: &mut impl Read) -> Result<Header, FormatError> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(FormatError::Invalid("not a fastdu binary file"));
    }
    let mut word = [0u8; 4];
    r.read_exact(&mut word)?;
    if u32::from_le_bytes(word) != VERSION {
        return Err(FormatError::Invalid("unsupported format version"));
    }
    r.read_exact(&mut word)?;
    let len = u32::from_le_bytes(word) as usize;
    if len > MAX_NAME + 64 {
        return Err(FormatError::Invalid("header too large"));
    }
    let mut head = vec![0u8; len];
    r.read_exact(&mut head)?;
    let mut f = Fields { r: &head[..] };
    let root = f.bytes(MAX_NAME)?;
    let fingerprint = f.varint()?;
    let created = f.varint()?;
    let history = match f.byte()? {
        0 => None,
        1 => {
            let event_id = f.varint()?;
            let mut volume = [0u8; 16];
            f.r.read_exact(&mut volume)?;
            Some(History { event_id, volume })
        }
        _ => return Err(FormatError::Invalid("unknown history kind")),
    };
    if !f.r.is_empty() {
        return Err(FormatError::Invalid("trailing header data"));
    }
    Ok(Header {
        root,
        meta: HeaderMeta {
            fingerprint,
            created,
            history,
        },
    })
}

enum Stop {
    Aborted,
    Failed(String),
}

/// Reads the record stream following the header and writes its items to
/// `out`.
pub fn decode(r: impl Read, cancel: &Cancel, out: &mut dyn Output) -> Outcome {
    let mut path = Vec::new();
    let result = decode_records(r, cancel, out, &mut path);
    match result {
        Ok(()) => Outcome::Complete,
        Err(Stop::Aborted) => Outcome::Aborted,
        Err(Stop::Failed(message)) => Outcome::Failed { path, message },
    }
}

fn invalid(e: FormatError) -> Stop {
    Stop::Failed(format!("Invalid binary data: {e}"))
}

fn decode_records(
    r: impl Read,
    cancel: &Cancel,
    out: &mut dyn Output,
    path: &mut Vec<u8>,
) -> Result<(), Stop> {
    let mut f = Fields {
        r: io::BufReader::with_capacity(256 * 1024, FrameDecoder::new(r)),
    };
    // (device, path length before entering) of each open directory.
    let mut open: Vec<(u64, usize)> = Vec::new();
    let mut started = false;
    let mut last_error: Option<Vec<u8>> = None;
    let mut after_file: Option<usize> = None;
    loop {
        match f.byte().map_err(invalid)? {
            TAG_ITEM => {
                if started && open.is_empty() {
                    return Err(invalid(FormatError::Invalid(
                        "item after the top-level directory",
                    )));
                }
                if cancel.is_cancelled() {
                    return Err(Stop::Aborted);
                }
                let name = f.bytes(MAX_NAME).map_err(invalid)?;
                if name.is_empty() {
                    return Err(invalid(FormatError::Invalid("empty name")));
                }
                let bits = u16::try_from(f.varint().map_err(invalid)?)
                    .map_err(|_| invalid(FormatError::Invalid("bad flags")))?;
                let flags = Flags::from_bits(bits);
                if !Flags::ITEM.contains(flags) {
                    return Err(invalid(FormatError::Invalid("bad flags")));
                }
                let has = f.byte().map_err(invalid)?;
                if has & !(HAS_EXT | HAS_STAMP | HAS_DEV) != 0 {
                    return Err(invalid(FormatError::Invalid("bad field set")));
                }
                let size = f.varint().map_err(invalid)?;
                let asize = f.varint().map_err(invalid)?;
                let ino = f.varint().map_err(invalid)?;
                let dev = if has & HAS_DEV != 0 {
                    f.varint().map_err(invalid)?
                } else {
                    match open.last() {
                        Some(&(d, _)) => d,
                        None => {
                            return Err(invalid(FormatError::Invalid(
                                "top-level item without a device",
                            )));
                        }
                    }
                };
                let ext = if has & HAS_EXT != 0 {
                    Some(Ext {
                        mtime: f.varint().map_err(invalid)?,
                        uid: f.u32().map_err(invalid)?,
                        gid: f.u32().map_err(invalid)?,
                        mode: u16::try_from(f.varint().map_err(invalid)?)
                            .map_err(|_| invalid(FormatError::Invalid("bad mode")))?,
                    })
                } else {
                    None
                };
                let stamp = if has & HAS_STAMP != 0 {
                    Some(Stamp {
                        mtime: f.signed().map_err(invalid)?,
                        mtime_nsec: f.u32().map_err(invalid)?,
                        ctime: f.signed().map_err(invalid)?,
                        ctime_nsec: f.u32().map_err(invalid)?,
                    })
                } else {
                    None
                };
                if !started && !flags.contains(Flags::DIR) {
                    return Err(invalid(FormatError::Invalid(
                        "the top-level item is not a directory",
                    )));
                }
                if let Some(len) = after_file.take() {
                    path.truncate(len);
                }
                let before = path.len();
                if !started {
                    path.clone_from(&name);
                } else {
                    if path.as_slice() != b"/" {
                        path.push(b'/');
                    }
                    path.extend_from_slice(&name);
                }
                started = true;
                if flags.contains(Flags::ERR) {
                    last_error = Some(path.clone());
                }
                let is_dir = flags.contains(Flags::DIR);
                out.item(Item {
                    name: name.into_boxed_slice(),
                    flags,
                    size,
                    asize,
                    ino,
                    dev,
                    ext,
                    stamp,
                })
                .map_err(|e| Stop::Failed(output_error(&e)))?;
                out.progress(path, last_error.as_deref());
                if is_dir {
                    open.push((dev, before));
                } else {
                    after_file = Some(before);
                }
            }
            TAG_LEAVE => {
                let Some((_, before)) = open.pop() else {
                    return Err(invalid(FormatError::Invalid("unbalanced directory end")));
                };
                if open.is_empty() {
                    out.flush(path, last_error.as_deref());
                } else {
                    after_file = None;
                    path.truncate(before);
                }
                out.leave().map_err(|e| Stop::Failed(output_error(&e)))?;
            }
            TAG_END => {
                if !started || !open.is_empty() {
                    return Err(invalid(FormatError::Invalid(
                        "data ends inside a directory",
                    )));
                }
                let mut rest = [0u8; 1];
                return match f.r.read(&mut rest) {
                    Ok(0) => Ok(()),
                    Ok(_) => Err(invalid(FormatError::Invalid("trailing data"))),
                    Err(e) => Err(invalid(e.into())),
                };
            }
            _ => return Err(invalid(FormatError::Invalid("unknown record"))),
        }
    }
}

/// Reads a binary file (header and records) and writes its items to `out`.
pub fn import(
    mut r: impl BufRead,
    source: &[u8],
    cancel: &Cancel,
    out: &mut dyn Output,
) -> Outcome {
    if let Err(e) = read_header(&mut r) {
        return Outcome::Failed {
            path: source.to_vec(),
            message: format!("Invalid binary data: {e}"),
        };
    }
    decode(r, cancel, out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build;

    fn item(name: &[u8], flags: Flags, size: u64, dev: u64) -> Item {
        Item {
            flags,
            size,
            asize: size / 2,
            ino: size + 1,
            dev,
            ..Item::blank(name.into())
        }
    }

    fn meta() -> HeaderMeta {
        HeaderMeta {
            fingerprint: 0xfeed,
            created: 1_700_000_000,
            history: Some(History {
                event_id: 99,
                volume: [7; 16],
            }),
        }
    }

    fn sample() -> Vec<u8> {
        let mut e = Encoder::new(Vec::new(), meta());
        let mut root = item(b"/data", Flags::DIR, 4096, 66);
        root.stamp = Some(Stamp {
            mtime: -5,
            mtime_nsec: 1,
            ctime: 1_700_000_000,
            ctime_nsec: 999_999_999,
        });
        root.ext = Some(Ext {
            mtime: 3,
            uid: 1000,
            gid: 100,
            mode: 0o40755,
        });
        e.item(&root).unwrap();
        e.item(&item(b"f", Flags::FILE | Flags::HLNKC, 12345, 66))
            .unwrap();
        e.item(&item(b"other", Flags::DIR | Flags::OTHFS, 0, 77))
            .unwrap();
        e.leave().unwrap();
        e.item(&item(b"bad\xffname", Flags::ERR, 0, 66)).unwrap();
        e.leave().unwrap();
        e.finish().unwrap()
    }

    #[derive(Default)]
    struct Collect(Vec<Option<Item>>);

    impl Output for Collect {
        fn item(&mut self, item: Item) -> io::Result<()> {
            self.0.push(Some(item));
            Ok(())
        }
        fn leave(&mut self) -> io::Result<()> {
            self.0.push(None);
            Ok(())
        }
        fn progress(&mut self, _: &[u8], _: Option<&[u8]>) {}
        fn flush(&mut self, _: &[u8], _: Option<&[u8]>) {}
    }

    fn read(data: &[u8]) -> (Outcome, Collect) {
        let mut c = Collect::default();
        let outcome = import(data, b"file", &Cancel::new(), &mut c);
        (outcome, c)
    }

    #[test]
    fn records_round_trip() {
        let data = sample();
        assert!(is_binary(&data));
        assert_eq!(
            read_header(&mut &data[..]).unwrap(),
            Header {
                root: b"/data".to_vec(),
                meta: meta()
            }
        );
        let (outcome, c) = read(&data);
        assert_eq!(outcome, Outcome::Complete);
        let items: Vec<&Item> = c.0.iter().flatten().collect();
        assert_eq!(c.0.len(), 6);
        assert_eq!(items[0].name.as_ref(), b"/data");
        assert_eq!(items[0].stamp.unwrap().mtime, -5);
        assert_eq!(items[0].stamp.unwrap().ctime_nsec, 999_999_999);
        assert_eq!(items[0].ext.unwrap().mode, 0o40755);
        assert_eq!(items[1].flags, Flags::FILE | Flags::HLNKC);
        assert_eq!(
            (items[1].size, items[1].asize, items[1].ino),
            (12345, 6172, 12346)
        );
        // Devices are inherited unless they differ.
        assert_eq!(items[1].dev, 66);
        assert_eq!(items[2].dev, 77);
        assert_eq!(items[3].dev, 66);
        assert_eq!(items[3].name.as_ref(), b"bad\xffname");
        assert!(c.0[3].is_none() && c.0[5].is_none());
    }

    #[test]
    fn damage_is_detected() {
        let data = sample();
        let body = 8 + 4 + 4 + encode_header(b"/data", &meta()).len();
        // Flipping any byte of the compressed body is caught by checksums.
        for i in (body..data.len()).step_by(3) {
            let mut bad = data.clone();
            bad[i] ^= 0x40;
            let (outcome, _) = read(&bad);
            assert!(
                matches!(&outcome, Outcome::Failed { message, .. } if message.starts_with("Invalid binary data")),
                "byte {i}: {outcome:?}"
            );
        }
        // Truncation anywhere is an error, never a partial success.
        for len in [10, body, body + 5, data.len() - 1] {
            let (outcome, _) = read(&data[..len]);
            assert!(matches!(outcome, Outcome::Failed { .. }), "length {len}");
        }
        let (outcome, _) = read(b"FASTDU\0Bxxxx");
        assert!(matches!(outcome, Outcome::Failed { .. }));
    }

    #[test]
    fn structural_errors_are_rejected() {
        // A file as the top-level item.
        let mut e = Encoder::new(Vec::new(), meta());
        let out = e.body(b"x").unwrap();
        out.write_all(&[TAG_ITEM]).unwrap();
        let mut rec = Vec::new();
        put_bytes(&mut rec, b"x");
        put_varint(&mut rec, u64::from(Flags::FILE.bits()));
        rec.push(HAS_DEV);
        for v in [1, 1, 1, 1] {
            put_varint(&mut rec, v);
        }
        rec.push(TAG_END);
        out.write_all(&rec).unwrap();
        let Stage::Body(out) = e.stage else {
            unreachable!()
        };
        let data = out.finish().unwrap();
        let (outcome, _) = read(&data);
        assert_eq!(
            outcome,
            Outcome::Failed {
                path: Vec::new(),
                message: "Invalid binary data: the top-level item is not a directory".to_owned()
            }
        );
    }

    #[test]
    fn trees_round_trip_with_own_sizes() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir_all(p.join("a/b")).unwrap();
        std::fs::write(p.join("a/b/f"), vec![0u8; 20_000]).unwrap();
        std::fs::hard_link(p.join("a/b/f"), p.join("a/hl")).unwrap();
        std::fs::write(p.join("top"), b"t").unwrap();
        let opts = crate::scan::ScanOptions {
            threads: std::num::NonZeroUsize::new(2).unwrap(),
            ..Default::default()
        };
        let (tree, outcome) = build::collect(true, |c, o| crate::scan::scan(p, &opts, c, o));
        assert_eq!(outcome, Outcome::Complete);
        let root = tree.root().unwrap();
        let data = encode_tree(&tree, root, Vec::new(), meta()).unwrap();
        let (copy, outcome) = build::collect(true, |c, o| import(&data[..], b"-", c, o));
        assert_eq!(outcome, Outcome::Complete);
        let describe = |t: &Tree| {
            let mut out = Vec::new();
            let mut stack = vec![t.root().unwrap()];
            while let Some(id) = stack.pop() {
                stack.extend(t.children(id));
                let n = &t[id];
                out.push(format!(
                    "{} {:?} {} {} {} {} {:?} {:?} {:?}",
                    String::from_utf8_lossy(&t.path_of(id)),
                    n.flags() & Flags::ITEM,
                    n.size(),
                    n.asize(),
                    n.items(),
                    n.ino(),
                    t.ext(id),
                    t.stamp(id),
                    t.own_sizes(id)
                ));
            }
            out.sort();
            out
        };
        assert_eq!(describe(&copy), describe(&tree));
    }
}
