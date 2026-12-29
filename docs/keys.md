---
title: Keys
---

# Keys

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

What is deleted, and what is asked first, is in
[How to free disk space](free-disk-space.md#deleting).
