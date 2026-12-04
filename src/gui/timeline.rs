use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use serde_json::Value;

pub struct TimelineEpisode<'a> {
    pub index: usize,
    pub left: f64,
    pub right: f64,
    pub enabled: bool,
    pub selected: bool,
    pub label: &'a str,
}

pub enum TimelineClick {
    SelectEpisode(usize, f64),
    Seek(f64),
}

pub fn format_time(seconds: f64) -> String {
    let clamped = seconds.max(0.0);
    let mins = (clamped / 60.0).floor() as u64;
    let secs = clamped - (mins as f64) * 60.0;
    format!("{mins:02}:{secs:04.1}")
}

pub fn show_timeline(
    ui: &mut egui::Ui,
    duration: f64,
    range_start: f64,
    range_end: f64,
    preview_time: f64,
    events: &[Value],
    episodes: &[TimelineEpisode<'_>],
) -> Option<TimelineClick> {
    let duration = duration.max(0.1);
    let desired = Vec2::new(ui.available_width().max(200.0), 66.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    let track_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 6.0, rect.top() + 18.0),
        Pos2::new(rect.right() - 6.0, rect.bottom() - 10.0),
    );
    let to_x = |t: f64| -> f32 {
        let frac = (t / duration).clamp(0.0, 1.0) as f32;
        track_rect.left() + frac * track_rect.width()
    };

    painter.rect_filled(rect, CornerRadius::same(6), Color32::from_rgb(20, 24, 30));
    painter.rect_filled(
        track_rect,
        CornerRadius::same(4),
        Color32::from_rgb(30, 36, 46),
    );

    // Selected analysis range highlight
    let rx0 = to_x(range_start);
    let rx1 = to_x(range_end);
    if rx1 > rx0 {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rx0, track_rect.top()),
                Pos2::new(rx1, track_rect.bottom()),
            ),
            CornerRadius::same(3),
            Color32::from_rgba_unmultiplied(64, 118, 178, 42),
        );
    }

    // Time ticks
    let tick_count = 6;
    for i in 0..=tick_count {
        let t = duration * (i as f64 / tick_count as f64);
        let x = to_x(t);
        painter.line_segment(
            [
                Pos2::new(x, track_rect.top() - 4.0),
                Pos2::new(x, track_rect.top()),
            ],
            Stroke::new(1.0, Color32::from_rgb(95, 108, 126)),
        );
        let align = if i == 0 {
            egui::Align2::LEFT_TOP
        } else if i == tick_count {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        painter.text(
            Pos2::new(x, rect.top() + 2.0),
            align,
            format_time(t),
            egui::FontId::proportional(10.5),
            Color32::from_rgb(150, 162, 180),
        );
    }

    // Episode blocks
    for ep in episodes {
        let x0 = to_x(ep.left);
        let x1 = to_x(ep.right).max(x0 + 4.0);
        let ep_rect = Rect::from_min_max(
            Pos2::new(x0, track_rect.top() + 4.0),
            Pos2::new(x1, track_rect.bottom() - 4.0),
        );
        let fill = if ep.selected {
            Color32::from_rgba_unmultiplied(235, 168, 52, 165)
        } else if ep.enabled {
            Color32::from_rgba_unmultiplied(58, 160, 218, 130)
        } else {
            Color32::from_rgba_unmultiplied(92, 100, 112, 85)
        };
        let stroke = if ep.selected {
            Stroke::new(2.0, Color32::from_rgb(255, 210, 102))
        } else if ep.enabled {
            Stroke::new(1.0, Color32::from_rgb(120, 205, 245))
        } else {
            Stroke::new(1.0, Color32::from_rgb(115, 122, 135))
        };
        painter.rect(
            ep_rect,
            CornerRadius::same(3),
            fill,
            stroke,
            StrokeKind::Inside,
        );
        if ep_rect.width() > 26.0 {
            painter.text(
                ep_rect.center(),
                egui::Align2::CENTER_CENTER,
                ep.label,
                egui::FontId::proportional(10.5),
                Color32::WHITE,
            );
        }
    }

    // Event markers
    for event in events {
        if let Some(t) = event.get("t").and_then(Value::as_f64) {
            let x = to_x(t);
            painter.line_segment(
                [
                    Pos2::new(x, track_rect.top() + 2.0),
                    Pos2::new(x, track_rect.bottom() - 2.0),
                ],
                Stroke::new(1.5, Color32::from_rgb(235, 86, 86)),
            );
        }
    }

    // Preview playhead
    let px = to_x(preview_time);
    painter.line_segment(
        [
            Pos2::new(px, rect.top() + 14.0),
            Pos2::new(px, rect.bottom() - 2.0),
        ],
        Stroke::new(2.0, Color32::from_rgb(255, 232, 140)),
    );

    // Handle interaction
    if (response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
        && track_rect.width() > 1.0
    {
        let frac = ((pos.x - track_rect.left()) / track_rect.width()).clamp(0.0, 1.0) as f64;
        let click_t = frac * duration;
        if response.clicked() {
            for ep in episodes {
                if click_t >= ep.left && click_t <= ep.right {
                    return Some(TimelineClick::SelectEpisode(ep.index, click_t));
                }
            }
        }
        return Some(TimelineClick::Seek(click_t));
    }

    None
}
