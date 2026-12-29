---
title: What the screen shows
---

# What the screen shows

## Marks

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
- *watching*: how changes are noticed (see [Changes as they happen](cache-and-live-updates.md#changes-as-they-happen));
- *Disk*: the free space and the size of the file system holding the
  directory on screen, as the system reports them (free space is what is
  available to you, without the superuser's reserve). It follows the view
  onto other file systems and is asked again every second. Imported data
  shows `-`: it may not be of this system.

The help window (`?`) explains these on its *Panel* page.

There is no separate scanning screen: the browser opens right away and
items appear and grow as they are found. Deleting, the shell and checking
again wait until loaded data is complete.

## Hard links

A file with several hard links is counted once in every directory that
contains at least one of its links. Each directory's size is therefore the
size of all distinct files below it. Deleting a directory does not necessarily
free that much space, as some of its files may also be linked from elsewhere.
