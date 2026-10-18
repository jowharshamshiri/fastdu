# fastdu

An interactive disk usage analyzer for the terminal. It scans a directory,
shows which directories use the most space, and lets you browse, inspect and
delete files from a full-screen interface. Scans can be exported to a JSON
file and browsed later or on another machine.

```
fastdu [options] [directory]
```

Without a directory, the current directory is scanned.

## Building

```
cargo build --release
```

Runs on Linux, macOS and FreeBSD.

## Options

### Mode selection

| Option | Description |
| --- | --- |
| `-h`, `-?`, `--help` | Print a short help message and exit. |
| `-v`, `-V`, `--version` | Print the version and exit. |
| `-f FILE` | Load a scan exported with `-o`. `-` reads standard input. Refresh, deletion and the shell are disabled for imported scans. |
| `-o FILE` | Export the scan to `FILE` instead of opening the browser. `-` writes to standard output. |
| `-e` | Extended information: also record ownership, permissions and modification time, enabling the mtime column (`m`) and sorting (`M`). Needed both when exporting and when importing. |

### Interface

| Option | Description |
| --- | --- |
| `-0` | No feedback while scanning or importing, except fatal errors. Default when exporting to standard output. |
| `-1` | A single status line on standard error. Default when exporting to a file. |
| `-2` | The full-screen interface while scanning. Default otherwise. |
| `-q` | Update the screen every 2 seconds instead of 10 times a second while scanning. |
| `-r` | Read-only: disable deletion. Given twice (`-rr`), also disable the shell. |
| `--si` | Use powers of 1000 (KB, MB, ...) instead of 1024 (KiB, MiB, ...). |
| `--confirm-quit` | Ask before quitting, and before aborting a scan. |
| `--color SCHEME` | `off` (default) or `dark`. |

### Scanning

| Option | Description |
| --- | --- |
| `-x` | Stay on the filesystem of the scanned directory. |
| `--exclude PATTERN` | Exclude items whose path matches the shell pattern. Matched against the full path and every trailing part of it, so `node_modules` excludes all directories of that name. May be repeated. |
| `-X FILE`, `--exclude-from FILE` | Exclude patterns from a file, one per line. |
| `--exclude-caches` | Exclude directories containing a valid `CACHEDIR.TAG`. |
| `-t N`, `--threads N` | Read directories with N threads (default: one per CPU). Results and exports are identical for any number of threads. |
| `-L`, `--follow-symlinks` | Count the targets of symbolic links to files (links to directories are not followed). |
| `--exclude-kernfs` | (Linux) Exclude pseudo filesystems: binfmt, bpf, cgroup, cgroup2, debugfs, devpts, proc, pstore, securityfs, selinuxfs, sysfs, tracefs. |
| `--exclude-firmlinks` | (macOS) Exclude firmlinks. |

Options can be clustered (`-1xo-`) and short option arguments attached
(`-ofile`). Long options take `--opt=value` or `--opt value`. `--` ends option
processing.

## Keys

| Key | Action |
| --- | --- |
| `up`, `k` / `down`, `j` | Move the cursor |
| `PgUp` / `PgDn`, `Home` / `End` | Move by a page / to the first or last item |
| `right`, `enter`, `l` | Open the selected directory |
| `left`, `<`, `h`, `backspace` | Open the parent directory |
| `n` | Sort by name (again for descending) |
| `s` | Sort by size (again for ascending) |
| `C` | Sort by number of items |
| `M` | Sort by latest modification time (`-e`) |
| `t` | Toggle directories before files |
| `a` | Toggle between disk usage and apparent size |
| `g` | Cycle between graph, percentage, both and neither |
| `c` | Toggle item counts |
| `m` | Toggle the modification time column (`-e`) |
| `e` | Show/hide hidden files (dot files, `~` backups) and excluded items |
| `i` | Information about the selected item; with hard links, `2` or `right` lists the other links |
| `r` | Rescan the current directory |
| `d` | Delete the selected item |
| `b` | Start a shell in the current directory |
| `?` | Help |
| `q` | Quit |

The shell command is taken from `FASTDU_SHELL`, then `SHELL`, then `/bin/sh`,
and run through `/bin/sh -c`, so `FASTDU_SHELL=vifm` opens a file manager
instead.

Deletion asks for confirmation (with an option not to ask again for the rest
of the session). Only items present in the scan are deleted: if a directory
contains something that was not scanned, removing it fails and the error is
shown, with the options to abort, ignore, or ignore all further errors.

## Flags

The character in front of an item means:

| Flag | Meaning |
| --- | --- |
| `!` | An error occurred while reading this directory |
| `.` | An error occurred while reading a subdirectory; sizes may be incomplete |
| `<` | Excluded by a pattern or a cache directory tag |
| `>` | On another filesystem (`-x`) |
| `^` | Excluded pseudo filesystem (`--exclude-kernfs`) |
| `F` | Excluded firmlink (`--exclude-firmlinks`) |
| `@` | Neither a regular file nor a directory (symlink, socket, ...) |
| `H` | A file with more than one hard link |
| `e` | Empty directory |

## Hard links

A file with several hard links is counted once in every directory that
contains at least one of its links. Each directory's size is therefore the
size of all distinct files below it. Deleting a directory does not necessarily
free that much space, as some of its files may also be linked from elsewhere.

## Examples

```
fastdu -x /                         # the root filesystem only
fastdu -1xo- / | gzip > scan.gz     # export, browse later with:
zcat scan.gz | fastdu -f-
fastdu -o- | tee scan.json | fastdu -f-
ssh -C host fastdu -o- / | fastdu -f-
```

## Export format

The export is a JSON array: the major format version `1`, the minor version,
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

## Exit status

0 on success, including quitting or aborting a scan; 1 on invalid options,
files that cannot be opened, fatal scan or import errors, and terminal
failures.
