# fastdu

An interactive disk usage analyzer for the terminal. It scans a directory,
shows which directories use the most space, and lets you browse, inspect and
delete files from a full-screen interface. It runs on Linux, macOS and FreeBSD.

The browser opens at once: directories show up as they are read, the one on
screen first. Later runs start from a cache of the previous scan and check it
while you browse, and changes made while browsing show up as they happen.

**[Documentation](https://docs.bahramj.com/fastdu/)** ·
[Options](https://docs.bahramj.com/fastdu/options/) ·
[Keys](https://docs.bahramj.com/fastdu/keys/)

## Install

```sh
brew install jowharshamshiri/tap/fastdu
```

[bahramj.com/products/fastdu](https://bahramj.com/products/fastdu/) has every
download and the other package managers. To build it from a clone of this
repository, with a [Rust toolchain](https://rustup.rs):

```sh
cargo build --release
```

## Example

```sh
fastdu -x /     # what fills the root filesystem
```

Move with the arrow keys, open a directory with `enter`, delete with `d`, and
press `?` for help.

fastdu started as a Rust rewrite of [ncdu](https://dev.yorhel.nl/ncdu), Yoran
Heling's disk usage analyzer ([its repository](https://code.blicky.net/yorhel/ncdu)).

## License

MIT; see [LICENSE](LICENSE).
