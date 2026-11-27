# Spotify setup

Riddim needs Spotify Premium. Setup has two parts: creating your own Spotify
developer app (once), and pairing Riddim's playback device (once, from any
Spotify app you already use).

## The two connections

Riddim talks to Spotify through two separate connections:

1. **Library and search** — the Spotify Web API, under *your* developer app.
   Grants reading your library and playlists, searching the catalog, and
   editing: creating playlists, adding, removing, and reordering their
   tracks, renaming them, and following or unfollowing them. This is the
   browser approval you see at sign-in.
2. **Playback** — [Soloist](https://developer.spotify.com/documentation/soloist),
   Spotify's official headless player. Riddim starts the Soloist daemon and
   drives it over a local WebSocket on `127.0.0.1`; the daemon owns the
   Spotify Connect session and the audio output. Playback authorizes through
   Spotify Connect pairing, not the browser.

## Create your developer app

The library connection needs a Client ID that belongs to you:

1. Open the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard)
   and sign in. Accept the developer terms if asked.
2. **Create app**: any name and description.
3. In the app's **Settings → Edit**, add the redirect URI:

   ```
   http://127.0.0.1:8888/callback
   ```

   Which API/SDKs are toggled does not matter.
4. Under **Web Playback** (or the app's API settings), generate a **Soloist
   API key**. It starts with `spak_`.
5. Copy the **Client ID** from Basic Information. The Client Secret is never
   needed — Riddim uses PKCE, which works without secrets.

## First launch

1. Start Riddim. The setup window asks for two things; paste both:
   the **Client ID** and the **Soloist API key**.
2. Your browser opens the **library approval** for your developer app.
   Approve it. Spotify redirects to `127.0.0.1:8888/callback`, which Riddim
   catches and closes out.
3. Your library loads. Riddim starts the Soloist daemon in the background;
   it registers itself as a Spotify Connect device named **Riddim**.
4. Pair it once: in any Spotify app (phone, desktop, web), start playing a
   track and choose **riddim** in the device picker. Playback then follows
   Riddim's queue.

The pairing is remembered in Riddim's data directory, so later launches
connect without the device-picker step. Soloist API keys are tied to your
account and never expire unless you revoke them.

Later sign-ins reuse stored tokens and open no browser until something
expires or you sign out.

## Where your data lives

- **Client ID** — app preferences, in SQLite under `~/.local/share/riddim`.
- **Spotify sign-in token and Soloist API key** — the desktop keyring
  (Secret Service: GNOME Keyring, KWallet, or another
  `org.freedesktop.secrets` provider), under the service name
  `io.github.Letdown2491.riddim`. Riddim never writes keys or tokens to plain
  files, and never sees your password.
- **Library cache** — SQLite, same data directory.
- **Soloist daemon state** — `~/.local/share/riddim/soloist`, holding the
  Spotify Connect session and audio cache. Riddim deletes this directory
  when you sign out.

Signing out inside Riddim removes the sign-in token and the API key from the
keyring, stops the daemon, and clears its pairing. It also removes copies
older Riddim versions stored under the previous service name
`io.github.letdown2491.riddim` (all lowercase). To revoke Riddim entirely, use
[Spotify's app management page](https://www.spotify.com/us/account/apps/)
— remove your developer app and revoke its Soloist key in the dashboard.

## The Soloist daemon

Playback runs on Soloist, Spotify's official headless player, as a separate
daemon that Riddim supervises. You do not install it: before playback starts,
Riddim downloads the build for your platform from Spotify's own download
server into its data directory, refreshes it well before Spotify's 90-day
build lifetime runs out, and replaces it automatically if a build ever
expires.

To run a daemon binary you manage yourself — a custom setup, or pinning a
version — set `RIDDIM_SOLOIST_BIN` to its path (or put `soloist` on `PATH` as
a fallback); Riddim prefers the override over its managed copy.

## Troubleshooting

**The browser did not open.** Riddim opens URLs with your desktop's default
browser (`xdg-open`). Check `xdg-settings get default-web-browser`. If your
session has no default, set one, then sign in again.

**Spotify shows "REDIRECT URI mismatch" or "INVALID_CLIENT".** The library
approval only works if `http://127.0.0.1:8888/callback` is listed in your
developer app's redirect URIs, exactly, including the trailing `/callback`.

**A playlist edit says Spotify needs a one-time re-approval.** Playlist
writing arrived in a Riddim update, and Spotify grants new permissions only
at approval time: a token from an older sign-in keeps its read-only scope
until you approve again. Sign out in Riddim's Settings and sign back in —
the browser approval now includes the playlist permissions, and edits work
afterwards. Your app setup, data, and pairing are untouched.

**"Could not listen for the … callback" at startup.** Port 8888 must be
free. A stuck previous instance usually holds it: `ss -tlnp | grep 8888`
and end that process.

**Login fails with a keyring or "Secret Service" error.** No keyring daemon
is answering on the `org.freedesktop.se` D-Bus name. Start one (GNOME
Keyring: `gnome-keyring-daemon --start --components=secrets`; KDE unlocks
KWallet automatically) and sign in again.

**riddim never appears in the Spotify device picker.** The daemon registers
itself over local network discovery, and its port changes on every start:

- **Firewall:** allow local TCP ports 40000–50000, e.g.
  `sudo firewall-cmd --add-port=40000-50000/tcp --permanent && sudo firewall-cmd --reload`.
  The discovery port is random per daemon start, so a range is required.
- **Same network:** phone-side pairing needs the Spotify app and the daemon
  on a network segment that allows local traffic (no guest-network client
  isolation). Pairing from the desktop Spotify app on the same machine
  always works.
- **Daemon up:** `RIDDIM_SOLOIST_BIN=/path/to/soloist riddim` and check the
  logs for `soloist:` lines; a daemon that exits with code 10 has an expired
  build and needs updating.

**The daemon fails to start with a missing `libatomic.so.1`.** Soloist needs
it on distributions that ship GCC's runtime split out, however the daemon was
installed. Install `libatomic` (Fedora: `sudo dnf install libatomic`). Riddim
checks a freshly downloaded daemon before installing it, so this surfaces as
a clear setup error rather than a mystery.

**A playlist says Spotify "only lets Development Mode apps read playlists you
own or collaborate on."** In February 2026 Spotify stopped Development Mode
apps — every personal developer app — from reading the contents of playlists
you follow rather than own; only the metadata still loads. Riddim works
around this for playback: the **Play** button hands the whole playlist to
Riddim's player daemon, which reads it through its own Spotify Connect
session (the track list stays hidden, and what is playing appears in the
player bar as the daemon reports it). Your own and collaborative playlists
load normally. Full playlist reading is only available to apps Spotify
approves for Extended Quota Mode; you can request it from your app's page in
the [developer dashboard](https://developer.spotify.com/dashboard).

**Approved everything but no sound.** Check that a normal browser or the
desktop Spotify app can play, then look for an ALSA/PipeWire default sink
(`pactl info`). Soloist outputs through ALSA to your sound server, at the
volume Riddim's slider sets.
