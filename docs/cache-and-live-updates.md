---
title: Cache and live updates
---

# Cache and live updates

## The cache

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

## Changes as they happen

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
