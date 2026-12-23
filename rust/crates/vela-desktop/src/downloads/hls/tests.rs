use super::*;
use crate::{
    downloads::{Library, Stage, transfer},
    worker::PlaybackTarget,
};
use std::{
    io::{BufRead, BufReader},
    net::TcpListener,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use vela_core::CatalogItem;

fn fixture(name: &str) -> Vec<u8> {
    fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/hls")
            .join(name),
    )
    .unwrap()
}

// A request beyond the expected count fails, including any network access
// during playback. Respond with actual byte slices for single-file playlists.
fn serve(
    count: usize,
    material: impl Fn(&str) -> Vec<u8> + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/private/", socket.local_addr().unwrap());
    let server = thread::spawn(move || {
        socket.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        for _ in 0..count {
            let mut client = loop {
                match socket.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "HLS request did not arrive");
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            client.set_nonblocking(false).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&client).lines().map(Result::unwrap);
            let request = reader.next().unwrap();
            let name = request
                .split_whitespace()
                .nth(1)
                .unwrap()
                .strip_prefix("/private/")
                .unwrap();
            let bytes = material(name);
            let range = reader.take_while(|line| !line.is_empty()).find_map(|line| {
                let line = line.to_ascii_lowercase();
                let (start, end) = line.strip_prefix("range: bytes=")?.split_once('-')?;
                Some((
                    start.parse::<usize>().unwrap(),
                    end.parse::<usize>().unwrap(),
                ))
            });
            let body = if let Some((start, end)) = range {
                write!(
                    client,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\n",
                    bytes.len()
                )
                .unwrap();
                &bytes[start..=end]
            } else {
                write!(client, "HTTP/1.1 200 OK\r\n").unwrap();
                &bytes[..]
            };
            write!(
                client,
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            client.write_all(body).unwrap();
        }
    });
    (base, server)
}

fn download(root: &Path, source: &str) -> Result<Stage> {
    transfer(
        root,
        uuid::Uuid::new_v4(),
        source,
        &AtomicBool::new(false),
        |_| {},
    )
}

fn save_fixture(root: &Path, name: &str, count: usize) -> Result<PathBuf> {
    let (base, server) = serve(count, fixture);
    let stage = download(root, &format!("{base}{name}"))?;
    server.join().unwrap();
    let target = PlaybackTarget::catalog(CatalogItem {
        content_type: "movie".into(),
        id: "film".into(),
        provider_id: "p".into(),
        ..Default::default()
    });
    let id = stage.path.file_stem().unwrap().to_str().unwrap().parse()?;
    stage.publish(&crate::downloads::Entry {
        id,
        target: target.clone(),
        episode: None,
        has_poster: false,
        state: crate::downloads::State::Queued,
    })?;
    let mut library = Library::open(&root.with_file_name("catalog.sqlite"));
    library.load()?;
    let path = PathBuf::from(
        library
            .local_path(&target)
            .expect("persisted local playlist"),
    );
    assert!(!fs::read_to_string(&path)?.contains("private"));
    Ok(path)
}

#[test]
fn hls_progress_counts_both_tracks_but_not_init_maps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (base, server) = serve(13, fixture);
    let mut updates = Vec::new();
    let _stage = transfer(
        dir.path(),
        uuid::Uuid::new_v4(),
        &format!("{base}master.m3u8"),
        &AtomicBool::new(false),
        |p| updates.push(p),
    )?;
    server.join().unwrap();
    assert!(updates.iter().all(|p| p.total_bytes.is_none()));
    assert!(updates.iter().any(|p| p.segments == Some((0, 9))));
    let last = updates.last().unwrap();
    assert_eq!(last.segments, Some((9, 9)));
    assert_eq!(last.fraction(), Some(1.0));
    let bytes: usize = [
        "init.mp4",
        "video0.m4s",
        "video1.m4s",
        "video2.m4s",
        "video3.m4s",
        "audio.ts",
    ]
    .iter()
    .map(|name| fixture(name).len())
    .sum();
    assert_eq!(last.bytes, bytes as u64);
    Ok(())
}

#[test]
fn variant_audio_map_and_byte_ranges_survive_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("downloads");
    let path = save_fixture(&root, "master.m3u8", 13)?;
    let bundle = path.parent().unwrap();
    assert_eq!(fs::read(bundle.join("audio.ts"))?, fixture("audio.ts"));
    assert!(fs::read(bundle.join("video.mp4"))?.starts_with(&fixture("init.mp4")));
    let mut library = Library::open(&dir.path().join("catalog.sqlite"));
    library.load()?;
    fs::remove_file(bundle.join("audio.ts"))?;
    assert!(library.local_path(&library.entries[0].target).is_none());
    library.clear(None)?;
    assert_eq!(fs::read_dir(root)?.count(), 0);
    Ok(())
}

#[test]
fn media_ranges_and_identity_key_rotation() -> Result<()> {
    use aes::cipher::BlockEncryptMut;
    let dir = tempfile::tempdir()?;
    let path = save_fixture(&dir.path().join("downloads"), "ts.m3u8", 5)?;
    assert_eq!(fs::read(path.with_file_name("video.ts"))?, fixture("ts.ts"));
    const LIST: &str = r#"#EXTM3U
#EXT-X-MEDIA-SEQUENCE:7
#EXT-X-KEY:METHOD=AES-128,URI="k1"
#EXTINF:1,
a
#EXT-X-KEY:METHOD=AES-128,URI="k2",IV=0x00000000000000000000000000000009
#EXTINF:1,
b
#EXT-X-KEY:METHOD=NONE
#EXTINF:1,
c
#EXT-X-ENDLIST
"#;
    let (base, server) = serve(6, |name| match name {
        "list" => LIST.as_bytes().to_vec(),
        "k1" => vec![1; 16],
        "k2" => vec![2; 16],
        "c" => fixture("ts.ts"),
        "a" | "b" => {
            let mut bytes = fixture("ts.ts");
            let size = bytes.len();
            bytes.resize(size + 16, 0);
            let (k, iv) = if name == "a" { (1, 7u128) } else { (2, 9u128) };
            cbc::Encryptor::<aes::Aes128>::new(&[k; 16].into(), &iv.to_be_bytes().into())
                .encrypt_padded_mut::<Pkcs7>(&mut bytes, size)
                .unwrap()
                .to_vec()
        }
        _ => panic!("unexpected resource"),
    });
    let stage = download(dir.path(), &format!("{base}list"))?;
    server.join().unwrap();
    assert_eq!(
        fs::read(stage.path.join("video.ts"))?,
        fixture("ts.ts").repeat(3)
    );
    assert!(!fs::read_to_string(stage.path.join("index.m3u8"))?.contains("KEY"));
    Ok(())
}

#[test]
fn reject_live_gapped_protected_or_non_http_media() {
    let base = Url::parse("https://example.test/secret/").unwrap();
    for text in [
        "#EXTINF:4,\na.ts",
        "#EXT-X-GAP\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST",
        "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"key\"\n#EXTINF:4,\na.ts\n#EXT-X-ENDLIST",
        "#EXTINF:4,\nfile:///tmp/private.ts\n#EXT-X-ENDLIST",
        "#EXTINF:4,\n#EXT-X-BYTERANGE:10\na.ts\n#EXT-X-ENDLIST",
    ] {
        assert!(parse(&base, format!("#EXTM3U\n{text}\n").as_bytes()).is_err());
    }
}

#[test]
fn failed_segment_discards_the_entire_bundle() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (base, server) = serve(3, |name| match name {
        "list" => b"#EXTM3U\n#EXTINF:1,\na\n#EXTINF:1,\nb\n#EXT-X-ENDLIST\n".to_vec(),
        "a" => fixture("ts.ts"),
        _ => b"<html>not available</html>".to_vec(),
    });
    let err = download(dir.path(), &format!("{base}list"))
        .err()
        .unwrap()
        .to_string();
    assert!(!err.contains("private"));
    server.join().unwrap();
    assert_eq!(fs::read_dir(dir.path())?.count(), 0);
    Ok(())
}

#[test]
#[ignore = "requires the packaged libmpv shared library"]
fn saved_hls_plays_and_seeks_without_provider() -> Result<()> {
    for (name, count) in [("ts.m3u8", 5), ("master.m3u8", 13)] {
        let dir = tempfile::tempdir()?;
        let path = save_fixture(&dir.path().join("downloads"), name, count)?;
        let player = vela_player::Player::headless()?;
        player.open(path.to_str().unwrap(), &[], None)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut sought = false;
        loop {
            let state = player.snapshot();
            assert!(
                state.error.is_none() && Instant::now() < deadline,
                "{name} {state:?}"
            );
            if state.position > 0.1
                && state.tracks.iter().any(|t| t.kind == "audio")
                && state.tracks.iter().any(|t| t.kind == "video")
            {
                if sought && state.position > 2.0 {
                    break;
                }
                if !sought {
                    player.seek(2.5)?;
                    sought = true;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}
