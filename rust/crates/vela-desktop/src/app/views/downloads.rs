use super::*;
use crate::downloads::{Entry, State};

fn episode_request(series: &CatalogItem, episode: &Episode) -> (PlaybackTarget, String) {
    (
        PlaybackTarget::episode(episode),
        format!(
            "{} · S{:02} E{:02}",
            series.title, episode.season_number, episode.episode_number
        ),
    )
}

fn size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1 << 20 {
        format!("{:.1} MiB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.0} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn status(state: &State) -> String {
    match state {
        State::Queued => "Queued".into(),
        State::Failed(reason) => reason.clone(),
        State::Ready(bytes) => format!("Available offline · {}", size(*bytes)),
        State::Saving(done, Some(total)) if *total > 0 => format!(
            "Downloading · {} of {} · {:.0}%",
            size(*done),
            size(*total),
            *done as f64 * 100.0 / *total as f64
        ),
        State::Saving(0, _) => "Connecting…".into(),
        State::Saving(done, _) => format!("Downloading · {}", size(*done)),
    }
}

impl VelaApp {
    fn download_state(&self, target: &PlaybackTarget) -> Option<&State> {
        self.downloads
            .iter()
            .find(|e| e.matches(target))
            .map(|e| &e.state)
    }

    fn download_button(&self, ui: &mut Ui, request: (PlaybackTarget, String), compact: bool) {
        let state = self.download_state(&request.0);
        let (icon, label, enabled) = match state {
            Some(State::Ready(_)) => ("checkCircle2", "Downloaded", false),
            Some(State::Queued) => ("clock", "Queued", false),
            Some(State::Saving(..)) => ("loaderCircle", "Downloading", false),
            Some(State::Failed(_)) => ("refreshCw", "Retry download", true),
            None => ("download", "Download", true),
        };
        let tooltip = state
            .map(status)
            .unwrap_or_else(|| "Download for offline viewing".into());
        let response = if compact {
            ui.add_enabled_ui(enabled, |ui| icon_button(ui, icon, label))
                .inner
        } else {
            action_enabled(ui, icon, label, false, enabled)
        };
        if response
            .on_disabled_hover_text(&tooltip)
            .on_hover_text(tooltip)
            .clicked()
        {
            self.worker.send(Command::Download(vec![request]));
        }
    }

    pub(super) fn download_episode(&self, ui: &mut Ui, series: &CatalogItem, episode: &Episode) {
        self.download_button(ui, episode_request(series, episode), true);
    }

    pub(super) fn download_movie(&self, ui: &mut Ui, item: &CatalogItem) {
        self.download_button(
            ui,
            (PlaybackTarget::catalog(item.clone()), "Movie".into()),
            false,
        );
    }

    pub(super) fn download_season(
        &self,
        ui: &mut Ui,
        item: &CatalogItem,
        episodes: &[Episode],
        season: i64,
    ) {
        if action(ui, "download", "Download season", false)
            .on_hover_text("Queue the remaining episodes in this season")
            .clicked()
        {
            let requests = episodes
                .iter()
                .filter(|e| e.season_number == season)
                .map(|e| episode_request(item, e))
                .filter(|(target, _)| {
                    matches!(self.download_state(target), None | Some(State::Failed(_)))
                })
                .collect::<Vec<_>>();
            if !requests.is_empty() {
                self.worker.send(Command::Download(requests));
            }
        }
    }

    pub(in crate::app) fn downloads_ui(&mut self, ui: &mut Ui) {
        egui::Frame::new().inner_margin(24.0).show(ui, |ui| {
            ui.label(title("Downloads", 28.0));
            self.notices(ui);
            ui.add_space(8.0);
            if self.downloads.is_empty() {
                ui.add_space(32.0);
                detail_notice(
                    ui, "download", "No downloads yet",
                    "Choose Download on a movie or episode to watch it offline. You can also download a season from the series details.",
                );
                return;
            }
            ui.label(RichText::new(summary(&self.downloads)).color(MUTED));
            ui.add_space(18.0);
            egui::ScrollArea::vertical()
                .id_salt("downloads")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for entry in &self.downloads {
                        let provider = self.providers.iter()
                            .find(|p| p.id == entry.target.item.provider_id)
                            .map(|p| p.name.as_str());
                        match download_row(ui, entry, provider) {
                            Some(RowAction::Play) => {
                                let mut target = entry.target.clone();
                                target.offline_only = true;
                                self.worker.send(Command::Prepare(target));
                            }
                            Some(RowAction::Retry) => self.worker.send(Command::Download(vec![
                                (entry.target.clone(),entry.label.clone())
                            ])),
                            Some(RowAction::Remove) => self.remove_download=Some(entry.id),
                            Some(RowAction::Cancel) => self.worker.send(Command::RemoveDownload(entry.id)),
                            None => {}
                        }
                    }
                });
        });
        if let Some(id) = self.remove_download {
            let mut open = true;
            egui::Window::new("Remove download?")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ui.ctx(), |ui| {
                    ui.label("The video will be removed from this device. Your watch progress will be kept.");
                    ui.horizontal(|ui| {
                        if action(ui, "trash2", "Remove", true).clicked() {
                            self.worker.send(Command::RemoveDownload(id));
                            self.remove_download = None;
                        }
                        if action(ui, "x", "Cancel", false).clicked() {
                            self.remove_download = None;
                        }
                    });
                });
            if !open {
                self.remove_download = None;
            }
        }
    }
}

fn summary(entries: &[Entry]) -> String {
    let (mut count, mut bytes, mut pending) = (0, 0, 0);
    for entry in entries {
        match entry.state {
            State::Ready(n) => {
                count += 1;
                bytes += n;
            }
            State::Saving(..) | State::Queued => pending += 1,
            State::Failed(_) => {}
        }
    }
    let mut text = format!("{count} available offline · {} stored", size(bytes));
    if pending > 0 {
        text.push_str(&format!(
            " · {pending} pending · Keep Vela open until downloads finish."
        ));
    }
    text
}

enum RowAction {
    Play,
    Retry,
    Remove,
    Cancel,
}

fn download_row(ui: &mut Ui, entry: &Entry, provider: Option<&str>) -> Option<RowAction> {
    let mut clicked = None;
    ui.push_id(entry.id, |ui| {
        ui.separator();
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            let width = (ui.available_width() - 200.0).max(100.0);
            ui.allocate_ui_with_layout(vec2(width, 60.0), Layout::top_down(Align::LEFT), |ui| {
                download_info(ui, entry, provider)
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                match &entry.state {
                    State::Ready(_) => {
                        if icon_button(ui, "trash2", "Remove download").clicked() {
                            clicked = Some(RowAction::Remove);
                        }
                        if action(ui, "play", "Play offline", false).clicked() {
                            clicked = Some(RowAction::Play);
                        }
                    }
                    State::Failed(_) => {
                        if icon_button(ui, "x", "Dismiss").clicked() {
                            clicked = Some(RowAction::Cancel);
                        }
                        if action(ui, "refreshCw", "Retry", false).clicked() {
                            clicked = Some(RowAction::Retry);
                        }
                    }
                    _ => {
                        if action(ui, "x", "Cancel", false).clicked() {
                            clicked = Some(RowAction::Cancel);
                        }
                    }
                }
            });
        });
        ui.add_space(10.0);
    });
    clicked
}

fn download_info(ui: &mut Ui, entry: &Entry, provider: Option<&str>) {
    let label = provider.map_or_else(
        || entry.label.clone(),
        |name| format!("{} · {name}", entry.label),
    );
    ui.add(
        egui::Label::new(
            RichText::new(theme::display_text(&label))
                .size(13.0)
                .color(MUTED),
        )
        .truncate(),
    )
    .on_hover_text(label);
    ui.add(egui::Label::new(title(&entry.target.item.title, 17.0)).truncate())
        .on_hover_text(theme::display_text(&entry.target.item.title));
    let color = match entry.state {
        State::Failed(_) => Color32::from_rgb(240, 150, 132),
        State::Ready(_) => MUTED,
        _ => ACCENT,
    };
    ui.label(RichText::new(status(&entry.state)).size(14.0).color(color));
    if let State::Saving(done, Some(total)) = entry.state
        && total > 0
    {
        ui.add_space(5.0);
        detail_progress_bar(ui, done as f32 / total as f32, 4.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn download_actions_fit_narrow_and_wide_windows() {
        for width in [560.0, 840.0, 1280.0] {
            let ctx = egui::Context::default();
            theme::install(&ctx);
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(width, 900.))),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let available = ui.available_width();
                    for state in [
                        State::Ready(1 << 32),
                        State::Saving(1024, Some(4096)),
                        State::Saving(2048, None),
                        State::Queued,
                        State::Failed("The provider returned an empty or incomplete file.".into()),
                    ] {
                        let entry = Entry {
                            id: uuid::Uuid::new_v4(),
                            target: PlaybackTarget::catalog(CatalogItem {
                                title: "Very long episode title ".repeat(20),
                                ..Default::default()
                            }),
                            label: "A long series name ".repeat(20),
                            state,
                        };
                        let rect = ui
                            .scope(|ui| download_row(ui, &entry, Some("Provider")))
                            .response
                            .rect;
                        assert!(
                            rect.width() <= available + 1.0 && rect.height() < 160.0,
                            "{rect:?} in {available}"
                        );
                    }
                });
            });
        }
        assert!(!status(&State::Saving(203, None)).contains('%'));
    }
}
