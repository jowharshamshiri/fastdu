---
title: fastdu
---

# fastdu

An interactive disk usage analyzer for the terminal. It scans a directory,
shows which directories use the most space, and lets you browse, inspect and
delete files from a full-screen interface.

```sh
fastdu            # the current directory
fastdu -x /       # the root filesystem only
```

The browser opens at once: directories show up as they are read, the one on
screen first, and a status panel tells what is being read and how far it got.
Later runs start from a cache of the previous scan and check it while you
browse, and changes made while browsing show up as they happen.

It runs on Linux, macOS and FreeBSD.

fastdu started as a Rust rewrite of [ncdu](https://dev.yorhel.nl/ncdu), Yoran
Heling's disk usage analyzer.

## Guides

- [How to install fastdu](install.md)
- [How to free disk space](free-disk-space.md)
- [How to browse a scan on another machine](browse-a-scan-elsewhere.md)

## Reference

- [Options](options.md): the command line, the exit status and the build
  information
- [Keys](keys.md): what each key does in the browser
- [What the screen shows](screen.md): the marks in front of an item, the status
  panel, and how hard links are counted
- [Export formats](export-formats.md): what `-o` and `-O` write

## Explanation

- [Cache and live updates](cache-and-live-updates.md): why a second run is
  quick, and how changes are noticed
