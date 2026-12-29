//! The niri version rule. Major and minor must match one of the releases this build is
//! made for; a different patch only warns. Anything unreadable fails closed.

use serde::Serialize;

/// The pinned `niri-ipc` version. A test keeps it equal to the pin in `Cargo.toml`.
pub(crate) const IPC_CRATE: &str = "26.12.0";

/// The releases this build acts on. The last is the pin's. niri 26.04 parses what the pin
/// sends as long as an action has nothing it lacks, which `Release::V26_04` keeps out.
const RELEASES: [(Release, [u32; 2]); 2] =
    [(Release::V26_04, [26, 4]), (Release::V26_12, [26, 12])];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Release {
    /// A virtual keyboard's keys go straight to the focused window.
    V26_04,
    /// A virtual keyboard's keys pass niri's own binds first, and its modifiers count for
    /// the pointer's binds.
    V26_12,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Compat {
    Ok,
    PatchWarning,
    ReadOnly,
}

/// Compares niri's `Request::Version` reply, such as `26.04 (8ed0da4)`, with `RELEASES`.
pub(crate) fn compat(niri: &str) -> Compat {
    match parsed(niri) {
        Some((_, 0)) => Compat::Ok,
        Some(_) => Compat::PatchWarning,
        None => Compat::ReadOnly,
    }
}

/// The release niri's `Request::Version` reply names. One that isn't in `RELEASES` counts
/// as the newest, whose rules refuse more.
pub(crate) fn release(niri: &str) -> Release {
    parsed(niri).map_or(Release::V26_12, |(release, _)| release)
}

/// The releases this build acts on, for a message: `26.04 or 26.12`.
pub(crate) fn supported() -> String {
    RELEASES
        .map(|(_, [major, minor])| format!("{major}.{minor:0>2}"))
        .join(" or ")
}

/// The release in `RELEASES` that niri's version names, and its patch.
fn parsed(niri: &str) -> Option<(Release, u32)> {
    let version = niri.split_once(" (").map_or(niri, |(version, _)| version);
    let numbers = version
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<Vec<u32>>>()?;
    let (named, patch) = match numbers.as_slice() {
        [major, minor] => ([*major, *minor], 0),
        [major, minor, patch] => ([*major, *minor], *patch),
        _ => return None,
    };
    RELEASES
        .into_iter()
        .find(|(_, release)| *release == named)
        .map(|(release, _)| (release, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pin_matches_cargo_toml_and_the_newest_release() {
        let manifest = include_str!("../../Cargo.toml");
        assert!(manifest.contains(&format!("niri-ipc = \"={IPC_CRATE}\"")));
        assert_eq!(parsed(IPC_CRATE), Some((Release::V26_12, 0)));
    }

    #[test]
    fn major_and_minor_must_match_and_patch_only_warns() {
        for release in ["26.04", "26.12"] {
            assert_eq!(compat(&format!("{release} (8ed0da4)")), Compat::Ok);
            assert_eq!(compat(release), Compat::Ok);
            assert_eq!(compat(&format!("{release}.0 (abc)")), Compat::Ok);
            assert_eq!(compat(&format!("{release}.1 (abc)")), Compat::PatchWarning);
        }
        for other in ["26.10 (abc)", "25.04 (abc)", "27.4", "25.11"] {
            assert_eq!(compat(other), Compat::ReadOnly, "{other}");
        }
    }

    #[test]
    fn an_unreadable_version_fails_closed() {
        for version in ["", "26", "26.x", "unknown (abc)", "26.04.1.2", "26.04-rc1"] {
            assert_eq!(compat(version), Compat::ReadOnly, "{version:?}");
            assert_eq!(release(version), Release::V26_12, "{version:?}");
        }
        assert_eq!(release("26.04.1 (abc)"), Release::V26_04);
    }

    #[test]
    fn a_message_names_the_releases_as_niri_does() {
        assert_eq!(supported(), "26.04 or 26.12");
    }
}
