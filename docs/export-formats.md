---
title: Export formats
---

# Export formats

## JSON

The JSON export (`-o`) is an array: the major format version `1`, the minor version,
a metadata object, and the top-level directory. A directory is an array whose
first element describes the directory and whose remaining elements are its
contents; any other item is an object. Item fields:

| Field | Meaning |
| --- | --- |
| `name` | File name; for the top-level directory, its absolute path. Bytes that are not valid UTF-8 are written as-is. |
| `asize`, `dsize` | Apparent size and disk usage; omitted when 0 |
| `dev` | Device number; omitted when equal to the parent's |
| `ino` | Inode number |
| `hlnkc` | `true` for files with more than one hard link |
| `read_error` | `true` if the item could not be read |
| `excluded` | `pattern`, `otherfs`, `kernfs` or `frmlnk` |
| `notreg` | `true` for items that are neither regular files nor directories |
| `uid`, `gid`, `mode`, `mtime` | Extended information, with `-e` |

Unknown fields are ignored on import. Excluded and unreadable items were never
inspected, so their type is unknown.

## Binary

The binary export (`-O`) is the format of the cache: a header (format
version, top-level path, scan options, creation time), then the items depth
first in an LZ4 frame with checksums. Damaged or truncated files are rejected
rather than partly loaded.
