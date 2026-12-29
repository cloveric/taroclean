use gpui_kit::{Hsla, IntoElement, Pixels, Styled, div, px, rgba, svg};

/// Handcrafted Apple-grade monochrome + semantic ink palette.
/// Light = "Porcelain & Graphite"; Dark = "Obsidian Studio".
#[derive(Clone, Copy)]
pub struct Palette {
    /// Outer window backdrop canvas
    pub canvas: Hsla,
    /// Frosted left navigation rail (translucent over macOS Blurred vibrancy)
    pub sidebar: Hsla,
    /// Sidebar active pill background
    pub sidebar_active: Hsla,
    /// Sidebar item hover background
    pub sidebar_hover: Hsla,
    /// Elevated crisp surface (cards, inspector, modals, dock)
    pub surface: Hsla,
    /// Subtle recessed inset surface (search bar, monospace path box, stat tiles)
    pub surface_muted: Hsla,
    /// Row hover fill
    pub row_hover: Hsla,
    /// Row currently focused in inspector
    pub row_inspect: Hsla,
    /// Row checked for cleanup
    pub row_checked: Hsla,
    /// Hairline structural border
    pub border: Hsla,
    /// Slightly stronger border for cards & inputs
    pub border_strong: Hsla,
    /// Primary text ink
    pub text: Hsla,
    /// Secondary descriptive text ink
    pub text_secondary: Hsla,
    /// Tertiary muted metadata ink
    pub text_tertiary: Hsla,
    /// Apple Cobalt primary accent
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub accent_text: Hsla,
    /// Safe / Protected Emerald
    pub safe: Hsla,
    pub safe_soft: Hsla,
    /// APFS Clone Synergy Cyan
    pub synergy: Hsla,
    pub synergy_soft: Hsla,
    /// Soft guard / Caution Amber
    pub caution: Hsla,
    pub caution_soft: Hsla,
    /// Final destructive confirmation Crimson (ONLY used on destructive confirm & hard lock alerts)
    pub danger: Hsla,
    pub danger_soft: Hsla,
    /// White ink on solid accent/danger buttons
    pub on_solid: Hsla,
    /// Modal frosted scrim
    pub backdrop: Hsla,
    /// Floating dark glass toast / undo bar
    pub toast_bg: Hsla,
    pub toast_text: Hsla,
    pub toast_subtext: Hsla,
}

impl Palette {
    pub fn for_mode(is_dark: bool) -> Self {
        if is_dark { Self::dark() } else { Self::light() }
    }

    pub fn light() -> Self {
        Self {
            canvas: rgba(0xF6F7FAFF).into(),
            sidebar: rgba(0xEFEFF5D8).into(),
            sidebar_active: rgba(0x0071E31A).into(),
            sidebar_hover: rgba(0x0F172A0B).into(),
            surface: rgba(0xFFFFFFFF).into(),
            surface_muted: rgba(0xF2F4F8FF).into(),
            row_hover: rgba(0x0F172A08).into(),
            row_inspect: rgba(0x0071E30F).into(),
            row_checked: rgba(0x0071E314).into(),
            border: rgba(0x0F172A12).into(),
            border_strong: rgba(0x0F172A1F).into(),
            text: rgba(0x111318FF).into(),
            text_secondary: rgba(0x555E6BFF).into(),
            text_tertiary: rgba(0x88919FFF).into(),
            accent: rgba(0x0071E3FF).into(),
            accent_soft: rgba(0x0071E317).into(),
            accent_text: rgba(0x0060C4FF).into(),
            safe: rgba(0x15803DFF).into(),
            safe_soft: rgba(0x15803D17).into(),
            synergy: rgba(0x0891B2FF).into(),
            synergy_soft: rgba(0x0891B217).into(),
            caution: rgba(0xB45309FF).into(),
            caution_soft: rgba(0xB4530917).into(),
            danger: rgba(0xDC2626FF).into(),
            danger_soft: rgba(0xDC262615).into(),
            on_solid: rgba(0xFFFFFFFF).into(),
            backdrop: rgba(0x0F172A58).into(),
            toast_bg: rgba(0x181B22F5).into(),
            toast_text: rgba(0xF8FAFCFF).into(),
            toast_subtext: rgba(0xA6B0C0FF).into(),
        }
    }

    pub fn dark() -> Self {
        Self {
            canvas: rgba(0x131519FF).into(),
            sidebar: rgba(0x181A20DA).into(),
            sidebar_active: rgba(0x3B9EFF28).into(),
            sidebar_hover: rgba(0xFFFFFF0D).into(),
            surface: rgba(0x1C1E24FF).into(),
            surface_muted: rgba(0x23262EFF).into(),
            row_hover: rgba(0xFFFFFF0A).into(),
            row_inspect: rgba(0x3B9EFF1C).into(),
            row_checked: rgba(0x3B9EFF24).into(),
            border: rgba(0xFFFFFF12).into(),
            border_strong: rgba(0xFFFFFF20).into(),
            text: rgba(0xF2F4F8FF).into(),
            text_secondary: rgba(0x9BA4B4FF).into(),
            text_tertiary: rgba(0x697282FF).into(),
            accent: rgba(0x3B9EFFFF).into(),
            accent_soft: rgba(0x3B9EFF24).into(),
            accent_text: rgba(0x69B4FFFF).into(),
            safe: rgba(0x34D399FF).into(),
            safe_soft: rgba(0x34D39922).into(),
            synergy: rgba(0x22D3EEFF).into(),
            synergy_soft: rgba(0x22D3EE22).into(),
            caution: rgba(0xFBBF24FF).into(),
            caution_soft: rgba(0xFBBF2422).into(),
            danger: rgba(0xEF4444FF).into(),
            danger_soft: rgba(0xEF444424).into(),
            on_solid: rgba(0xFFFFFFFF).into(),
            backdrop: rgba(0x00000080).into(),
            toast_bg: rgba(0x242833F8).into(),
            toast_text: rgba(0xF8FAFCFF).into(),
            toast_subtext: rgba(0x9CA6B8FF).into(),
        }
    }
}

/// Crisp Lucide SVG icon from `gpui_kit::assets::AllAssets`.
pub fn ic(name: &'static str, size: Pixels, color: Hsla) -> impl IntoElement {
    svg()
        .path(format!("icons/{name}.svg"))
        .size(size)
        .flex_shrink_0()
        .text_color(color)
}

/// Subtle horizontal hairline divider.
pub fn hairline(p: &Palette) -> impl IntoElement {
    div().w_full().h(px(1.)).bg(p.border)
}
