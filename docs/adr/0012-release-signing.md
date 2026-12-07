# ADR-0012: Signing the builds for testers

- Status: Accepted
- Date: 2026-12-08

## Context
Builds for testers are published on GitHub Releases (no stores). Android installs an APK over an
existing app, with all of its data (the tablet's identity key and the paired computers), only when
both are signed with the same key. The first release workflow signed release APKs with the
development key, which is checked in so that builds from every development machine update each
other. With the repository public, anyone could sign an APK with that key, and it would install
over a tester's app and inherit its pairings.

macOS and Windows builds are not signed by Apple or Microsoft yet (ad-hoc signature on macOS,
none on Windows). That needs paid developer accounts and is left for later.

## Decision
- Release APKs are signed with a private key (RSA 4096, PKCS#12, alias `inkbridge`, valid 50
  years), certificate SHA-256
  `5D:81:D0:53:B8:E4:26:5F:9E:7C:E6:AD:FD:EA:85:17:3F:C7:7B:34:EA:30:A5:F2:C8:55:7C:5B:38:28:48:F4`.
- The key lives in the GitHub environment `release` (secrets `ANDROID_KEYSTORE_BASE64`,
  `ANDROID_KEYSTORE_PASSWORD`) and offline with the maintainer. The environment is limited to `v*`
  tags and waits for the maintainer's approval on every run; a tag ruleset lets only repository
  admins create, move or delete `v*` tags.
- The Android build job never sees the key: on a tag it builds an unsigned APK. A separate
  `sign-android` job, the only one in the `release` environment, signs it with the Android SDK's
  `apksigner` from the runner image, checks the certificate against the one above and deletes the
  key file. It runs no third-party code. Every action in `release.yml` is pinned to a commit, and
  the build tools to exact versions.
- Gradle also signs with the key when `INKBRIDGE_KEYSTORE` and `INKBRIDGE_KEYSTORE_PASSWORD` are
  set, for a signed build on the maintainer's machine. Without them, release builds (local, or the
  release workflow run by hand) use the development key.
- The development key stays checked in for debug builds.

To release: wait for CI to pass on the commit on `main`, push a `v*` tag, approve the
`sign-android` deployment on the run's page, then publish the draft release after a look.

## Consequences
- + Only the maintainer can produce an APK that updates a tester's install: a `v*` tag needs an
  admin, and the key needs the maintainer's approval of that run.
- − Losing the key means testers must uninstall and pair again, so the offline copy must be backed
  up (a password manager is enough).
- − An APK built from the development key (local or by hand) does not update a release install,
  and the other way round: switching between them needs an uninstall.
- − Each release needs one manual approval.
- Pinned actions don't get updates by themselves: bump them on purpose, checking the change.
