---
title: Options
---

# Options

```
fastdu [options] [directory]
```

Without a directory, the current directory is scanned.

## Mode selection

| Option | Description |
| --- | --- |
| `-h`, `-?`, `--help` | Print a short help message and exit. |
| `-v`, `-V`, `--version` | Print the version and exit. |
| `-f FILE` | Load a scan exported with `-o` or `-O` (the format is recognized). `-` reads standard input. Checking again, deletion and the shell are disabled for imported scans. |
| `-o FILE` | Export the scan to `FILE` as JSON instead of opening the browser. `-` writes to standard output. |
| `-O FILE` | Like `-o`, in the compact binary format: several times smaller and faster to write and read. |
| `-e` | Extended information: also record ownership, permissions and modification time, enabling the mtime column (`m`) and sorting (`M`). Needed both when exporting and when importing. |

## Interface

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

## Scanning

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

## Cache

| Option | Description |
| --- | --- |
| `--no-cache` | Neither read nor write the cache. Changes are still checked and watched while browsing. |
| `--cache-dir DIR` | Keep caches in `DIR` instead of `$XDG_CACHE_HOME/fastdu` (or `~/.cache/fastdu`). |

Options can be clustered (`-1xo-`) and short option arguments attached
(`-ofile`). Long options take `--opt=value` or `--opt value`. `--` ends option
processing.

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
