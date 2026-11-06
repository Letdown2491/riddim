use super::*;

/// What a page, or anything nested inside one, asks the workspace to do.
///
/// Pages own their own contents but not the route, the player context or the
/// notice bar, so every request that outlives a single page travels up as one
/// of these rather than reaching back into the workspace.
#[derive(Clone)]
pub(super) enum PageEvent {
    /// Fresh contents arrived, so any stale failure can be cleared.
    Loaded,
    Failed(SharedString),
    OpenArtist(model::ArtistRef),
    OpenAlbum(model::AlbumRef),
    OpenShow(model::Show),
    StartRadio(model::Track),
    /// A track joined the queue from a row menu. The workspace confirms it
    /// with the notice bar; the write itself already went to the player.
    Queued,
    /// Opens the add-to-playlist picker over the whole workspace; the
    /// choice of destination happens there, not in the page.
    AddToPlaylist(model::Track),
    /// Edits the playlist the page is showing: the row at `index` leaves
    /// it, or moves one place. The page sends the write and applies the
    /// result to its own copy of the tracks.
    RemoveFromPlaylist(usize),
    MovePlaylistTrack {
        index: usize,
        up: bool,
    },
    /// Opens the picker over the playlist's details — its name and
    /// description, prefetched so saving never clobbers the description.
    EditPlaylistDetails(model::Playlist),
}

/// Re-emits every event a nested page part raises, unchanged.
pub(super) fn forward<Parent, Child>(
    child: &Entity<Child>,
    cx: &mut Context<Parent>,
) -> Subscription
where
    Parent: EventEmitter<PageEvent> + 'static,
    Child: EventEmitter<PageEvent> + 'static,
{
    cx.subscribe(child, |_, _, event: &PageEvent, cx| cx.emit(event.clone()))
}
