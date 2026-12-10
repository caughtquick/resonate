//! Interactive 5-band parametric equalizer and 2-band tone curve canvas widget.
//!
//! Renders a smooth spline curve and control node handles for 5 frequency bands
//! (60 Hz, 250 Hz, 1 kHz, 4 kHz, 12 kHz) with gains from -6.0 dB to +6.0 dB.

use cquifw::theme::Theme;
use iced::mouse::{self, Cursor};
use iced::widget::canvas::{
    self, Action, Event, Frame, Geometry, Path, Program, Stroke,
};
use iced::{Point, Rectangle};

pub const BAND_FREQUENCIES: [&str; 5] = ["60 Hz", "250 Hz", "1 kHz", "4 kHz", "12 kHz"];
pub const MIN_GAIN_DB: f32 = -6.0;
pub const MAX_GAIN_DB: f32 = 6.0;

#[derive(Debug, Clone)]
pub struct EqCanvas<Message> {
    pub gains: [f32; 5],
    pub theme: Theme,
    pub interactive: bool,
    pub on_change: fn(usize, f32) -> Message,
    pub on_release: fn() -> Message,
}

#[derive(Debug, Default)]
pub struct EqState {
    pub active_band: Option<usize>,
}

impl<Message: Clone> Program<Message> for EqCanvas<Message> {
    type State = EqState;

    fn update(
        &self,
        state: &mut Self::State,
        event: &Event,
        bounds: Rectangle,
        cursor: Cursor,
    ) -> Option<Action<Message>> {
        if !self.interactive {
            state.active_band = None;
            return None;
        }

        // Always allow releasing an active drag even if the cursor left the canvas bounds.
        if let Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) = event {
            if state.active_band.take().is_some() {
                return Some(Action::publish((self.on_release)()).and_capture());
            }
            return None;
        }

        let top_padding = 24.0;
        let bottom_padding = 30.0;
        let left_padding = 48.0;
        let right_padding = 28.0;

        let usable_width = (bounds.width - left_padding - right_padding).max(1.0);
        let usable_height = (bounds.height - top_padding - bottom_padding).max(1.0);

        let get_band_x = |idx: usize| -> f32 {
            left_padding + (idx as f32 / 4.0) * usable_width
        };

        let gain_to_y = |gain: f32| -> f32 {
            let norm = (gain - MIN_GAIN_DB) / (MAX_GAIN_DB - MIN_GAIN_DB);
            top_padding + (1.0 - norm) * usable_height
        };

        let y_to_gain = |y: f32| -> f32 {
            let clamped_y = y.clamp(top_padding, top_padding + usable_height);
            let norm = 1.0 - ((clamped_y - top_padding) / usable_height);
            let raw = MIN_GAIN_DB + norm * (MAX_GAIN_DB - MIN_GAIN_DB);
            (raw * 2.0).round() / 2.0
        };

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                let cursor_position = cursor.position_in(bounds)?;
                for (idx, &gain) in self.gains.iter().enumerate() {
                    let bx = get_band_x(idx);
                    let by = gain_to_y(gain);
                    let dist_sq =
                        (cursor_position.x - bx).powi(2) + (cursor_position.y - by).powi(2);
                    if dist_sq <= 18.0 * 18.0 {
                        state.active_band = Some(idx);
                        let new_gain = y_to_gain(cursor_position.y);
                        return Some(Action::publish((self.on_change)(idx, new_gain)).and_capture());
                    }
                }
                None
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if let Some(band_idx) = state.active_band {
                    let cursor_position = cursor.position_from(bounds.position())?;
                    let new_gain = y_to_gain(cursor_position.y);
                    Some(Action::publish((self.on_change)(band_idx, new_gain)).and_capture())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn draw(
        &self,
        state: &Self::State,
        renderer: &iced::Renderer,
        _theme: &iced::Theme,
        bounds: Rectangle,
        _cursor: Cursor,
    ) -> Vec<Geometry> {
        let p = &self.theme.palette;
        let mut frame = Frame::new(renderer, bounds.size());

        let top_padding = 24.0;
        let bottom_padding = 30.0;
        let left_padding = 48.0;
        let right_padding = 28.0;

        let usable_width = (bounds.width - left_padding - right_padding).max(1.0);
        let usable_height = (bounds.height - top_padding - bottom_padding).max(1.0);

        let get_band_x = |idx: usize| -> f32 {
            left_padding + (idx as f32 / 4.0) * usable_width
        };

        let gain_to_y = |gain: f32| -> f32 {
            let norm = (gain - MIN_GAIN_DB) / (MAX_GAIN_DB - MIN_GAIN_DB);
            top_padding + (1.0 - norm) * usable_height
        };

        // 1. Draw horizontal grid lines and dB labels
        for db_val in [-6.0, -3.0, 0.0, 3.0, 6.0] {
            let y = gain_to_y(db_val);
            let is_zero = (db_val.abs() as i32) == 0;
            let line_color = if is_zero {
                p.border_highlight
            } else {
                p.border_subtle
            };

            let grid_path = Path::line(
                Point::new(left_padding, y),
                Point::new(bounds.width - right_padding, y),
            );
            frame.stroke(
                &grid_path,
                Stroke::default()
                    .with_color(line_color)
                    .with_width(if is_zero { 1.5 } else { 1.0 }),
            );

            let label_text = if db_val > 0.0 {
                format!("+{:.0}", db_val)
            } else {
                format!("{:.0}", db_val)
            };

            frame.fill_text(canvas::Text {
                content: label_text,
                position: Point::new(left_padding - 8.0, y - 6.0),
                color: if is_zero { p.text_secondary } else { p.text_muted },
                size: 11.0.into(),
                font: self.theme.font(),
                align_x: iced::alignment::Horizontal::Right.into(),
                ..Default::default()
            });
        }

        // 2. Draw vertical grid lines and bottom axis labels
        let axis_labels: &[(usize, &str)] = if self.interactive {
            &[
                (0, BAND_FREQUENCIES[0]),
                (1, BAND_FREQUENCIES[1]),
                (2, BAND_FREQUENCIES[2]),
                (3, BAND_FREQUENCIES[3]),
                (4, BAND_FREQUENCIES[4]),
            ]
        } else {
            &[(0, "Bass"), (2, "Mid"), (4, "Treble")]
        };

        for &(idx, axis_label) in axis_labels {
            let x = get_band_x(idx);
            let vert_path = Path::line(
                Point::new(x, top_padding),
                Point::new(x, bounds.height - bottom_padding),
            );
            frame.stroke(
                &vert_path,
                Stroke::default().with_color(p.border_subtle).with_width(1.0),
            );

            frame.fill_text(canvas::Text {
                content: axis_label.to_string(),
                position: Point::new(x, bounds.height - bottom_padding + 8.0),
                color: p.text_muted,
                size: 11.0.into(),
                font: self.theme.font(),
                align_x: iced::alignment::Horizontal::Center.into(),
                ..Default::default()
            });
        }

        // 3. Construct Spline Curve through the 5 points
        let points: Vec<Point> = self
            .gains
            .iter()
            .enumerate()
            .map(|(i, &g)| Point::new(get_band_x(i), gain_to_y(g)))
            .collect();

        let zero_y = gain_to_y(0.0);

        let curve_builder = |builder: &mut canvas::path::Builder| {
            builder.move_to(Point::new(left_padding, points[0].y));
            for i in 0..points.len() - 1 {
                let p0 = if i == 0 { points[0] } else { points[i - 1] };
                let p1 = points[i];
                let p2 = points[i + 1];
                let p3 = if i + 2 < points.len() {
                    points[i + 2]
                } else {
                    p2
                };

                let cp1 = Point::new(
                    p1.x + (p2.x - p0.x) / 6.0,
                    p1.y + (p2.y - p0.y) / 6.0,
                );
                let cp2 = Point::new(
                    p2.x - (p3.x - p1.x) / 6.0,
                    p2.y - (p3.y - p1.y) / 6.0,
                );

                builder.bezier_curve_to(cp1, cp2, p2);
            }
        };

        // Area fill under curve
        let area_path = Path::new(|builder| {
            builder.move_to(Point::new(left_padding, zero_y));
            builder.line_to(Point::new(left_padding, points[0].y));
            curve_builder(builder);
            builder.line_to(Point::new(points.last().unwrap().x, zero_y));
            builder.close();
        });

        let mut fill_color = p.accent;
        fill_color.a = 0.15;
        frame.fill(&area_path, fill_color);

        // Stroke curve
        let stroke_path = Path::new(|builder| {
            curve_builder(builder);
        });
        frame.stroke(
            &stroke_path,
            Stroke::default().with_color(p.accent).with_width(2.5),
        );

        // 4. Draw control handles (all 5 when interactive, subtle Bass/Treble endpoints otherwise)
        let visible_nodes: &[usize] = if self.interactive {
            &[0, 1, 2, 3, 4]
        } else {
            &[0, 4]
        };

        for &idx in visible_nodes {
            let pt = points[idx];
            if self.interactive {
                let is_active = state.active_band == Some(idx);
                let radius = if is_active { 8.0 } else { 6.5 };

                let node_circle = Path::circle(pt, radius);
                frame.fill(&node_circle, p.bg_card);

                frame.stroke(
                    &node_circle,
                    Stroke::default().with_color(p.accent).with_width(2.0),
                );

                let core_circle = Path::circle(pt, if is_active { 4.0 } else { 3.0 });
                frame.fill(&core_circle, p.accent);
            } else {
                let marker_outer = Path::circle(pt, 4.5);
                frame.fill(&marker_outer, p.bg_card);
                frame.stroke(
                    &marker_outer,
                    Stroke::default().with_color(p.accent).with_width(1.75),
                );
                let marker_inner = Path::circle(pt, 2.0);
                frame.fill(&marker_inner, p.accent);
            }

            let gain = self.gains[idx];
            let text_val = if gain > 0.0 {
                format!("+{:.1}", gain)
            } else {
                format!("{:.1}", gain)
            };

            let is_active = self.interactive && state.active_band == Some(idx);
            frame.fill_text(canvas::Text {
                content: text_val,
                position: Point::new(pt.x, pt.y - 18.0),
                color: if is_active {
                    p.accent
                } else {
                    p.text_secondary
                },
                size: 11.5.into(),
                font: self.theme.font(),
                align_x: iced::alignment::Horizontal::Center.into(),
                ..Default::default()
            });
        }

        vec![frame.into_geometry()]
    }
}
