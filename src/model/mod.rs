//! In-memory representation of a scanned directory tree.

mod tree;

pub use tree::{Attach, Children, NewNode, Node, NodeId, NodeRef, Tree};

use std::ops::{BitAnd, BitOr, BitOrAssign};

/// Per-item status bits.
#[derive(Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Flags(u16);

impl Flags {
    pub const NONE: Flags = Flags(0);
    /// Item is a directory.
    pub const DIR: Flags = Flags(0x001);
    /// Item is a regular file.
    pub const FILE: Flags = Flags(0x002);
    /// An error occurred while reading this item.
    pub const ERR: Flags = Flags(0x004);
    /// Excluded because it lives on another filesystem.
    pub const OTHFS: Flags = Flags(0x008);
    /// Excluded by a pattern or by a cache directory tag.
    pub const EXL: Flags = Flags(0x010);
    /// An error occurred somewhere below this directory.
    pub const SERR: Flags = Flags(0x020);
    /// Hard link candidate: a non-directory with more than one link.
    pub const HLNKC: Flags = Flags(0x040);
    /// The remembered cursor position inside the parent's listing.
    pub const SELECTED: Flags = Flags(0x080);
    /// Excluded because it is a Linux pseudo filesystem.
    pub const KERNFS: Flags = Flags(0x100);
    /// Excluded because it is a macOS firmlink.
    pub const FRMLNK: Flags = Flags(0x200);
    /// A directory whose entries were read (or confirmed) during this
    /// session, as opposed to taken from a cache.
    pub const VERIFIED: Flags = Flags(0x400);

    /// Flags that mean the item was not descended into or counted.
    pub const EXCLUDED_ANY: Flags = Flags(0x008 | 0x010 | 0x100 | 0x200);

    /// Flags that describe an item as scanned; the others (SERR, SELECTED,
    /// VERIFIED) are maintained by the tree and the interface.
    pub const ITEM: Flags = Flags(0x001 | 0x002 | 0x004 | 0x008 | 0x010 | 0x040 | 0x100 | 0x200);

    /// Flags from their bit representation.
    pub const fn from_bits(bits: u16) -> Flags {
        Flags(bits)
    }

    /// Whether these are the flags of a directory whose contents are part
    /// of the tree (not excluded); unreadable directories are, since
    /// reading them may succeed another time.
    pub const fn is_walkable_dir(self) -> bool {
        self.contains(Flags::DIR) && !self.intersects(Flags::EXCLUDED_ANY)
    }

    pub const fn contains(self, other: Flags) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersects(self, other: Flags) -> bool {
        self.0 & other.0 != 0
    }

    pub fn insert(&mut self, other: Flags) {
        self.0 |= other.0;
    }

    pub fn remove(&mut self, other: Flags) {
        self.0 &= !other.0;
    }

    pub fn set(&mut self, other: Flags, on: bool) {
        if on {
            self.insert(other)
        } else {
            self.remove(other)
        }
    }

    pub const fn bits(self) -> u16 {
        self.0
    }
}

impl BitOr for Flags {
    type Output = Flags;
    fn bitor(self, rhs: Flags) -> Flags {
        Flags(self.0 | rhs.0)
    }
}

impl BitOrAssign for Flags {
    fn bitor_assign(&mut self, rhs: Flags) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for Flags {
    type Output = Flags;
    fn bitand(self, rhs: Flags) -> Flags {
        Flags(self.0 & rhs.0)
    }
}

impl std::fmt::Debug for Flags {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const NAMES: [(Flags, &str); 11] = [
            (Flags::DIR, "DIR"),
            (Flags::FILE, "FILE"),
            (Flags::ERR, "ERR"),
            (Flags::OTHFS, "OTHFS"),
            (Flags::EXL, "EXL"),
            (Flags::SERR, "SERR"),
            (Flags::HLNKC, "HLNKC"),
            (Flags::SELECTED, "SELECTED"),
            (Flags::KERNFS, "KERNFS"),
            (Flags::FRMLNK, "FRMLNK"),
            (Flags::VERIFIED, "VERIFIED"),
        ];
        let names: Vec<&str> = NAMES
            .iter()
            .filter(|(flag, _)| self.contains(*flag))
            .map(|(_, name)| *name)
            .collect();
        write!(f, "Flags({})", names.join("|"))
    }
}

/// Extended information, kept only when extended mode (`-e`) is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ext {
    pub mtime: u64,
    pub uid: u32,
    pub gid: u32,
    pub mode: u16,
}

/// Modification and change time of a directory. Creating, removing or
/// renaming an entry changes both, so an unchanged stamp means an unchanged
/// list of entries (file contents changing does not touch it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Hash)]
pub struct Stamp {
    pub mtime: i64,
    pub mtime_nsec: u32,
    pub ctime: i64,
    pub ctime_nsec: u32,
}

/// Largest size any counter may hold; sizes saturate here (8 EiB minus one byte).
pub const SIZE_MAX: u64 = i64::MAX as u64;

/// Adds to a size counter, saturating at [`SIZE_MAX`].
pub fn size_add(a: u64, b: u64) -> u64 {
    a.saturating_add(b).min(SIZE_MAX)
}

/// Subtracts from a size counter, saturating at zero.
pub fn size_sub(a: u64, b: u64) -> u64 {
    a.saturating_sub(b)
}
