use eframe::egui::{self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use serde_json::Value;

use super::theme;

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
    Seek { time_sec: f64, dragging: bool },
}

pub fn format_time(seconds: f64) -> String {
    let clamped = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let tenths = (clamped * 10.0).round() as u64;
    let mins = tenths / 600;
    let secs = (tenths % 600) as f64 / 10.0;
    format!("{mins:02}:{secs:04.1}")
}

#[allow(clippy::too_many_arguments)]
pub fn show_timeline(
    ui: &mut egui::Ui,
    duration: f64,
    range_start: f64,
    range_end: f64,
    preview_time: f64,
    all_events: &[Value],
    filtered_events: &[Value],
    episodes: &[TimelineEpisode<'_>],
) -> Option<TimelineClick> {
    let duration = duration.max(0.1);
    let desired = Vec2::new(ui.available_width().max(200.0), 68.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click_and_drag());
    let painter = ui.painter_at(rect);

    let track_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 8.0, rect.top() + 19.0),
        Pos2::new(rect.right() - 8.0, rect.bottom() - 10.0),
    );
    let to_x = |t: f64| -> f32 {
        let frac = (t / duration).clamp(0.0, 1.0) as f32;
        track_rect.left() + frac * track_rect.width()
    };

    painter.rect(
        rect,
        CornerRadius::same(10),
        theme::BG_CARD,
        Stroke::new(1.0, theme::BORDER),
        StrokeKind::Inside,
    );
    painter.rect_filled(track_rect, CornerRadius::same(5), theme::BG_INPUT);

    // Selected analysis range highlight
    let rx0 = to_x(range_start);
    let rx1 = to_x(range_end);
    if rx1 > rx0 {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(rx0, track_rect.top()),
                Pos2::new(rx1, track_rect.bottom()),
            ),
            CornerRadius::same(4),
            Color32::from_rgba_unmultiplied(64, 124, 186, 46),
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
            Stroke::new(1.0, theme::BORDER),
        );
        let align = if i == 0 {
            egui::Align2::LEFT_TOP
        } else if i == tick_count {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        painter.text(
            Pos2::new(x, rect.top() + 3.0),
            align,
            format_time(t),
            egui::FontId::proportional(10.5),
            theme::TEXT_DIM,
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
            Color32::from_rgba_unmultiplied(240, 142, 48, 175)
        } else if ep.enabled {
            Color32::from_rgba_unmultiplied(64, 162, 224, 130)
        } else {
            Color32::from_rgba_unmultiplied(92, 100, 112, 80)
        };
        let stroke = if ep.selected {
            Stroke::new(2.0, theme::ACCENT)
        } else if ep.enabled {
            Stroke::new(1.0, Color32::from_rgb(120, 205, 245))
        } else {
            Stroke::new(1.0, Color32::from_rgb(115, 122, 135))
        };
        painter.rect(
            ep_rect,
            CornerRadius::same(4),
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
                if ep.selected {
                    theme::ACCENT_TEXT
                } else {
                    Color32::WHITE
                },
            );
        }
    }

    // Dim markers for all raw events (so filtered-out events stay subtly visible)
    for event in all_events {
        if let Some(t) = event.get("t").and_then(Value::as_f64) {
            let x = to_x(t);
            painter.line_segment(
                [
                    Pos2::new(x, track_rect.top() + 5.0),
                    Pos2::new(x, track_rect.bottom() - 5.0),
                ],
                Stroke::new(1.0, Color32::from_rgba_unmultiplied(214, 72, 72, 75)),
            );
        }
    }

    // Bright markers for active (filtered) events
    for event in filtered_events {
        if let Some(t) = event.get("t").and_then(Value::as_f64) {
            let x = to_x(t);
            painter.line_segment(
                [
                    Pos2::new(x, track_rect.top() + 2.0),
                    Pos2::new(x, track_rect.bottom() - 2.0),
                ],
                Stroke::new(1.5, theme::DANGER),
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
    let interacted = response.clicked() || response.dragged() || response.drag_stopped();
    if interacted
        && let Some(pos) = response.interact_pointer_pos()
        && track_rect.width() > 1.0
    {
        let frac = ((pos.x - track_rect.left()) / track_rect.width()).clamp(0.0, 1.0) as f64;
        let click_t = frac * duration;
        if response.clicked() {
            // Iterate in reverse so overlapping episodes pick the topmost rendered block.
            for ep in episodes.iter().rev() {
                if click_t >= ep.left && click_t <= ep.right {
                    return Some(TimelineClick::SelectEpisode(ep.index, click_t));
                }
            }
        }
        return Some(TimelineClick::Seek {
            time_sec: click_t,
            dragging: response.dragged() && !response.drag_stopped(),
        });
    }

    None
}

#[cfg(test)]
mod tests {
    use super::format_time;

    #[test]
    fn format_time_handles_minute_rollover_and_invalid_inputs() {
        assert_eq!(format_time(0.0), "00:00.0");
        assert_eq!(format_time(-5.0), "00:00.0");
        assert_eq!(format_time(f64::NAN), "00:00.0");
        assert_eq!(format_time(59.94), "00:59.9");
        assert_eq!(format_time(59.96), "01:00.0");
        assert_eq!(format_time(119.99), "02:00.0");
        assert_eq!(format_time(125.44), "02:05.4");
    }
}
