# Changelog

All notable changes to this project are listed here ([Keep a Changelog](https://keepachangelog.com), [SemVer](https://semver.org)).

## [Unreleased]

## [0.2.0] - 2026-11-10

- Rewritten in Rust: same commands, config, queue layout and job files (old queues and jobs work as they are).
- `install.sh` builds and installs the binary (or takes `WHENUP_BINARY=`) and points the timer at it.
- The `whenup` file in the repo is now a shim that builds and runs the binary, so old links keep working.

## [0.1.0] - 2026-11-05

- First release.
