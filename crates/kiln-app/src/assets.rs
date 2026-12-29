//! The app's asset source: gpui-kit's default icons plus the few Lucide icons the file viewer
//! draws for kinds of files (the default set only has a plain file and a folder) and the composer's
//! popup and queue use, and the Kiln icon ([`crate::icon::SIDEBAR_ICON`]).

use std::borrow::Cow;

use gpui_kit::assets::{Assets, icon_assets};
use gpui_kit::{AssetSource, Result, SharedString};

pub(crate) const OPENAI: &str = "icons/openai.svg";
pub(crate) const CLAUDE: &str = "icons/claude.svg";
pub(crate) const ANTIGRAVITY: &str = "icons/antigravity.svg";
pub(crate) const MISTRAL: &str = "icons/mistral.svg";
pub(crate) const FILLED_STAR: &str = "icons/star-filled.svg";

const PICKER_ICONS: [(&str, &[u8]); 5] = [
    (OPENAI, include_bytes!("../assets/model-picker/openai.svg")),
    (CLAUDE, include_bytes!("../assets/model-picker/claude.svg")),
    (
        MISTRAL,
        include_bytes!("../assets/model-picker/mistral.svg"),
    ),
    (
        ANTIGRAVITY,
        include_bytes!("../assets/model-picker/antigravity.svg"),
    ),
    (
        FILLED_STAR,
        include_bytes!("../assets/model-picker/star-filled.svg"),
    ),
];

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
        // Quotes of assistant responses.
        MessageSquareQuote,
        // Settings' nav (T3's section icons).
        ChartColumn,
        Bot,
        MessageSquareText,
        MessagesSquare,
        CalendarClock,
        Server,
        ServerCog,
        ShieldCheck,
        FlaskConical,
        Archive,
        // The sidebar rows: a thread's branch, and the snooze and wake controls.
        GitBranch,
        GitFork,
        Clock,
        AlarmClockOff,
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
        if let Some((_, svg)) = PICKER_ICONS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(svg)));
        }
        match FileIcons.load(path)? {
            Some(icon) => Ok(Some(icon)),
            None => Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(FileIcons.list(path)?);
        paths.extend(
            PICKER_ICONS
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::from(*name)),
        );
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
        let quote = "icons/message-square-quote.svg";
        assert!(AppAssets.load(quote).unwrap().is_some());
    }

    #[test]
    fn picker_assets_rasterize_with_their_fills_and_colors() {
        let renderer = gpui_kit::SvgRenderer::new(std::sync::Arc::new(AppAssets));
        for path in [OPENAI, CLAUDE, ANTIGRAVITY, MISTRAL, FILLED_STAR] {
            let asset = AppAssets.load(path).unwrap().unwrap();
            let image = renderer.render_single_frame(&asset, 1.).unwrap();
            let (pixels, _) = image.as_bytes(0).unwrap().as_chunks::<4>();
            assert!(pixels.iter().any(|pixel| pixel[3] > 0), "{path}");
            if path == ANTIGRAVITY {
                assert!(
                    pixels.iter().any(|pixel| {
                        pixel[3] > 0 && (pixel[0] != pixel[1] || pixel[1] != pixel[2])
                    }),
                    "the Antigravity mark retains its colors"
                );
            }
            if path == FILLED_STAR {
                let size = image.size(0);
                let (width, height) = (size.width.0 as usize, size.height.0 as usize);
                let center = width * (height / 2) + width / 2;
                assert_eq!(pixels[center][3], 255, "the star's center is filled");
            }
        }
    }
}
