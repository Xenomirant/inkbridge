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
  `ANDROID_KEYSTORE_PASSWORD`), which only `v*` tags can use, and offline with the maintainer.
  Gradle signs with it when `INKBRIDGE_KEYSTORE` and `INKBRIDGE_KEYSTORE_PASSWORD` are set.
- Without the key, release builds (local, or the release workflow run by hand) fall back to the
  development key. A tag build without the key fails instead.
- The development key stays checked in for debug builds.

## Consequences
- + Only the maintainer, or a workflow started by a `v*` tag, can produce an APK that updates a
  tester's install.
- − Losing the key means testers must uninstall and pair again, so the offline copy must be backed
  up (a password manager is enough).
- − An APK built from the development key (local or by hand) does not update a release install,
  and the other way round: switching between them needs an uninstall.
- Anyone who can push a `v*` tag can use the key, so tag pushes stay limited to the maintainer.
