# Homebrew tap for Saturn (Apple Silicon)

This directory is the source of truth for `Zer0dot/homebrew-saturn`.
Self-host release CI copies `Formula/saturn.rb` to that tap through the GitHub
Contents API; direct tap edits are overwritten on the next release.

```sh
brew tap zer0dot/saturn
brew install saturn
```

The formula installs `saturn-aarch64-apple.tar.gz` (signed binary plus
`libkrun.dylib`, `libkrunfw.5.dylib`, `gvproxy`, and `mkfs.ext4`) in `libexec`.
Its `bin/saturn` exec wrapper prevents Homebrew from re-patching the signed
Mach-O: relocation or re-signing drops the `com.apple.security.hypervisor`
entitlement and prevents the microVM from booting.

## Rewrite contract (tap-bump)

The checked-in formula contains sentinels. Release CI rewrites exactly three
lines before pushing the tap:

| Line | Sentinel | Replacement |
|---|---|---|
| `url` | `…/selfhost-v0.0.0-dev/saturn-aarch64-apple.tar.gz` | `…/selfhost-v<version>/saturn-aarch64-apple.tar.gz` |
| `version` | `0.0.0-dev` | `<version>` |
| `sha256` | 64 zeros | released archive's SHA-256 |

Nothing else is machine-edited. The fixed asset name is
`saturn-aarch64-apple.tar.gz` and must match the release build.

## Mac windows

Run `saturn` or `open "$(brew --prefix saturn)/libexec/libexec/Saturn.app"`.
Keep the app in the keg: it starts the adjacent launcher. Pin it in the Dock
for future launches. ⌘T or Control-T opens a window; ⌘W or Control-W closes
only that window. Quit leaves Saturn running; `saturn down` stops it.
