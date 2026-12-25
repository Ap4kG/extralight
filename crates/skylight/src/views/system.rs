//! System load: processor, graphics, memory, network and disk. A ring in the
//! bubble or beside the bar, and the figures when the card is open.

use super::parts::tinted;
use super::{left, Activity, Column, Form, Pointer, EXPANDED_WIDTH as W, PILL};
use crate::i18n::tr;
use crate::render::icons;
use crate::render::text::{style, Align};
use crate::shape::Shape;
use crate::sources::system::Snapshot;
use crate::ui::{Canvas, Layer, Ui};
use windows::core::Result;

type Rgb = (f32, f32, f32);
const PAD: f32 = 22.0;
const COMPACT: f32 = 204.0;
/// A little longer than a round bubble, to say how full in figures.
const BALL: f32 = 78.0;
const RING: f32 = 31.0;
const MIDDLE: (f32, f32) = (PAD + RING + 2.0, 64.0);
const LIST_X: f32 = PAD + RING * 2.0 + 28.0;
const LIST_Y: f32 = 12.0;
const ROW: f32 = 42.0;
/// Four rows: graphics, memory, network and disk.
const ROWS: usize = 4;
const TALL: f32 = LIST_Y + ROW * ROWS as f32 + 12.0;

const GREEN: Rgb = (0.19, 0.82, 0.35);
const ORANGE: Rgb = (1.0, 0.62, 0.04);
const RED: Rgb = (1.0, 0.27, 0.23);

pub struct System {
    wide_card: f32,
    now: Snapshot,
    form: Form,
    card: Layer,
    pill: Layer,
    bubble: Layer,
}

fn tint(part: f32) -> Rgb {
    if part >= 0.88 {
        RED
    } else if part >= 0.7 {
        ORANGE
    } else {
        GREEN
    }
}

fn percent(part: f32) -> String {
    format!("{:.0}%", (part * 100.0).clamp(0.0, 100.0))
}

fn temp(celsius: Option<f32>) -> String {
    celsius.map_or_else(String::new, |t| format!("{t:.0}°C"))
}

fn hertz(mhz: Option<u32>) -> String {
    match mhz {
        Some(mhz) if mhz >= 1000 => format!("{:.1} GHz", mhz as f32 / 1000.0),
        Some(mhz) => format!("{mhz} MHz"),
        None => String::new(),
    }
}

/// A transfer rate, short enough for a row.
fn rate(bytes: f32) -> String {
    let bytes = bytes.max(0.0);
    if bytes >= 1024.0 * 1024.0 {
        format!("{:.1} MB/s", bytes / (1024.0 * 1024.0))
    } else if bytes >= 1024.0 {
        format!("{:.0} KB/s", bytes / 1024.0)
    } else {
        format!("{:.0} B/s", bytes)
    }
}

/// GB with one decimal above 10 GB, none below it.
fn size(gb: f32) -> String {
    if gb < 0.95 {
        format!("{:.0} MB", gb * 1024.0)
    } else if gb < 10.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{gb:.0} GB")
    }
}

impl System {
    pub fn new(ui: &Ui, main: &Shape, bubble: &Shape, now: Snapshot) -> Result<Self> {
        let me = Self {
            wide_card: W,
            now,
            form: Form::Hidden,
            card: ui.layer((W, TALL), |_| Ok(()))?,
            pill: ui.layer((COMPACT, PILL), |_| Ok(()))?,
            bubble: ui.layer((BALL, PILL), |_| Ok(()))?,
        };
        me.bubble.visual.SetOffset(ui.v3(((PILL - BALL) / 2.0, 0.0)))?;
        for (layer, w) in [(&me.card, W), (&me.pill, COMPACT)] {
            layer.visual.SetOffset(ui.v3((left(w), 0.0)))?;
            main.content.Children()?.InsertAtTop(&layer.visual)?;
        }
        bubble.pinned.Children()?.InsertAtTop(&me.bubble.visual)?;
        me.draw(ui)?;
        Ok(me)
    }

    pub fn set(&mut self, ui: &Ui, now: Snapshot) -> Result<()> {
        // Redraw only when something shown would look different.
        let same = percent(self.now.cpu) == percent(now.cpu)
            && (self.now.ram_used * 10.0).round() == (now.ram_used * 10.0).round()
            && temp(self.now.cpu_temp) == temp(now.cpu_temp)
            && rate(self.now.down) == rate(now.down)
            && rate(self.now.up) == rate(now.up)
            && self.now.gpu.map(percent) == now.gpu.map(percent)
            && self.now.gpu_temp.map(|t| t.round() as i32) == now.gpu_temp.map(|t| t.round() as i32)
            && self.now.cpu_mhz.map(|m| m / 100) == now.cpu_mhz.map(|m| m / 100)
            && self.now.disk == now.disk;
        self.now = now;
        if same && self.form != Form::Expanded {
            Ok(())
        } else {
            self.draw(ui)
        }
    }

    fn draw(&self, ui: &Ui) -> Result<()> {
        let part = self.now.cpu;
        let color = tint(part);
        let small = (PILL / 2.0, PILL / 2.0);
        match self.form {
            Form::Hidden | Form::Bar(_) | Form::Wings(..) => self.bubble.redraw(ui, |c| {
                c.arc(small, 12.5, 2.4, 1.0, &c.color(color, 0.25)?)?;
                c.arc(small, 12.5, 2.4, part, &c.color(color, 1.0)?)?;
                tinted(c, &icons::GAUGE, small, 14.0, crate::theme::ink(), 0.95)?;
                let area = (PILL - 3.0, 0.0, BALL - PILL - 2.0, PILL);
                c.text.draw(c.dc, &percent(part), style(13.0, 650.0, Align::Center), area, &c.white(1.0)?)
            }),
            Form::Compact => self.pill.redraw(ui, |c| {
                let at = (small.0 + 1.0, small.1);
                c.arc(at, 8.5, 2.8, 1.0, &c.color(color, 0.25)?)?;
                c.arc(at, 8.5, 2.8, part, &c.color(color, 1.0)?)?;
                c.text.draw(c.dc, tr("System"), style(14.0, 600.0, Align::Left), (PILL + 2.0, 0.0, 90.0, PILL), &c.white(1.0)?)?;
                let area = (COMPACT - 74.0, 0.0, 60.0, PILL);
                c.text.draw(c.dc, &percent(part), style(14.0, 600.0, Align::Right), area, &c.color(color, 1.0)?)
            }),
            Form::Expanded => self.card.redraw(ui, |c| {
                c.arc(MIDDLE, RING, 6.0, 1.0, &c.color(color, 0.2)?)?;
                c.arc(MIDDLE, RING, 6.0, part, &c.color(color, 1.0)?)?;
                let number = (MIDDLE.0 - RING, MIDDLE.1 - 12.0, RING * 2.0, 24.0);
                c.text.draw(c.dc, &percent(part), style(17.0, 680.0, Align::Center), number, &c.white(1.0)?)?;
                let under = |y: f32| (PAD - 12.0, MIDDLE.1 + RING + y, RING * 2.0 + 28.0, 16.0);
                c.text.draw(c.dc, "CPU", style(12.5, 650.0, Align::Center), under(5.0), &c.white(0.95)?)?;
                let mut parts = vec![];
                let temperature = temp(self.now.cpu_temp);
                if !temperature.is_empty() {
                    parts.push(temperature);
                }
                let clock = hertz(self.now.cpu_mhz);
                if !clock.is_empty() {
                    parts.push(clock);
                }
                if !parts.is_empty() {
                    c.text.draw(c.dc, &parts.join(" · "), style(11.5, 540.0, Align::Center), under(21.0), &c.white(0.55)?)?;
                }
                self.draw_rows(c)
            }),
        }
    }

    fn draw_rows(&self, c: &Canvas) -> Result<()> {
        let end = self.wide_card - PAD;
        let wide = end - LIST_X;
        let line = |row: usize| -> f32 { LIST_Y + row as f32 * ROW };
        // Graphics.
        {
            let y = line(0);
            let (value, part) = match (self.now.gpu, self.now.gpu_temp) {
                (Some(gpu), Some(heat)) => (format!("{} · {}", percent(gpu), temp(Some(heat))), Some(gpu)),
                (Some(gpu), None) => (percent(gpu), Some(gpu)),
                (None, Some(heat)) => (temp(Some(heat)), None),
                (None, None) => ("—".into(), None),
            };
            self.draw_metric(c, y, wide, "GPU", &value, part)?;
        }
        // Memory.
        {
            let y = line(1);
            let value = format!("{} / {}", size(self.now.ram_used), size(self.now.ram_total));
            let part = (self.now.ram_used / self.now.ram_total.max(0.001)).clamp(0.0, 1.0);
            self.draw_metric(c, y, wide, "RAM", &value, Some(part))?;
        }
        // Network.
        {
            let y = line(2);
            let value = format!("↓ {}  ↑ {}", rate(self.now.down), rate(self.now.up));
            c.text.draw(c.dc, tr("Network"), style(12.5, 540.0, Align::Left), (LIST_X, y, 120.0, 20.0), &c.white(0.6)?)?;
            c.text.draw(c.dc, &value, style(12.5, 560.0, Align::Right), (LIST_X + 120.0, y, wide - 120.0, 20.0), &c.white(0.9)?)?;
        }
        // Disk.
        {
            let y = line(3);
            let value = format!("{} · {}", percent(self.now.disk), size(self.now.disk_free));
            self.draw_metric(c, y, wide, tr("Disk"), &value, Some(self.now.disk))?;
        }
        Ok(())
    }

    fn draw_metric(&self, c: &Canvas, y: f32, wide: f32, label: &str, value: &str, part: Option<f32>) -> Result<()> {
        c.text.draw(c.dc, label, style(12.5, 540.0, Align::Left), (LIST_X, y, 120.0, 20.0), &c.white(0.6)?)?;
        c.text.draw(c.dc, value, style(12.5, 560.0, Align::Right), (LIST_X + 120.0, y, wide - 120.0, 20.0), &c.white(0.9)?)?;
        c.pill((LIST_X, y + 24.0, wide, 5.0), &c.white(0.14)?);
        if let Some(part) = part {
            let shade = tint(part);
            let length = (wide * part.clamp(0.0, 1.0)).max(2.0);
            c.pill((LIST_X, y + 24.0, length, 5.0), &c.color(shade, 0.95)?);
        }
        Ok(())
    }
}

impl Activity for System {
    fn repaint(&mut self, ui: &Ui) -> Result<()> {
        self.draw(ui)
    }

    fn size(&self, form: Form) -> (f32, f32) {
        if form == Form::Expanded {
            (self.wide_card, TALL)
        } else {
            (COMPACT, PILL)
        }
    }

    fn arrange(&mut self, ui: &Ui, form: Form) -> Result<()> {
        self.form = form;
        self.draw(ui)?;
        self.pill.show(ui, form == Form::Compact)?;
        self.card.show(ui, form == Form::Expanded)
    }

    fn set_column(&mut self, ui: &Ui, col: Column) -> Result<()> {
        if self.wide_card == col.width {
            return Ok(());
        }
        self.wide_card = col.width;
        self.card.resize(ui, (col.width, TALL))?;
        self.card.visual.SetOffset(ui.v3((col.from, 0.0)))?;
        self.draw(ui)
    }

    fn bubble(&self) -> &Layer {
        &self.bubble
    }

    fn ball(&self) -> f32 {
        BALL
    }

    fn pointer(&mut self, _: &Ui, _: Pointer, _: f32, _: f32) -> Result<bool> {
        Ok(false)
    }

    fn open(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figures_are_short_and_readable() {
        assert_eq!(percent(0.456), "46%");
        assert_eq!(temp(Some(52.4)), "52°C");
        assert_eq!((temp(None), hertz(Some(4100)), hertz(None)), (String::new(), "4.1 GHz".into(), String::new()));
        assert_eq!(rate(2.5 * 1024.0 * 1024.0), "2.5 MB/s");
        assert_eq!((size(0.5), size(3.46), size(31.2)), ("512 MB".to_string(), "3.5 GB".to_string(), "31 GB".to_string()));
    }
}
