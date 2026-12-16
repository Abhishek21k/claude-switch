use super::attribute::{
    capture_signals, load_config, load_labels, merge_touch_signals, transfer_touch_signals,
};
use super::parse::{CostState, Request, parse};
use crate::atomic;
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

#[derive(Clone)]
pub struct Source {
    pub profile: String,
    pub directory: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Title {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<DateTime<Utc>>,
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub offset: u64,
    pub value: String,
    pub source: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub profile: String,
    pub id: String,
    pub first: Option<DateTime<Utc>>,
    pub last: Option<DateTime<Utc>>,
    pub titles: Vec<Title>,
    pub cost_state: Option<CostState>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Cursor {
    pub device: u64,
    pub inode: u64,
    pub size: u64,
    pub offset: u64,
    pub partial: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Cursors {
    pub files: BTreeMap<String, Cursor>,
    pub duplicates: u64,
    pub malformed: u64,
    #[serde(default)]
    pub synthetic_skipped: u64,
    pub sidechain_replays: Vec<String>,
}

#[derive(Default)]
pub struct Ledger {
    pub requests: Vec<Request>,
    pub sessions: Vec<Session>,
    pub cursors: Cursors,
    pub malformed_rows: u64,
}

#[derive(Debug, Default)]
pub struct IngestReport {
    pub skipped_lock: bool,
    pub bytes_read: u64,
    pub new_requests: usize,
    pub duplicates: u64,
    pub malformed: u64,
    pub synthetic_skipped: u64,
    pub partial: u64,
}

fn json_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn jsonl<T: DeserializeOwned>(path: &Path, malformed_rows: &mut u64) -> Result<Vec<T>> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let bytes = fs::read(path)?;
    Ok(bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| match serde_json::from_slice(line) {
            Ok(row) => Some(row),
            Err(_) => {
                *malformed_rows += 1;
                None
            }
        })
        .collect())
}

pub(super) fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    match fs::read(path) {
        Ok(existing) if existing == bytes => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    atomic::write_private(path, bytes)
}

fn request_month(request: &Request) -> String {
    request.time.format("%Y-%m").to_string()
}

fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_if_changed(path, &serde_json::to_vec_pretty(value)?)
}

fn save_jsonl<T: Serialize>(path: &Path, values: &[T]) -> Result<()> {
    let mut bytes = Vec::new();
    for value in values {
        serde_json::to_writer(&mut bytes, value)?;
        bytes.push(b'\n');
    }
    write_if_changed(path, &bytes)
}

fn create_usage_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    restrict_permissions(path, 0o700)?;
    Ok(())
}

#[cfg(unix)]
fn restrict_permissions(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() || meta.is_dir() => {
            if meta.permissions().mode() & 0o7777 != mode {
                fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
            }
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

fn is_atomic_temp_name(name: &str) -> bool {
    let Some(stem) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
    else {
        return false;
    };
    let mut parts = stem.rsplitn(4, '.');
    (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    }) && parts.next().is_some_and(|file| !file.is_empty())
}

fn remove_stale_usage_temps(dir: &Path) -> io::Result<()> {
    const SAFE_AGE: Duration = Duration::from_secs(15 * 60);
    let now = SystemTime::now();
    for directory in [dir.to_path_buf(), dir.join("requests")] {
        match fs::symlink_metadata(&directory) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if !entry.file_name().to_str().is_some_and(is_atomic_temp_name) {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_file()
                && metadata
                    .modified()
                    .ok()
                    .and_then(|time| now.duration_since(time).ok())
                    .is_some_and(|age| age > SAFE_AGE)
            {
                match fs::remove_file(entry.path()) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(())
}

fn transcript_files(root: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if metadata.is_dir() {
            transcript_files(&path, out)?;
        } else if metadata.is_file() && path.extension().is_some_and(|ext| ext == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn device_inode(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn device_inode(_metadata: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

pub struct Store {
    pub dir: PathBuf,
    pub sources: Vec<Source>,
}

impl Store {
    pub fn new(dir: PathBuf, sources: Vec<Source>) -> Self {
        Self { dir, sources }
    }

    pub fn load(&self) -> Result<Ledger> {
        let requests_dir = self.dir.join("requests");
        let mut requests = Vec::new();
        let mut malformed_rows = 0;
        if requests_dir.exists() {
            let mut paths = fs::read_dir(requests_dir)?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                .collect::<Vec<_>>();
            paths.sort();
            for path in paths {
                requests.extend(jsonl(&path, &mut malformed_rows)?);
            }
        }
        Ok(Ledger {
            requests,
            sessions: jsonl(&self.dir.join("sessions.jsonl"), &mut malformed_rows)?,
            cursors: json_or_default(&self.dir.join("cursors.json"))?,
            malformed_rows,
        })
    }

    fn save_data(&self, ledger: &Ledger, dirty_months: BTreeSet<String>) -> Result<()> {
        if !dirty_months.is_empty() {
            let mut months = dirty_months
                .into_iter()
                .map(|month| (month, Vec::new()))
                .collect::<BTreeMap<_, _>>();
            for request in &ledger.requests {
                if let Some(rows) = months.get_mut(&request_month(request)) {
                    rows.push(request);
                }
            }
            let requests_dir = self.dir.join("requests");
            create_usage_directory(&requests_dir)?;
            for (month, rows) in months {
                save_jsonl(&requests_dir.join(format!("{month}.jsonl")), &rows)?;
            }
        }
        save_jsonl(&self.dir.join("sessions.jsonl"), &ledger.sessions)
    }

    #[cfg(unix)]
    fn restrict_existing_files(&self) -> io::Result<()> {
        for name in [
            ".lock",
            "sessions.jsonl",
            "summary.json",
            "cursors.json",
            "rates.json",
            "labels.json",
            "hourly.json",
            "chats.json",
            "limits.jsonl",
        ] {
            restrict_permissions(&self.dir.join(name), 0o600)?;
        }
        let requests = self.dir.join("requests");
        match fs::symlink_metadata(&requests) {
            Ok(meta) if meta.is_dir() => {
                restrict_permissions(&requests, 0o700)?;
                for entry in fs::read_dir(requests)? {
                    let entry = entry?;
                    if entry.path().extension().is_some_and(|ext| ext == "jsonl") {
                        restrict_permissions(&entry.path(), 0o600)?;
                    }
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    pub(crate) fn try_lock(&self) -> Result<Option<File>> {
        create_usage_directory(&self.dir)?;
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(self.dir.join(".lock"))?;
        match file.try_lock() {
            Ok(()) => {
                #[cfg(unix)]
                self.restrict_existing_files()?;
                Ok(Some(file))
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(error) => Err(anyhow::anyhow!(error)),
        }
    }

    pub fn ingest(&self) -> Result<IngestReport> {
        let Some(_lock) = self.try_lock()? else {
            return Ok(IngestReport {
                skipped_lock: true,
                ..IngestReport::default()
            });
        };
        remove_stale_usage_temps(&self.dir)?;
        let mut ledger = self.load()?;
        let config = load_config(&self.dir)?;
        let mut report = IngestReport::default();
        let mut dirty_months = BTreeSet::new();
        let mut keys = ledger
            .requests
            .iter()
            .enumerate()
            .map(|(index, request)| (request.key.clone(), index))
            .collect::<HashMap<_, _>>();
        let mut sidechain_ids = ledger
            .requests
            .iter()
            .enumerate()
            .filter_map(|(index, request)| {
                request.message_id.as_ref().map(|id| {
                    (
                        (request.profile.clone(), request.session.clone(), id.clone()),
                        index,
                    )
                })
            })
            .collect::<HashMap<_, _>>();
        let mut sessions = ledger
            .sessions
            .iter()
            .enumerate()
            .map(|(index, session)| ((session.profile.clone(), session.id.clone()), index))
            .collect::<HashMap<_, _>>();
        let mut sources = self.sources.clone();
        sources.sort_by(|a, b| {
            (a.profile != "default")
                .cmp(&(b.profile != "default"))
                .then_with(|| a.profile.cmp(&b.profile))
        });
        for source in sources {
            let mut files = Vec::new();
            transcript_files(&source.directory.join("projects"), &mut files)?;
            files.sort();
            for path in files {
                let mut file = match File::open(&path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error.into()),
                };
                let metadata = file.metadata()?;
                let (device, inode) = device_inode(&metadata);
                let path_key = path.to_string_lossy().into_owned();
                let previous = ledger.cursors.files.get(&path_key).cloned();
                if previous.as_ref().is_some_and(|cursor| {
                    cursor.device == device
                        && cursor.inode == inode
                        && cursor.size == metadata.len()
                        && cursor.offset <= metadata.len()
                }) {
                    continue;
                }
                let offset = previous
                    .as_ref()
                    .filter(|cursor| {
                        cursor.device == device
                            && cursor.inode == inode
                            && metadata.len() >= cursor.size
                    })
                    .map_or(0, |cursor| cursor.offset);
                file.seek(SeekFrom::Start(offset))?;
                let mut reader = BufReader::new(file);
                let mut line = Vec::new();
                let mut cursor = Cursor {
                    device,
                    inode,
                    size: offset,
                    offset,
                    partial: false,
                };
                loop {
                    line.clear();
                    let read = reader.read_until(b'\n', &mut line)?;
                    if read == 0 {
                        break;
                    }
                    report.bytes_read += read as u64;
                    cursor.size += read as u64;
                    if line.pop() != Some(b'\n') {
                        cursor.partial = true;
                        break;
                    }
                    let current_offset = cursor.offset;
                    cursor.offset = cursor.size;
                    if line.is_empty() {
                        continue;
                    }
                    // Avoid JSON parsing ordinary transcript lines while retaining
                    // explicit title and cost metadata alongside usage rows.
                    if !line.windows(7).any(|part| part == b"\"usage\"")
                        && !line.windows(12).any(|part| part == b"custom-title")
                        && !line.windows(8).any(|part| part == b"ai-title")
                        && !line.windows(10).any(|part| part == b"cost-state")
                        && !line.windows(8).any(|part| part == b"/rename ")
                    {
                        continue;
                    }
                    let parsed = match parse(&line, &source.profile) {
                        Ok(Some(parsed)) => parsed,
                        Ok(None) => continue,
                        Err(()) => {
                            report.malformed += 1;
                            continue;
                        }
                    };
                    report.synthetic_skipped += u64::from(parsed.synthetic_skipped);
                    let session_key = (source.profile.clone(), parsed.session.clone());
                    let index = *sessions.entry(session_key).or_insert_with(|| {
                        ledger.sessions.push(Session {
                            profile: source.profile.clone(),
                            id: parsed.session.clone(),
                            first: None,
                            last: None,
                            titles: Vec::new(),
                            cost_state: None,
                        });
                        ledger.sessions.len() - 1
                    });
                    let session = &mut ledger.sessions[index];
                    if let Some(time) = parsed.time {
                        session.first = Some(session.first.map_or(time, |first| first.min(time)));
                        session.last = Some(session.last.map_or(time, |last| last.max(time)));
                    }
                    if let Some((value, source)) = parsed.title {
                        let title = Title {
                            time: parsed.time,
                            file: path_key.clone(),
                            offset: current_offset,
                            value,
                            source,
                        };
                        if !session.titles.contains(&title) {
                            session.titles.push(title);
                        }
                    }
                    if let Some(mut cost) = parsed.cost {
                        cost.file = path_key.clone();
                        cost.offset = current_offset;
                        if session.cost_state.as_ref().is_none_or(|old| {
                            (cost.file.as_str(), cost.offset) >= (old.file.as_str(), old.offset)
                        }) {
                            session.cost_state = Some(cost);
                        }
                    }
                    for mut request in parsed.requests {
                        capture_signals(&mut request, &config);
                        let replay = request
                            .message_id
                            .as_ref()
                            .and_then(|id| {
                                sidechain_ids.get(&(
                                    request.profile.clone(),
                                    request.session.clone(),
                                    id.clone(),
                                ))
                            })
                            .copied()
                            .filter(|&index| ledger.requests[index].sidechain || request.sidechain);
                        let same_key = keys.get(&request.key).copied();
                        if let Some(existing) = same_key.or(replay) {
                            report.duplicates += 1;
                            let old = &mut ledger.requests[existing];
                            if old.profile != request.profile {
                                // Copied history cannot replace a row from the source
                                // that first supplied it.
                                continue;
                            }
                            let previous_touch_count = old.touch_count;
                            merge_touch_signals(old, &request);
                            let replace = if old.sidechain || request.sidechain {
                                if same_key.is_none()
                                    && !ledger.cursors.sidechain_replays.contains(&request.key)
                                {
                                    ledger.cursors.sidechain_replays.push(request.key.clone());
                                }
                                if old.sidechain && !request.sidechain {
                                    keys.remove(&old.key);
                                    keys.insert(request.key.clone(), existing);
                                    true
                                } else {
                                    old.sidechain == request.sidechain
                                        && request.output > old.output
                                }
                            } else {
                                // Streamed copies carry cumulative output. Keep the
                                // largest count, including across separate ingest runs.
                                request.output > old.output
                            };
                            if replace {
                                dirty_months.insert(request_month(&request));
                                dirty_months.insert(request_month(old));
                                transfer_touch_signals(old, &mut request);
                                *old = request;
                            } else if old.touch_count != previous_touch_count {
                                dirty_months.insert(request_month(old));
                            }
                        } else {
                            if let Some(id) = &request.message_id {
                                sidechain_ids.insert(
                                    (request.profile.clone(), request.session.clone(), id.clone()),
                                    ledger.requests.len(),
                                );
                            }
                            keys.insert(request.key.clone(), ledger.requests.len());
                            dirty_months.insert(request_month(&request));
                            ledger.requests.push(request);
                            report.new_requests += 1;
                        }
                    }
                }
                // A concurrent writer may append while we read. Keep the exact
                // observed byte count so the next pass checks for new data.
                ledger.cursors.files.insert(path_key, cursor);
            }
        }
        report.partial = ledger
            .cursors
            .files
            .values()
            .filter(|cursor| cursor.partial)
            .count() as u64;
        ledger.cursors.duplicates += report.duplicates;
        ledger.cursors.malformed += report.malformed;
        ledger.cursors.synthetic_skipped += report.synthetic_skipped;
        if ledger.requests.is_empty()
            && ledger.sessions.is_empty()
            && ledger.cursors.files.is_empty()
            && !self.dir.join("summary.json").exists()
        {
            // Limit snapshots don't depend on transcripts: record a new one even
            // when there is no ledger to write.
            super::metrics::append_history(&self.dir, &self.sources)?;
            return Ok(report);
        }
        self.save_data(&ledger, dirty_months)?;
        super::report::refresh_summary(self, &ledger)?;
        super::metrics::append_history(&self.dir, &self.sources)?;
        // Cursor is last: a failed data or summary write leaves a harmless
        // replay for deduplication on the next ingest.
        let cursors_path = self.dir.join("cursors.json");
        save_json(&cursors_path, &ledger.cursors)?;
        File::options()
            .write(true)
            .open(cursors_path)?
            .set_modified(SystemTime::now())?;
        Ok(report)
    }

    #[cfg(test)]
    pub fn purge_profile(&self, profile: &str) -> Result<usize> {
        let Some(_lock) = self.try_lock()? else {
            anyhow::bail!("usage ledger is busy");
        };
        self.purge_profile_locked(profile)
    }

    pub(crate) fn purge_profile_locked(&self, profile: &str) -> Result<usize> {
        let mut ledger = self.load()?;
        let removed_sessions = ledger
            .sessions
            .iter()
            .filter(|session| session.profile == profile)
            .map(|session| session.id.clone())
            .collect::<std::collections::HashSet<_>>();
        let before = ledger.requests.len();
        let mut dirty_months = BTreeSet::new();
        ledger.requests.retain(|row| {
            if row.profile == profile {
                dirty_months.insert(request_month(row));
                false
            } else {
                true
            }
        });
        ledger.sessions.retain(|row| row.profile != profile);
        if before != ledger.requests.len() {
            // Publish the cursor reset first so an interrupted purge can still
            // recover rows from surviving sources, including legacy duplicates.
            ledger.cursors.files.clear();
        } else {
            ledger.cursors.files.retain(|path, _| {
                !self.sources.iter().any(|source| {
                    source.profile == profile && Path::new(path).starts_with(&source.directory)
                })
            });
        }
        save_json(&self.dir.join("cursors.json"), &ledger.cursors)?;
        self.save_data(&ledger, dirty_months)?;
        let mut labels = load_labels(&self.dir)?;
        labels.sessions.retain(|session, _| {
            !removed_sessions.contains(session)
                || ledger
                    .sessions
                    .iter()
                    .any(|remaining| &remaining.id == session)
        });
        if self.dir.join("labels.json").exists() {
            save_json(&self.dir.join("labels.json"), &labels)?;
        }
        super::report::refresh_summary(self, &ledger)?;
        Ok(before - ledger.requests.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Write;

    fn setup() -> (tempfile::TempDir, Store, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let profile = tmp.path().join("profile");
        let projects = profile.join("projects/demo");
        fs::create_dir_all(&projects).unwrap();
        let store = Store::new(
            tmp.path().join("ledger"),
            vec![Source {
                profile: "sample".into(),
                directory: profile,
            }],
        );
        (tmp, store, projects)
    }

    fn row(id: &str, request: &str, session: &str) -> String {
        json!({
            "type":"assistant", "timestamp":"2030-01-01T12:00:00Z", "sessionId":session,
            "requestId":request, "message":{"id":id,"model":"claude-sonnet-5",
                "usage":{"input_tokens":10,"output_tokens":20,"cache_creation_input_tokens":30,
                    "cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20},
                    "cache_read_input_tokens":40}}
        }).to_string() + "\n"
    }

    fn fixture(store: &Store, projects: &Path) {
        let source = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/usage/profile/projects/demo");
        fs::copy(source.join("a.jsonl"), projects.join("a.jsonl")).unwrap();
        fs::copy(source.join("b.jsonl"), projects.join("b.jsonl")).unwrap();
        assert_eq!(store.sources.len(), 1);
    }

    fn configured_projects(tmp: &tempfile::TempDir, store: &Store) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp.path().join("atlas");
        let alpha = root.join("teams/blue/apps/alpha");
        let beta = root.join("teams/blue/apps/beta");
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(alpha.join(".git")).unwrap();
        fs::create_dir_all(beta.join(".git")).unwrap();
        fs::create_dir_all(&store.dir).unwrap();
        fs::write(
            store.dir.join("config.json"),
            serde_json::to_vec(&json!({
                "superproject":root,
                "project_globs":["teams/*/apps/*"],
                "workspaces":[{"glob":"teams/*","segment":1}]
            }))
            .unwrap(),
        )
        .unwrap();
        (root, alpha, beta)
    }

    fn streamed_copy(
        time: &str,
        request_id: &str,
        output: u64,
        cwd: &Path,
        block: serde_json::Value,
        sidechain: bool,
    ) -> String {
        json!({
            "type":"assistant","timestamp":time,"sessionId":"sample",
            "requestId":request_id,"isSidechain":sidechain,"cwd":cwd,
            "message":{"id":"msg-union","model":"claude-sonnet-5","content":[block],
                "usage":{"input_tokens":10,"output_tokens":output}}
        })
        .to_string()
            + "\n"
    }

    #[test]
    fn parity_cross_file_dedup_and_sidechain_parent_wins() {
        // Known-bad: no dedup inflates requests; file-local dedup misses resumed copies;
        // retaining the sidechain replay loses the parent's token counts.
        let (_tmp, store, projects) = setup();
        fixture(&store, &projects);
        let report = store.ingest().unwrap();
        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 3);
        assert_eq!(ledger.sessions.len(), 2);
        assert_eq!(report.duplicates, 3);
        assert_eq!(report.malformed, 1);
        assert_eq!(report.synthetic_skipped, 1);
        assert_eq!(ledger.cursors.sidechain_replays.len(), 1);
        assert_eq!(
            5 - ledger.requests.len(),
            report.synthetic_skipped as usize + ledger.cursors.sidechain_replays.len()
        );
        assert_eq!(
            ledger.cursors.sidechain_replays,
            vec![serde_json::to_string(&("request", "msg-2", "req-parent")).unwrap()]
        );
        assert_eq!(
            ledger
                .requests
                .iter()
                .find(|row| row.message_id.as_deref() == Some("msg-2"))
                .unwrap()
                .input,
            3
        );
        assert_eq!(
            ledger
                .requests
                .iter()
                .find(|row| row.message_id.as_deref() == Some("msg-3"))
                .unwrap()
                .model,
            "claude-haiku-4-5-20251001"
        );
    }

    #[test]
    fn streamed_copies_keep_largest_output_across_ingest_runs() {
        // Known-bad: keeping the first streamed copy leaves output at 8 even
        // after the final 240-token copy arrives in a later ingest run.
        let (_tmp, store, projects) = setup();
        let path = projects.join("stream.jsonl");
        let copy = |time: &str, output: u64| {
            json!({"type":"assistant","timestamp":time,"sessionId":"sample",
                "requestId":"req-1","message":{"id":"msg-1","model":"claude-sonnet-5",
                    "usage":{"input_tokens":10,"output_tokens":output}}})
            .to_string()
                + "\n"
        };
        fs::write(
            &path,
            format!(
                "{}{}",
                copy("2030-01-01T12:00:00Z", 8),
                copy("2030-01-01T12:00:01Z", 8)
            ),
        )
        .unwrap();
        assert_eq!(store.ingest().unwrap().duplicates, 1);
        assert_eq!(store.load().unwrap().requests[0].output, 8);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(copy("2030-01-01T12:00:02Z", 240).as_bytes())
            .unwrap();
        assert_eq!(store.ingest().unwrap().duplicates, 1);
        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 1);
        assert_eq!(ledger.requests[0].output, 240);
        assert_eq!(ledger.cursors.duplicates, 2);
    }

    #[test]
    fn streamed_tool_ids_union_across_runs_files_and_rereads() {
        // Known-bad: taking touches from the final copy loses the first Read;
        // summing every copy without tool ids double-counts a replay on re-read.
        let (tmp, store, projects) = setup();
        let (root, alpha, beta) = configured_projects(&tmp, &store);
        let path = projects.join("a.jsonl");
        let thinking = streamed_copy(
            "2030-01-01T12:00:00Z",
            "req-union",
            5,
            &root,
            json!({"type":"thinking","thinking":"synthetic"}),
            false,
        );
        let read = streamed_copy(
            "2030-01-01T12:00:01Z",
            "req-union",
            40,
            &root,
            json!({"type":"tool_use","id":"toolu_synthetic_read","name":"Read",
                "input":{"file_path":alpha.join("a.rs")}}),
            false,
        );
        let edit = streamed_copy(
            "2030-01-01T12:00:02Z",
            "req-union",
            90,
            &root,
            json!({"type":"tool_use","id":"toolu_synthetic_edit","name":"Edit",
                "input":{"file_path":beta.join("b.rs")}}),
            false,
        );
        fs::write(&path, format!("{thinking}{read}")).unwrap();
        store.ingest().unwrap();
        let first = store.load().unwrap();
        assert_eq!(
            (first.requests[0].output, first.requests[0].touch_count),
            (40, 1)
        );
        assert_eq!(first.requests[0].touched_projects, vec!["blue/alpha"]);

        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(edit.as_bytes())
            .unwrap();
        store.ingest().unwrap();
        let second = store.load().unwrap();
        assert_eq!(
            (second.requests[0].output, second.requests[0].touch_count),
            (90, 2)
        );
        assert_eq!(
            second.requests[0].touched_projects,
            vec!["blue/alpha", "blue/beta"]
        );
        assert_eq!(second.requests[0].touched_workspaces, vec!["blue", "blue"]);
        assert_eq!(second.requests[0].seen_tool_use_ids.len(), 2);

        fs::write(projects.join("b.jsonl"), &read).unwrap();
        store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests[0].touch_count, 2);

        fs::write(&path, format!("{thinking}{read}")).unwrap();
        store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests[0].touch_count, 2);

        let replacement = projects.join("replacement.tmp");
        fs::write(&replacement, format!("{thinking}{read}{edit}")).unwrap();
        fs::rename(replacement, &path).unwrap();
        store.ingest().unwrap();
        let final_row = &store.load().unwrap().requests[0];
        assert_eq!((final_row.output, final_row.touch_count), (90, 2));
        assert_eq!(final_row.touched_projects, vec!["blue/alpha", "blue/beta"]);
        assert!(final_row.tool_touches.is_empty());
        let ledger_bytes = fs::read_to_string(store.dir.join("requests/2030-01.jsonl")).unwrap();
        assert!(!ledger_bytes.contains(alpha.join("a.rs").to_str().unwrap()));
        assert!(!ledger_bytes.contains(beta.join("b.rs").to_str().unwrap()));
    }

    #[test]
    fn parent_replacement_keeps_sidechain_tool_union() {
        // Known-bad: replacing a sidechain row with its parent discards the
        // sidechain's already-counted tool id and project touch.
        let (tmp, store, projects) = setup();
        let (root, alpha, beta) = configured_projects(&tmp, &store);
        let path = projects.join("sidechain.jsonl");
        let sidechain = streamed_copy(
            "2030-01-01T12:00:00Z",
            "req-side",
            40,
            &root,
            json!({"type":"tool_use","id":"toolu_synthetic_side","name":"Read",
                "input":{"file_path":alpha.join("a.rs")}}),
            true,
        );
        let parent = streamed_copy(
            "2030-01-01T12:00:01Z",
            "req-parent",
            90,
            &root,
            json!({"type":"tool_use","id":"toolu_synthetic_parent","name":"Edit",
                "input":{"file_path":beta.join("b.rs")}}),
            false,
        );
        fs::write(&path, sidechain).unwrap();
        store.ingest().unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(parent.as_bytes())
            .unwrap();
        store.ingest().unwrap();
        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 1);
        let row = &ledger.requests[0];
        assert_eq!(
            row.key,
            serde_json::to_string(&("request", "msg-union", "req-parent")).unwrap()
        );
        assert_eq!((row.output, row.touch_count), (90, 2));
        assert_eq!(row.touched_projects, vec!["blue/alpha", "blue/beta"]);
        assert_eq!(row.seen_tool_use_ids.len(), 2);
    }

    #[test]
    fn metadata_only_session_uses_last_title_in_file_order() {
        // Known-bad: requiring timestamps on title metadata discards these
        // rows; sorting by invented times cannot identify the last title.
        let (_tmp, store, projects) = setup();
        let path = projects.join("titles.jsonl");
        let titles = [
            json!({"type":"ai-title","sessionId":"sample","aiTitle":"first idea"}),
            json!({"type":"ai-title","sessionId":"sample","aiTitle":"current idea"}),
            json!({"type":"custom-title","sessionId":"sample","customTitle":"first name"}),
        ];
        fs::write(
            &path,
            titles
                .iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        assert_eq!(store.ingest().unwrap().malformed, 0);
        OpenOptions::new().append(true).open(&path).unwrap()
            .write_all(b"{\"type\":\"custom-title\",\"sessionId\":\"sample\",\"customTitle\":\"current name\"}\n")
            .unwrap();
        assert_eq!(store.ingest().unwrap().malformed, 0);
        let ledger = store.load().unwrap();
        let session = &ledger.sessions[0];
        assert_eq!((session.first, session.last), (None, None));
        assert_eq!(session.titles.len(), 4);
        assert_eq!(
            session
                .titles
                .iter()
                .filter(|title| title.source == "rename")
                .max_by_key(|title| (&title.file, title.offset))
                .unwrap()
                .value,
            "current name"
        );
    }

    #[test]
    fn incremental_partial_and_shrunk_file() {
        // Known-bad: advancing past a partial last line loses it; retaining an old
        // offset after shrink misses replacement content; rereading all bytes inflates counts.
        let (_tmp, store, projects) = setup();
        let path = projects.join("live.jsonl");
        let first = row("m1", "r1", "s1");
        let second = row("m2", "r2", "s1");
        fs::write(&path, format!("{first}{}", &second[..second.len() - 2])).unwrap();
        let first_run = store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests.len(), 1);
        assert_eq!(first_run.partial, 1);
        assert_eq!(store.ingest().unwrap().bytes_read, 0);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"}\n")
            .unwrap();
        let second_run = store.ingest().unwrap();
        assert_eq!(second_run.new_requests, 1);
        assert_eq!(store.load().unwrap().requests.len(), 2);
        fs::write(&path, &first).unwrap();
        let shrunk = store.ingest().unwrap();
        assert_eq!(shrunk.duplicates, 1);
        assert_eq!(store.load().unwrap().requests.len(), 2);
        let replacement = projects.join("replacement.tmp");
        fs::write(&replacement, row("m3", "r3", "s1")).unwrap();
        fs::rename(replacement, &path).unwrap();
        store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn incremental_ingest_leaves_unchanged_ledger_files_in_place() {
        use std::os::unix::fs::MetadataExt;

        let (_tmp, store, projects) = setup();
        let transcript = projects.join("source.jsonl");
        let january = row("jan", "jan", "sample");
        let february = row("feb", "feb", "sample").replace("2030-01-01", "2030-02-01");
        fs::write(&transcript, format!("{january}{february}")).unwrap();
        store.ingest().unwrap();
        let paths = [
            "requests/2030-01.jsonl",
            "requests/2030-02.jsonl",
            "sessions.jsonl",
            "summary.json",
            "cursors.json",
            "rates.json",
            ".lock",
        ];
        let inodes = || paths.map(|path| fs::metadata(store.dir.join(path)).unwrap().ino());
        let before = inodes();

        assert_eq!(store.ingest().unwrap().bytes_read, 0);
        assert_eq!(inodes(), before);

        let extra = row("extra", "extra", "sample").replace("2030-01-01", "2030-02-02");
        let mut writer = OpenOptions::new().append(true).open(&transcript).unwrap();
        writer.write_all(extra.as_bytes()).unwrap();
        assert_eq!(store.ingest().unwrap().new_requests, 1);
        let after = inodes();
        let changed = paths
            .into_iter()
            .zip(before.into_iter().zip(after))
            .filter_map(|(path, (old, new))| (old != new).then_some(path))
            .collect::<Vec<_>>();
        assert_eq!(
            changed,
            [
                "requests/2030-02.jsonl",
                "sessions.jsonl",
                "summary.json",
                "cursors.json"
            ]
        );
    }

    #[test]
    fn ingest_persists_tool_touches_on_same_output_duplicates() {
        let (tmp, store, projects) = setup();
        let (root, alpha, _) = configured_projects(&tmp, &store);
        let path = projects.join("stream.jsonl");
        let text = streamed_copy(
            "2030-01-01T12:00:00Z",
            "req-1",
            40,
            &root,
            json!({"type":"text","text":"synthetic"}),
            false,
        );
        fs::write(&path, text).unwrap();
        store.ingest().unwrap();
        let first = store.load().unwrap();
        assert_eq!(first.requests[0].touch_count, 0);

        let tool = streamed_copy(
            "2030-01-01T12:00:01Z",
            "req-1",
            40,
            &root,
            json!({"type":"tool_use","id":"toolu_synthetic_read","name":"Read",
                "input":{"file_path":alpha.join("src/lib.rs")}}),
            false,
        );
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tool.as_bytes())
            .unwrap();
        let report = store.ingest().unwrap();

        assert_eq!(report.duplicates, 1);
        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 1);
        let row = &ledger.requests[0];
        assert_eq!(row.output, 40);
        assert_eq!(row.time, first.requests[0].time);
        assert_eq!(row.touch_count, 1);
        assert_eq!(row.touched_projects, ["blue/alpha"]);
    }

    #[test]
    fn ingest_moves_replaced_rows_between_month_files() {
        let (_tmp, store, projects) = setup();
        let path = projects.join("source.jsonl");
        let first = row("move", "move", "sample");
        fs::write(&path, &first).unwrap();
        store.ingest().unwrap();
        let replacement = first
            .replace("2030-01-01", "2030-02-01")
            .replace("\"output_tokens\":20", "\"output_tokens\":21");
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writer.write_all(replacement.as_bytes()).unwrap();

        store.ingest().unwrap();

        assert!(
            fs::read(store.dir.join("requests/2030-01.jsonl"))
                .unwrap()
                .is_empty()
        );
        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 1);
        assert_eq!(ledger.requests[0].output, 21);
        assert!(store.dir.join("requests/2030-02.jsonl").is_file());
    }

    fn copied_history_fixture() -> (tempfile::TempDir, Store) {
        let tmp = tempfile::tempdir().unwrap();
        let history = |name| tmp.path().join(name).join("projects/history.jsonl");
        let default = history("default");
        let alice = history("alice");
        fs::create_dir_all(default.parent().unwrap()).unwrap();
        fs::write(&default, row("m1", "r1", "s1") + &row("m2", "r2", "s2")).unwrap();
        fs::create_dir_all(alice.parent().unwrap()).unwrap();
        fs::copy(&default, &alice).unwrap();
        let store = Store::new(
            tmp.path().join("usage"),
            vec![
                Source {
                    profile: "alice".into(),
                    directory: tmp.path().join("alice"),
                },
                Source {
                    profile: "default".into(),
                    directory: tmp.path().join("default"),
                },
            ],
        );
        (tmp, store)
    }

    #[test]
    fn copied_history_prefers_default_to_a_named_copy() {
        let (_tmp, store) = copied_history_fixture();

        store.ingest().unwrap();

        let ledger = store.load().unwrap();
        assert_eq!(ledger.requests.len(), 2);
        assert!(ledger.requests.iter().all(|row| row.profile == "default"));

        let copy = store.sources[0].directory.join("projects/history.jsonl");
        let streamed =
            row("m1", "r1", "s1").replace("\"output_tokens\":20", "\"output_tokens\":21");
        let mut writer = OpenOptions::new().append(true).open(copy).unwrap();
        writer.write_all(streamed.as_bytes()).unwrap();
        store.ingest().unwrap();
        assert!(
            store
                .load()
                .unwrap()
                .requests
                .iter()
                .all(|row| row.profile == "default")
        );
    }

    #[test]
    fn copied_history_is_recovered_from_surviving_source_after_purge() {
        let (_tmp, mut store) = copied_history_fixture();
        // Model a legacy ledger where Alice ingested first and the default
        // cursor subsequently advanced past the same deduplicated requests.
        let default = store.sources.pop().unwrap();
        store.ingest().unwrap();
        store.sources.push(default);
        store.ingest().unwrap();
        let before = store.load().unwrap();
        assert_eq!(before.requests.len(), 2);
        assert!(before.requests.iter().all(|row| row.profile == "alice"));
        assert_eq!(before.cursors.files.len(), 2);

        assert_eq!(store.purge_profile("alice").unwrap(), 2);
        store.sources.retain(|source| source.profile != "alice");
        store.ingest().unwrap();

        let after = store.load().unwrap();
        assert_eq!(after.requests.len(), 2);
        assert!(after.requests.iter().all(|row| row.profile == "default"));
        assert_eq!(
            after
                .requests
                .iter()
                .map(|row| &row.key)
                .collect::<Vec<_>>(),
            before
                .requests
                .iter()
                .map(|row| &row.key)
                .collect::<Vec<_>>(),
        );
    }

    #[cfg(unix)]
    #[test]
    fn usage_files_are_private_on_creation_and_after_migration() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, store, projects) = setup();
        fs::write(projects.join("source.jsonl"), row("m1", "r1", "s1")).unwrap();
        store.ingest().unwrap();
        super::super::report::label(&store, "s1", "workspace/project").unwrap();
        let files = [
            ".lock",
            "sessions.jsonl",
            "summary.json",
            "cursors.json",
            "rates.json",
            "labels.json",
            "requests/2030-01.jsonl",
        ];
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        let assert_modes = || {
            assert_eq!(mode(&store.dir), 0o700);
            assert_eq!(mode(&store.dir.join("requests")), 0o700);
            for name in files {
                assert_eq!(mode(&store.dir.join(name)), 0o600, "{name}");
            }
        };
        assert_modes();
        fs::set_permissions(&store.dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            store.dir.join("requests"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        for name in files {
            fs::set_permissions(store.dir.join(name), fs::Permissions::from_mode(0o644)).unwrap();
        }
        let rates_before = fs::read(store.dir.join("rates.json")).unwrap();

        assert_eq!(store.ingest().unwrap().bytes_read, 0);

        assert_modes();
        assert_eq!(
            fs::read(store.dir.join("rates.json")).unwrap(),
            rates_before
        );
    }

    #[test]
    fn malformed_ledger_rows_are_counted_and_do_not_block_purge() {
        let (tmp, mut store, projects) = setup();
        let other = tmp.path().join("other");
        fs::create_dir_all(other.join("projects")).unwrap();
        fs::write(projects.join("sample.jsonl"), row("m1", "r1", "s1")).unwrap();
        fs::write(other.join("projects/other.jsonl"), row("m2", "r2", "s2")).unwrap();
        store.sources.push(Source {
            profile: "other".into(),
            directory: other,
        });
        store.ingest().unwrap();
        let month = store.dir.join("requests/2030-01.jsonl");
        let rows = fs::read_to_string(&month).unwrap();
        let (first, rest) = rows.split_once('\n').unwrap();
        fs::write(&month, format!("{first}\ninvalid ledger row\n{rest}")).unwrap();

        let loaded = store.load();
        assert!(loaded.is_ok());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.requests.len(), 2);
        assert_eq!(loaded.malformed_rows, 1);
        let (report, _) = super::super::report::verify(&store).unwrap();
        assert!(report.contains("1 unreadable lines"), "{report}");

        assert_eq!(store.purge_profile("sample").unwrap(), 1);
        let remaining = store.load().unwrap();
        assert_eq!(remaining.malformed_rows, 0);
        assert_eq!(remaining.requests.len(), 1);
        assert_eq!(remaining.requests[0].profile, "other");
    }

    #[test]
    fn transcript_deletion_does_not_delete_ledger_rows() {
        // Known-bad: rebuilding the ledger from only currently present transcripts.
        let (_tmp, store, projects) = setup();
        let path = projects.join("history.jsonl");
        fs::write(&path, row("m1", "r1", "s1")).unwrap();
        store.ingest().unwrap();
        fs::remove_file(path).unwrap();
        store.ingest().unwrap();
        assert_eq!(store.load().unwrap().requests.len(), 1);
    }

    #[test]
    fn ingest_is_read_only_toward_source_and_purge_removes_only_selected_profile() {
        // Known-bad: rewriting a transcript during ingest, or deleting ledger
        // rows as a side effect of ordinary source disappearance.
        let (_tmp, store, projects) = setup();
        let path = projects.join("source.jsonl");
        fs::write(&path, row("m1", "r1", "s1")).unwrap();
        let before_bytes = fs::read(&path).unwrap();
        let before_mtime = fs::metadata(&path).unwrap().modified().unwrap();
        store.ingest().unwrap();
        assert_eq!(fs::read(&path).unwrap(), before_bytes);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            before_mtime
        );
        assert_eq!(store.purge_profile("sample").unwrap(), 1);
        assert!(store.load().unwrap().requests.is_empty());
    }

    #[test]
    fn ingest_removes_only_stale_atomic_usage_temps() {
        let (_tmp, store, _) = setup();
        let requests = store.dir.join("requests");
        fs::create_dir_all(&requests).unwrap();
        let stale = [
            store.dir.join(".summary.json.123.456.0.tmp"),
            requests.join(".cswitch.123.456.1.tmp"),
        ];
        let nonmatching = [
            store.dir.join(".summary.json.notes.456.0.tmp"),
            requests.join(".2030-01.jsonl.123.456.tmp"),
        ];
        let fresh = [
            store.dir.join(".cswitch.123.456.2.tmp"),
            requests.join(".2030-01.jsonl.123.456.2.tmp"),
        ];
        let old = SystemTime::now() - Duration::from_secs(16 * 60);
        for path in stale.iter().chain(&nonmatching) {
            File::create(path).unwrap().set_modified(old).unwrap();
        }
        for path in &fresh {
            fs::write(path, "another writer").unwrap();
        }
        #[cfg(unix)]
        let matching_dir = {
            let path = requests.join(".cswitch.123.456.3.tmp");
            fs::create_dir(&path).unwrap();
            File::open(&path).unwrap().set_modified(old).unwrap();
            path
        };

        store.ingest().unwrap();

        assert!(stale.iter().all(|path| !path.exists()));
        assert!(nonmatching.iter().chain(&fresh).all(|path| path.is_file()));
        #[cfg(unix)]
        assert!(matching_dir.is_dir());
    }

    #[test]
    fn held_lock_skips_ingest_without_writing_rows() {
        // Known-bad: proceeding when try_lock reports contention writes
        // ledger rows while another ingest owns the lock.
        let (_tmp, store, projects) = setup();
        fs::write(projects.join("one.jsonl"), row("m1", "r1", "s1")).unwrap();
        fs::create_dir_all(&store.dir).unwrap();
        let lock = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(store.dir.join(".lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(store.ingest().unwrap().skipped_lock);
        assert!(store.load().unwrap().requests.is_empty());
        drop(lock);
        assert_eq!(store.ingest().unwrap().new_requests, 1);
        assert_eq!(store.load().unwrap().requests.len(), 1);
    }

    #[test]
    fn ingested_session_titles_are_capped_at_two_hundred_characters() {
        let (_tmp, store, projects) = setup();
        let long = "é".repeat(10_000);
        let lines = [
            json!({"type":"user","timestamp":"2030-01-01T12:00:00Z",
                "sessionId":"sample","message":{"content":format!("/rename {long}")}}),
            json!({"type":"custom-title","sessionId":"sample","customTitle":long}),
            json!({"type":"system","subtype":"ai-title","sessionId":"sample","aiTitle":long}),
        ];
        let text = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        fs::write(projects.join("titles.jsonl"), text).unwrap();

        store.ingest().unwrap();

        let ledger = store.load().unwrap();
        let titles = &ledger.sessions[0].titles;
        assert_eq!(titles.len(), 3);
        for title in titles {
            assert_eq!(title.value, "é".repeat(200));
        }
    }

    #[test]
    fn prompt_and_tool_input_canary_never_enters_ledger() {
        // Known-bad: serializing message content or raw file_path, path, and
        // notebook_path tool values leaks prompts and tool-input paths.
        let (_tmp, store, projects) = setup();
        let canary = "CANARY_PRIVATE_PROMPT_0000";
        let mut value: serde_json::Value =
            serde_json::from_str(row("m1", "r1", "s1").trim()).unwrap();
        value["message"]["content"] = json!([
            {"type":"text", "text":canary},
            {"type":"tool_use", "id":"toolu_synthetic_canary", "input":{"command":canary,
                "file_path":format!("/synthetic/atlas/{canary}.rs"),
                "path":format!("/synthetic/atlas/{canary}.txt"),
                "notebook_path":format!("/synthetic/atlas/{canary}.ipynb")}}
        ]);
        fs::write(projects.join("one.jsonl"), value.to_string() + "\n").unwrap();
        store.ingest().unwrap();
        for entry in fs::read_dir(&store.dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                assert!(
                    !fs::read_to_string(path)
                        .unwrap_or_default()
                        .contains(canary)
                );
            } else if path.is_dir() {
                for file in fs::read_dir(path).unwrap() {
                    assert!(
                        !fs::read_to_string(file.unwrap().path())
                            .unwrap()
                            .contains(canary)
                    );
                }
            }
        }
        let stored = store.load().unwrap();
        assert!(stored.requests[0].tool_touches.is_empty());
        assert_eq!(stored.requests[0].touch_count, 3);
    }
}
