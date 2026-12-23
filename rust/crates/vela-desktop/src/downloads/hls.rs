//! Materialize a finite HLS presentation as local, byte-ranged tracks. Generate
//! playlists from typed fields so provider URLs and tags never reach disk.
use super::{Meter, Progress};
use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use anyhow::{Result, anyhow, bail, ensure};
use quick_m3u8::{
    HlsLine, Reader,
    config::ParsingOptionsBuilder,
    tag::{
        KnownTag,
        hls::{EnumeratedString::Known, MediaType, Method, Tag},
    },
};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{CONTENT_RANGE, RANGE},
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};
use url::Url;

const MAX_PLAYLIST: u64 = 4 << 20;
const MAX_PART: u64 = 128 << 20;
const INVALID: &str = "The provider returned an invalid HLS playlist.";
const UNSUPPORTED: &str = "This HLS stream uses unsupported encryption or DRM.";
const INCOMPLETE: &str = "An HLS segment is missing or incomplete. Retry the download.";

struct Key {
    url: Url,
    iv: Option<[u8; 16]>,
}

struct Part {
    url: Url,
    range: Option<(u64, u64)>, // first byte and length
    key: Option<Rc<Key>>,
    sequence: u64,
    duration: Option<f64>, // None denotes an initialization section.
    discontinuity: bool,
}

struct Variant {
    url: Url,
    bandwidth: u64,
    video: bool,
    audio: Option<String>,
}

enum Playlist {
    Master(Variant, Option<Url>),
    Media(Vec<Part>),
}

fn resolve(base: &Url, uri: &str) -> Result<Url> {
    ensure!(!uri.is_empty() && !uri.contains("{$"), "{INVALID}");
    let url = base.join(uri).map_err(|_| anyhow!(INVALID))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.as_str().len() <= 16384,
        "{INVALID}"
    );
    Ok(url)
}

fn parse(base: &Url, body: &[u8]) -> Result<Playlist> {
    let text = std::str::from_utf8(body)
        .map_err(|_| anyhow!(INVALID))?
        .trim_start_matches('\u{feff}')
        .trim_start();
    ensure!(text.lines().next() == Some("#EXTM3U"), "{INVALID}");
    let options = ParsingOptionsBuilder::new()
        .with_parsing_for_stream_inf()
        .with_parsing_for_media()
        .with_parsing_for_inf()
        .with_parsing_for_media_sequence()
        .with_parsing_for_key()
        .with_parsing_for_map()
        .with_parsing_for_byterange()
        .with_parsing_for_discontinuity()
        .with_parsing_for_endlist()
        .with_parsing_for_gap()
        .with_parsing_for_skip()
        .with_parsing_for_i_frames_only()
        .build();
    let mut reader = Reader::from_str(text, options);
    let mut best: Option<Variant> = None;
    let mut stream = None;
    let mut audio = Vec::new();
    let mut parts: Vec<Part> = Vec::new();
    let mut end = false;
    let mut sequence = 0;
    let mut key: Option<Rc<Key>> = None;
    let mut duration = None;
    let mut discontinuity = false;
    let mut range = None;
    let mut url_bytes = 0;
    while let Some(line) = reader.read_line().map_err(|_| anyhow!(INVALID))? {
        match line {
            HlsLine::KnownTag(KnownTag::Hls(tag)) => match tag {
                Tag::StreamInf(info) => {
                    ensure!(stream.is_none(), "{INVALID}");
                    stream = Some((
                        info.bandwidth(),
                        info.resolution().is_some(),
                        info.audio().map(str::to_owned),
                    ));
                }
                Tag::Media(m) if m.media_type() == Known(MediaType::Audio) => {
                    audio.push((
                        m.group_id().to_owned(),
                        m.default(),
                        m.uri().map(str::to_owned),
                    ));
                }
                Tag::MediaSequence(n) => sequence = n.media_sequence(),
                Tag::Endlist(_) => end = true,
                Tag::Inf(info) => {
                    ensure!(
                        duration.is_none() && info.duration().is_finite() && info.duration() > 0.,
                        "{INVALID}"
                    );
                    duration = Some(info.duration());
                }
                Tag::Discontinuity(_) => discontinuity = true,
                Tag::Gap(_) | Tag::Skip(_) | Tag::IFramesOnly(_) => {
                    bail!("Incomplete HLS playlists cannot be saved.")
                }
                Tag::Byterange(r) => range = Some((r.offset(), r.length())),
                Tag::Key(k) => {
                    key = match k.method() {
                        Known(Method::None) => None,
                        Known(Method::Aes128) if k.keyformat() == "identity" => {
                            let iv = k
                                .iv()
                                .map(|value| {
                                    let hex = value
                                        .strip_prefix("0x")
                                        .or_else(|| value.strip_prefix("0X"))
                                        .ok_or_else(|| anyhow!(INVALID))?;
                                    Ok::<_, anyhow::Error>(
                                        u128::from_str_radix(hex, 16)
                                            .map_err(|_| anyhow!(INVALID))?
                                            .to_be_bytes(),
                                    )
                                })
                                .transpose()?;
                            Some(Rc::new(Key {
                                url: resolve(base, k.uri().ok_or_else(|| anyhow!(INVALID))?)?,
                                iv,
                            }))
                        }
                        _ => bail!("{UNSUPPORTED}"),
                    };
                }
                Tag::Map(m) => {
                    ensure!(key.as_ref().is_none_or(|k| k.iv.is_some()), "{INVALID}");
                    let url = resolve(base, m.uri())?;
                    url_bytes += url.as_str().len();
                    parts.push(Part {
                        url,
                        range: m.byterange().map(|r| (r.offset, r.length)),
                        key: key.clone(),
                        sequence,
                        duration: None,
                        discontinuity: std::mem::take(&mut discontinuity),
                    });
                }
                _ => {}
            },
            HlsLine::Uri(uri) => {
                let url = resolve(base, uri.trim())?;
                url_bytes += url.as_str().len();
                if let Some((bandwidth, video, audio)) = stream.take() {
                    if best
                        .as_ref()
                        .is_none_or(|v| (video, bandwidth) > (v.video, v.bandwidth))
                    {
                        best = Some(Variant {
                            url,
                            bandwidth,
                            video,
                            audio,
                        });
                    }
                    continue;
                }
                ensure!(duration.is_some(), "{INVALID}");
                let range = match range.take() {
                    Some((None, length)) => {
                        let (start, len) = parts
                            .last()
                            .filter(|p| p.url == url && p.duration.is_some())
                            .and_then(|p| p.range)
                            .ok_or_else(|| anyhow!(INVALID))?;
                        Some((
                            start.checked_add(len).ok_or_else(|| anyhow!(INVALID))?,
                            length,
                        ))
                    }
                    Some((Some(offset), length)) => Some((offset, length)),
                    None => None,
                };
                parts.push(Part {
                    url,
                    range,
                    key: key.clone(),
                    sequence,
                    duration: duration.take(),
                    discontinuity: std::mem::take(&mut discontinuity),
                });
                sequence = sequence.checked_add(1).ok_or_else(|| anyhow!(INVALID))?;
            }
            _ => {}
        }
        ensure!(
            parts.len() <= 50000 && url_bytes <= 32 << 20,
            "HLS playlist is too large."
        );
    }
    ensure!(
        stream.is_none() && duration.is_none() && range.is_none(),
        "{INVALID}"
    );
    if let Some(variant) = best {
        ensure!(parts.is_empty(), "{INVALID}");
        let mut selected = None;
        if let Some(group) = &variant.audio {
            let (_, _, uri) = audio
                .iter()
                .filter(|(id, _, _)| id == group)
                .max_by_key(|(_, default, _)| *default)
                .ok_or_else(|| anyhow!(INVALID))?;
            selected = uri.as_deref().map(|uri| resolve(base, uri)).transpose()?;
        }
        return Ok(Playlist::Master(variant, selected));
    }
    ensure!(
        end,
        "Only finished HLS movies and episodes can be downloaded. Live playlists are unsupported."
    );
    ensure!(parts.iter().any(|p| p.duration.is_some()), "{INVALID}");
    Ok(Playlist::Media(parts))
}

fn read_limited(
    input: impl Read,
    limit: u64,
    expected: Option<u64>,
    cancel: &AtomicBool,
    mut received: impl FnMut(usize),
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 32768];
    let limit = expected.map_or(limit, |n| n.min(limit));
    let mut input = input.take(limit + 1);
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Download canceled.");
        let n = input.read(&mut buffer).map_err(|_| anyhow!(INCOMPLETE))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..n]);
        received(n);
    }
    ensure!(
        !bytes.is_empty() && bytes.len() as u64 <= limit,
        "Invalid or oversized HLS resource."
    );
    ensure!(
        expected.is_none_or(|n| n == bytes.len() as u64),
        "{INCOMPLETE}"
    );
    Ok(bytes)
}

struct Transfer<'a> {
    client: &'a Client,
    cancel: &'a AtomicBool,
    directory: &'a Path,
    meter: Meter<'a>,
    key: Option<(Url, [u8; 16])>,
}

impl Transfer<'_> {
    fn request(&self, url: &Url, range: Option<(u64, u64)>) -> Result<(Response, Option<u64>)> {
        ensure!(!self.cancel.load(Ordering::Relaxed), "Download canceled.");
        let mut request = self.client.get(url.clone());
        let expected = if let Some((offset, len)) = range {
            ensure!((1..=MAX_PART).contains(&len), "{INVALID}");
            let end = offset
                .checked_add(len - 1)
                .ok_or_else(|| anyhow!(INVALID))?;
            request = request.header(RANGE, format!("bytes={offset}-{end}"));
            Some((format!("bytes {offset}-{end}/"), len))
        } else {
            None
        };
        let response = request.send().map_err(|_| anyhow!(INCOMPLETE))?;
        let length = if let Some((prefix, len)) = expected {
            ensure!(
                response.status() == StatusCode::PARTIAL_CONTENT
                    && response
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.starts_with(&prefix)),
                "{INCOMPLETE}"
            );
            Some(len)
        } else {
            super::complete_length(&response)?
        };
        Ok((response, length))
    }

    fn media(&self, url: &Url) -> Result<Vec<Part>> {
        let (response, length) = self.request(url, None)?;
        let base = response.url().clone();
        let data = read_limited(response, MAX_PLAYLIST, length, self.cancel, |_| {})?;
        match parse(&base, &data)? {
            Playlist::Media(parts) => Ok(parts),
            Playlist::Master(..) => bail!("Nested HLS master playlists are unsupported."),
        }
    }

    fn part(&mut self, part: &Part) -> Result<Vec<u8>> {
        let (response, length) = self.request(&part.url, part.range)?;
        let mut bytes = read_limited(response, MAX_PART, length, self.cancel, |n| {
            self.meter.received(n)
        })?;
        // Standard identity-key HLS only. Never persist provider keys or key URLs.
        if let Some(key) = &part.key {
            if self.key.as_ref().is_none_or(|(url, _)| url != &key.url) {
                let (response, length) = self.request(&key.url, None)?;
                let data = read_limited(response, 16, length, self.cancel, |_| {})?;
                self.key = Some((
                    key.url.clone(),
                    data.try_into().map_err(|_| anyhow!(INCOMPLETE))?,
                ));
            }
            let secret = &self.key.as_ref().unwrap().1;
            let iv = key
                .iv
                .unwrap_or_else(|| u128::from(part.sequence).to_be_bytes());
            let len = cbc::Decryptor::<aes::Aes128>::new(secret.into(), &iv.into())
                .decrypt_padded_mut::<Pkcs7>(&mut bytes)
                .map_err(|_| anyhow!(INCOMPLETE))?
                .len();
            bytes.truncate(len);
        }
        ensure!(
            bytes.len() >= 8
                && (matches!(
                    &bytes[4..8],
                    b"ftyp" | b"styp" | b"moof" | b"sidx" | b"emsg" | b"moov" | b"mdat" | b"free"
                ) || bytes[0] == 0x47 && bytes.len() >= 188
                    || bytes.starts_with(b"ID3")
                    || bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0
                    || bytes.starts_with(&[0x0b, 0x77])),
            "{INCOMPLETE}"
        );
        Ok(bytes)
    }

    fn track(&mut self, parts: Vec<Part>, name: &str, index: &str) -> Result<()> {
        let duration = parts
            .iter()
            .filter_map(|p| p.duration)
            .fold(1., f64::max)
            .ceil() as u64;
        let ext = if parts.iter().any(|p| p.duration.is_none()) {
            "mp4"
        } else {
            "ts"
        };
        let filename = format!("{name}.{ext}");
        let mut file = File::create_new(self.directory.join(&filename))?;
        let mut playlist = File::create_new(self.directory.join(index))?;
        writeln!(
            playlist,
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{duration}\n#EXT-X-PLAYLIST-TYPE:VOD"
        )?;
        let mut offset = 0;
        for part in parts {
            let bytes = self.part(&part)?;
            let len = bytes.len();
            file.write_all(&bytes)?;
            if part.discontinuity {
                writeln!(playlist, "#EXT-X-DISCONTINUITY")?;
            }
            if let Some(duration) = part.duration {
                writeln!(
                    playlist,
                    "#EXTINF:{duration:.6},\n#EXT-X-BYTERANGE:{len}@{offset}\n{filename}"
                )?;
            } else {
                writeln!(
                    playlist,
                    "#EXT-X-MAP:URI=\"{filename}\",BYTERANGE=\"{len}@{offset}\""
                )?;
            }
            offset += len as u64;
            if part.duration.is_some() {
                self.meter.segment_done();
            }
        }
        writeln!(playlist, "#EXT-X-ENDLIST")?;
        file.sync_all()?;
        playlist.sync_all()?;
        Ok(())
    }
}

pub(super) fn save(
    client: &Client,
    response: Response,
    prefix: &[u8],
    expected: Option<u64>,
    directory: &Path,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<()> {
    let base = response.url().clone();
    let body = read_limited(
        prefix.chain(response),
        MAX_PLAYLIST,
        expected,
        cancel,
        |_| {},
    )?;
    let mut transfer = Transfer {
        client,
        cancel,
        directory,
        meter: Meter::new(progress, None),
        key: None,
    };
    let (video, audio) = match parse(&base, &body)? {
        Playlist::Media(parts) => (parts, None),
        Playlist::Master(variant, audio) => {
            let video = transfer.media(&variant.url)?;
            let audio = audio.map(|url| transfer.media(&url)).transpose()?;
            (video, audio.map(|parts| (parts, variant.bandwidth)))
        }
    };
    let segments = video
        .iter()
        .chain(audio.iter().flat_map(|(parts, _)| parts))
        .filter(|part| part.duration.is_some())
        .count();
    transfer.meter.start_segments(segments);
    fs::create_dir(directory)?;
    if let Some((audio, bandwidth)) = audio {
        transfer.track(video, "video", "video.m3u8")?;
        transfer.key = None;
        transfer.track(audio, "audio", "audio.m3u8")?;
        fs::write(
            directory.join("index.m3u8"),
            format!(
                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Default\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH={bandwidth},AUDIO=\"audio\"\nvideo.m3u8\n"
            ),
        )?;
    } else {
        transfer.track(video, "video", "index.m3u8")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
