# Changelog

## 0.3.0

- Search songs, artists, albums, playlists, and podcasts, as you type.
- Queue: drag to reorder, Clear, and Undo for removals and un-likes.
- Keyboard shortcuts for skipping, volume, mute, liking, the queue, back,
  and settings (listed in the README); the volume slider takes arrow keys
  and the scroll wheel.
- Screen-reader names and tooltips on every icon-only control, toggles that
  report their state, and text contrast of at least 4.5:1.
- The playing song shows a speaker, keeps its highlight, and pauses on
  click; error pages offer Try again; logging out asks first.
- Linux builds check GitHub for new releases and link to the release page.
- Sign-out now also clears credentials stored under the old app ID, so it
  stays signed out.
- Playback rides out brief daemon disconnects instead of restarting the
  session; stale daemon endpoints are no longer adopted.
- Lower CPU and memory use while playing: position updates redraw only the
  player bar, the image cache keeps visible covers and backs off failures,
  and the backend uses two worker threads.
- The Soloist API key no longer shows in the process list once the daemon
  is up, and the key field is masked during setup.
- Flatpak: X11 only as a fallback, no portal talk-name; OpenSSL is gone
  from the build.
- GPUI updated (gpui-kit 0.11).

## 0.2.0

- Queue drawer that removes, reorders, and scrolls to newly queued tracks;
  shuffle and repeat.
- Edit owned playlists (rename, remove, reorder) and follow new ones.
- Hearts on every track and queue row edit your Liked Songs.
- Volume follows the daemon's own reports; a stale sign-in that cannot
  write is reported at startup.

## 0.1.0

First release.

- Search tracks and playlists, browse artist and album pages, pin playlists
  to the sidebar.
- Play locally with queue, history, and radio, driven by Spotify's Soloist
  daemon, which Riddim downloads and keeps updated.
- Now Playing and media keys through MPRIS; light, dark, and system
  appearances; persistent playback and library state.
- Requires Spotify Premium and a one-time setup (your own Spotify developer
  app, then pairing the Riddim playback device); the walkthrough is in
  `docs/spotify-setup.md`.
- Linux (x86_64, aarch64), distributed as a Flatpak and published through
  [Orchard](https://github.com/Letdown2491/orchard).
