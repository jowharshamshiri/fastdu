# fastdu

An interactive disk usage analyzer for the terminal. It scans a directory,
shows which directories use the most space, and lets you browse, inspect and
delete files from a full-screen interface. Scans can be exported to a JSON or
binary file and browsed later or on another machine.

fastdu started as a Rust rewrite of [ncdu](https://dev.yorhel.nl/ncdu), Yoran
Heling's disk usage analyzer ([its repository](https://code.blicky.net/yorhel/ncdu)).

The browser opens at once: directories show up as they are read, the one on
screen first, and a status panel tells what is being read and how far it got.
Later runs start from a cache of the previous scan and check it while you
browse; changes made while browsing show up as they happen (see
[Cache and live updates](#cache-and-live-updates)).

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
| `-f FILE` | Load a scan exported with `-o` or `-O` (the format is recognized). `-` reads standard input. Checking again, deletion and the shell are disabled for imported scans. |
| `-o FILE` | Export the scan to `FILE` as JSON instead of opening the browser. `-` writes to standard output. |
| `-O FILE` | Like `-o`, in the compact binary format: several times smaller and faster to write and read. |
| `-e` | Extended information: also record ownership, permissions and modification time, enabling the mtime column (`m`) and sorting (`M`). Needed both when exporting and when importing. |

### Interface

| Option | Description |
| --- | --- |
| `-0` | When exporting: no feedback except fatal errors. Default when exporting to standard output. |
| `-1` | When exporting: a single status line on standard error. Default when exporting to a file. |
| `-2` | When exporting: a full-screen progress window. |
| `-q` | Update the screen every 2 seconds instead of 10 times a second while reading. |
| `--panel SIDE` | Where the status panel goes: `top`, `bottom` (default), `left` or `right`. |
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

### Cache

| Option | Description |
| --- | --- |
| `--no-cache` | Neither read nor write the cache. Changes are still checked and watched while browsing. |
| `--cache-dir DIR` | Keep caches in `DIR` instead of `$XDG_CACHE_HOME/fastdu` (or `~/.cache/fastdu`). |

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
| `r` | Check the current directory and everything below it again |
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

The first character in front of an item means:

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

A `~` in the second column (and a dimmed size) marks an item that has not
been read yet in this session: its directory is still to be scanned, its size
comes from the cache, or a change was reported and it is being read again.
The footer starts with `~` while anything below the directory on screen is
unread. The info window (`i`) shows whether an item is checked, and when the
cache it came from was written.

## Status panel

The panel (at the bottom unless `--panel` says otherwise) shows:

- what is going on: *Loading* (a cache or an imported file, with the items
  so far), *Scanning* (a first reading, with the directories still to read),
  *Checking* (cached data or reported changes), *Up to date*, *Imported*, or
  *Stopped* when the scanned directory can no longer be read;
- *Reading*: the directory read last;
- *Here*: how many directories below the one on screen are still to read;
  they are read first;
- *watching*: how changes are noticed (see below);
- *Disk*: the free space and the size of the file system holding the
  directory on screen, as the system reports them (free space is what is
  available to you, without the superuser's reserve). It follows the view
  onto other file systems and is asked again every second. Imported data
  shows `-`: it may not be of this system.

The help window (`?`) explains these on its *Panel* page.

There is no separate scanning screen: the browser opens right away and
items appear and grow as they are found. Deleting, the shell and checking
again wait until loaded data is complete.

## Cache and live updates

When the browser quits (and whenever everything has been checked), the scan is
saved in the cache directory, one file per scanned directory and set of scan
options (`-x`, exclusions, `-L`, `-e`...), readable only by you. The 16 most
recently written caches are kept. A scan of a directory below a cached one
starts from that cache too.

A first run reads the directories, and a later run checks the cached data,
in the order of the user's focus: the directory on screen first, then
the directories shown in it from top to bottom, then directories known to
have changed, then the rest below the directory on screen (largest first),
then its parents and their other directories. Moving elsewhere moves the
reading along within milliseconds. Directories whose list of entries changed
since the cache was written are found first by comparing their change times;
files that grew in place are found when their directory is read.

While browsing, changes are reported by the system as they happen:

- Linux, as root: fanotify watches the scanned filesystems as a whole.
- Linux otherwise: inotify watches the directory on screen and the largest
  directories below it, within a share of the user's watch limit.
- macOS: FSEvents watches everything below the scanned directory. Its
  persistent history also tells, on the next run, which directories changed
  while no browser ran, so only those are read again.
- FreeBSD: kqueue watches the entries of the directory on screen and the
  largest directories below it (one descriptor each; files growing in place
  are found by the background pass).

Once everything is checked, the whole tree is read again slowly in the
background (one directory at a time, a pass a minute), which catches what no
watcher reported. Damaged caches are reported and replaced by a new scan.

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

## Export formats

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

The binary export (`-O`) is the format of the cache: a header (format
version, top-level path, scan options, creation time), then the items depth
first in an LZ4 frame with checksums. Damaged or truncated files are rejected
rather than partly loaded.

## Exit status

0 on success, including quitting or aborting a scan; 1 on invalid options,
files that cannot be opened, fatal scan or import errors, and terminal
failures.

## Build information

`fastdu --build-info`, given alone, prints one line of JSON saying what the
program is: its name, its version, the commit it was built from (`null` when
it was built from a tree with uncommitted changes or with no git metadata),
and, for a released program, the release line it was released on (`null` for
any other build):

```
{"program":"fastdu","version":"…","commit":"…","release":{"channel":"release","registry":"https://releases.bahramj.com","environment":"prod"}}
```

## License

MIT; see [LICENSE](LICENSE).
