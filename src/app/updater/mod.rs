//! In-app updates.
//!
//! On macOS the implementation is Sparkle ([`sparkle`]), driven by the
//! framework that `package-app.sh` embeds in the app bundle, and it installs
//! updates in place. Elsewhere [`github`] checks GitHub releases and points
//! at the release page, because how to install depends on the package.

use super::*;

/// What the updater last reported, watched by the settings page.
#[derive(Default)]
pub(crate) struct UpdateStatus {
    pub(crate) check: UpdateCheck,
}

/// The outcome of the most recent update check, by display version. Each
/// updater constructs only the variants it can report.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum UpdateCheck {
    #[default]
    Unknown,
    Checking,
    UpToDate,
    Available(String),
    Skipped(String),
    Failed,
}

/// Whether this build installs an update itself (Sparkle), rather than only
/// pointing at the release.
pub(crate) const INSTALLS_IN_PLACE: bool = cfg!(target_os = "macos");

#[cfg(target_os = "macos")]
pub(crate) use sparkle::*;

#[cfg(target_os = "macos")]
mod sparkle;

#[cfg(not(target_os = "macos"))]
pub(crate) use github::*;

#[cfg(not(target_os = "macos"))]
mod github;
