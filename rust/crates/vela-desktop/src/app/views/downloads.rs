use super::*;
use crate::downloads::{Entry, EpisodeInfo, Progress, State};

fn episode_request(
    series: &CatalogItem,
    episode: &Episode,
) -> (PlaybackTarget, Option<EpisodeInfo>) {
    (
        PlaybackTarget::episode(episode),
        Some(EpisodeInfo {
            series_title: series.title.clone(),
            season: episode.season_number,
            number: episode.episode_number,
            poster_url: series
                .artwork_url
                .clone()
                .or_else(|| episode.artwork_url.clone()),
        }),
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

const DOWNLOAD_COLOR: Color32 = Color32::from_rgb(143, 183, 176);

fn compact_progress(progress: Progress) -> String {
    let mut text = match progress.fraction() {
        Some(fraction) => format!("{}%", (fraction * 100.0).floor() as u32),
        None if progress.bytes == 0 => "Connecting…".into(),
        None => size(progress.bytes),
    };
    if let Some(speed) = progress.bytes_per_second(Instant::now()) {
        text.push_str(&format!(" · {}/s", size(speed)));
    }
    text
}

fn status(state: &State) -> String {
    match state {
        State::Queued => "Queued".into(),
        State::Failed(reason) => reason.clone(),
        State::Ready(bytes) => format!("Available offline · {}", size(*bytes)),
        State::Saving(p) => {
            let compact = compact_progress(*p);
            if let Some((done, count)) = p.segments {
                format!(
                    "Downloading · {compact} · {done}/{count} segments · {}",
                    size(p.bytes)
                )
            } else if let Some(total) = p.total_bytes {
                format!(
                    "Downloading · {compact} · {} of {}",
                    size(p.bytes),
                    size(total)
                )
            } else if p.bytes > 0 {
                format!("Downloading · {compact}")
            } else {
                compact
            }
        }
    }
}

fn download_bar(ui: &mut Ui, fraction: f32) {
    ui.add_space(4.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
    ui.painter().rect_filled(rect, 2, BORDER);
    let mut fill = rect;
    fill.set_width(rect.width() * fraction.clamp(0.0, 1.0));
    ui.painter().rect_filled(fill, 2, DOWNLOAD_COLOR);
}

pub(super) fn inline_status(ui: &mut Ui, state: &State, compact: bool) {
    let (label, color) = match state {
        State::Saving(progress) if compact => (compact_progress(*progress), DOWNLOAD_COLOR),
        State::Saving(_) => (status(state), DOWNLOAD_COLOR),
        State::Queued => ("Queued for download".into(), MUTED),
        State::Ready(_) => ("Available offline".into(), DOWNLOAD_COLOR),
        State::Failed(_) => (
            "Download failed · Retry".into(),
            Color32::from_rgb(240, 150, 132),
        ),
    };
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(RichText::new(label).font(theme::medium(12.0)).color(color)).truncate(),
    )
    .on_hover_text(status(state));
    if let State::Saving(p) = state
        && let Some(fraction) = p.fraction()
    {
        download_bar(ui, fraction);
    }
}

#[derive(Default)]
pub(super) struct SeasonProgress {
    total: usize,
    ready: usize,
    queued: usize,
    failed: usize,
    active: Option<(i64, Progress)>,
}

impl SeasonProgress {
    fn add(&mut self, episode_number: i64, state: Option<&State>) {
        self.total += 1;
        match state {
            Some(State::Ready(_)) => self.ready += 1,
            Some(State::Queued) => self.queued += 1,
            Some(State::Failed(_)) => self.failed += 1,
            Some(State::Saving(p)) => self.active = Some((episode_number, *p)),
            None => {}
        }
    }

    fn fraction(&self) -> f32 {
        // Count each episode equally. Queued videos have no known size yet.
        let current = self
            .active
            .and_then(|(_, p)| p.fraction())
            .unwrap_or_default();
        (self.ready as f32 + current) / self.total.max(1) as f32
    }

    pub(super) fn show(&self, ui: &mut Ui) {
        if self.ready + self.queued + self.failed == 0 && self.active.is_none() {
            return;
        }
        let mut label = format!("{} of {} episodes offline", self.ready, self.total);
        if self.queued > 0 {
            label.push_str(&format!(" · {} queued", self.queued));
        }
        if self.failed > 0 {
            label.push_str(&format!(" · {} failed", self.failed));
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(label).size(13.0).color(MUTED));
            if let Some((number, progress)) = self.active {
                ui.label(
                    RichText::new(format!("Episode {number} · {}", compact_progress(progress)))
                        .font(theme::medium(13.0))
                        .color(DOWNLOAD_COLOR),
                );
            }
        });
        if self.active.is_some() || self.queued > 0 {
            download_bar(ui, self.fraction());
        }
    }
}

impl VelaApp {
    fn download_state(&self, target: &PlaybackTarget) -> Option<&State> {
        self.downloads
            .iter()
            .find(|e| e.matches(target))
            .map(|e| &e.state)
    }

    fn download_button(
        &self,
        ui: &mut Ui,
        request: (PlaybackTarget, Option<EpisodeInfo>),
        compact: bool,
    ) {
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
        let target = PlaybackTarget::catalog(item.clone());
        if let Some(state @ State::Saving(_)) = self.download_state(&target) {
            inline_status(ui, state, true);
        }
        self.download_button(ui, (target, None), false);
    }

    pub(super) fn download_season(
        &self,
        ui: &mut Ui,
        item: &CatalogItem,
        episodes: &[Episode],
        season: i64,
    ) -> SeasonProgress {
        let mut summary = SeasonProgress::default();
        let mut remaining = Vec::new();
        for episode in episodes.iter().filter(|e| e.season_number == season) {
            let state = self.episode_download_state(episode);
            summary.add(episode.episode_number, state);
            if matches!(state, None | Some(State::Failed(_))) {
                remaining.push(episode);
            }
        }
        let (icon, label) = if summary.ready == summary.total {
            ("checkCircle2", "Downloaded")
        } else if remaining.is_empty() {
            (
                "clock",
                if summary.active.is_some() {
                    "Downloading"
                } else {
                    "Queued"
                },
            )
        } else if remaining.len() == summary.failed {
            ("refreshCw", "Retry failed")
        } else {
            ("download", "Download season")
        };
        if action_enabled(ui, icon, label, false, !remaining.is_empty())
            .on_hover_text("Queue the remaining episodes in this season")
            .clicked()
        {
            let requests = remaining
                .into_iter()
                .map(|e| episode_request(item, e))
                .collect();
            self.worker.send(Command::Download(requests));
        }
        summary
    }

    pub(in crate::app) fn downloads_ui(&mut self, ui: &mut Ui) {
        egui::Frame::new().inner_margin(24.0).show(ui, |ui| {

            if self.download_series.as_ref().is_some_and(|(provider, series)| {
                !self.downloads.iter().any(|entry| series_key(entry) == Some((provider.as_str(), series.as_str())))
            }) {
                self.download_series = None;
            }
            if self.download_series.is_some() {
                let back = action(ui, "arrowLeft", "All downloads", false).clicked();
                if back || (self.remove_download.is_none() && ui.input(|i| i.key_pressed(egui::Key::Escape))) {
                    self.download_series = None;
                }
            }
            if self.download_series.is_none() {
                ui.label(title("Downloads", 28.0));
            }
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
            let mut shows = group_series(&self.downloads);
            let selected = self.download_series.clone();
            if selected.is_none() {
                ui.label(RichText::new(summary(self.downloads.iter())).color(MUTED));
                if self.downloads.iter().any(|e| matches!(e.state, State::Saving(_) | State::Queued)) {
                    ui.label(RichText::new("Keep Vela open until downloads finish.").size(13.0).color(MUTED));
                }
                ui.add_space(18.0);
            }
            egui::ScrollArea::vertical()
                .id_salt(("downloads", &selected))
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let mut season = None;
                    for entry in &self.downloads {
                        let provider = self.providers.iter()
                            .find(|p| p.id == entry.target.item.provider_id)
                            .map(|p| p.name.as_str());
                        if let Some(key) = series_key(entry) {
                            let Some(episodes) = shows.remove(&key) else { continue; };
                            if let Some((p, s)) = &selected && key != (p.as_str(), s.as_str()) { continue; }
                            let overview = selected.is_none();
                            if series_card(ui, &episodes, provider, &mut self.artwork, &self.db_path, overview) {
                                self.download_series = Some((key.0.to_owned(), key.1.to_owned()));
                            }
                            if overview { continue; }
                            for episode in episodes {
                                let number = episode.episode.as_ref().unwrap().season;
                                if season != Some(number) {
                                    season = Some(number);
                                    ui.add_space(14.0);
                                    ui.label(title(format!("Season {number}"), 20.0));
                                    ui.add_space(6.0);
                                }
                                handle_row(ui, episode, None, &self.worker, &mut self.remove_download);
                            }
                        } else if selected.is_none() {
                            handle_row(ui, entry, provider, &self.worker, &mut self.remove_download);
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

fn series_key(entry: &Entry) -> Option<(&str, &str)> {
    entry.episode.as_ref()?;
    Some((
        &entry.target.item.provider_id,
        entry.target.series_id.as_deref()?,
    ))
}

fn group_series(entries: &[Entry]) -> BTreeMap<(&str, &str), Vec<&Entry>> {
    let mut groups = BTreeMap::new();
    for entry in entries {
        if let Some(key) = series_key(entry) {
            groups.entry(key).or_insert_with(Vec::new).push(entry);
        }
    }
    for episodes in groups.values_mut() {
        episodes.sort_by_key(|e| e.episode.as_ref().map(|info| (info.season, info.number)));
    }
    groups
}

fn series_card(
    ui: &mut Ui,
    episodes: &[&Entry],
    provider: Option<&str>,
    artwork: &mut crate::artwork::Artwork,
    catalog: &std::path::Path,
    clickable: bool,
) -> bool {
    let info = episodes[0].episode.as_ref().unwrap();
    let name = &info.series_title;
    let response = egui::Frame::new()
        .fill(PANEL)
        .corner_radius(10)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (poster, _) = ui.allocate_exact_size(vec2(76.0, 114.0), Sense::hover());
                if ui.is_rect_visible(poster) {
                    let texture = if let Some(saved) = episodes.iter().find(|e| e.has_poster) {
                        artwork.saved_poster(ui.ctx(), catalog, saved.id)
                    } else {
                        episodes
                            .iter()
                            .find_map(|e| e.episode.as_ref()?.poster_url.as_deref())
                            .and_then(|url| artwork.texture(ui.ctx(), url))
                    };
                    ui.painter().rect_filled(poster, 5, BG);
                    if let Some(texture) = texture {
                        let image = texture.size_vec2();
                        let scale = (poster.width() / image.x).min(poster.height() / image.y);
                        egui::Image::new(&texture)
                            .corner_radius(5)
                            .paint_at(ui, Rect::from_center_size(poster.center(), image * scale));
                    } else {
                        ui.painter().text(
                            poster.center(),
                            Align2::CENTER_CENTER,
                            glyph("library"),
                            FontId::new(28.0, egui::FontFamily::Name("Vela Lucide".into())),
                            MUTED,
                        );
                    }
                }
                ui.add_space(10.0);
                let width = (ui.available_width() - if clickable { 62.0 } else { 0.0 }).max(100.0);
                ui.allocate_ui_with_layout(
                    vec2(width, 92.0),
                    Layout::top_down(Align::LEFT),
                    |ui| {
                        ui.set_width(width);
                        let label =
                            provider.map_or_else(|| "Series".into(), |p| format!("Series · {p}"));
                        ui.add(
                            egui::Label::new(
                                RichText::new(theme::display_text(&label))
                                    .size(13.0)
                                    .color(MUTED),
                            )
                            .truncate(),
                        );
                        ui.add(egui::Label::new(title(name, 21.0)).truncate())
                            .on_hover_text(name);
                        ui.label(
                            RichText::new(summary(episodes.iter().copied()))
                                .size(14.0)
                                .color(MUTED),
                        );
                        if let Some(active) = episodes
                            .iter()
                            .find(|e| matches!(e.state, State::Saving(_)))
                        {
                            let episode = active.episode.as_ref().unwrap();
                            if let State::Saving(p) = active.state {
                                ui.label(
                                    RichText::new(format!(
                                        "S{:02} E{:02} · {}",
                                        episode.season,
                                        episode.number,
                                        compact_progress(p)
                                    ))
                                    .size(13.0)
                                    .color(DOWNLOAD_COLOR),
                                );
                                if let Some(fraction) = p.fraction() {
                                    download_bar(ui, fraction);
                                }
                            }
                        }
                    },
                );
                if clickable {
                    ui.label(theme::icon("chevronRight").color(ACCENT));
                }
            });
        })
        .response;
    ui.add_space(10.0);
    if !clickable {
        return false;
    }
    let response = response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Open downloads for {name}"),
        )
    });
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            10,
            Stroke::new(1.0_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    response.clicked()
}

fn handle_row(
    ui: &mut Ui,
    entry: &Entry,
    provider: Option<&str>,
    worker: &Worker,
    remove: &mut Option<uuid::Uuid>,
) {
    match download_row(ui, entry, provider) {
        Some(RowAction::Play) => {
            let mut target = entry.target.clone();
            target.offline_only = true;
            worker.send(Command::Prepare(target));
        }
        Some(RowAction::Retry) => worker.send(Command::Download(vec![(
            entry.target.clone(),
            entry.episode.clone(),
        )])),
        Some(RowAction::Remove) => *remove = Some(entry.id),
        Some(RowAction::Cancel) => worker.send(Command::RemoveDownload(entry.id)),
        None => {}
    }
}

fn summary<'a>(entries: impl Iterator<Item = &'a Entry>) -> String {
    let (mut count, mut bytes, mut pending, mut failed) = (0, 0, 0, 0);
    for entry in entries {
        match entry.state {
            State::Ready(n) => {
                count += 1;
                bytes += n;
            }
            State::Saving(..) | State::Queued => pending += 1,
            State::Failed(_) => failed += 1,
        }
    }
    let mut text = format!("{count} available offline · {} stored", size(bytes));
    if failed > 0 {
        text.push_str(&format!(" · {failed} failed"));
    }
    if pending > 0 {
        text.push_str(&format!(" · {pending} pending"));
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
    let label = if let Some(info) = &entry.episode {
        format!("Episode {}", info.number)
    } else {
        provider.map_or_else(|| "Movie".into(), |name| format!("Movie · {name}"))
    };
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
        State::Saving(_) => DOWNLOAD_COLOR,
        _ => ACCENT,
    };
    ui.label(RichText::new(status(&entry.state)).size(14.0).color(color));
    if let State::Saving(p) = entry.state
        && let Some(fraction) = p.fraction()
    {
        download_bar(ui, fraction);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offline_series_are_provider_scoped_and_sorted_numerically() {
        let episode = |provider: &str, series: &str, season, number| {
            let (target, episode) = episode_request(
                &CatalogItem {
                    title: "Same title".into(),
                    ..Default::default()
                },
                &Episode {
                    provider_id: provider.into(),
                    series_id: series.into(),
                    season_number: season,
                    episode_number: number,
                    ..Default::default()
                },
            );
            Entry {
                id: uuid::Uuid::new_v4(),
                target,
                episode,
                has_poster: false,
                state: State::Ready(50),
            }
        };
        let entries = vec![
            episode("a", "show", 10, 1),
            episode("b", "show", 1, 1),
            episode("a", "show", 2, 12),
            episode("a", "other", 2, 1),
            episode("a", "show", 2, 3),
            Entry {
                id: uuid::Uuid::new_v4(),
                target: PlaybackTarget::catalog(CatalogItem::default()),
                episode: None,
                has_poster: false,
                state: State::Queued,
            },
        ];
        let groups = group_series(&entries);
        assert_eq!(groups.len(), 3);
        let ids: Vec<_> = groups[&("a", "show")].iter().map(|e| e.id).collect();
        assert_eq!(ids, [entries[4].id, entries[2].id, entries[0].id]);
    }

    #[test]
    fn download_labels_show_speed_and_only_known_percentages() {
        let mut p = Progress {
            bytes: 4 << 20,
            rate: Some((Instant::now(), 2 << 20)),
            ..Default::default()
        };
        assert_eq!(compact_progress(p), "4.0 MiB · 2.0 MiB/s");
        p.total_bytes = Some(16 << 20);
        assert_eq!(compact_progress(p), "25% · 2.0 MiB/s");
        p.total_bytes = None;
        p.segments = Some((3, 5));
        assert_eq!(
            status(&State::Saving(p)),
            "Downloading · 60% · 2.0 MiB/s · 3/5 segments · 4.0 MiB"
        );
        assert!(!status(&State::Ready(p.bytes)).contains("/s"));
    }

    #[test]
    fn season_weights_each_episode_equally_and_only_counts_ready_as_offline() {
        let mut season = SeasonProgress::default();
        season.add(1, Some(&State::Ready(1 << 30)));
        season.add(
            2,
            Some(&State::Saving(Progress {
                segments: Some((2, 4)),
                ..Default::default()
            })),
        );
        season.add(3, Some(&State::Queued));
        season.add(4, Some(&State::Failed("Interrupted".into())));
        season.add(5, None);
        assert_eq!(season.ready, 1);
        assert_eq!(season.queued, 1);
        assert_eq!(season.failed, 1);
        assert_eq!(season.active.unwrap().0, 2);
        assert_eq!(season.fraction(), 0.3);
    }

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
                        State::Saving(Progress {
                            bytes: 1024,
                            total_bytes: Some(4096),
                            rate: Some((Instant::now(), 5242880)),
                            ..Default::default()
                        }),
                        State::Saving(Progress {
                            bytes: 2048,
                            ..Default::default()
                        }),
                        State::Queued,
                        State::Failed("The provider returned an empty or incomplete file.".into()),
                    ] {
                        let entry = Entry {
                            id: uuid::Uuid::new_v4(),
                            target: PlaybackTarget::catalog(CatalogItem {
                                title: "Very long episode title ".repeat(20),
                                ..Default::default()
                            }),
                            episode: None,
                            has_poster: false,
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
        assert!(
            !status(&State::Saving(Progress {
                bytes: 203,
                ..Default::default()
            }))
            .contains('%')
        );
    }
}
