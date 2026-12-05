//! The app's asset source: gpui-kit's default icons plus the few Lucide icons the file viewer
//! draws for kinds of files (the default set only has a plain file and a folder) and the composer's
//! popup and queue use, and the Kiln icon ([`crate::icon::SIDEBAR_ICON`]).

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

icon_assets!(
    FileIcons,
    [
        FileCode,
        FileBraces,
        FileImage,
        FileCog,
        FileTerminal,
        FileText,
        FileType,
        FileLock,
        CircleDot,
        CircleSlash,
        GitMerge,
        GitPullRequestArrow,
        GitPullRequestClosed,
        GitPullRequestDraft,
        Layers,
        Paperclip,
        // The composer's popup rows and queue buttons.
        CornerDownRight,
        ListEnd,
        Pencil,
        Play,
        Slash,
        Sparkles,
        X,
        // Settings' nav (T3's section icons).
        Bot,
        MessageSquareText,
        MessagesSquare,
        CalendarClock,
        Server,
        ShieldCheck,
        FlaskConical,
        Archive,
    ]
);

/// Pass to `Application::with_assets`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == crate::icon::SIDEBAR_ICON {
            return Ok(Some(Cow::Borrowed(crate::icon::SIDEBAR_ICON_PNG)));
        }
        match FileIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(FileIcons.list(path)?);
        Ok(paths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_the_kiln_icon_and_still_the_icon_sets() {
        let icon = AppAssets.load(crate::icon::SIDEBAR_ICON).unwrap().unwrap();
        assert_eq!(&icon[1..4], b"PNG");
        assert!(AppAssets.load("icons/file-code.svg").unwrap().is_some());
    }
}
