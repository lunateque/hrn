set shell := ["sh", "-eu", "-c"]
set windows-shell := ["sh", "-eu", "-c"]

ci:
    cargo fmt --all --check
    cargo xtask check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo clippy --workspace --all-targets --all-features -- -D warnings
    cargo check -p hrn --no-default-features
    cargo test --workspace --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --all-features
    cargo xtask clean --auto

clean:
    cargo xtask clean

clean-all:
    cargo xtask clean --all

removability:
    cargo xtask removability

fix:
    cargo fmt --all
    cargo clippy --fix --allow-dirty --allow-staged --workspace --all-targets --all-features
