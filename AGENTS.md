# Agent Instructions

## Build & Test

kumaOS is atomic and has no host toolchain: cargo runs inside the
`localhost/riddim-dev` podman container via `./scripts/build.sh`. The script
builds the image on first use, keeps rustup and the cargo registry in named
volumes for incremental builds, and installs the built binary to
`~/.local/bin/riddim` on `build`. Set `SPOTIFY_CLIENT_ID` on the host to skip
the setup screen at launch.

CI runs the checks (fmt --check, clippy, test) on every push and PR via
`.github/workflows/ci.yml`; releases additionally build the flatpak, smoke
it, and publish it. Run them before committing:

```bash
./scripts/build.sh build
./scripts/build.sh fmt --all --check
./scripts/build.sh clippy --all-targets
./scripts/build.sh test
```

## Platform Notes

Riddim is a Linux port of cadence (macOS). Code paths that only exist on macOS
are `cfg`-gated, not deleted:

- `src/app/updater/` — Sparkle on macOS; a no-op stub elsewhere. Linux has no
  in-app update channel yet; distribute via desktop packaging when that comes.
- `src/app/windows.rs` — the macOS-only AppKit window pinning (onboarding
  window locked over main) simply does not run elsewhere.
- Media keys and Now Playing go through `souvlaki`: MPRIS on Linux (zbus),
  MPNowPlayingInfoCenter on macOS.
- Credentials go through `keyring`'s `v1` mode: macOS Keychain, Windows
  credential store, or the Linux Secret Service (zbus), all from one API.

Workspace keybindings follow platform convention: Cmd on macOS, Ctrl
everywhere else. Tests pick the modifier with `primary_modifier()`.

## Spotify Auth

The authorization flow is documented for users in
`docs/spotify-setup.md`. Riddim has one browser OAuth flow: the Web API
under the user's developer app (`127.0.0.1:8888/callback`, PKCE, with a
fresh `state` nonce and a Host check per sign-in). Playback needs no OAuth
flow — it runs through the Soloist daemon, which uses its own API key and
Spotify Connect pairing. If you change scopes, ports, or token storage in
`src/spotify.rs`, update that page in the same commit.

## Naming

The app is riddim. The word "cadence" also means a beat pattern — a few
comments use it in that English sense (for example "refresh cadence"); do not
rename those. The logo and screenshots are riddim art now
(`assets/riddim-icon.svg`, `riddim-mark.png`, `riddim-liked.png`); no
cadence-branded assets remain in the tree.

## Non-Interactive Shell Commands

**ALWAYS use non-interactive flags** with file operations to avoid hanging on
confirmation prompts.

Shell commands like `cp`, `mv`, and `rm` may be aliased to include `-i`
(interactive) mode on some systems, causing the agent to hang indefinitely
waiting for y/n input.

**Use these forms instead:**
```bash
# Force overwrite without prompting
cp -f source dest           # NOT: cp source dest
mv -f source dest           # NOT: mv source dest
rm -f file                  # NOT: rm file

# For recursive operations
rm -rf directory            # NOT: rm -r directory
cp -rf source dest          # NOT: cp -rf source dest
```

**Other commands that may prompt:**
- `scp` - use `-o BatchMode=yes` for non-interactive
- `ssh` - use `-o BatchMode=yes` to fail instead of prompting
- `dnf` - use `-y` flag
