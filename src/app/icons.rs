//! The app's own icon set, bundled under `assets/icons/riddim`, drawn through
//! gpui-kit's `Icon` so they take the text colour and size of wherever they
//! sit.

use gpui_kit::{SharedString, component::IconNamed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RiddimIcon {
    Heart,
    HeartFilled,
    Clock,
    ClockFilled,
    Search,
    Playlist,
    PlaylistFilled,
    Queue,
    MusicNote,
    Person,
    ChevronLeft,
    Close,
    SkipBack,
    Pause,
    Play,
    SkipForward,
    Key,
    Settings,
    SignOut,
    Pin,
    PinFilled,
    SpeakerMuted,
    Speaker,
    More,
    SystemAppearance,
    Sun,
    Moon,
    Copy,
    ArrowUpRight,
    Mic,
    Plus,
    Shuffle,
    Repeat,
    RepeatOne,
}

impl RiddimIcon {
    #[cfg(test)]
    pub(super) const ALL: [Self; 34] = [
        Self::Heart,
        Self::HeartFilled,
        Self::Clock,
        Self::ClockFilled,
        Self::Search,
        Self::Playlist,
        Self::PlaylistFilled,
        Self::Queue,
        Self::MusicNote,
        Self::Person,
        Self::ChevronLeft,
        Self::Close,
        Self::SkipBack,
        Self::Pause,
        Self::Play,
        Self::SkipForward,
        Self::Key,
        Self::Settings,
        Self::SignOut,
        Self::Pin,
        Self::PinFilled,
        Self::SpeakerMuted,
        Self::Speaker,
        Self::More,
        Self::SystemAppearance,
        Self::Sun,
        Self::Moon,
        Self::Copy,
        Self::ArrowUpRight,
        Self::Mic,
        Self::Plus,
        Self::Shuffle,
        Self::Repeat,
        Self::RepeatOne,
    ];

    fn file_name(self) -> &'static str {
        match self {
            Self::Heart => "heart",
            Self::HeartFilled => "heart-filled",
            Self::Clock => "clock",
            Self::ClockFilled => "clock-filled",
            Self::Search => "search",
            Self::Playlist => "playlist",
            Self::PlaylistFilled => "playlist-filled",
            Self::Queue => "queue",
            Self::MusicNote => "music-note",
            Self::Person => "person",
            Self::ChevronLeft => "chevron-left",
            Self::Close => "close",
            Self::SkipBack => "skip-back",
            Self::Pause => "pause",
            Self::Play => "play",
            Self::SkipForward => "skip-forward",
            Self::Key => "key",
            Self::Settings => "settings",
            Self::SignOut => "sign-out",
            Self::Pin => "pin",
            Self::PinFilled => "pin-filled",
            Self::SpeakerMuted => "speaker-muted",
            Self::Speaker => "speaker",
            Self::More => "more",
            Self::SystemAppearance => "system-appearance",
            Self::Sun => "sun",
            Self::Moon => "moon",
            Self::Copy => "copy",
            Self::ArrowUpRight => "arrow-up-right",
            Self::Mic => "mic",
            Self::Plus => "plus",
            Self::Shuffle => "shuffle",
            Self::Repeat => "repeat",
            Self::RepeatOne => "repeat-one",
        }
    }
}

impl IconNamed for RiddimIcon {
    fn path(self) -> SharedString {
        format!("icons/riddim/{}.svg", self.file_name()).into()
    }
}
