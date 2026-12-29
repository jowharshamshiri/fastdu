---
title: How to free disk space
---

# How to free disk space

This guide shows how to find what fills a disk and delete it.

1. Scan the filesystem that is full. `-x` stays on it, so what is mounted below
   it is left out:

   ```sh
   fastdu -x /
   ```

   Directories you may not read are marked `!`, and the sizes above them are
   incomplete. Run fastdu as root to read them all.

2. Follow the largest item down. Items are sorted by size: press `enter` to open
   the selected directory and `left` to go back. You can start before the scan
   has ended, since the directory on screen is read first.

3. Press `i` on an item to see what it is before you decide. For a file with
   hard links, `2` lists its other links: deleting one of them frees no space
   while another remains.

4. Press `d` to delete the selected item, and confirm. Deleting waits until
   loaded data is complete.

5. Read the free space after *Disk* in the status panel. It is asked again every
   second.

To look around with nothing deleted by mistake, start fastdu with `-r`, which
turns deletion off, or `-rr`, which turns off the shell too.

## Deleting

Deletion asks for confirmation (with an option not to ask again for the rest
of the session). Only items present in the scan are deleted: if a directory
contains something that was not scanned, removing it fails and the error is
shown, with the options to abort, ignore, or ignore all further errors.

## Working in a directory

Press `b` for a shell in the directory on screen, and leave the shell to come
back. The shell command is taken from `FASTDU_SHELL`, then `SHELL`, then `/bin/sh`,
and run through `/bin/sh -c`, so `FASTDU_SHELL=vifm` opens a file manager
instead.

[Keys](keys.md) lists every key, and [What the screen shows](screen.md) every
mark.
