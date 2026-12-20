# Contributing to Scrip

Open an issue for a bug or feature. Include the Scrip version, distribution, and steps to reproduce the issue. For preview bugs, attach a small LaTeX project and the system information from **About Scrip**.

Before submitting a pull request, run these checks.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-features
```

To test live editing, set `HLATEX_TEST_RUNTIME_ARCHIVE` to the installed academic runtime and `HLATEX_TEST_RUNSC` to the pinned gVisor executable, then run `GDK_BACKEND=x11 xvfb-run -a cargo test --release --locked -- --ignored`. The test requires a Linux user session that supports the hlatex sandbox.

## Measure desktop preview latency

Run the measurement against a rootless-installed Scrip binary on a Linux desktop. It opens an article, a thesis, and a figure-heavy book in a virtual display. It records painted and verified timings, exercises LaTeX error recovery, and checks PDF export.

```sh
xvfb-run -a -s '-screen 0 1360x860x24' /usr/bin/python3 tests/desktop_benchmark.py \
  --scrip "$HOME/.local/bin/scrip" --opens 5 --edits 10 --output timings.jsonl
```

The script uses Python GObject with the AT-SPI 2.0 typelib, Pillow with X11 capture, D-Bus, Xvfb, and xdotool. Use the same host and sample counts for comparisons. Set `--chapter-dwell-ms` to measure an edit after time spent reading a verified chapter. The report includes actual screen paint, trace timings, and checkpoint hits.

## Patras thesis verification target

Use the Patras fixture from hlatex to measure full verification after warm prose edits. Every sample should paint a verified frame in under 3,000 ms from the last edit. The check reports all samples and exits with an error when the target is missed.

```sh
xvfb-run -a -s '-screen 0 1360x860x24' /usr/bin/python3 tests/desktop_benchmark.py \
  --scrip "$HOME/.local/bin/scrip" --patras ../hlatex/tests/fixtures/compatibility/patras \
  --opens 3 --edits 5 --verified-frame-limit-ms 3000 --output patras-timings.jsonl
```

## Prepare a prerelease

Choose matching candidate versions for Scrip and hlatex. Use a SemVer prerelease suffix such as `0.1.3-beta.1`, and move the relevant changelog entries under that version in each repository. Run the package build and install checks against the matching engine source and runtime.

Publish the hlatex prerelease first. Pin its tag in Scrip's `Cargo.toml`, regenerate Scrip's `Cargo.lock`, and rerun the locked build and GUI checks with that pin before tagging Scrip. A version tag starts the release workflow. The workflows mark suffixed versions as GitHub prereleases, and the default installer and in-app update check continue to select stable releases. Testers opt in by passing the full prerelease tag to the installer with `--version`.
