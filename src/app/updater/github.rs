//! Update checks against GitHub releases, for builds that cannot install an
//! update themselves.
//!
//! The check reports a newer release and opens its page. It never says how
//! to install it, because that depends on how riddim was packaged.

use futures::AsyncReadExt as _;
use gpui_kit::http_client::{AsyncBody, http};

use anyhow::Result;

use super::*;

const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/Letdown2491/riddim/releases/latest";
const RELEASE_PAGE_PREFIX: &str = "https://github.com/Letdown2491/riddim/releases/tag/v";
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

struct GithubUpdater {
    status: Entity<UpdateStatus>,
    automatic: bool,
    /// The daily check loop, while automatic checks are on.
    poll: Option<gpui_kit::Task<()>>,
    /// The check in flight. Dropping it cancels the request.
    check: Option<gpui_kit::Task<()>>,
}

impl gpui_kit::Global for GithubUpdater {}

pub(crate) fn start(cx: &mut App) -> bool {
    let automatic = services::AppServices::preferences(cx).update_checks;
    let status = cx.new(|_| UpdateStatus::default());
    cx.set_global(GithubUpdater {
        status,
        automatic,
        poll: None,
        check: None,
    });
    if automatic {
        start_polling(cx);
    }
    log::info!("startup: update checks via GitHub releases");
    true
}

/// Opens the release page when a newer release is known; checks otherwise.
pub(crate) fn check_for_updates(cx: &mut App) {
    let Some(updater) = cx.try_global::<GithubUpdater>() else {
        return;
    };
    match updater.status.read(cx).check.clone() {
        UpdateCheck::Available(version) => cx.open_url(&release_page(&version)),
        UpdateCheck::Checking => {}
        _ => run_check(cx),
    }
}

pub(crate) fn status(cx: &App) -> Option<Entity<UpdateStatus>> {
    cx.try_global::<GithubUpdater>()
        .map(|updater| updater.status.clone())
}

pub(crate) fn automatic_checks(cx: &App) -> Option<bool> {
    cx.try_global::<GithubUpdater>()
        .map(|updater| updater.automatic)
}

pub(crate) fn set_automatic_checks(enabled: bool, cx: &mut App) {
    if !cx.has_global::<GithubUpdater>() {
        return;
    }
    if let Some(Err(error)) = services::AppServices::set_update_checks(enabled, cx) {
        log::warn!("updates: could not save the automatic-check preference: {error:#}");
    }
    let updater = cx.global_mut::<GithubUpdater>();
    updater.automatic = enabled;
    if enabled {
        start_polling(cx);
    } else {
        updater.poll = None;
    }
}

/// Checks now, then once a day while riddim stays open.
fn start_polling(cx: &mut App) {
    let task = cx.spawn(async move |cx| {
        loop {
            cx.update(run_check);
            cx.background_executor().timer(CHECK_INTERVAL).await;
        }
    });
    cx.global_mut::<GithubUpdater>().poll = Some(task);
}

fn run_check(cx: &mut App) {
    let status = cx.global::<GithubUpdater>().status.clone();
    let previous = status.read(cx).check.clone();
    if previous == UpdateCheck::Checking {
        return;
    }
    set_check(&status, UpdateCheck::Checking, cx);
    let client = cx.http_client();
    let task = cx.spawn(async move |cx| {
        let outcome = match latest_release(client).await {
            Ok(tag) => match newer_version(&tag, env!("CARGO_PKG_VERSION")) {
                Some(version) => UpdateCheck::Available(version),
                None => UpdateCheck::UpToDate,
            },
            Err(error) => {
                log::warn!("updates: could not check GitHub releases: {error:#}");
                // A failed background check keeps what an earlier one found.
                match previous {
                    UpdateCheck::Available(_) | UpdateCheck::UpToDate => previous,
                    _ => UpdateCheck::Failed,
                }
            }
        };
        cx.update(|cx| set_check(&status, outcome, cx));
    });
    cx.global_mut::<GithubUpdater>().check = Some(task);
}

fn set_check(status: &Entity<UpdateStatus>, check: UpdateCheck, cx: &mut App) {
    status.update(cx, |status, cx| {
        if status.check != check {
            status.check = check;
            cx.notify();
        }
    });
}

async fn latest_release(client: Arc<dyn gpui_kit::http_client::HttpClient>) -> Result<String> {
    #[derive(serde::Deserialize)]
    struct Release {
        tag_name: String,
    }
    let request = http::Request::get(LATEST_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .body(AsyncBody::empty())?;
    let mut response = client.send(request).await?;
    let mut body = Vec::new();
    response.body_mut().read_to_end(&mut body).await?;
    Ok(serde_json::from_slice::<Release>(&body)?.tag_name)
}

fn release_page(version: &str) -> String {
    format!("{RELEASE_PAGE_PREFIX}{version}")
}

/// The release's version when it is newer than `current`. Tags look like
/// `v0.3.0`; anything that does not parse is never offered.
fn newer_version(tag: &str, current: &str) -> Option<String> {
    let version = tag.trim().trim_start_matches('v');
    (parse_version(version)? > parse_version(current)?).then(|| version.to_owned())
}

fn parse_version(version: &str) -> Option<Vec<u64>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_strictly_newer_release_is_offered() {
        assert_eq!(newer_version("v0.3.0", "0.2.0").as_deref(), Some("0.3.0"));
        assert_eq!(newer_version("v0.10.0", "0.9.1").as_deref(), Some("0.10.0"));
        assert_eq!(newer_version("v0.2.0", "0.2.0"), None);
        assert_eq!(newer_version("v0.1.9", "0.2.0"), None);
        assert_eq!(newer_version("nightly", "0.2.0"), None);
        assert_eq!(newer_version("v0.3.0-rc1", "0.2.0"), None);
    }

    #[test]
    fn the_release_page_names_the_tag() {
        assert_eq!(
            release_page("0.3.0"),
            "https://github.com/Letdown2491/riddim/releases/tag/v0.3.0"
        );
    }
}
