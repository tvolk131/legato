//! The engine supplies the labels, units and ordering of live metrics.

use iced::widget::{Space, column, row};
use iced::{Alignment, Length};
use iced_m3::{Element, SurfaceVariant, TypeScale, button, divider, surface, typography};
use legato_engine::diagnostics::Metric;

use super::{body, error, heading};
use crate::{
    Message,
    model::{Model, Report},
};

pub fn page(m: &Model) -> Element<'_, Message> {
    let saving = m.report == Report::Saving;
    let save = button(if saving {
        "Saving…"
    } else {
        "Save last 30 seconds"
    })
    .on_press_maybe((!saving).then_some(Message::SaveDiagnostics));
    let header = row![
        heading("Diagnostics"),
        Space::new().width(Length::Fill),
        save
    ]
    .align_y(Alignment::Center);
    let report = match &m.report {
        Report::Idle | Report::Saving => None,
        Report::Saved(path) => Some(body(format!("Saved to {}", path.display()))),
        Report::Failed(reason) => Some(error(format!("Couldn’t save diagnostics. {reason}"))),
    };
    let mut page = column![header, report].spacing(12);
    if m.diagnostics.metrics.is_empty() {
        return page.push(body("Waiting for diagnostic data…")).into();
    }
    // Preserve first-seen section order even for interleaved measurements.
    let mut groups: Vec<(&str, Vec<&Metric>)> = Vec::new();
    for metric in &m.diagnostics.metrics {
        if let Some((_, rows)) = groups.iter_mut().find(|(s, _)| *s == metric.section) {
            rows.push(metric);
        } else {
            groups.push((&metric.section, vec![metric]));
        }
    }
    for (section, metrics) in groups {
        let mut group = column![typography(section, TypeScale::TitleMedium), divider()].spacing(10);
        for metric in metrics {
            group = group.push(
                row![
                    typography(&metric.label, TypeScale::BodyMedium).width(Length::Fill),
                    typography(&metric.value, TypeScale::LabelLarge)
                        .width(Length::FillPortion(2))
                        .align_x(iced::alignment::Horizontal::Right),
                ]
                .spacing(16),
            );
        }
        page = page.push(surface(group).variant(SurfaceVariant::Outlined));
    }
    page.push(Space::new().height(8)).into()
}
