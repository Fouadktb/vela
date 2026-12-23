//! The catalog worker owns the queue. One background transfer streams to disk,
//! and only the catalog worker can publish a completed file or delete it.
mod hls;
mod progress;
use crate::worker::PlaybackTarget;
use anyhow::{Result, bail, ensure};
use progress::Meter;
pub use progress::Progress;
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::CONTENT_RANGE,
};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use uuid::Uuid;
use vela_core::{CatalogItem, Provider, imports};

#[derive(Clone, Debug)]
pub enum State {
    Queued,
    Saving(Progress),
    Ready(u64),
    Failed(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpisodeInfo {
    pub series_title: String,
    pub season: i64,
    pub number: i64,
    #[serde(skip)]
    pub poster_url: Option<String>,
}

impl EpisodeInfo {
    // Earlier v0.5.6 builds saved only the display label.
    fn from_label(label: &str) -> Option<Self> {
        let (title, numbers) = label.rsplit_once(" · S")?;
        let (season, number) = numbers.split_once(" E")?;
        Some(Self {
            series_title: title.to_owned(),
            season: season.parse().ok()?,
            number: number.parse().ok()?,
            poster_url: None,
        })
    }

    fn label(&self) -> String {
        format!(
            "{} · S{:02} E{:02}",
            self.series_title, self.season, self.number
        )
    }
}

#[derive(Clone)]
pub struct Entry {
    pub id: Uuid,
    pub target: PlaybackTarget,
    pub episode: Option<EpisodeInfo>,
    pub has_poster: bool,
    pub state: State,
}

impl Entry {
    fn pin_poster(&mut self, root: &Path) {
        if let Some(url) = self.episode.as_ref().and_then(|e| e.poster_url.as_deref()) {
            self.has_poster = crate::artwork::pin_poster(root, self.id, url);
        }
    }

    pub fn matches(&self, target: &PlaybackTarget) -> bool {
        let saved = &self.target;
        saved.item.provider_id == target.item.provider_id
            && saved.item.content_type == target.item.content_type
            && saved.item.id == target.item.id
            && saved.series_id == target.series_id
            && saved.season_id == target.season_id
    }
}

// Explicit allowlist. Provider URLs, headers and credentials stay out of sidecars.
#[derive(Serialize, Deserialize)]
struct Metadata {
    provider_id: String,
    kind: String,
    item_id: String,
    title: String,
    series_id: Option<String>,
    season_id: Option<String>,
    label: String,
    episode: Option<EpisodeInfo>,
    bytes: u64,
    saved_at: i64,
}

pub struct Library {
    root: PathBuf,
    pub entries: Vec<Entry>,
    active: Option<(Uuid, Arc<AtomicBool>)>,
}

impl Library {
    pub fn open(catalog: &Path) -> Self {
        Self {
            root: catalog.with_file_name("downloads"),
            entries: Vec::new(),
            active: None,
        }
    }

    pub fn load(&mut self) -> Result<()> {
        let root = &self.root;
        let mut saved = Vec::new();
        if root.try_exists()? {
            for file in fs::read_dir(root)? {
                let path = file?.path();
                let Some(id) = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(|s| Uuid::parse_str(s).ok())
                else {
                    continue;
                };
                if path == root.join(format!("{id}.part")) {
                    // Leave recent writes alone in case another Vela window is downloading.
                    if let Ok(modified) = path.metadata().and_then(|m| m.modified())
                        && modified
                            .elapsed()
                            .is_ok_and(|age| age > Duration::from_secs(86400))
                    {
                        let _ = remove_path(&path);
                    }
                    continue;
                }
                if path != root.join(format!("{id}.json")) {
                    continue;
                }
                let Ok(data) = fs::read(&path) else { continue };
                let Ok(meta) = serde_json::from_slice::<Metadata>(&data) else {
                    continue;
                };
                if media_path(&path, meta.bytes).is_none()
                    || !matches!(meta.kind.as_str(), "movie" | "episode")
                {
                    continue;
                }
                let mut target = PlaybackTarget::catalog(CatalogItem {
                    provider_id: meta.provider_id,
                    content_type: meta.kind,
                    id: meta.item_id,
                    title: meta.title,
                    ..Default::default()
                });
                target.series_id = meta.series_id;
                target.season_id = meta.season_id;
                saved.push((
                    meta.saved_at,
                    Entry {
                        id,
                        target,
                        episode: meta
                            .episode
                            .or_else(|| EpisodeInfo::from_label(&meta.label)),
                        has_poster: path.with_extension("png").is_file(),
                        state: State::Ready(meta.bytes),
                    },
                ));
            }
        }
        saved.sort_by_key(|(time, _)| *time);
        self.entries = saved.into_iter().map(|(_, entry)| entry).collect();
        Ok(())
    }

    // Backfill older downloads from the local catalog without calling the provider.
    pub fn restore_posters(&mut self, store: &vela_core::store::Store) {
        let mut urls = std::collections::HashMap::new();
        for entry in &mut self.entries {
            if entry.has_poster {
                continue;
            }
            let (Some(info), Some(series)) = (&mut entry.episode, &entry.target.series_id) else {
                continue;
            };
            let provider = &entry.target.item.provider_id;
            info.poster_url = urls
                .entry((provider.clone(), series.clone()))
                .or_insert_with(|| {
                    store
                        .item(provider, "series", series)
                        .ok()
                        .flatten()
                        .and_then(|item| item.artwork_url)
                })
                .clone();
            entry.pin_poster(&self.root);
        }
    }

    pub fn enqueue(
        &mut self,
        mut target: PlaybackTarget,
        episode: Option<EpisodeInfo>,
        provider: &Provider,
    ) -> Result<()> {
        ensure!(
            matches!(target.item.content_type.as_str(), "movie" | "episode"),
            "Only movies and episodes can be downloaded."
        );
        if let Some(existing) = self.entries.iter().find(|e| e.matches(&target)) {
            if !matches!(existing.state, State::Failed(_)) {
                return Ok(());
            }
            self.remove(existing.id)?;
        }
        if target.item.stream_url.is_none()
            && let Some(data) = &target.item.stream_json
        {
            target.item.stream_url =
                imports::resolve_stream_url(provider, data, &target.item.content_type).ok();
        }
        self.entries.push(Entry {
            id: Uuid::new_v4(),
            target,
            episode,
            has_poster: false,
            state: State::Queued,
        });
        Ok(())
    }

    pub fn start_next(&mut self, send: impl Fn(Update) + Send + 'static) {
        if self.active.is_some() {
            return;
        }
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| matches!(e.state, State::Queued))
        else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let id = entry.id;
        self.active = Some((id, cancel.clone()));
        entry.state = State::Saving(Progress::default());
        let source = entry.target.item.stream_url.clone().unwrap_or_default();
        let root = self.root.clone();
        std::thread::spawn(move || {
            let result = transfer(&root, id, &source, &cancel, |progress| {
                send(Update::Progress(id, progress))
            });
            send(Update::Finished(id, result));
        });
    }

    pub fn update(&mut self, update: Update) {
        match update {
            Update::Progress(id, progress) => {
                if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
                    entry.state = State::Saving(progress);
                }
            }
            Update::Finished(id, result) => {
                self.active = None;
                if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
                    entry.state = match result.and_then(|stage| stage.publish(entry)) {
                        Ok(bytes) => {
                            entry.pin_poster(&self.root);
                            State::Ready(bytes)
                        }
                        Err(error) => State::Failed(error.to_string()),
                    };
                }
            }
        }
    }

    pub fn remove(&mut self, id: Uuid) -> Result<()> {
        let Some(index) = self.entries.iter().position(|e| e.id == id) else {
            return Ok(());
        };
        if let Some((active, cancel)) = &self.active
            && *active == id
        {
            cancel.store(true, Ordering::Relaxed);
        }
        for ext in ["png", "video", "hls", "json", "part"] {
            let path = self.root.join(format!("{id}.{ext}"));
            if let Err(e) = remove_path(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                bail!("Could not remove the download. Check file permissions and try again.");
            }
        }
        self.entries.remove(index);
        Ok(())
    }

    pub fn clear(&mut self, provider: Option<&str>) -> Result<()> {
        let ids = self
            .entries
            .iter()
            .filter(|e| provider.is_none_or(|p| e.target.item.provider_id == p))
            .map(|e| e.id)
            .collect::<Vec<_>>();
        for id in ids {
            self.remove(id)?;
        }
        Ok(())
    }

    pub fn local_path(&self, target: &PlaybackTarget) -> Option<String> {
        let entry = self.entries.iter().find(|e| e.matches(target))?;
        let State::Ready(bytes) = entry.state else {
            return None;
        };
        let path = self.root.join(format!("{}.video", entry.id));
        media_path(&path, bytes).map(|p| p.to_string_lossy().into_owned())
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        if let Some((id, cancel)) = &self.active {
            cancel.store(true, Ordering::Relaxed);
            let _ = remove_path(&self.root.join(format!("{id}.part")));
        }
    }
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn media_path(path: &Path, bytes: u64) -> Option<PathBuf> {
    let video = path.with_extension("video");
    if bytes > 0
        && video
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == bytes)
    {
        return Some(video);
    }
    let bundle = path.with_extension("hls");
    (bundle_bytes(&bundle).ok()? == bytes).then(|| bundle.join("index.m3u8"))
}

fn bundle_bytes(path: &Path) -> Result<u64> {
    ensure!(path.symlink_metadata()?.is_dir(), "Missing HLS download.");
    let mut total = 0;
    let mut index = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        ensure!(meta.is_file() && meta.len() > 0, "Incomplete HLS download.");
        index |= entry.file_name() == "index.m3u8";
        total += meta.len();
    }
    ensure!(index, "Missing HLS playlist.");
    Ok(total)
}

pub enum Update {
    Progress(Uuid, Progress),
    Finished(Uuid, Result<Stage>),
}

pub struct Stage {
    hls: bool,
    path: PathBuf,
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = remove_path(&self.path);
    }
}
impl Stage {
    fn publish(self, entry: &Entry) -> Result<u64> {
        let (bytes, extension) = if self.hls {
            (bundle_bytes(&self.path)?, "hls")
        } else {
            (self.path.metadata()?.len(), "video")
        };
        let target = &entry.target;
        let meta = Metadata {
            provider_id: target.item.provider_id.clone(),
            kind: target.item.content_type.clone(),
            item_id: target.item.id.clone(),
            title: target.item.title.clone(),
            series_id: target.series_id.clone(),
            season_id: target.season_id.clone(),
            label: entry
                .episode
                .as_ref()
                .map_or_else(|| "Movie".into(), EpisodeInfo::label),
            episode: entry.episode.clone(),
            bytes,
            saved_at: chrono::Utc::now().timestamp_millis(),
        };
        let manifest = self.path.with_extension("json");
        fs::write(&manifest, serde_json::to_vec(&meta)?)?;
        if let Err(error) = fs::rename(&self.path, self.path.with_extension(extension)) {
            let _ = fs::remove_file(manifest);
            return Err(error.into());
        }
        Ok(bytes)
    }
}

// Some providers send Content-Range even for an ordinary GET of the entire
// file. Only accept that when the range proves the full size. The caller must
// also compare it with the bytes read, even without a Content-Length header.
fn complete_length(response: &Response) -> Result<Option<u64>> {
    let status = response.status();
    ensure!(
        matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT),
        "The provider rejected the download (HTTP {}).",
        status.as_u16()
    );
    let mut ranges = response.headers().get_all(CONTENT_RANGE).iter();
    let Some(value) = ranges.next() else {
        ensure!(
            status == StatusCode::OK,
            "The provider only returned part of the file."
        );
        return Ok(response.content_length());
    };
    let total = value.to_str().ok().and_then(full_range_size);
    ensure!(
        ranges.next().is_none()
            && total.is_some()
            && response.content_length().is_none_or(|n| Some(n) == total),
        "The provider returned an incomplete or inconsistent file range."
    );
    Ok(total)
}

fn full_range_size(value: &str) -> Option<u64> {
    let (unit, range) = value.split_once(' ')?;
    let (span, total) = range.trim_start().split_once('/')?;
    let (first, last) = span.split_once('-')?;
    if !unit.eq_ignore_ascii_case("bytes")
        || ![first, last, total]
            .iter()
            .all(|s| s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let size = total.parse::<u64>().ok()?;
    (first.parse::<u64>().ok()? == 0 && last.parse::<u64>().ok()?.checked_add(1)? == size)
        .then_some(size)
}

fn transfer(
    root: &Path,
    id: Uuid,
    source: &str,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
) -> Result<Stage> {
    let url = url::Url::parse(source)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| anyhow::anyhow!("A direct HTTP or HTTPS video link is required."))?;
    let client = Client::builder()
        .user_agent("VLC/3.0.20 LibVLC/3.0.20")
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|_| anyhow::anyhow!("Could not reach the provider. Check your connection."))?;
    let total = complete_length(&response)?;
    // Check actual container bytes, including when a server labels a playlist
    // or an authentication page as application/octet-stream.
    let mut prefix = [0; 16];
    response
        .read_exact(&mut prefix)
        .map_err(|_| anyhow::anyhow!("The provider returned an empty or incomplete file."))?;
    let is_hls = prefix
        .strip_prefix(b"\xef\xbb\xbf")
        .unwrap_or(&prefix)
        .trim_ascii_start()
        .starts_with(b"#EXTM3U");
    ensure!(
        is_hls || video_header(&prefix),
        "This stream cannot be saved. Choose a video file or a finished HLS stream."
    );
    ensure!(!cancel.load(Ordering::Relaxed), "Download canceled.");
    let mut directory = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
    directory.recursive(true).create(root)?;
    let path = root.join(format!("{id}.part"));
    let stage = Stage { hls: is_hls, path };
    if is_hls {
        hls::save(
            &client,
            response,
            &prefix,
            total,
            &stage.path,
            cancel,
            &mut progress,
        )?;
        return Ok(stage);
    }
    let mut file = File::create_new(&stage.path)?;
    let mut buffer = vec![0u8; 128 * 1024];
    file.write_all(&prefix)?;
    let mut meter = Meter::new(&mut progress, total);
    meter.received(prefix.len());
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Download canceled.");
        let n = response.read(&mut buffer).map_err(|_| {
            anyhow::anyhow!("Transfer interrupted. Check your connection and retry.")
        })?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n])?;
        meter.received(n);
    }
    ensure!(
        total.is_none_or(|len| len == meter.bytes()),
        "The provider returned an empty or incomplete file."
    );
    file.sync_all()?;
    Ok(stage)
}

fn video_header(bytes: &[u8; 16]) -> bool {
    matches!(&bytes[4..8], b"ftyp"|b"moov"|b"mdat"|b"wide"|b"free") // MP4, MOV
        || bytes.starts_with(&[0x1a,0x45,0xdf,0xa3]) // Matroska, WebM
        || (bytes.starts_with(b"RIFF") && &bytes[8..12]==b"AVI ")
        || bytes.starts_with(b"FLV")
        || bytes.starts_with(&[0,0,1,0xba]) // MPEG program stream
        || bytes.starts_with(&[0x30,0x26,0xb2,0x75,0x8e,0x66,0xcf,0x11]) // ASF
        || (bytes[0]==0x47 && bytes[1]&0x80==0 && bytes[3]&0x30!=0) // MPEG-TS
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_episode_sidecars_restore_show_and_episode_numbers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let mut library = Library::open(&temp.path().join("catalog.sqlite"));
        fs::create_dir(&library.root)?;
        let id = Uuid::new_v4();
        fs::write(library.root.join(format!("{id}.video")), b"video")?;
        fs::write(
            library.root.join(format!("{id}.json")),
            r#"{"provider_id":"p","kind":"episode","item_id":"ep","title":"Pilot","series_id":"show","season_id":"a","label":"A · Series · S02 E101","bytes":5,"saved_at":1}"#,
        )?;
        library.load()?;
        let info = library.entries[0].episode.as_ref().unwrap();
        assert_eq!(info.series_title, "A · Series");
        assert_eq!((info.season, info.number), (2, 101));
        assert!(info.poster_url.is_none());
        Ok(())
    }
}
