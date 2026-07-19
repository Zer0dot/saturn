# Homebrew tap for Saturn (Apple Silicon)

This directory is the **source of truth** for the `Zer0dot/homebrew-saturn`
Homebrew tap. `Formula/saturn.rb` is CI-synced to that tap repo on every macOS
self-host release (same push-via-Contents-API model as `install.sh`). Edits made
directly in the tap repo get **overwritten** on the next release — change the
formula here.

```sh
brew tap zer0dot/saturn
brew install saturn
```

Installs `saturn-aarch64-apple.tar.gz` (the signed binary + bundled
`libkrun.dylib` / `libkrunfw.5.dylib` / `gvproxy` / `mkfs.ext4`) into `libexec`
and exposes `bin/saturn` via an exec-script wrapper, so Homebrew never re-patches
the ad-hoc-signed Mach-O (a relocated/re-signed binary loses its
`com.apple.security.hypervisor` entitlement and fails to boot the microVM).

## Rewrite contract (tap-bump)

The formula in this repo carries **sentinel** values. The release workflow's
tap-bump step rewrites exactly these three lines before pushing to the tap,
substituting the real release version and asset checksum:

| Line       | Sentinel                                              | Rewritten to                                          |
|------------|-------------------------------------------------------|-------------------------------------------------------|
| `url`      | `…/selfhost-v0.0.0-dev/saturn-aarch64-apple.tar.gz`   | `…/selfhost-v<version>/saturn-aarch64-apple.tar.gz`   |
| `version`  | `0.0.0-dev`                                            | `<version>`                                            |
| `sha256`   | 64 zeros                                               | sha256 of the released `saturn-aarch64-apple.tar.gz`  |

Nothing else in the formula is machine-edited. The asset name
(`saturn-aarch64-apple.tar.gz`) is fixed and must match the release build.
