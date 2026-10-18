//! Decoding the records of macOS `getattrlistbulk(2)`.
//!
//! This is plain data decoding, kept free of platform APIs so that it is
//! built and tested everywhere. The layout follows getattrlist(2): each
//! record starts with its `u32` length and the `attribute_set_t` of returned
//! attributes; then, for each returned attribute in bit order (with
//! `ATTR_CMN_ERROR` right after the returned set), its value, each value
//! 4-byte aligned. Variable-length values are `attrreference_t` pointing
//! into the record.

use std::ffi::CString;

use super::{Kind, Meta, RawEntry};

// Attribute bits (sys/attr.h).
pub const ATTR_CMN_NAME: u32 = 0x0000_0001;
pub const ATTR_CMN_DEVID: u32 = 0x0000_0002;
pub const ATTR_CMN_OBJTYPE: u32 = 0x0000_0008;
pub const ATTR_CMN_MODTIME: u32 = 0x0000_0400;
pub const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
pub const ATTR_CMN_OWNERID: u32 = 0x0000_8000;
pub const ATTR_CMN_GRPID: u32 = 0x0001_0000;
pub const ATTR_CMN_ACCESSMASK: u32 = 0x0002_0000;
pub const ATTR_CMN_FILEID: u32 = 0x0200_0000;
pub const ATTR_CMN_ERROR: u32 = 0x2000_0000;
pub const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
pub const ATTR_FILE_LINKCOUNT: u32 = 0x0000_0001;
pub const ATTR_FILE_ALLOCSIZE: u32 = 0x0000_0004;
pub const ATTR_FILE_DATALENGTH: u32 = 0x0000_0200;

/// The common attributes requested.
pub const COMMON: u32 = ATTR_CMN_RETURNED_ATTRS
    | ATTR_CMN_NAME
    | ATTR_CMN_ERROR
    | ATTR_CMN_DEVID
    | ATTR_CMN_OBJTYPE
    | ATTR_CMN_MODTIME
    | ATTR_CMN_CHGTIME
    | ATTR_CMN_OWNERID
    | ATTR_CMN_GRPID
    | ATTR_CMN_ACCESSMASK
    | ATTR_CMN_FILEID;
/// The file attributes requested (only returned for non-directories).
pub const FILE: u32 = ATTR_FILE_LINKCOUNT | ATTR_FILE_ALLOCSIZE | ATTR_FILE_DATALENGTH;

// fsobj_type_t values (sys/vnode.h).
const VREG: u32 = 1;
const VDIR: u32 = 2;
const VBLK: u32 = 3;
const VCHR: u32 = 4;
const VLNK: u32 = 5;
const VSOCK: u32 = 6;
const VFIFO: u32 = 7;

const S_IFIFO: u16 = 0o010000;
const S_IFCHR: u16 = 0o020000;
const S_IFDIR: u16 = 0o040000;
const S_IFBLK: u16 = 0o060000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;
const S_IFSOCK: u16 = 0o140000;

/// Why a buffer could not be decoded. The kernel produced it, so this
/// means the layout assumptions are wrong and decoding must stop.
#[derive(Debug, PartialEq, Eq)]
pub struct BadRecord(pub &'static str);

/// A cursor over one record.
struct Fields<'a> {
    rec: &'a [u8],
    pos: usize,
}

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], BadRecord> {
        let end = self.pos.checked_add(n).ok_or(BadRecord("overflow"))?;
        let bytes = self
            .rec
            .get(self.pos..end)
            .ok_or(BadRecord("field beyond record"))?;
        // Every attribute value starts on a 4-byte boundary.
        self.pos = end.next_multiple_of(4);
        Ok(bytes)
    }

    fn u32(&mut self) -> Result<u32, BadRecord> {
        Ok(u32::from_ne_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn i32(&mut self) -> Result<i32, BadRecord> {
        Ok(i32::from_ne_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn u64(&mut self) -> Result<u64, BadRecord> {
        Ok(u64::from_ne_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }

    /// A `struct timespec` (64-bit seconds and nanoseconds).
    fn timespec(&mut self) -> Result<(i64, u32), BadRecord> {
        let b = self.take(16)?;
        let sec = i64::from_ne_bytes(b[..8].try_into().expect("8 bytes"));
        let nsec = i64::from_ne_bytes(b[8..].try_into().expect("8 bytes"));
        Ok((
            sec,
            u32::try_from(nsec).map_err(|_| BadRecord("nanoseconds out of range"))?,
        ))
    }
}

/// Decodes the next record of `buf`, returning the entry (unless it is `.`
/// or `..`) and the number of bytes consumed.
pub fn decode(buf: &[u8]) -> Result<(Option<RawEntry>, usize), BadRecord> {
    let len_bytes = buf.get(..4).ok_or(BadRecord("truncated record length"))?;
    let len = u32::from_ne_bytes(len_bytes.try_into().expect("4 bytes")) as usize;
    if len < 4 + 20 || len > buf.len() {
        return Err(BadRecord("record length out of range"));
    }
    let rec = &buf[..len];
    let mut f = Fields { rec, pos: 4 };
    let common = f.u32()?;
    let _vol = f.u32()?;
    let _dir = f.u32()?;
    let file = f.u32()?;
    let _fork = f.u32()?;

    let error = if common & ATTR_CMN_ERROR != 0 {
        f.u32()?
    } else {
        0
    };
    if common & ATTR_CMN_NAME == 0 {
        return Err(BadRecord("record without a name"));
    }
    let name_at = f.pos;
    let offset = f.i32()?;
    let name_len = f.u32()? as usize;
    let start = usize::try_from(name_at as i64 + i64::from(offset))
        .map_err(|_| BadRecord("name before record"))?;
    let raw_name = rec
        .get(start..start + name_len)
        .ok_or(BadRecord("name beyond record"))?;
    // The length includes the terminating NUL.
    let name = raw_name.split(|&b| b == 0).next().unwrap_or(&[]);
    let consumed = len;
    if name == b"." || name == b".." {
        return Ok((None, consumed));
    }
    let name = CString::new(name).expect("split at the first NUL");

    let opt = |bit: u32, group: u32| group & bit != 0;
    let dev = if opt(ATTR_CMN_DEVID, common) {
        Some(f.i32()?)
    } else {
        None
    };
    let objtype = if opt(ATTR_CMN_OBJTYPE, common) {
        Some(f.u32()?)
    } else {
        None
    };
    let mtime = if opt(ATTR_CMN_MODTIME, common) {
        Some(f.timespec()?)
    } else {
        None
    };
    let ctime = if opt(ATTR_CMN_CHGTIME, common) {
        Some(f.timespec()?)
    } else {
        None
    };
    let uid = if opt(ATTR_CMN_OWNERID, common) {
        Some(f.u32()?)
    } else {
        None
    };
    let gid = if opt(ATTR_CMN_GRPID, common) {
        Some(f.u32()?)
    } else {
        None
    };
    let access = if opt(ATTR_CMN_ACCESSMASK, common) {
        Some(f.u32()?)
    } else {
        None
    };
    let ino = if opt(ATTR_CMN_FILEID, common) {
        Some(f.u64()?)
    } else {
        None
    };
    let nlink = if opt(ATTR_FILE_LINKCOUNT, file) {
        Some(f.u32()?)
    } else {
        None
    };
    let alloc = if opt(ATTR_FILE_ALLOCSIZE, file) {
        Some(f.u64()?)
    } else {
        None
    };
    let length = if opt(ATTR_FILE_DATALENGTH, file) {
        Some(f.u64()?)
    } else {
        None
    };

    // Directories get no file attributes; they, and anything else with
    // missing attributes, are stat'ed separately.
    let meta = (|| {
        let objtype = objtype?;
        let (kind, ftype) = match objtype {
            VREG => (Kind::File, S_IFREG),
            VDIR => (Kind::Dir, S_IFDIR),
            VLNK => (Kind::Symlink, S_IFLNK),
            VBLK => (Kind::Other, S_IFBLK),
            VCHR => (Kind::Other, S_IFCHR),
            VSOCK => (Kind::Other, S_IFSOCK),
            VFIFO => (Kind::Other, S_IFIFO),
            _ => return None,
        };
        let (mtime, mtime_nsec) = mtime?;
        let (ctime, ctime_nsec) = ctime?;
        Some(Meta {
            kind,
            mode: ftype | (access? as u16 & 0o7777),
            nlink: u64::from(nlink?),
            ino: ino?,
            dev: dev? as u32 as u64,
            size: length?,
            blocks: alloc? / 512,
            mtime,
            mtime_nsec,
            ctime,
            ctime_nsec,
            uid: uid?,
            gid: gid?,
        })
    })();

    Ok((
        Some(RawEntry {
            name,
            ino: ino.unwrap_or(0),
            meta: if error == 0 { meta } else { None },
            error: error != 0,
        }),
        consumed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a record the way the kernel lays it out.
    struct Rec {
        common: u32,
        file: u32,
        fields: Vec<u8>,
    }

    impl Rec {
        fn new(common: u32, file: u32) -> Rec {
            Rec {
                common: common | ATTR_CMN_RETURNED_ATTRS,
                file,
                fields: Vec::new(),
            }
        }
        fn put(mut self, bytes: &[u8]) -> Rec {
            self.fields.extend_from_slice(bytes);
            while !self.fields.len().is_multiple_of(4) {
                self.fields.push(0);
            }
            self
        }
        fn build(self, name: &[u8]) -> Vec<u8> {
            // length, returned set, then fields; the name reference is the
            // first field after an optional error and points past them.
            let mut out = Vec::new();
            out.extend_from_slice(&0u32.to_ne_bytes());
            for v in [self.common, 0, 0, self.file, 0] {
                out.extend_from_slice(&v.to_ne_bytes());
            }
            out.extend_from_slice(&self.fields);
            let mut name_z = name.to_vec();
            name_z.push(0);
            out.extend_from_slice(&name_z);
            while out.len() % 4 != 0 {
                out.push(0);
            }
            let len = out.len() as u32;
            out[..4].copy_from_slice(&len.to_ne_bytes());
            out
        }
    }

    fn timespec(sec: i64, nsec: i64) -> Vec<u8> {
        [sec.to_ne_bytes(), nsec.to_ne_bytes()].concat()
    }

    /// A complete record for a regular file; `name_ref` is patched to point
    /// at the name stored after the fixed fields.
    fn file_record(name: &[u8], error: Option<u32>) -> Vec<u8> {
        let mut common = COMMON & !ATTR_CMN_RETURNED_ATTRS;
        if error.is_none() {
            common &= !ATTR_CMN_ERROR;
        }
        let mut r = Rec::new(common, FILE);
        if let Some(e) = error {
            r = r.put(&e.to_ne_bytes());
        }
        // Placeholder name reference, patched below.
        r = r.put(&[0; 8]);
        r = r
            .put(&(-5i32).to_ne_bytes()) // dev
            .put(&VREG.to_ne_bytes())
            .put(&timespec(1_600_000_000, 123))
            .put(&timespec(1_600_000_100, 456))
            .put(&501u32.to_ne_bytes())
            .put(&20u32.to_ne_bytes())
            .put(&0o644u32.to_ne_bytes())
            .put(&777u64.to_ne_bytes())
            .put(&2u32.to_ne_bytes())
            .put(&8192u64.to_ne_bytes())
            .put(&5000u64.to_ne_bytes());
        let fixed_len = 4 + 20 + r.fields.len();
        let name_ref_at = 4 + 20 + if error.is_some() { 4 } else { 0 };
        let mut out = r.build(name);
        let offset = (fixed_len - name_ref_at) as i32;
        out[name_ref_at..name_ref_at + 4].copy_from_slice(&offset.to_ne_bytes());
        out[name_ref_at + 4..name_ref_at + 8]
            .copy_from_slice(&(name.len() as u32 + 1).to_ne_bytes());
        out
    }

    #[test]
    fn decodes_a_regular_file() {
        let buf = file_record(b"report.pdf", None);
        let (entry, used) = decode(&buf).unwrap();
        assert_eq!(used, buf.len());
        let e = entry.unwrap();
        assert_eq!(e.name.as_bytes(), b"report.pdf");
        assert_eq!(e.ino, 777);
        assert!(!e.error);
        let m = e.meta.unwrap();
        assert_eq!(m.kind, Kind::File);
        assert_eq!(m.mode, 0o100644);
        assert_eq!((m.size, m.blocks, m.nlink), (5000, 16, 2));
        assert_eq!(
            (m.mtime, m.mtime_nsec, m.ctime, m.ctime_nsec),
            (1_600_000_000, 123, 1_600_000_100, 456)
        );
        assert_eq!((m.uid, m.gid), (501, 20));
        // dev_t is a signed 32-bit value; its bit pattern is kept.
        assert_eq!(m.dev, 0xffff_fffb);
    }

    #[test]
    fn entries_with_errors_have_no_attributes() {
        let buf = file_record(b"locked", Some(13));
        let (entry, _) = decode(&buf).unwrap();
        let e = entry.unwrap();
        assert!(e.error);
        assert!(e.meta.is_none());
    }

    #[test]
    fn directories_without_file_attributes_need_a_stat() {
        let mut r = Rec::new(ATTR_CMN_NAME | ATTR_CMN_OBJTYPE | ATTR_CMN_FILEID, 0);
        r = r
            .put(&[0; 8])
            .put(&VDIR.to_ne_bytes())
            .put(&42u64.to_ne_bytes());
        let fixed = 4 + 20 + r.fields.len();
        let mut buf = r.build(b"sub");
        buf[24..28].copy_from_slice(&((fixed - 24) as i32).to_ne_bytes());
        buf[28..32].copy_from_slice(&4u32.to_ne_bytes());
        let (entry, _) = decode(&buf).unwrap();
        let e = entry.unwrap();
        assert_eq!(e.name.as_bytes(), b"sub");
        assert_eq!(e.ino, 42);
        assert!(e.meta.is_none());
    }

    #[test]
    fn records_are_consumed_in_sequence_and_dot_entries_skipped() {
        let mut buf = file_record(b".", None);
        buf.extend(file_record(b"a", None));
        let (first, used) = decode(&buf).unwrap();
        assert!(first.is_none());
        let (second, used2) = decode(&buf[used..]).unwrap();
        assert_eq!(second.unwrap().name.as_bytes(), b"a");
        assert_eq!(used + used2, buf.len());
    }

    #[test]
    fn malformed_records_are_rejected() {
        let buf = file_record(b"x", None);
        assert!(decode(&buf[..10]).is_err());
        let mut bad = buf.clone();
        bad[..4].copy_from_slice(&1000u32.to_ne_bytes());
        assert_eq!(
            decode(&bad).unwrap_err(),
            BadRecord("record length out of range")
        );
        let mut bad = buf;
        bad[24..28].copy_from_slice(&900i32.to_ne_bytes());
        assert_eq!(decode(&bad).unwrap_err(), BadRecord("name beyond record"));
    }
}
