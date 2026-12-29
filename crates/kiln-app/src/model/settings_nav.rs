//! Settings' sections and the left nav that picks one, after T3's settings sidebar
//! (`apps/web/src/components/settings/settingsSearch.ts` `ALL_SETTINGS_NAV_GROUPS`): the same
//! names, groups and order, keeping only the sections Kiln has settings for.

/// One page of Settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SettingsSection {
    #[default]
    General,
    Appearance,
    Chat,
    KeyboardShortcuts,
    Providers,
    Usage,
    Threads,
    ScheduledTasks,
    Environments,
    Access,
    Server,
    Telegram,
    Workspaces,
    Labs,
    Archive,
}

/// A run of sections in the nav; a hidden heading sets its group apart by space alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavGroup {
    pub heading: &'static str,
    pub heading_hidden: bool,
    pub sections: &'static [SettingsSection],
}

/// The nav, top to bottom.
pub const NAV_GROUPS: [NavGroup; 4] = {
    use SettingsSection::*;
    [
        NavGroup {
            heading: "Preferences",
            heading_hidden: true,
            sections: &[General, Appearance, Chat, KeyboardShortcuts],
        },
        NavGroup {
            heading: "Agents",
            heading_hidden: false,
            sections: &[Providers, Usage, Threads, ScheduledTasks],
        },
        NavGroup {
            heading: "Connections",
            heading_hidden: false,
            sections: &[Environments, Access, Server, Telegram],
        },
        NavGroup {
            heading: "More",
            heading_hidden: true,
            sections: &[Workspaces, Labs, Archive],
        },
    ]
};

impl SettingsSection {
    /// Every section in nav order.
    pub const ALL: [SettingsSection; 15] = {
        use SettingsSection::*;
        [
            General,
            Appearance,
            Chat,
            KeyboardShortcuts,
            Providers,
            Usage,
            Threads,
            ScheduledTasks,
            Environments,
            Access,
            Server,
            Telegram,
            Workspaces,
            Labs,
            Archive,
        ]
    };

    /// T3's name for it.
    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Appearance => "Appearance",
            Self::Chat => "Chat",
            Self::KeyboardShortcuts => "Keyboard Shortcuts",
            Self::Providers => "Providers",
            Self::Usage => "Usage",
            Self::Threads => "Threads",
            Self::ScheduledTasks => "Scheduled tasks",
            Self::Environments => "Environments",
            Self::Access => "Sharing & access",
            Self::Server => "Server",
            Self::Telegram => "Telegram",
            Self::Workspaces => "Workspaces",
            Self::Labs => "Labs",
            Self::Archive => "Archive",
        }
    }

    /// The last segment of T3's route for it (`/settings/<slug>`); element ids use it too.
    pub fn slug(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Appearance => "appearance",
            Self::Chat => "chat",
            Self::KeyboardShortcuts => "keyboard-shortcuts",
            Self::Providers => "providers",
            Self::Usage => "usage",
            Self::Threads => "threads",
            Self::ScheduledTasks => "scheduled-tasks",
            Self::Environments => "connections",
            Self::Access => "access",
            Self::Server => "server",
            Self::Telegram => "telegram",
            Self::Workspaces => "workspaces",
            Self::Labs => "labs",
            Self::Archive => "archived",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// A key that moves the nav's selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavKey {
    Up,
    Down,
    Home,
    End,
}

/// Which section Settings shows. It outlives the dialog, so reopening Settings returns to the
/// section last shown (for the session; it is not saved).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettingsNav {
    selected: SettingsSection,
}

impl SettingsNav {
    pub fn selected(&self) -> SettingsSection {
        self.selected
    }

    pub fn select(&mut self, section: SettingsSection) {
        self.selected = section;
    }

    /// Opening Settings: at `target` when an entry point names one, else where it was left.
    pub fn open(&mut self, target: Option<SettingsSection>) {
        if let Some(section) = target {
            self.selected = section;
        }
    }

    /// Up and down step through the sections, stopping at either end; Home and End jump there.
    pub fn key(&mut self, key: NavKey) {
        let last = SettingsSection::ALL.len() - 1;
        let at = self.selected.index();
        let next = match key {
            NavKey::Up => at.saturating_sub(1),
            NavKey::Down => (at + 1).min(last),
            NavKey::Home => 0,
            NavKey::End => last,
        };
        self.selected = SettingsSection::ALL[next];
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use SettingsSection::*;

    #[test]
    fn the_nav_lists_sections_in_order_and_groups() {
        let labels: Vec<_> = NAV_GROUPS
            .iter()
            .map(|g| {
                (
                    g.heading,
                    g.heading_hidden,
                    g.sections.iter().map(|s| s.label()).collect::<Vec<_>>(),
                )
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                (
                    "Preferences",
                    true,
                    vec!["General", "Appearance", "Chat", "Keyboard Shortcuts"]
                ),
                (
                    "Agents",
                    false,
                    vec!["Providers", "Usage", "Threads", "Scheduled tasks"]
                ),
                (
                    "Connections",
                    false,
                    vec!["Environments", "Sharing & access", "Server", "Telegram"]
                ),
                ("More", true, vec!["Workspaces", "Labs", "Archive"]),
            ]
        );
        // The flat list is the groups read top to bottom.
        let flat: Vec<_> = NAV_GROUPS
            .iter()
            .flat_map(|g| g.sections)
            .copied()
            .collect();
        assert_eq!(flat, SettingsSection::ALL);
        // Slugs are T3's routes.
        assert_eq!(Environments.slug(), "connections");
        assert_eq!(Access.slug(), "access");
        assert_eq!(Archive.slug(), "archived");
    }

    #[test]
    fn settings_open_on_general_and_reopen_where_they_were_left() {
        let mut nav = SettingsNav::default();
        nav.open(None);
        assert_eq!(nav.selected(), General);
        nav.select(Labs);
        nav.open(None);
        assert_eq!(nav.selected(), Labs, "the last section, for the session");
    }

    #[test]
    fn an_entry_point_opens_settings_at_its_section() {
        let mut nav = SettingsNav::default();
        nav.select(Appearance);
        nav.open(Some(Environments));
        assert_eq!(nav.selected(), Environments);
        // ... which is then the one remembered.
        nav.open(None);
        assert_eq!(nav.selected(), Environments);
    }

    #[test]
    fn arrow_keys_step_through_sections_and_stop_at_the_ends() {
        let mut nav = SettingsNav::default();
        nav.key(NavKey::Up);
        assert_eq!(nav.selected(), General, "stays at the top");
        nav.key(NavKey::Down);
        nav.key(NavKey::Down);
        nav.key(NavKey::Down);
        nav.key(NavKey::Down);
        assert_eq!(nav.selected(), Providers, "crosses into the next group");
        nav.key(NavKey::End);
        assert_eq!(nav.selected(), Archive);
        nav.key(NavKey::Down);
        assert_eq!(nav.selected(), Archive, "stays at the bottom");
        nav.key(NavKey::Up);
        assert_eq!(nav.selected(), Labs);
        nav.key(NavKey::Home);
        assert_eq!(nav.selected(), General);
    }
}
