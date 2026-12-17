use ratatui::style::{Color, Modifier, Style};
use ris_protocol::{ItemStatus, PermissionMode};

/// Aurora — a self-contained dark palette inspired by the TUI research:
/// deep navy canvas, violet accent, mint success, amber attention, rose errors.
pub struct Theme;

impl Theme {
    pub const BG: Color = Color::Rgb(11, 14, 20);
    pub const BG_DEEP: Color = Color::Rgb(8, 10, 15);
    pub const SURFACE: Color = Color::Rgb(17, 22, 36);
    pub const SURFACE_HI: Color = Color::Rgb(24, 31, 50);
    pub const USER_BG: Color = Color::Rgb(21, 28, 46);
    pub const CODE_BG: Color = Color::Rgb(14, 19, 31);
    pub const BORDER: Color = Color::Rgb(40, 49, 70);
    pub const BORDER_SOFT: Color = Color::Rgb(28, 35, 52);
    pub const TEXT: Color = Color::Rgb(230, 234, 242);
    pub const TEXT_SOFT: Color = Color::Rgb(190, 198, 214);
    pub const MUTED: Color = Color::Rgb(140, 150, 172);
    pub const FAINT: Color = Color::Rgb(88, 98, 122);
    pub const ACCENT: Color = Color::Rgb(167, 139, 250);
    pub const ACCENT_SOFT: Color = Color::Rgb(124, 140, 255);
    pub const CYAN: Color = Color::Rgb(103, 232, 249);
    pub const GREEN: Color = Color::Rgb(52, 211, 153);
    pub const AMBER: Color = Color::Rgb(251, 191, 36);
    pub const RED: Color = Color::Rgb(251, 113, 133);
    pub const ORANGE: Color = Color::Rgb(251, 146, 60);

    pub fn base() -> Style {
        Style::new().fg(Self::TEXT).bg(Self::BG)
    }

    pub fn canvas() -> Style {
        Style::new().fg(Self::TEXT).bg(Self::BG)
    }

    pub fn panel() -> Style {
        Style::new().fg(Self::TEXT).bg(Self::SURFACE)
    }

    pub fn muted() -> Style {
        Style::new().fg(Self::MUTED)
    }

    pub fn faint() -> Style {
        Style::new().fg(Self::FAINT)
    }

    pub fn accent() -> Style {
        Style::new().fg(Self::ACCENT)
    }

    pub fn accent_bold() -> Style {
        Style::new().fg(Self::ACCENT).add_modifier(Modifier::BOLD)
    }

    pub fn bold() -> Style {
        Style::new().fg(Self::TEXT).add_modifier(Modifier::BOLD)
    }

    pub fn status_style(status: ItemStatus) -> Style {
        match status {
            ItemStatus::Pending => Style::new().fg(Self::MUTED),
            ItemStatus::Running => Style::new().fg(Self::ACCENT),
            ItemStatus::Completed => Style::new().fg(Self::GREEN),
            ItemStatus::Failed => Style::new().fg(Self::RED),
            ItemStatus::Denied => Style::new().fg(Self::AMBER),
            ItemStatus::Cancelled => Style::new().fg(Self::FAINT),
        }
    }

    pub fn mode_label(mode: PermissionMode) -> &'static str {
        match mode {
            PermissionMode::Plan => "PLAN",
            PermissionMode::Default => "DEFAULT",
            PermissionMode::AcceptEdits => "ACCEPT EDITS",
            PermissionMode::Yolo => "YOLO",
        }
    }

    pub fn mode_style(mode: PermissionMode) -> Style {
        let color = match mode {
            PermissionMode::Plan => Self::CYAN,
            PermissionMode::Default => Self::ACCENT_SOFT,
            PermissionMode::AcceptEdits => Self::GREEN,
            PermissionMode::Yolo => Self::AMBER,
        };
        Style::new().fg(color).add_modifier(Modifier::BOLD)
    }

    pub fn mode_description(mode: PermissionMode) -> &'static str {
        match mode {
            PermissionMode::Plan => "read-only planning; every mutating tool is blocked",
            PermissionMode::Default => "reads are automatic; edits, shell and network ask",
            PermissionMode::AcceptEdits => "workspace edits are automatic; shell and network ask",
            PermissionMode::Yolo => "approvals bypassed except hard blocks (use with care)",
        }
    }
}
