#![allow(dead_code)]

//! Painted controls the launcher uses where egui's defaults are not enough:
//! icons, buttons, switches, badges and cards.

use eframe::egui::text::{LayoutJob, TextWrapping};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Painter, Pos2, Rect, Response, Role,
    Sense, Shape, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::theme;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Network,
    Frames,
    Timeline,
    Monitor,
    Cpu,
    Ram,
    Gpu,
    Terminal,
    Laptop,
    Search,
    Refresh,
    Arrow,
    File,
    Clipboard,
    Plus,
    Folder,
    Upload,
    Close,
    Gear,
    ChevronDown,
    ChevronUp,
    Info,
    Down,
    Up,
    Home,
    Drive,
    Check,
    /// A crescent moon, for sleeping after renders finish.
    Moon,
    /// An arrow into a tray, for downloading an update.
    Update,
}

/// Draws `icon` inside the square `rect`, designed on a 24 unit grid.
pub fn paint_icon(painter: &Painter, rect: Rect, icon: Icon, color: Color32) {
    let unit = rect.width() / 24.0;
    let at = |x: f32, y: f32| rect.min + vec2(x * unit, y * unit);
    let stroke = Stroke::new((1.7 * unit).max(1.2), color);
    let path = |points: &[(f32, f32)]| {
        painter.add(Shape::line(
            points.iter().map(|&(x, y)| at(x, y)).collect(),
            stroke,
        ));
    };
    let boxed = |x: f32, y: f32, w: f32, h: f32| {
        painter.rect_stroke(
            Rect::from_min_size(at(x, y), vec2(w * unit, h * unit)),
            CornerRadius::same((2.0 * unit).round() as u8),
            stroke,
            StrokeKind::Middle,
        );
    };
    let ring = |x: f32, y: f32, r: f32| {
        painter.circle_stroke(at(x, y), r * unit, stroke);
    };
    match icon {
        Icon::Network => {
            boxed(1.0, 9.0, 6.0, 6.0);
            boxed(16.0, 2.0, 6.0, 6.0);
            boxed(16.0, 16.0, 6.0, 6.0);
            path(&[(7.0, 12.0), (11.0, 12.0)]);
            path(&[(16.0, 5.0), (11.0, 5.0), (11.0, 19.0), (16.0, 19.0)]);
        }
        Icon::Frames => {
            for x in [2.0, 13.0] {
                for y in [2.0, 13.0] {
                    boxed(x, y, 8.0, 8.0);
                }
            }
        }
        Icon::Timeline => {
            path(&[(2.0, 3.0), (2.0, 21.0), (22.0, 21.0)]);
            path(&[(6.0, 5.0), (14.0, 5.0)]);
            path(&[(11.0, 10.0), (21.0, 10.0)]);
            path(&[(6.0, 15.0), (11.0, 15.0)]);
        }
        Icon::Terminal => {
            path(&[(4.0, 6.0), (10.0, 12.0), (4.0, 18.0)]);
            path(&[(13.0, 18.0), (21.0, 18.0)]);
        }
        Icon::Cpu => {
            boxed(5.0, 5.0, 14.0, 14.0);
            boxed(9.0, 9.0, 6.0, 6.0);
            for pin in [8.0, 12.0, 16.0] {
                path(&[(pin, 2.0), (pin, 5.0)]);
                path(&[(pin, 19.0), (pin, 22.0)]);
                path(&[(2.0, pin), (5.0, pin)]);
                path(&[(19.0, pin), (22.0, pin)]);
            }
        }
        Icon::Ram => {
            boxed(1.5, 6.0, 21.0, 10.0);
            for x in [6.0, 10.0, 14.0, 18.0] {
                path(&[(x, 9.0), (x, 13.0)]);
                path(&[(x, 16.0), (x, 19.0)]);
            }
        }
        Icon::Gpu => {
            boxed(4.0, 5.0, 18.0, 13.0);
            path(&[(1.0, 3.0), (4.0, 3.0), (4.0, 20.0)]);
            ring(11.0, 11.5, 3.5);
            path(&[(17.5, 9.0), (17.5, 14.0)]);
            path(&[(8.0, 20.5), (16.0, 20.5)]);
        }
        Icon::Monitor => {
            boxed(3.0, 4.0, 18.0, 12.0);
            path(&[(8.0, 20.0), (16.0, 20.0)]);
            path(&[(12.0, 16.0), (12.0, 20.0)]);
        }
        Icon::Laptop => {
            boxed(5.0, 5.0, 14.0, 10.0);
            path(&[(3.0, 19.0), (21.0, 19.0)]);
        }
        Icon::Search => {
            ring(11.0, 11.0, 6.0);
            path(&[(15.5, 15.5), (20.0, 20.0)]);
        }
        Icon::Refresh => {
            // Most of a circle, ending at the arrow head.
            let points: Vec<_> = (0..=20)
                .map(|i| {
                    let angle = (20.0 + 300.0 * i as f32 / 20.0_f32).to_radians();
                    (12.0 + 8.0 * angle.cos(), 12.0 + 8.0 * angle.sin())
                })
                .collect();
            path(&points);
            path(&[(19.0, 2.5), (19.0, 8.0), (13.5, 8.0)]);
        }
        Icon::Arrow => {
            path(&[(5.0, 12.0), (19.0, 12.0)]);
            path(&[(13.0, 6.0), (19.0, 12.0), (13.0, 18.0)]);
        }
        Icon::File => path(&[
            (14.0, 3.0),
            (5.0, 3.0),
            (5.0, 21.0),
            (19.0, 21.0),
            (19.0, 8.0),
            (14.0, 3.0),
            (14.0, 8.0),
            (19.0, 8.0),
        ]),
        Icon::Clipboard => {
            boxed(5.0, 5.0, 14.0, 16.0);
            boxed(9.0, 3.0, 6.0, 4.0);
        }
        Icon::Plus => {
            path(&[(5.0, 12.0), (19.0, 12.0)]);
            path(&[(12.0, 5.0), (12.0, 19.0)]);
        }
        Icon::Folder => path(&[
            (3.0, 6.0),
            (10.0, 6.0),
            (12.0, 8.5),
            (21.0, 8.5),
            (21.0, 19.0),
            (3.0, 19.0),
            (3.0, 6.0),
        ]),
        Icon::Upload => {
            path(&[(12.0, 15.0), (12.0, 4.0)]);
            path(&[(6.0, 10.0), (12.0, 4.0), (18.0, 10.0)]);
            path(&[(4.0, 20.0), (20.0, 20.0)]);
        }
        Icon::Close => {
            path(&[(6.0, 6.0), (18.0, 18.0)]);
            path(&[(18.0, 6.0), (6.0, 18.0)]);
        }
        Icon::Gear => {
            ring(12.0, 12.0, 3.0);
            ring(12.0, 12.0, 7.0);
            for step in 0..8 {
                let (sin, cos) = (step as f32 * 45.0).to_radians().sin_cos();
                path(&[
                    (12.0 + 7.0 * cos, 12.0 + 7.0 * sin),
                    (12.0 + 10.0 * cos, 12.0 + 10.0 * sin),
                ]);
            }
        }
        Icon::ChevronDown => path(&[(6.0, 9.0), (12.0, 15.0), (18.0, 9.0)]),
        Icon::ChevronUp => path(&[(6.0, 15.0), (12.0, 9.0), (18.0, 15.0)]),
        Icon::Info => {
            ring(12.0, 12.0, 9.0);
            path(&[(12.0, 11.0), (12.0, 16.5)]);
            path(&[(12.0, 7.5), (12.0, 8.5)]);
        }
        Icon::Down => {
            path(&[(12.0, 4.0), (12.0, 19.0)]);
            path(&[(6.0, 13.0), (12.0, 19.0), (18.0, 13.0)]);
        }
        Icon::Up => {
            path(&[(12.0, 20.0), (12.0, 5.0)]);
            path(&[(6.0, 11.0), (12.0, 5.0), (18.0, 11.0)]);
        }
        Icon::Home => {
            path(&[(3.5, 11.5), (12.0, 4.0), (20.5, 11.5)]);
            path(&[(6.0, 10.0), (6.0, 19.5), (18.0, 19.5), (18.0, 10.0)]);
            path(&[(10.0, 19.5), (10.0, 14.0), (14.0, 14.0), (14.0, 19.5)]);
        }
        Icon::Drive => {
            boxed(3.0, 6.0, 18.0, 12.0);
            path(&[(3.5, 13.5), (20.5, 13.5)]);
            painter.circle_filled(at(17.5, 15.8), 1.1 * unit, color);
        }
        Icon::Check => {
            path(&[(4.5, 12.5), (9.5, 17.5), (19.5, 6.5)]);
        }
        Icon::Moon => {
            let outer: Vec<_> = (0..=14)
                .map(|i| {
                    let angle = (50.0 + 225.0 * i as f32 / 14.0_f32).to_radians();
                    (12.5 + 8.0 * angle.cos(), 12.0 + 8.0 * angle.sin())
                })
                .collect();
            let inner: Vec<_> = (0..=10)
                .map(|i| {
                    let angle = (255.0 - 150.0 * i as f32 / 10.0_f32).to_radians();
                    (15.5 + 6.2 * angle.cos(), 10.2 + 6.2 * angle.sin())
                })
                .collect();
            let mut pts = outer;
            pts.extend(inner);
            path(&pts);
        }
        Icon::Update => {
            path(&[(12.0, 3.5), (12.0, 14.5)]);
            path(&[(7.5, 10.0), (12.0, 14.5), (16.5, 10.0)]);
            path(&[(4.0, 14.0), (4.0, 19.5), (20.0, 19.5), (20.0, 14.0)]);
        }
    }
}

pub fn icon(ui: &mut Ui, icon: Icon, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_icon(ui.painter(), rect, icon, color);
}

/// An icon centred on a rounded square.
pub fn paint_tile(painter: &Painter, rect: Rect, icon: Icon, fill: Color32, color: Color32) {
    let radius = CornerRadius::same((rect.width() / 4.0).round() as u8);
    painter.rect_filled(rect, radius, fill);
    let inner = Rect::from_center_size(rect.center(), rect.size() * 0.58);
    paint_icon(painter, inner, icon, color);
}

pub fn tile(ui: &mut Ui, icon: Icon, size: f32, fill: Color32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    paint_tile(ui.painter(), rect, icon, fill, color);
}

/// How often a [`Spinner`] moves. egui's own repaints the whole window at the
/// display's refresh rate, which costs about half a CPU core at 143 Hz.
const SPIN_EVERY: std::time::Duration = std::time::Duration::from_millis(80);

/// A small turning arc for work in progress.
#[derive(Default)]
pub struct Spinner {
    color: Option<Color32>,
}

impl Spinner {
    pub fn color(mut self, color: Color32) -> Self {
        self.color = Some(color);
        self
    }
}

impl egui::Widget for Spinner {
    fn ui(self, ui: &mut Ui) -> Response {
        let (rect, response) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        response.widget_info(|| WidgetInfo::new(Role::ProgressIndicator));
        if ui.is_rect_visible(rect) {
            ui.ctx().request_repaint_after(SPIN_EVERY);
            let start = ui.input(|i| i.time) * std::f64::consts::TAU;
            let points = (0..=12)
                .map(|i| {
                    let angle = (start + f64::from(i) / 12.0 * 4.2) as f32;
                    rect.center() + 5.0 * Vec2::angled(angle)
                })
                .collect();
            let color = self
                .color
                .unwrap_or_else(|| ui.visuals().strong_text_color());
            ui.painter()
                .add(Shape::line(points, Stroke::new(2.5, color)));
        }
        response
    }
}

pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

/// Paints one line of text, cut off with an ellipsis at `width`. `anchor` says
/// which point of the text sits at `pos`. Returns the area covered.
pub fn text(
    painter: &Painter,
    pos: Pos2,
    anchor: Align2,
    text: impl Into<String>,
    font: FontId,
    color: Color32,
    width: f32,
) -> Rect {
    let mut job = LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(0.0));
    let galley = painter.layout_job(job);
    let rect = anchor.anchor_size(pos, galley.size());
    painter.galley(rect.min, galley, color);
    rect
}

pub fn text_width(ui: &Ui, text: &str, font: FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_owned(), font, theme::TEXT)
        .size()
        .x
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Normal,
    Primary,
    /// Accent outline, for the main action of a smaller card.
    Outline,
    /// No background until hovered.
    Ghost,
    Danger,
}

/// A button with an optional icon.
pub struct Button<'a> {
    text: &'a str,
    /// What screen readers call it. Also the tooltip of an icon-only button.
    name: &'a str,
    icon: Option<Icon>,
    kind: Kind,
    height: f32,
}

impl<'a> Button<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            name: text,
            icon: None,
            kind: Kind::Normal,
            height: 28.0,
        }
    }

    /// A square button showing only `icon`.
    pub fn icon_only(icon: Icon, name: &'a str) -> Self {
        Self {
            name,
            ..Self::new("").icon(icon).kind(Kind::Ghost)
        }
    }

    /// Screen-reader name when it should differ from the visible label.
    pub fn name(mut self, name: &'a str) -> Self {
        self.name = name;
        self
    }

    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    fn font(&self) -> FontId {
        let size = if self.height >= 36.0 { 14.0 } else { 12.5 };
        if self.kind == Kind::Primary {
            theme::semibold(size)
        } else {
            theme::regular(size)
        }
    }

    /// Space between the icon and the text, when there are both.
    fn gap(&self) -> f32 {
        if self.icon.is_some() && !self.text.is_empty() {
            6.0
        } else {
            0.0
        }
    }

    fn content_width(&self, ui: &Ui) -> f32 {
        let icon = if self.icon.is_some() { 14.0 } else { 0.0 };
        let text = if self.text.is_empty() {
            0.0
        } else {
            text_width(ui, self.text, self.font()).ceil()
        };
        icon + self.gap() + text
    }

    pub fn width(&self, ui: &Ui) -> f32 {
        if self.text.is_empty() {
            return self.height;
        }
        let padding = if self.height >= 36.0 { 20.0 } else { 11.0 };
        self.content_width(ui) + 2.0 * padding
    }
}

impl egui::Widget for Button<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        let size = vec2(self.width(ui), self.height);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let enabled = ui.is_enabled();
        response.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, self.name));
        let hovered = enabled && response.hovered();
        let focused = enabled && response.has_focus();
        let hot = hovered || focused;
        let (mut fill, mut line, mut ink) = match self.kind {
            Kind::Primary => (theme::ACCENT, theme::ACCENT, theme::ACCENT_INK),
            Kind::Outline => (Color32::TRANSPARENT, theme::ACCENT, theme::ACCENT),
            Kind::Normal => (theme::RAISED, theme::CONTROL_BORDER, theme::TEXT),
            Kind::Ghost => (Color32::TRANSPARENT, Color32::TRANSPARENT, theme::MUTED),
            Kind::Danger => (theme::RAISED, theme::CONTROL_BORDER, theme::RED),
        };
        if hot {
            (fill, line) = match self.kind {
                Kind::Primary => (theme::ACCENT_HOVER, theme::ACCENT_HOVER),
                Kind::Outline => (theme::ACCENT_SOFT, theme::ACCENT),
                Kind::Danger => (theme::RED_SOFT, theme::RED),
                Kind::Normal | Kind::Ghost => (theme::HOVER, theme::FAINT),
            };
            if self.kind == Kind::Ghost {
                ink = theme::TEXT;
            }
        }
        // An unavailable action must not look like the one to press.
        if !enabled {
            (fill, line, ink) = match self.kind {
                Kind::Ghost => (Color32::TRANSPARENT, Color32::TRANSPARENT, theme::FAINT),
                _ => (theme::RAISED, theme::LINE_STRONG, theme::FAINT),
            };
        }
        ui.painter().rect(
            rect,
            CornerRadius::same(7),
            fill,
            Stroke::new(1.0, line),
            StrokeKind::Inside,
        );
        if focused {
            let ring_color = if self.kind == Kind::Primary {
                theme::TEXT
            } else {
                theme::ACCENT
            };
            ui.painter().rect_stroke(
                rect.expand(1.5),
                CornerRadius::same(8),
                Stroke::new(2.0, ring_color),
                StrokeKind::Outside,
            );
        }
        // Optical alignment: shift icon+label buttons 1px toward the icon side.
        let optical = if self.icon.is_some() && !self.text.is_empty() {
            -1.0
        } else {
            0.0
        };
        let mut x = rect.center().x - self.content_width(ui) / 2.0 + optical;
        if let Some(icon) = self.icon {
            let square = Rect::from_center_size(pos2(x + 7.0, rect.center().y), Vec2::splat(14.0));
            paint_icon(ui.painter(), square, icon, ink);
            x += 14.0 + self.gap();
        }
        if !self.text.is_empty() {
            ui.painter().text(
                pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                self.text,
                self.font(),
                ink,
            );
        }
        let response = if enabled {
            response.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            response
        };
        if self.text.is_empty() {
            response.on_hover_text(self.name)
        } else {
            response
        }
    }
}

/// An on/off switch with its label.
pub fn switch<'a>(on: &'a mut bool, label: &'a str) -> impl egui::Widget + 'a {
    move |ui: &mut Ui| {
        let font = theme::regular(12.5);
        let width = 36.0 + text_width(ui, label, font.clone()).ceil();
        let (rect, mut response) = ui.allocate_exact_size(vec2(width, 24.0), Sense::click());
        let enabled = ui.is_enabled();
        if enabled && response.clicked() {
            *on = !*on;
            response.mark_changed();
        }
        response.widget_info(|| WidgetInfo::selected(Role::CheckBox, enabled, *on, label));
        let track = Rect::from_min_size(pos2(rect.left(), rect.center().y - 8.0), vec2(28.0, 16.0));
        paint_switch(ui, &response, track, *on, enabled);
        ui.painter().text(
            pos2(track.right() + 8.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            if !enabled {
                theme::FAINT
            } else if *on || response.hovered() {
                theme::TEXT
            } else {
                theme::MUTED
            },
        );
        if enabled {
            response.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            response
        }
    }
}

fn paint_switch(ui: &Ui, response: &egui::Response, track: Rect, on: bool, enabled: bool) {
    let track_fill = if !enabled {
        theme::LINE_STRONG
    } else if on {
        if response.hovered() {
            theme::ACCENT_HOVER
        } else {
            theme::ACCENT
        }
    } else if response.hovered() {
        theme::FAINT
    } else {
        theme::CONTROL_BORDER
    };
    let painter = ui.painter();
    painter.rect_filled(track, CornerRadius::same(8), track_fill);
    if enabled && response.has_focus() {
        painter.rect_stroke(
            track.expand(1.5),
            CornerRadius::same(9),
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Outside,
        );
    }
    let knob = if on {
        track.right() - 8.0
    } else {
        track.left() + 8.0
    };
    let knob_color = if enabled { theme::TEXT } else { theme::MUTED };
    painter.circle_filled(pos2(knob, track.center().y), 6.0, knob_color);
}

/// A label-free switch for a computer card, with a larger pointer target.
pub fn card_switch(ui: &mut Ui, rect: Rect, name: &str, on: bool, enabled: bool) -> egui::Response {
    let enabled = enabled && ui.is_enabled();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let response = ui.interact(rect, ui.scope_id().with(("participation", name)), sense);
    response.widget_info(|| {
        WidgetInfo::selected(
            Role::CheckBox,
            enabled,
            on,
            format!("Compute pool on {name}"),
        )
    });
    let track = Rect::from_center_size(rect.center(), vec2(28.0, 16.0));
    paint_switch(ui, &response, track, on, enabled);
    if enabled {
        response.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        response
    }
}

/// One option in [`segmented_options`].
pub struct Segment<'a, T> {
    pub value: T,
    pub label: &'a str,
    pub hint: &'a str,
    pub enabled: bool,
    pub disabled_hint: &'a str,
    /// Optional pill badge `(text, ink, fill)` drawn beside the label.
    pub badge: Option<(&'a str, Color32, Color32)>,
}

/// A row of mutually exclusive choices: `(value, label, tooltip)`.
/// `group` prefixes each option's accessible name (for example `Mode: Work`).
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    value: &mut T,
    group: &str,
    options: &[(T, &str, &str)],
) {
    let items: Vec<Segment<'_, T>> = options
        .iter()
        .map(|&(option, label, hint)| Segment {
            value: option,
            label,
            hint,
            enabled: true,
            disabled_hint: hint,
            badge: None,
        })
        .collect();
    segmented_options(ui, value, group, &items);
}

/// Width needed to render `options` on a single row without wrapping.
pub fn segmented_options_width<T>(ui: &Ui, options: &[Segment<'_, T>]) -> f32 {
    let font = theme::regular(12.5);
    let badge_font = theme::mono(10.5);
    let inner: f32 = options
        .iter()
        .map(|option| {
            let label_w = text_width(ui, option.label, font.clone()).ceil();
            let badge_w = option
                .badge
                .map(|(text, _, _)| {
                    (text_width(ui, text, badge_font.clone()).ceil() + 10.0).max(16.0)
                })
                .unwrap_or(0.0);
            let extra = if badge_w > 0.0 { badge_w + 6.0 } else { 0.0 };
            label_w + extra + 22.0
        })
        .sum();
    inner + 4.0
}

/// A row of mutually exclusive choices where individual options may be disabled.
/// Wraps into multiple rows when the options are wider than `ui.available_width()`.
pub fn segmented_options<T: PartialEq + Copy>(
    ui: &mut Ui,
    value: &mut T,
    group: &str,
    options: &[Segment<'_, T>],
) {
    let font = theme::regular(12.5);
    let badge_font = theme::mono(10.5);
    let avail = ui.available_width().max(64.0);
    let max_inner = (avail - 4.0).max(60.0);
    let widths: Vec<(f32, f32)> = options
        .iter()
        .map(|option| {
            let label_w = text_width(ui, option.label, font.clone()).ceil();
            let badge_w = option
                .badge
                .map(|(text, _, _)| {
                    (text_width(ui, text, badge_font.clone()).ceil() + 10.0).max(16.0)
                })
                .unwrap_or(0.0);
            let extra = if badge_w > 0.0 { badge_w + 6.0 } else { 0.0 };
            ((label_w + extra + 22.0).min(max_inner), badge_w)
        })
        .collect();

    // Pack segments into rows so the control never exceeds available_width().
    let mut rows: Vec<Vec<usize>> = Vec::new();
    let mut row_widths: Vec<f32> = Vec::new();
    for (i, &(w, _)) in widths.iter().enumerate() {
        let fits_current = row_widths
            .last()
            .is_some_and(|&current| current + w <= max_inner + 0.5);
        if fits_current {
            rows.last_mut().unwrap().push(i);
            *row_widths.last_mut().unwrap() += w;
        } else {
            rows.push(vec![i]);
            row_widths.push(w);
        }
    }

    let row_h = 26.0;
    let row_gap = 2.0;
    let outer_w = row_widths.iter().copied().fold(0.0_f32, f32::max) + 4.0;
    let outer_h = if rows.is_empty() {
        30.0
    } else {
        rows.len() as f32 * row_h + rows.len().saturating_sub(1) as f32 * row_gap + 4.0
    };
    let (outer, outer_response) = ui.allocate_exact_size(vec2(outer_w, outer_h), Sense::hover());
    // Key segments off this row's allocated id so two rows that share a
    // label (both have "Auto") do not trip egui's duplicate-id overlay.
    let group_id = outer_response.id;
    ui.painter().rect(
        outer,
        CornerRadius::same(8),
        theme::BG,
        Stroke::new(1.0, theme::CONTROL_BORDER),
        StrokeKind::Inside,
    );
    for (row_idx, row) in rows.iter().enumerate() {
        let mut x = outer.left() + 2.0;
        let y = outer.top() + 2.0 + row_idx as f32 * (row_h + row_gap);
        for &i in row {
            let option = &options[i];
            let (width, badge_w) = widths[i];
            let rect = Rect::from_min_size(pos2(x, y), vec2(width, row_h));
            x += width;
            let enabled = ui.is_enabled() && option.enabled;
            let sense = if enabled {
                Sense::click()
            } else {
                Sense::hover()
            };
            let response = ui.interact(rect, group_id.with(i), sense);
            if enabled && response.clicked() {
                *value = option.value;
            }
            let selected = *value == option.value;
            let access_name = if group.is_empty() {
                option.label.to_owned()
            } else {
                format!("{group}: {}", option.label)
            };
            response.widget_info(|| {
                WidgetInfo::selected(Role::RadioButton, enabled, selected, access_name.clone())
            });
            if selected || (enabled && (response.hovered() || response.has_focus())) {
                let fill = if !enabled {
                    theme::BG
                } else if selected {
                    theme::HOVER
                } else {
                    theme::RAISED
                };
                let line = if selected {
                    theme::CONTROL_BORDER
                } else {
                    theme::LINE_STRONG
                };
                ui.painter().rect(
                    rect,
                    CornerRadius::same(6),
                    fill,
                    Stroke::new(1.0, line),
                    StrokeKind::Inside,
                );
            }
            if enabled && response.has_focus() {
                ui.painter().rect_stroke(
                    rect.expand(1.0),
                    CornerRadius::same(7),
                    Stroke::new(2.0, theme::ACCENT),
                    StrokeKind::Outside,
                );
            }
            let text_color = if !enabled {
                theme::FAINT
            } else if selected {
                theme::TEXT
            } else {
                theme::MUTED
            };
            if let Some((badge_text, badge_fg, badge_bg)) = option.badge {
                let max_label_w = (rect.width() - badge_w - 20.0).max(0.0);
                let label_w = text_width(ui, option.label, font.clone())
                    .ceil()
                    .min(max_label_w);
                let content_w = label_w + 6.0 + badge_w;
                let start_x = rect.center().x - content_w / 2.0;
                text(
                    ui.painter(),
                    pos2(start_x, rect.center().y),
                    Align2::LEFT_CENTER,
                    option.label,
                    font.clone(),
                    text_color,
                    max_label_w,
                );
                let badge_rect = Rect::from_center_size(
                    pos2(start_x + label_w + 6.0 + badge_w / 2.0, rect.center().y),
                    vec2(badge_w, 16.0),
                );
                ui.painter()
                    .rect_filled(badge_rect, CornerRadius::same(8), badge_bg);
                ui.painter().text(
                    badge_rect.center(),
                    Align2::CENTER_CENTER,
                    badge_text,
                    badge_font.clone(),
                    badge_fg,
                );
            } else {
                text(
                    ui.painter(),
                    rect.center(),
                    Align2::CENTER_CENTER,
                    option.label,
                    font.clone(),
                    text_color,
                    (rect.width() - 12.0).max(0.0),
                );
            }
            if enabled {
                response
                    .on_hover_text(option.hint)
                    .on_hover_cursor(CursorIcon::PointingHand);
            } else {
                response
                    .on_hover_text(option.disabled_hint)
                    .on_disabled_hover_text(option.disabled_hint);
            }
        }
    }
}

/// A rounded status label with a dot.
pub fn pill(ui: &mut Ui, label: &str, color: Color32, fill: Color32) -> Response {
    let font = theme::semibold(12.0);
    let width = text_width(ui, label, font.clone()).ceil() + 34.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, 26.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(13), fill);
    painter.circle_filled(pos2(rect.left() + 14.0, rect.center().y), 4.0, color);
    painter.text(
        pos2(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    response
}

/// A clickable rounded status pill with hover/focus affordance.
pub fn pill_button(ui: &mut Ui, label: &str, color: Color32, fill: Color32) -> Response {
    let font = theme::semibold(12.0);
    let width = text_width(ui, label, font.clone()).ceil() + 34.0;
    let (rect, response) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(Role::Button, ui.is_enabled(), label));
    let stroke = if response.hovered() {
        Stroke::new(1.0, color)
    } else {
        Stroke::NONE
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(13),
        fill,
        stroke,
        StrokeKind::Inside,
    );
    if response.has_focus() {
        painter.rect_stroke(
            rect.expand(1.5),
            CornerRadius::same(14),
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Outside,
        );
    }
    painter.circle_filled(pos2(rect.left() + 14.0, rect.center().y), 4.0, color);
    painter.text(
        pos2(rect.left() + 24.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        color,
    );
    response.on_hover_cursor(CursorIcon::PointingHand)
}

/// A small filled label painted with the middle of its left edge at `left`.
pub fn paint_badge(painter: &Painter, left: Pos2, label: &str, color: Color32, fill: Color32) {
    let galley = painter.layout_no_wrap(label.to_owned(), theme::semibold(11.0), color);
    let rect = Rect::from_min_size(
        pos2(left.x, left.y - 10.0),
        vec2(galley.size().x + 14.0, 20.0),
    );
    painter.rect_filled(rect, CornerRadius::same(5), fill);
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
}

/// Width of the key cap [`key`] draws for `label`.
pub fn key_width(ui: &Ui, label: &str) -> f32 {
    text_width(ui, label, theme::mono(11.0)).ceil() + 12.0
}

/// A keyboard shortcut drawn as a key cap.
pub fn key(ui: &mut Ui, label: &str) {
    let font = theme::mono(11.0);
    let width = key_width(ui, label);
    let (rect, _) = ui.allocate_exact_size(vec2(width, 20.0), Sense::hover());
    ui.painter().rect(
        rect,
        CornerRadius::same(4),
        theme::RAISED,
        Stroke::new(1.0, theme::LINE_STRONG),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font,
        theme::MUTED,
    );
}

/// A full-width horizontal rule.
pub fn rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::LINE);
}

/// The rounded surface that groups related controls.
pub fn surface() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE))
        .corner_radius(12.0)
}

/// An inset rounded surface for grouping content inside a dialog or card.
pub fn inset_surface() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::RAISED)
        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
        .corner_radius(8.0)
}

/// The frame every dialog uses, so they share their padding and edges.
pub fn dialog_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::PANEL)
        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
        .corner_radius(12.0)
        .inner_margin(18.0)
}

/// A dialog that dims the window behind it and closes on Escape or a click
/// beside it, `width` points wide or less in a small window. Returns what
/// `add` returns and whether it should close.
pub fn dialog<R>(
    ctx: &egui::Context,
    id: &str,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let screen = ctx.content_rect();
    let max_w = (screen.width() - 72.0).max(240.0).min(width);
    let max_h = (screen.height() - 64.0).max(180.0);
    let response = egui::Modal::new(egui::Id::unique(id))
        .frame(dialog_frame())
        .show(ctx, |ui| {
            ui.set_width(max_w);
            // A modal remembers its previous size. Give the scroll area room to
            // grow when a short loading message is replaced by the full dialog.
            ui.set_max_height(max_h);
            ui.spacing_mut().item_spacing.y = 6.0;
            egui::ScrollArea::vertical()
                .id_salt((id, "dialog_scroll"))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    add(ui)
                })
                .inner
        });
    let escape = !egui::Popup::is_any_open(ctx)
        && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
    let close = response.should_close() || escape;
    (response.inner, close)
}

/// A dialog's title row with its close button. Returns whether that was
/// clicked. `closable` is false while the dialog is busy.
pub fn dialog_header(ui: &mut Ui, title: &str, closable: bool) -> bool {
    let mut close = false;
    // The close button first, so a long title is cut short instead of it.
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 26.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            let x = Button::icon_only(Icon::Close, "Close").height(24.0);
            close = ui.add_enabled(closable, x).clicked();
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let title = egui::RichText::new(title).font(theme::semibold(16.0));
                ui.add(egui::Label::new(title).truncate());
            });
        },
    );
    ui.add_space(2.0);
    close
}

/// A card whose header and rows reach its edges. `height` fills a fixed space.
pub fn card<R>(ui: &mut Ui, height: Option<f32>, add: impl FnOnce(&mut Ui) -> R) -> R {
    surface()
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            if let Some(height) = height {
                let inner = (height - 2.0).max(0.0);
                ui.set_min_height(inner);
                ui.set_max_height(inner);
            }
            add(ui)
        })
        .inner
}

/// A card's title row. `leading` follows the title and `trailing` is laid out
/// from the right edge.
pub fn card_header(
    ui: &mut Ui,
    symbol: Option<Icon>,
    title: &str,
    trailing: impl FnOnce(&mut Ui),
    leading: impl FnOnce(&mut Ui),
) {
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(14, 6))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                vec2(width, 28.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                    if let Some(symbol) = symbol {
                        icon(ui, symbol, 16.0, theme::MUTED);
                    }
                    ui.label(egui::RichText::new(title).font(theme::semibold(13.0)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        trailing(ui);
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                            leading(ui);
                        });
                    });
                },
            );
        });
    rule(ui);
}

/// A full-width list row. Returns its area and response; the caller paints it.
pub fn row(ui: &mut Ui, height: f32, sense: Sense) -> (Rect, Response) {
    ui.allocate_exact_size(vec2(ui.available_width(), height), sense)
}

/// Adds a widget inside a row that is already allocated. Unlike `Ui::put`, it
/// leaves the cursor below the row.
pub fn place(ui: &mut Ui, rect: Rect, widget: impl egui::Widget) -> Response {
    let layout = egui::Layout::centered_and_justified(egui::Direction::LeftToRight);
    let builder = egui::UiBuilder::new().max_rect(rect).layout(layout);
    ui.new_child(builder).add(widget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spinner_does_not_repaint_on_every_display_refresh() {
        let ctx = egui::Context::default();
        let mut delay = std::time::Duration::ZERO;
        // The first passes repaint at once for egui's own layout.
        for _ in 0..5 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.add(Spinner::default());
            });
            output.textures_delta.clear();
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        assert!(delay >= SPIN_EVERY / 2 && delay <= SPIN_EVERY, "{delay:?}");
    }

    #[test]
    fn segmented_rows_may_reuse_labels() {
        #[derive(Clone, Copy, PartialEq)]
        enum Choice {
            Auto,
            Other,
        }
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut first = Choice::Auto;
        let mut second = Choice::Auto;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 120.0))),
                ..Default::default()
            },
            |ui| {
                ui.horizontal(|ui| {
                    segmented(
                        ui,
                        &mut first,
                        "FPS",
                        &[
                            (Choice::Auto, "Auto", "first"),
                            (Choice::Other, "60", "sixty"),
                        ],
                    );
                    segmented(
                        ui,
                        &mut second,
                        "Connect over",
                        &[
                            (Choice::Auto, "Auto", "second"),
                            (Choice::Other, "LAN only", "lan"),
                        ],
                    );
                });
            },
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .all(|text| !text.contains("Second use of widget ID")),
            "duplicate segment ids; got {texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "Auto").count(),
            2
        );
    }

    #[test]
    fn segmented_options_wraps_to_stay_within_available_width() {
        #[derive(Clone, Copy, PartialEq)]
        enum RouteChoice {
            Auto,
            Lan,
            LocalWifi,
            Tailscale,
        }
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut route = RouteChoice::Tailscale;
        let mut used_rect = Rect::NOTHING;
        let container_w = 300.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    pos2(0.0, 0.0),
                    vec2(container_w, 200.0),
                )),
                ..Default::default()
            },
            |ui| {
                ui.set_width(container_w);
                ui.set_max_width(container_w);
                segmented(
                    ui,
                    &mut route,
                    "Connect over",
                    &[
                        (RouteChoice::Auto, "Auto", "auto"),
                        (RouteChoice::Lan, "LAN only", "lan"),
                        (
                            RouteChoice::LocalWifi,
                            "Local Wi-Fi (no Tailscale)",
                            "local wifi",
                        ),
                        (RouteChoice::Tailscale, "Tailscale only", "tailscale"),
                    ],
                );
                used_rect = ui.min_rect();
            },
        );
        output.textures_delta.clear();
        assert!(
            used_rect.width() <= container_w + 1.0,
            "segmented control overflowed {container_w}px container: {used_rect:?}"
        );
        assert!(
            used_rect.height() > 40.0,
            "segmented control should wrap onto multiple rows when narrow: {used_rect:?}"
        );
    }

    #[test]
    fn dialog_grows_when_settings_arrive_after_loading() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut last_row_visible = false;
        for loaded in [false, false, true, true] {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 650.0))),
                    ..Default::default()
                },
                |ui| {
                    dialog(ui.ctx(), "loading_dialog", 460.0, |ui| {
                        dialog_header(ui, "Settings", true);
                        if loaded {
                            for i in 0..10 {
                                ui.label(format!("Setting {i}"));
                            }
                        }
                        let last = ui.label(if loaded { "Refresh" } else { "Loading…" });
                        last_row_visible = ui.clip_rect().contains_rect(last.rect);
                    });
                },
            );
            output.textures_delta.clear();
        }
        assert!(
            last_row_visible,
            "loaded settings should fit without scrolling"
        );
    }

    #[test]
    fn dialog_clamps_height_to_short_viewport() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(560.0, 420.0));
        let mut output = egui::FullOutput::default();
        for _ in 0..3 {
            output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| {
                    dialog(ui.ctx(), "tall_test_dialog", 460.0, |ui| {
                        dialog_header(ui, "Tall Dialog", true);
                        for i in 0..40 {
                            ui.label(format!("Setting row {i} with extra details"));
                        }
                    });
                },
            );
            output.textures_delta.clear();
        }
        for clipped in &output.shapes {
            if clipped.clip_rect.is_positive() {
                assert!(
                    clipped.clip_rect.bottom() <= viewport.bottom() + 2.0
                        && clipped.clip_rect.top() >= viewport.top() - 2.0,
                    "dialog clip rect overflowed 560x420 viewport: {:?}",
                    clipped.clip_rect
                );
            }
        }
    }
}
