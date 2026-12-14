//! Stamps what `fastdu --build-info` says into the program (`build/stamp.rs`
//! holds the rules): `FASTDU_COMMIT`, the commit it is built from (empty when
//! it is no one commit), and, for a release build, `FASTDU_RELEASE_CHANNEL`,
//! `FASTDU_RELEASE_REGISTRY` and `FASTDU_RELEASE_ENVIRONMENT` (empty for any
//! other build).

#[path = "build/stamp.rs"]
mod stamp;

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets it"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build/stamp.rs");
    println!("cargo:rerun-if-env-changed={}", stamp::SOURCE_COMMIT);
    for name in stamp::RELEASE_INPUTS {
        println!("cargo:rerun-if-env-changed={name}");
    }
    let given = std::env::var(stamp::SOURCE_COMMIT).ok();
    let commit = stamp::commit_of(&root, given.as_deref()).unwrap_or_else(|e| panic!("{e}"));
    for path in &commit.watch {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    println!(
        "cargo:rustc-env=FASTDU_COMMIT={}",
        commit.named.unwrap_or_default()
    );
    let line =
        stamp::release_line(&|name| std::env::var(name).ok()).unwrap_or_else(|e| panic!("{e}"));
    let (channel, registry, environment) = match line {
        Some(line) => (line.channel, line.registry, line.environment),
        None => Default::default(),
    };
    println!("cargo:rustc-env=FASTDU_RELEASE_CHANNEL={channel}");
    println!("cargo:rustc-env=FASTDU_RELEASE_REGISTRY={registry}");
    println!("cargo:rustc-env=FASTDU_RELEASE_ENVIRONMENT={environment}");
}
