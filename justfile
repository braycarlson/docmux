set shell := ["sh", "-c"]
set windows-shell := ["powershell.exe", "-c"]

[doc('Compile every crate and target without running it')]
check:
    cargo check --workspace --all-targets

[doc('Run the continuous integration pipeline')]
ci:
    cargo +nightly fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
    cargo test --workspace --release
    cargo +nightly fuzz build

[doc('Format every crate')]
fmt:
    cargo +nightly fmt --all

[doc('Run a fuzzer: just fuzz <fuzzer>')]
fuzz *arguments:
    cargo +nightly fuzz run {{ arguments }}

[doc('Lint the library and the tests with tigerstyle-lsp and clippy, and check the format')]
lint:
    tigerstyle-lsp check src tests --format concise
    cargo clippy --workspace --all-targets
    cargo +nightly fmt --all --check

[default]
[doc('List every recipe')]
list:
    @just --list

[doc('Run every test suite')]
test:
    cargo test --workspace
