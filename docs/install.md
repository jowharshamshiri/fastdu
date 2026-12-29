---
title: How to install fastdu
---

# How to install fastdu

## A release

Every release is at
[bahramj.com/products/fastdu](https://bahramj.com/products/fastdu/): the
download for each platform with its SHA-256, and how to install it with a
package manager.

With Homebrew:

```sh
brew install jowharshamshiri/tap/fastdu
```

Confirm the installation:

```sh
fastdu --version
```

## Build from source

You need a [Rust toolchain](https://rustup.rs). fastdu builds on Linux, macOS
and FreeBSD:

```sh
git clone https://github.com/jowharshamshiri/fastdu
cd fastdu
cargo build --release
```

The program is `target/release/fastdu`. Copy it to a directory on your `PATH`.
