// SPDX-License-Identifier: GPL-3.0-or-later
//! Music source provider definitions, availability checks, and disk persistence.

use std::fs;
use std::path::PathBuf;

use crate::paths;

/// Release maturity classification displayed for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Maturity {
    Ready,
    Beta,
    Alpha,
}

/// Active music backend selected by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Provider {
    #[default]
    AppleMusic,
    Local,
    Spotify,
    YoutubeMusic,
    Tidal,
}

impl Provider {
    /// All supported providers in canonical UI index order.
    pub const ALL: [Self; 5] = [
        Self::AppleMusic,
        Self::Local,
        Self::Spotify,
        Self::YoutubeMusic,
        Self::Tidal,
    ];

    /// Canonical serialized slug for this provider.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AppleMusic => "apple-music",
            Self::Local => "local",
            Self::Spotify => "spotify",
            Self::YoutubeMusic => "youtube-music",
            Self::Tidal => "tidal",
        }
    }

    /// Parse a provider slug or accepted alias after trimming whitespace.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "apple-music" | "apple" => Some(Self::AppleMusic),
            "local" | "files" => Some(Self::Local),
            "spotify" => Some(Self::Spotify),
            "youtube-music" | "youtube" | "ytmusic" => Some(Self::YoutubeMusic),
            "tidal" => Some(Self::Tidal),
            _ => None,
        }
    }

    /// Convert a UI dropdown index back to a provider, falling back to [`Self::AppleMusic`].
    pub fn from_index(index: u32) -> Self {
        Self::ALL
            .get(index as usize)
            .copied()
            .unwrap_or(Self::AppleMusic)
    }

    /// Zero-based position of this provider in [`Self::ALL`].
    pub fn index(self) -> u32 {
        match self {
            Self::AppleMusic => 0,
            Self::Local => 1,
            Self::Spotify => 2,
            Self::YoutubeMusic => 3,
            Self::Tidal => 4,
        }
    }

    /// Whether this provider can run on the current platform installation.
    pub fn is_available(self) -> bool {
        #[cfg(target_os = "macos")]
        {
            match self {
                Self::AppleMusic => crate::player::sidecar::locate()
                    .ok()
                    .is_some_and(|dir| crate::player::sidecar::vmp_signed(&dir)),
                Self::Local | Self::Spotify | Self::YoutubeMusic | Self::Tidal => true,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = self;
            true
        }
    }

    /// True when playback relies on the Electron Widevine sidecar.
    pub fn needs_sidecar(self) -> bool {
        matches!(self, Self::AppleMusic)
    }

    /// True when Apple Music authentication and MusicKit tokens are required.
    pub fn needs_apple(self) -> bool {
        matches!(self, Self::AppleMusic)
    }

    /// True for third-party streaming catalog providers backed by stream IDs.
    pub fn is_catalog(self) -> bool {
        matches!(self, Self::Spotify | Self::YoutubeMusic | Self::Tidal)
    }

    /// Support maturity tier for UI badges.
    pub fn maturity(self) -> Maturity {
        match self {
            Self::AppleMusic | Self::Local | Self::Spotify => Maturity::Ready,
            Self::YoutubeMusic => Maturity::Beta,
            Self::Tidal => Maturity::Alpha,
        }
    }

    /// Cache filename suffix (`None` for the default unscoped Apple Music cache).
    pub fn cache_stem(self) -> Option<&'static str> {
        match self {
            Self::AppleMusic => None,
            Self::Local => Some("local"),
            Self::Spotify => Some("spotify"),
            Self::YoutubeMusic => Some("youtube-music"),
            Self::Tidal => Some("tidal"),
        }
    }
}

fn config_path() -> Option<PathBuf> {
    Some(paths::config_dir()?.join("provider"))
}

/// Read the saved provider selection from disk, if present and valid.
pub fn load() -> Option<Provider> {
    let raw = fs::read_to_string(config_path()?).ok()?;
    Provider::parse(&raw)
}

/// Persist the chosen provider to disk on a best-effort basis.
pub fn save(provider: Provider) {
    let Some(path) = config_path() else {
        return;
    };
    if let Some(dir) = path.parent()
        && let Err(err) = fs::create_dir_all(dir)
    {
        tracing::warn!(error = %err, dir = %dir.display(), "failed to create provider config dir");
        return;
    }
    if let Err(err) = fs::write(&path, format!("{}\n", provider.as_str())) {
        tracing::warn!(error = %err, path = %path.display(), "failed to save provider selection");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_indices_and_aliases() {
        for (pos, p) in Provider::ALL.into_iter().enumerate() {
            assert_eq!(p.index() as usize, pos);
            assert_eq!(Provider::from_index(p.index()), p);
            assert_eq!(Provider::parse(p.as_str()), Some(p));
        }
        assert_eq!(Provider::from_index(99), Provider::AppleMusic);
        assert_eq!(
            Provider::parse("  ytmusic \n"),
            Some(Provider::YoutubeMusic)
        );
        assert_eq!(Provider::parse("files"), Some(Provider::Local));
        assert_eq!(Provider::parse("apple"), Some(Provider::AppleMusic));
        assert_eq!(Provider::parse("unknown"), None);
    }
}
