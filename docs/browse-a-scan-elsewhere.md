---
title: How to browse a scan on another machine
---

# How to browse a scan on another machine

A scan can be exported to a file and browsed later, or on another machine.

Export it on the machine that has the files, and compress it:

```sh
fastdu -1xo- / | gzip > scan.gz
```

Browse it anywhere:

```sh
zcat scan.gz | fastdu -f-
```

To write the file and browse it at once:

```sh
fastdu -o- | tee scan.json | fastdu -f-
```

To scan another machine over SSH and browse the result here:

```sh
ssh -C host fastdu -o- / | fastdu -f-
```

For a large scan, `-O FILE` in place of `-o FILE` writes a file that is several
times smaller, and faster to write and read. fastdu recognizes either format.

Nothing can be checked again or deleted from an exported scan, and no shell
opens from it. [Export formats](export-formats.md) says what the files hold.
