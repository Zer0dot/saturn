# Homebrew tap for Saturn (Apple Silicon)

Source of truth for `Zer0dot/homebrew-saturn`. Self-host release CI copies `Formula/saturn.rb` to the tap through the GitHub Contents API; direct tap edits are overwritten on the next release. Install and window usage: [selfhost README](../../README.md).

- The formula installs `saturn-aarch64-apple.tar.gz` (signed binary plus `libkrun.dylib`, `libkrunfw.5.dylib`, `gvproxy`, `mkfs.ext4`) in `libexec`.
- Its `bin/saturn` exec wrapper stops Homebrew re-patching the signed Mach-O: relocation or re-signing drops the `com.apple.security.hypervisor` entitlement and the microVM cannot boot.
- Keep `Saturn.app` in the keg: it starts the adjacent launcher.

## Rewrite contract (tap-bump)

Release CI rewrites exactly three sentinel lines before pushing the tap; nothing else is machine-edited. The asset name `saturn-aarch64-apple.tar.gz` is fixed and must match the release build.

| Line | Sentinel | Replacement |
|---|---|---|
| `url` | `…/selfhost-v0.0.0-dev/saturn-aarch64-apple.tar.gz` | `…/selfhost-v<version>/saturn-aarch64-apple.tar.gz` |
| `version` | `0.0.0-dev` | `<version>` |
| `sha256` | 64 zeros | released archive's SHA-256 |
