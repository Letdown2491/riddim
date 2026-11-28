# self: flatpak packaging + Orchard publishing

Everything flatpak lives here. The app id is `io.github.Letdown2491.riddim`
(reverse-DNS from the GitHub repo).

## Layout

- `io.github.Letdown2491.riddim.yml`: the flatpak manifest (freedesktop
  25.08 runtime, rust-stable sdk extension).
- `io.github.Letdown2491.riddim.desktop`, `*.metainfo.xml`, `*.png`:
  appstream + launcher metadata, installed by the manifest. The scalable
  launcher icon is `assets/riddim-icon.svg`; the committed 512px PNG here
  is its raster (appstream compose needs a raster source) and doubles as
  the Orchard listing icon.
- `io.github.Letdown2491.riddim.publish.toml`: the Orchard listing.
- `description.md`: the listing's long form.
- `tree/`: flatpak-builder's work area (gitignored).

## Dependencies of the build

One-time, on the host (the host has no compiler; the SDK does the build):

```
flatpak install -y --system flathub \
  org.freedesktop.Platform//25.08 \
  org.freedesktop.Sdk//25.08 \
  org.freedesktop.Sdk.Extension.rust-stable//25.08 \
  org.flatpak.Builder
```

Crate sources are vendored at the repo root (`vendor/`, gitignored): the
manifest's build step appends a vendored-sources replacement to
`.cargo/config.toml` and builds `--offline`. Locally, generate it before
building:

```
cargo vendor vendor
```

(In CI the release workflow vendors instead.)

## Build, install, run (local test)

```
flatpak run --user --command=sh org.flatpak.Builder -c \
  'XDG_DATA_HOME="$HOME/.local/share" exec flatpak-builder \
    --force-clean --repo=self/repo self/tree \
    self/packaging/io.github.Letdown2491.riddim.yml'

# once: register the local repo
flatpak --user remote-add --if-not-exists --no-gpg-verify --no-enumerate \
  riddim-local "file://$PWD/self/repo"

flatpak --user install --reinstall --noninteractive \
  riddim-local io.github.Letdown2491.riddim

flatpak run io.github.Letdown2491.riddim
```

The Builder sandbox only builds, into `self/repo`. The host's own `flatpak`
does the install. Do not pass `--install` to the sandboxed flatpak-builder:
the sandbox's `flatpak` would do the install and write its own path
(`/app/bin/flatpak`) into the exported desktop entry. That path does not
exist on the host, so launching from the application menu fails silently,
while `flatpak run` from a terminal still works.

The `XDG_DATA_HOME` override matters when the SDK is installed per user.
flatpak-builder looks runtimes up by running `flatpak` on the host, and that
call inherits the sandbox's `XDG_DATA_HOME`
(`~/.var/app/org.flatpak.Builder/data`). Its "user installation" is then an
empty directory, so only system runtimes are found and the build fails with
"Unable to find sdk". `flatpak run --env=` cannot override the variable,
because flatpak forces it for apps. Setting it inside the sandbox, as above,
works.

Inside the sandbox the app keeps its state under
`~/.var/app/io.github.Letdown2491.riddim/` (flatpak's sandboxed HOME), one
level deeper than a bare run. First launch inside the sandbox deserves a
real pass: the OAuth browser callback on `127.0.0.1:8888`, the keyring
write, MPRIS media keys, and Soloist playback through ALSA are the four
things a bare-metal run exercises differently.

## Permissions (finish-args, why each exists)

- `--socket=wayland` / `--socket=fallback-x11`: windowing. Wayland is
  primary. X11 is granted only when no Wayland session exists, so under
  Wayland the app gets no X11 socket to read input from. `--device=dri` is
  for Vulkan rendering.
- `--share=network`: the Spotify Web API, the OAuth callback server on
  `127.0.0.1:8888`, and the Soloist daemon download.
- `--socket=pulseaudio`: Soloist speaks the ALSA API; the freedesktop
  runtime routes ALSA's default device through its pulse plugin
  (`99-pulseaudio-default.conf`), and PipeWire serves that pulse-compatible
  socket on the host. No direct ALSA hardware access is granted.
- `--talk-name=org.freedesktop.secrets`: the desktop keyring holds the
  OAuth token and the Soloist API key; nothing is written to plain files.
- `--own-name=org.mpris.MediaPlayer2.riddim`: MPRIS for media keys and
  Now Playing.
- No portal grant: `org.freedesktop.portal.*` is reachable from every
  sandbox, which covers desktop settings (cursor theme, dark mode).

## Publishing to Orchard

Automated: pushing a tag `v*` runs [.github/workflows/release.yml](../../.github/workflows/release.yml),
which builds the flatpak on the freedesktop 25.08 runtime, attaches the
bundle to the GitHub release, unpacks it into an app tree, and publishes to
Orchard with `orchard-publish` (built from Orchard's pinned v0.3.0): the
prepared trees go to `ghcr.io/letdown2491/riddim-flatpak` as OCI images and
the events are signed and sent in one pass (listing 32267, release 30063,
asset events 3063 pinning the image digests). Secrets it needs:

- `ORCHARD_NSEC`: the publisher's Nostr key. Never in the repo.
- ghcr pushes use the workflow's `GITHUB_TOKEN` (packages:write); the first
  push creates the package and it must be flipped to **public** once (Orchard
  cannot pull a private image).

`orchard.txt` at the repo root is written by `--prove` on the publish job
and names the publisher npub, so Orchard shows the repository link as
verified: keep it in step with the signing key. It needs the repository
public.

Manual (any machine with flatpak + ostree, for re-publishing without a tag):

```
flatpak run --command=flatpak-builder org.flatpak.Builder \
  --force-clean --repo=self/tree/export self/tree/stage \
  self/packaging/io.github.Letdown2491.riddim.yml

# single-file bundle alternative:
flatpak build-bundle self/tree/export \
  riddim-0.1.0.flatpak io.github.Letdown2491.riddim stable
```
