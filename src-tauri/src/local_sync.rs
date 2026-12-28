// Shares a folder of local music with the Monochrome iOS app over the local network.
use lofty::config::{ParseOptions, ParsingMode};
use lofty::file::{AudioFile, TaggedFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use parking_lot::Mutex;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager, State};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const DEFAULT_PORT: u16 = 48321;
const PORT_ATTEMPTS: u16 = 40;
const AUDIO_EXTS: [&str; 5] = ["flac", "mp3", "m4a", "wav", "ogg"];
const UNKNOWN_ALBUM: &str = "Unknown Album";
const UNKNOWN_ARTIST: &str = "Unknown Artist";
const MAX_COVER_CACHE: usize = 256;
const CONFIG_FILE: &str = "local_sync.json";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSyncView {
    pub folder: Option<String>,
    pub url: Option<String>,
    pub token: String,
    pub scanning: bool,
    pub track_count: usize,
    pub album_count: usize,
    pub error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct SyncConfig {
    #[serde(default)]
    folder: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncTrack {
    id: String,
    /// Folder-relative path; matches the `local-<path>` track IDs used by
    /// playlists so the phone can map playlist entries to shared tracks.
    local_path: String,
    title: String,
    artists: Vec<String>,
    album: String,
    album_artist: String,
    album_id: String,
    track_number: u32,
    disc_number: u32,
    duration_ms: i64,
    format: String,
    lossless: bool,
    release_date: Option<String>,
    isrc: Option<String>,
    stream_url: String,
    cover_url: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncAlbum {
    id: String,
    title: String,
    artist: String,
    release_date: Option<String>,
    track_ids: Vec<String>,
    cover_url: Option<String>,
}

struct Library {
    name: String,
    generated_at: i64,
    tracks: Vec<SyncTrack>,
    albums: Vec<SyncAlbum>,
    track_paths: HashMap<String, PathBuf>,
    cover_for_track: HashMap<String, String>,
}

struct Status {
    folder: Option<PathBuf>,
    token: String,
    port: Option<u16>,
    scanning: bool,
    error: Option<String>,
    library: Option<Arc<Library>>,
}

struct Inner {
    config_path: Option<PathBuf>,
    status: Mutex<Status>,
    covers: Mutex<HashMap<String, Arc<(String, Vec<u8>)>>>,
    generation: AtomicU64,
}

pub struct LocalSync {
    inner: Arc<Inner>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryResponse<'a> {
    version: u32,
    name: &'a str,
    generated_at: i64,
    tracks: &'a [SyncTrack],
    albums: &'a [SyncAlbum],
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn generate_token() -> String {
    let mut bytes = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn local_ip() -> Option<String> {
    local_ip_address::local_ip().ok().map(|ip| ip.to_string())
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Desktop".into())
}

fn fnv1a_hex(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn normalize_key(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn audio_format(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    AUDIO_EXTS.contains(&ext.as_str()).then_some(ext)
}

fn content_type(format: &str) -> &'static str {
    match format {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        _ => "application/octet-stream",
    }
}

fn load_config(path: Option<&Path>) -> SyncConfig {
    path.and_then(|p| fs::read(p).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_config(inner: &Inner) {
    let Some(path) = inner.config_path.as_ref() else { return };
    let (folder, token) = {
        let status = inner.status.lock();
        (
            status.folder.as_ref().map(|p| p.to_string_lossy().into_owned()),
            status.token.clone(),
        )
    };
    let config = SyncConfig {
        folder,
        token: Some(token),
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(data) = serde_json::to_vec_pretty(&config) {
        let _ = fs::write(path, data);
    }
}

fn view(inner: &Inner) -> LocalSyncView {
    let (folder, token, port, scanning, error, track_count, album_count) = {
        let status = inner.status.lock();
        (
            status.folder.clone(),
            status.token.clone(),
            status.port,
            status.scanning,
            status.error.clone(),
            status.library.as_ref().map_or(0, |lib| lib.tracks.len()),
            status.library.as_ref().map_or(0, |lib| lib.albums.len()),
        )
    };
    let url = port.and_then(|p| local_ip().map(|ip| format!("http://{ip}:{p}")));
    LocalSyncView {
        folder: folder.map(|p| p.to_string_lossy().into_owned()),
        url,
        token,
        scanning,
        track_count,
        album_count,
        error,
    }
}

struct ParsedTrack {
    id: String,
    local_path: String,
    path: PathBuf,
    title: String,
    artists: Vec<String>,
    album_title: String,
    album_artist: String,
    album_id: String,
    track_number: u32,
    disc_number: u32,
    duration_ms: i64,
    format: String,
    lossless: bool,
    release_date: Option<String>,
    isrc: Option<String>,
    has_cover: bool,
}

fn resolve_album_info(
    album_tag: Option<&str>,
    album_artist_tag: Option<&str>,
    track_artist: &str,
    folder_name: &str,
) -> (String, String, String) {
    let title = match album_tag
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != UNKNOWN_ALBUM)
    {
        Some(title) => title.to_string(),
        None => {
            let folder = folder_name.trim();
            if folder.is_empty() {
                UNKNOWN_ALBUM.to_string()
            } else {
                folder.to_string()
            }
        }
    };
    let artist = match album_artist_tag.map(str::trim).filter(|s| !s.is_empty() && *s != UNKNOWN_ARTIST) {
        Some(artist) => artist.to_string(),
        None => track_artist.to_string(),
    };
    let key = format!(
        "{}\u{0}{}",
        normalize_key(&artist),
        normalize_key(&title)
    );
    let id = format!("desktop-album-{}", fnv1a_hex(key.as_bytes()));
    (title, artist, id)
}

fn read_tagged(path: &Path) -> Result<TaggedFile, String> {
    let mut relaxed = ParseOptions::new();
    let _ = relaxed.parsing_mode(ParsingMode::Relaxed);
    if let Ok(file) = Probe::open(path).and_then(|probe| probe.options(relaxed).read()) {
        return Ok(file);
    }
    let mut properties_only = ParseOptions::new();
    let _ = properties_only.read_tags(false);
    let _ = properties_only.parsing_mode(ParsingMode::Relaxed);
    Probe::open(path)
        .and_then(|probe| probe.options(properties_only).read())
        .map_err(|error| error.to_string())
}

fn read_track(path: &Path, rel: &str) -> Result<ParsedTrack, String> {
    let format = audio_format(path).ok_or_else(|| "unsupported audio file".to_string())?;
    let tagged = read_tagged(path)?;
    let duration_ms = tagged.properties().duration().as_millis() as i64;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown Title")
        .to_string();

    let title = tag
        .and_then(|t| t.title())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(file_stem);

    let mut artists: Vec<String> = tag
        .map(|t| {
            t.get_strings(&ItemKey::TrackArtist)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if artists.is_empty() {
        artists.push(UNKNOWN_ARTIST.to_string());
    }
    let track_artist = artists[0].clone();

    let album_tag = tag.and_then(|t| t.album()).map(|s| s.trim().to_string());
    let album_artist_tag = tag
        .and_then(|t| t.get_string(&ItemKey::AlbumArtist))
        .map(|s| s.trim().to_string());
    let folder_name = rel
        .rsplit_once('/')
        .map(|(folder, _)| folder.rsplit('/').next().unwrap_or(""))
        .unwrap_or("");
    let (album_title, album_artist, album_id) = resolve_album_info(
        album_tag.as_deref(),
        album_artist_tag.as_deref(),
        &track_artist,
        folder_name,
    );

    let release_date = tag
        .and_then(|t| {
            t.get_string(&ItemKey::ReleaseDate)
                .or_else(|| t.get_string(&ItemKey::RecordingDate))
                .map(|s| s.trim().to_string())
        })
        .filter(|s| !s.is_empty())
        .or_else(|| tag.and_then(|t| t.year()).map(|y| y.to_string()));

    let isrc = tag
        .and_then(|t| t.get_string(&ItemKey::Isrc))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let has_cover = tag.map(|t| !t.pictures().is_empty()).unwrap_or(false);

    Ok(ParsedTrack {
        id: format!("desktop-{}", fnv1a_hex(rel.as_bytes())),
        local_path: rel.to_string(),
        path: path.to_path_buf(),
        title,
        artists,
        album_title,
        album_artist,
        album_id,
        track_number: tag.and_then(|t| t.track()).unwrap_or(0),
        disc_number: tag.and_then(|t| t.disk()).unwrap_or(0),
        duration_ms,
        lossless: matches!(format.as_str(), "flac" | "wav"),
        format,
        release_date,
        isrc,
        has_cover,
    })
}

fn collect_audio_files(root: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                crate::log!("local-sync: skipping {}: {error}", dir.display());
                continue;
            }
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if file_type.is_dir() {
                stack.push(path);
            } else if file_type.is_file() && audio_format(&path).is_some() {
                if let Ok(rel) = path.strip_prefix(root) {
                    let rel = rel.to_string_lossy().replace('\\', "/");
                    out.push((path, rel));
                }
            }
        }
    }
    out.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    out
}

fn scan_folder(root: &Path) -> Result<Library, String> {
    if !root.is_dir() {
        return Err(format!("Folder not found: {}", root.display()));
    }
    let files = collect_audio_files(root);
    let mut parsed = Vec::with_capacity(files.len());
    for (path, rel) in files {
        match read_track(&path, &rel) {
            Ok(track) => parsed.push(track),
            Err(error) => crate::log!("local-sync: skipping {}: {error}", path.display()),
        }
    }

    struct AlbumBuild {
        id: String,
        title: String,
        artist: String,
        release_date: Option<String>,
        tracks: Vec<usize>,
    }

    let mut album_map: HashMap<String, AlbumBuild> = HashMap::new();
    for (index, track) in parsed.iter().enumerate() {
        let album = album_map
            .entry(track.album_id.clone())
            .or_insert_with(|| AlbumBuild {
                id: track.album_id.clone(),
                title: track.album_title.clone(),
                artist: track.album_artist.clone(),
                release_date: track.release_date.clone(),
                tracks: Vec::new(),
            });
        if album.release_date.is_none() {
            album.release_date = track.release_date.clone();
        }
        album.tracks.push(index);
    }

    let mut albums: Vec<AlbumBuild> = album_map.into_values().collect();
    albums.sort_by(|a, b| {
        normalize_key(&a.artist)
            .cmp(&normalize_key(&b.artist))
            .then_with(|| normalize_key(&a.title).cmp(&normalize_key(&b.title)))
    });

    let mut library = Library {
        name: hostname(),
        generated_at: now_ms(),
        tracks: Vec::new(),
        albums: Vec::new(),
        track_paths: HashMap::new(),
        cover_for_track: HashMap::new(),
    };

    for album in albums {
        let mut indices = album.tracks;
        indices.sort_by(|&a, &b| {
            let left = &parsed[a];
            let right = &parsed[b];
            let disc_left = if left.disc_number > 0 { left.disc_number } else { 1 };
            let disc_right = if right.disc_number > 0 { right.disc_number } else { 1 };
            let num_left = if left.track_number > 0 { left.track_number } else { u32::MAX };
            let num_right = if right.track_number > 0 { right.track_number } else { u32::MAX };
            disc_left
                .cmp(&disc_right)
                .then_with(|| num_left.cmp(&num_right))
                .then_with(|| normalize_key(&left.title).cmp(&normalize_key(&right.title)))
                .then_with(|| left.id.cmp(&right.id))
        });

        let cover_track = indices
            .iter()
            .map(|&i| &parsed[i])
            .find(|track| track.has_cover)
            .map(|track| track.id.clone());
        let cover_url = cover_track
            .as_ref()
            .map(|id| format!("/api/cover/{id}"));

        let mut track_ids = Vec::with_capacity(indices.len());
        for index in indices {
            let track = &parsed[index];
            let stream_url = format!("/api/stream/{}", track.id);
            track_ids.push(track.id.clone());
            library.track_paths.insert(track.id.clone(), track.path.clone());
            if let Some(cover_id) = cover_track.as_ref() {
                library
                    .cover_for_track
                    .insert(track.id.clone(), cover_id.clone());
            }
            library.tracks.push(SyncTrack {
                id: track.id.clone(),
                local_path: track.local_path.clone(),
                title: track.title.clone(),
                artists: track.artists.clone(),
                album: album.title.clone(),
                album_artist: album.artist.clone(),
                album_id: album.id.clone(),
                track_number: track.track_number,
                disc_number: track.disc_number,
                duration_ms: track.duration_ms,
                format: track.format.clone(),
                lossless: track.lossless,
                release_date: track.release_date.clone(),
                isrc: track.isrc.clone(),
                stream_url,
                cover_url: cover_url.clone(),
            });
        }

        library.albums.push(SyncAlbum {
            id: album.id,
            title: album.title,
            artist: album.artist,
            release_date: album.release_date,
            track_ids,
            cover_url,
        });
    }

    Ok(library)
}

fn spawn_scan(inner: Arc<Inner>, folder: PathBuf) {
    let generation = inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut status = inner.status.lock();
        status.scanning = true;
        status.error = None;
    }
    let scan_inner = inner.clone();
    let spawned = std::thread::Builder::new()
        .name("local-sync-scan".into())
        .spawn(move || {
            let result = scan_folder(&folder);
            if scan_inner.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            let mut status = scan_inner.status.lock();
            status.scanning = false;
            match result {
                Ok(library) => {
                    crate::log!(
                        "local-sync: indexed {} tracks in {} albums from {}",
                        library.tracks.len(),
                        library.albums.len(),
                        folder.display()
                    );
                    status.library = Some(Arc::new(library));
                    status.error = None;
                }
                Err(error) => {
                    crate::log!("local-sync: scan failed: {error}");
                    status.library = None;
                    status.error = Some(error);
                }
            }
            drop(status);
            scan_inner.covers.lock().clear();
        });
    if let Err(error) = spawned {
        crate::log!("local-sync: could not start scan thread: {error}");
        let mut status = inner.status.lock();
        status.scanning = false;
        status.error = Some("Could not start scan".into());
    }
}

fn header(name: &'static str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid HTTP header")
}

fn respond_json(request: Request, status: u16, body: &str) {
    let response = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(header("Content-Type", "application/json; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"));
    let _ = request.respond(response);
}

fn respond_text(request: Request, status: u16, body: &str) {
    let response = Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(header("Content-Type", "text/plain; charset=utf-8"))
        .with_header(header("Cache-Control", "no-store"));
    let _ = request.respond(response);
}

fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then_some(v)
    })
}

fn parse_range(value: &str, len: u64) -> Option<(u64, u64)> {
    if len == 0 {
        return None;
    }
    let spec = value.trim().strip_prefix("bytes=")?;
    let first = spec.split(',').next()?;
    let (start_part, end_part) = first.split_once('-')?;
    let (start, end) = if start_part.is_empty() {
        let suffix: u64 = end_part.trim().parse().ok()?;
        if suffix == 0 {
            return None;
        }
        (len.saturating_sub(suffix), len - 1)
    } else {
        let start: u64 = start_part.trim().parse().ok()?;
        let end = if end_part.trim().is_empty() {
            len - 1
        } else {
            end_part.trim().parse::<u64>().ok()?.min(len - 1)
        };
        (start, end)
    };
    (start <= end && start < len).then_some((start, end))
}

fn handle_stream(lib: &Library, request: Request, id: &str) {
    let Some(path) = lib.track_paths.get(id) else {
        respond_text(request, 404, "Not found");
        return;
    };
    let Ok(mut file) = File::open(path) else {
        respond_text(request, 404, "File not found");
        return;
    };
    let Ok(meta) = file.metadata() else {
        respond_text(request, 500, "Could not read file");
        return;
    };
    let len = meta.len();
    let format = audio_format(path).unwrap_or_default();
    let mime = content_type(&format);
    let is_head = request.method() == &Method::Head;
    let range = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    if let Some(range_header) = range {
        let Some((start, end)) = parse_range(&range_header, len) else {
            let response = Response::empty(StatusCode(416))
                .with_header(header("Content-Range", &format!("bytes */{len}")));
            let _ = request.respond(response);
            return;
        };
        let count = end - start + 1;
        if file.seek(SeekFrom::Start(start)).is_err() {
            respond_text(request, 500, "Could not read file");
            return;
        }
        let headers = vec![
            header("Content-Type", mime),
            header("Accept-Ranges", "bytes"),
            header("Content-Range", &format!("bytes {start}-{end}/{len}")),
            header("Cache-Control", "no-store"),
        ];
        if is_head {
            let response = Response::empty(StatusCode(206))
                .with_header(header("Content-Type", mime))
                .with_header(header("Accept-Ranges", "bytes"))
                .with_header(header("Content-Range", &format!("bytes {start}-{end}/{len}")))
                .with_header(header("Content-Length", &count.to_string()))
                .with_chunked_threshold(usize::MAX);
            let _ = request.respond(response);
            return;
        }
        let response = Response::new(StatusCode(206), headers, file.take(count), Some(count as usize), None)
            .with_chunked_threshold(usize::MAX);
        let _ = request.respond(response);
        return;
    }

    if is_head {
        let response = Response::empty(StatusCode(200))
            .with_header(header("Content-Type", mime))
            .with_header(header("Accept-Ranges", "bytes"))
            .with_header(header("Content-Length", &len.to_string()))
            .with_chunked_threshold(usize::MAX);
        let _ = request.respond(response);
        return;
    }

    let response = Response::new(
        StatusCode(200),
        vec![
            header("Content-Type", mime),
            header("Accept-Ranges", "bytes"),
            header("Cache-Control", "no-store"),
        ],
        file,
        Some(len as usize),
        None,
    )
    .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn cover_from_file(path: &Path) -> Option<(String, Vec<u8>)> {
    let tagged = read_tagged(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let picture = tag.pictures().first()?;
    let mime = picture
        .mime_type()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "image/jpeg".into());
    Some((mime, picture.data().to_vec()))
}

fn handle_cover(inner: &Inner, lib: &Library, request: Request, id: &str) {
    let cover_id = lib
        .cover_for_track
        .get(id)
        .cloned()
        .unwrap_or_else(|| id.to_string());
    let cached = inner.covers.lock().get(&cover_id).cloned();
    let (mime, data) = if let Some(hit) = cached {
        (hit.0.clone(), hit.1.clone())
    } else {
        let Some(path) = lib.track_paths.get(&cover_id) else {
            respond_text(request, 404, "Not found");
            return;
        };
        let Some((mime, data)) = cover_from_file(path) else {
            respond_text(request, 404, "No cover");
            return;
        };
        {
            let mut covers = inner.covers.lock();
            if covers.len() >= MAX_COVER_CACHE {
                covers.clear();
            }
            covers.insert(cover_id, Arc::new((mime.clone(), data.clone())));
        }
        (mime, data)
    };

    let response = Response::from_data(data)
        .with_header(header("Content-Type", &mime))
        .with_header(header("Cache-Control", "public, max-age=3600"))
        .with_chunked_threshold(usize::MAX);
    let _ = request.respond(response);
}

fn handle_request(inner: Arc<Inner>, request: Request) {
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let supplied = query_param(query, "token")
        .map(str::to_string)
        .or_else(|| {
            request
                .headers()
                .iter()
                .find(|h| h.field.equiv("X-Monochrome-Token"))
                .map(|h| h.value.as_str().to_string())
        })
        .unwrap_or_default();

    let (expected_token, library) = {
        let status = inner.status.lock();
        (status.token.clone(), status.library.clone())
    };
    if !supplied.eq_ignore_ascii_case(&expected_token) {
        respond_json(request, 401, r#"{"error":"unauthorized"}"#);
        return;
    }

    if !matches!(request.method(), Method::Get | Method::Head) {
        respond_text(request, 405, "Method not allowed");
        return;
    }

    if path == "/api/ping" {
        respond_json(request, 200, r#"{"app":"monochrome-desktop","version":1}"#);
        return;
    }

    let Some(lib) = library else {
        respond_json(
            request,
            503,
            r#"{"error":"not_ready","message":"The desktop app is still scanning the folder or no folder is shared."}"#,
        );
        return;
    };

    match path {
        "/api/library" => {
            let body = LibraryResponse {
                version: 1,
                name: &lib.name,
                generated_at: lib.generated_at,
                tracks: &lib.tracks,
                albums: &lib.albums,
            };
            match serde_json::to_string(&body) {
                Ok(json) => respond_json(request, 200, &json),
                Err(error) => respond_json(request, 500, &format!(r#"{{"error":"serialize","message":"{error}"}}"#)),
            }
        }
        _ if path.starts_with("/api/stream/") => {
            let id = &path["/api/stream/".len()..];
            handle_stream(&lib, request, id);
        }
        _ if path.starts_with("/api/cover/") => {
            let id = &path["/api/cover/".len()..];
            handle_cover(&inner, &lib, request, id);
        }
        _ => respond_text(request, 404, "Not found"),
    }
}

fn start_server(inner: Arc<Inner>) -> Option<u16> {
    for offset in 0..PORT_ATTEMPTS {
        let port = DEFAULT_PORT + offset;
        match Server::http(("0.0.0.0", port)) {
            Ok(server) => {
                let server_inner = inner.clone();
                let spawned = std::thread::Builder::new()
                    .name("local-sync-http".into())
                    .spawn(move || {
                        for request in server.incoming_requests() {
                            let inner = server_inner.clone();
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                handle_request(inner, request);
                            }));
                        }
                    });
                if spawned.is_ok() {
                    return Some(port);
                }
                crate::log!("local-sync: could not start HTTP thread on port {port}");
            }
            Err(error) => {
                crate::log!("local-sync: port {port} unavailable: {error}");
            }
        }
    }
    None
}

pub fn setup(app: &AppHandle) {
    let config_path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|dir| dir.join(CONFIG_FILE));
    let config = load_config(config_path.as_deref());
    let token = config
        .token
        .map(|t| t.trim().to_ascii_uppercase())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(generate_token);
    let folder = config
        .folder
        .map(PathBuf::from)
        .filter(|path| path.is_dir());

    let inner = Arc::new(Inner {
        config_path,
        status: Mutex::new(Status {
            folder: folder.clone(),
            token,
            port: None,
            scanning: false,
            error: None,
            library: None,
        }),
        covers: Mutex::new(HashMap::new()),
        generation: AtomicU64::new(0),
    });

    let port = start_server(inner.clone());
    {
        let mut status = inner.status.lock();
        status.port = port;
        if port.is_none() {
            status.error = Some("Could not open a port for phone sync".into());
        }
    }
    save_config(&inner);
    crate::log!(
        "local-sync: listening on port {:?}, folder {:?}",
        port,
        folder.as_ref().map(|p| p.display().to_string())
    );

    if let Some(folder) = folder {
        spawn_scan(inner.clone(), folder);
    }

    app.manage(LocalSync { inner });
}

#[tauri::command]
pub fn local_sync_status(state: State<'_, LocalSync>) -> LocalSyncView {
    view(&state.inner)
}

#[tauri::command]
pub async fn local_sync_choose_folder(state: State<'_, LocalSync>) -> Result<LocalSyncView, String> {
    let inner = state.inner.clone();
    let start_dir = inner.status.lock().folder.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title("Choose a folder to share with Monochrome for iPhone");
        if let Some(dir) = start_dir {
            dialog = dialog.set_directory(dir);
        }
        dialog.pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(folder) = picked else {
        return Ok(view(&inner));
    };
    {
        let mut status = inner.status.lock();
        status.folder = Some(folder.clone());
        status.error = None;
    }
    save_config(&inner);
    spawn_scan(inner.clone(), folder);
    Ok(view(&inner))
}

#[tauri::command]
pub fn local_sync_set_folder(folder: String, state: State<'_, LocalSync>) -> Result<LocalSyncView, String> {
    let inner = state.inner.clone();
    let path = PathBuf::from(folder.trim());
    if !path.is_dir() {
        return Err(format!("Folder not found: {}", path.display()));
    }
    {
        let mut status = inner.status.lock();
        status.folder = Some(path.clone());
        status.error = None;
    }
    save_config(&inner);
    spawn_scan(inner.clone(), path);
    Ok(view(&inner))
}

#[tauri::command]
pub fn local_sync_rescan(state: State<'_, LocalSync>) -> Result<LocalSyncView, String> {
    let inner = state.inner.clone();
    let folder = inner
        .status
        .lock()
        .folder
        .clone()
        .ok_or_else(|| "No folder is selected for phone sync".to_string())?;
    spawn_scan(inner.clone(), folder);
    Ok(view(&inner))
}

#[tauri::command]
pub fn local_sync_clear(state: State<'_, LocalSync>) -> LocalSyncView {
    let inner = state.inner.clone();
    inner.generation.fetch_add(1, Ordering::SeqCst);
    {
        let mut status = inner.status.lock();
        status.folder = None;
        status.library = None;
        status.scanning = false;
        status.error = None;
    }
    save_config(&inner);
    inner.covers.lock().clear();
    view(&inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=0-9999", 1000), Some((0, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("nope", 1000), None);
    }

    #[test]
    fn album_grouping_fallback() {
        let (title, artist, _) = resolve_album_info(None, None, "Artist", "Folder Album");
        assert_eq!(title, "Folder Album");
        assert_eq!(artist, "Artist");
        let (title, artist, _) = resolve_album_info(Some("Record"), Some("Various Artists"), "Track Artist", "");
        assert_eq!(title, "Record");
        assert_eq!(artist, "Various Artists");
    }
}
