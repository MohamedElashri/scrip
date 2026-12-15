# Contributing to Scrip

Open an issue for a bug or feature. Include the Scrip version, distribution, and steps to reproduce the issue. For preview bugs, attach a small LaTeX project and the system information from **About Scrip**.

Before submitting a pull request, run these checks.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

To test live editing, set `HLATEX_TEST_RUNTIME_ARCHIVE` to the installed academic runtime and `HLATEX_TEST_RUNSC` to the pinned gVisor executable, then run `xvfb-run -a cargo test --release --locked -- --ignored`. The test requires a Linux user session that supports the hlatex sandbox.
