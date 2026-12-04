---
name: inkbridge-review
description: Review an Inkbridge change against the project's own rules (latency first, no admin/drivers/adb on the default path, general-purpose hardware, backends behind traits with fakes, SAFETY comments, tests, ADRs, signed-off conventional commits). Use when asked to review, check or audit a change, branch, commit range or PR in this repository against project conventions or best practices, or before pushing a larger change.
argument-hint: "[commit range | PR number | path]  (default: unpushed work, else the last commit)"
---

# Inkbridge review

Review one change against the rules in `CLAUDE.md`, `CONTRIBUTING.md` and `docs/adr/`.
Generic bug hunting belongs to `/code-review`, security to `/security-review`.
This review is about what those don't know: the project's product rules and architecture.

## 1. Pick the change

- With an argument: a commit range (`git diff A..B`), a PR (`gh pr diff N`) or a path (review those files as they are).
- Without one: `git diff origin/main...HEAD` plus uncommitted changes (`git diff HEAD`).
  If both are empty, the last commit (`git show HEAD`).
- Say which change you reviewed in the first line of the report.

Read the touched files around the diff, not only the hunks, and the ADRs the touched code names.

## 2. Run the checks that apply

Run only what the change touches, and report each as passed, failed (with the first error) or skipped (with why).

| Touched | Command |
| --- | --- |
| Any Rust in `crates/` | `cargo fmt --all --check`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` |
| Rust on Linux | also `cargo clippy --workspace --all-targets --no-default-features` |
| `Cargo.toml` / `Cargo.lock` | `cargo deny check` (and in `apps/desktop` for its own lock file) |
| `apps/desktop` | `cargo clippy --all-targets` and `cargo test` in `apps/desktop` |
| `apps/android` | in `apps/android`: `./gradlew testDebugUnitTest assembleDebug lintDebug` (needs the SDK, NDK and cargo-ndk), `ktlint "app/src/**/*.kt" "**/*.kts"`, `detekt --input app/src --config detekt.yml --build-upon-default-config` |
| `apps/ios` | `apps/ios/build-core.sh`, then `xcodegen` and `xcodebuild -scheme Inkbridge -destination 'generic/platform=iOS Simulator' CODE_SIGNING_ALLOWED=NO build`, and `swiftlint lint --strict` in `apps/ios` (needs Xcode, use `DEVELOPER_DIR` if `xcode-select` points to the CLT) |

Code for another OS can't be compiled here: name it under "Not verified" instead of guessing.

## 3. Check the rules

Report a rule only where the change breaks it. Each finding needs a concrete place and consequence.

### Product
1. **Latency is the #1 priority.**
   The pen and video paths are `ib-protocol`, `ib-transport`, `ib-session`, `ib-capture`, `ib-encode`, `ib-inject`, `crates/ib-host/src/{pen_thread,video,server}.rs`, `crates/ib-ffi/src/pen.rs` and the tablet renderers and pen views.
   On those paths look for:
   - new blocking calls, locks held across I/O, or waits;
   - per-sample allocation or logging above `trace`;
   - extra queues or buffering, or frame copies where a GPU frame went through before;
   - work moved from a background thread onto the pen or frame thread.
   A change that can add latency needs measured numbers in the commit or PR (methods in `docs/latency.md`, "How to measure"), not an estimate.
2. **The default path needs no admin rights, drivers or adb.**
   Anything needing them (uinput, udev, root, adb, a driver) is an opt-in "Advanced" option, off by default, with the fix explained to the user.
3. **Nothing that can break at any OS update.**
   Private or undocumented APIs and gestures are out, unless contained behind a trait with a working fallback and recorded in an ADR (precedent: ADR-0008, the macOS virtual display).
4. **General-purpose hardware.**
   No branches or constants for one pen, tablet or model (a model name, a fixed pressure range, a button code that only one pen sends).
   Capabilities are detected at runtime, with a generic fallback.
   Hardware that lacks a feature gets at most a low-effort alternative, not a workaround built around it.

### Architecture
5. **OS code stays at the edges.**
   It goes only in backends behind the traits (`PenSink`/`PointerSink`/`KeySink`, `ScreenSource`, `VideoEncoder`, `DisplayBackend`/`VirtualScreen`, `CableLink`), gated with `#[cfg(...)]`.
   The pure crates (`ib-protocol`, `ib-geometry`, `ib-clock`) do no I/O.
   A new backend comes with a fake or is covered by an existing one.
6. **Tablet behaviour lives in the core (ADR-0010).**
   Pairing, connecting, reconnecting, USB, pen mapping and gestures belong in `crates/ib-ffi` (`Client`, `PenInput`).
   Kotlin and Swift only adapt platform events and draw.
   Logic duplicated in both apps is a finding.
7. **Wire format.**
   A change to messages bumps `PROTOCOL_VERSION` (minor for additions, major for breaking), keeps older peers working where the minor says so, and updates `docs/protocol.md`.

### Code
8. Every `unsafe` block has a `// SAFETY:` comment that states why it holds, not just what the code does.
9. `thiserror` in libraries, `anyhow` in binaries, `tracing` for logs.
   `println!` only for output a CLI user is meant to read.
10. No `unwrap`/`expect` on data from the network, the tablet, the OS or files outside tests.
    New lint exceptions prefer `#[expect(..., reason = "...")]`, which fails once the exception is no longer needed, over `#[allow]`.
11. **Security model.**
    - Every connection path ends in TLS pinned to a paired fingerprint, or to the on-screen pairing secret.
    - Nothing received from the tablet builds a file path or a shell command, and subprocesses get argument lists.
    - Private files are written with mode 0600.
    - The tablet gets no ability beyond what the paired session advertises.

### Tests and records
12. Every behaviour change has a test.
    Hardware-dependent tests are `#[ignore]`d with how to run them in the doc comment.
13. A costly or hard-to-reverse decision has an ADR in `docs/adr/`.
    `docs/status.md`, `docs/protocol.md` or `docs/latency.md` are updated when the change affects them.
14. **Licensing.**
    New dependencies pass `cargo deny`.
    No GPL code without the App Store permission in anything linked into the iPad app (`ib-ffi` and its dependencies).
15. **Commits.**
    Conventional, signed off (`Signed-off-by:`), small and focused.
    Check with `git log --format='%h %s%n%b' <range>`.

## 4. Report

```
Reviewed: <range or files>

Findings (most severe first)
1. <file:line>, rule <n>: <what is wrong and its consequence>. Fix: <one line>.

Checks
- cargo clippy: passed
- ./gradlew ...: skipped (no Android SDK here)

Not verified
- <code for another OS, behaviour that needs the tablet, latency that needs a measurement>
```

Leave out style that `cargo fmt` and clippy already enforce, and rules the change doesn't touch.
If nothing breaks a rule, say so in one line, then list the checks.
Fix findings only when asked.
