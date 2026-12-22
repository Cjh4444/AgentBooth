check:
    cargo fmt --check
    cargo check --all-targets

test:
    cargo test

clippy:
    cargo clippy --all-targets -- -D warnings

# Drive the real app in tmux against a scripted agent
smoke:
    tests/smoke.sh

# Install the copy you use day to day, so a broken build can't take it down
install:
    cargo install --path . --locked
