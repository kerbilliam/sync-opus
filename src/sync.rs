use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::SystemTime;

use walkdir::WalkDir;

const LOSSLESS_EXTENSIONS: &[&str] = &["flac", "wav", "wave", "aiff", "aif", "aifc"];

pub struct Options {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub bitrate: u32,
    pub jobs: usize,
    pub discard_pictures: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub encoded: usize,
    pub copied: usize,
    pub skipped: usize,
    pub failed: usize,
}

struct PlannedFile {
    rel: PathBuf,
    source: PathBuf,
    mtime: SystemTime,
    lossless: bool,
}

struct Collision {
    discarded: PathBuf,
    kept: PathBuf,
    output: PathBuf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Encode,
    Copy,
}

struct Task {
    source: PathBuf,
    dest: PathBuf,
    action: Action,
}

enum TaskOutcome {
    Encoded,
    Copied,
    Failed { source: PathBuf, message: String },
}

struct Work {
    tasks: Vec<Task>,
    skipped: usize,
    failed: usize,
    collisions: Vec<Collision>,
}

pub fn run(options: Options) -> Result<Summary, String> {
    if options.bitrate == 0 {
        return Err("bitrate must be a positive number of kbps".into());
    }

    let source = require_directory(&options.source, false)?;
    let destination = require_directory(&options.destination, true)?;
    if let Some(message) = directories_overlap(&source, &destination) {
        return Err(message);
    }
    ensure_opusenc()?;

    let work = collect_work(&source, &destination)?;
    for collision in &work.collisions {
        eprintln!(
            "syncopus: '{}' and '{}' both produce '{}'; keeping '{}'",
            collision.discarded.display(),
            collision.kept.display(),
            collision.output.display(),
            collision.kept.display()
        );
    }

    let already_done = work.skipped + work.failed;
    let (encoded, copied, failed) = execute(
        work.tasks,
        options.jobs,
        options.bitrate,
        options.discard_pictures,
        already_done,
    );

    Ok(Summary {
        encoded,
        copied,
        skipped: work.skipped,
        failed: work.failed + failed,
    })
}

fn require_directory(path: &Path, create: bool) -> Result<PathBuf, String> {
    if create {
        fs::create_dir_all(path)
            .map_err(|err| format!("creating directory '{}': {err}", path.display()))?;
    }

    let metadata =
        fs::metadata(path).map_err(|_| format!("'{}' is not a directory", path.display()))?;
    if !metadata.is_dir() {
        return Err(format!("'{}' is not a directory", path.display()));
    }

    fs::canonicalize(path).map_err(|err| format!("resolving '{}': {err}", path.display()))
}

fn directories_overlap(source: &Path, destination: &Path) -> Option<String> {
    if source == destination {
        Some("source and destination are the same directory".into())
    } else if destination.starts_with(source) {
        Some(format!(
            "destination '{}' is inside source '{}'",
            destination.display(),
            source.display()
        ))
    } else if source.starts_with(destination) {
        Some(format!(
            "source '{}' is inside destination '{}'",
            source.display(),
            destination.display()
        ))
    } else {
        None
    }
}

fn ensure_opusenc() -> Result<(), String> {
    match Command::new("opusenc")
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            Err("opusenc not found. Install opus-tools to provide opusenc.".into())
        }
        Err(err) => Err(format!("running opusenc: {err}")),
    }
}

#[cfg(test)]
fn opusenc_available() -> bool {
    ensure_opusenc().is_ok()
}

fn collect_work(source: &Path, destination: &Path) -> Result<Work, String> {
    let mut directories = Vec::new();
    let mut files = Vec::new();
    let mut failed = 0usize;

    for entry in WalkDir::new(source).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                failed += 1;
                eprintln!("syncopus: {err}");
                continue;
            }
        };

        let file_type = entry.file_type();
        let rel = entry.path().strip_prefix(source).map_err(|_| {
            format!(
                "'{}' is not under '{}'",
                entry.path().display(),
                source.display()
            )
        })?;

        if file_type.is_dir() {
            directories.push(rel.to_path_buf());
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        let mtime = match modified_time(&entry) {
            Ok(mtime) => mtime,
            Err(err) => {
                failed += 1;
                eprintln!("syncopus: {}: {err}", entry.path().display());
                continue;
            }
        };

        files.push(PlannedFile {
            rel: rel.to_path_buf(),
            source: entry.path().to_path_buf(),
            mtime,
            lossless: is_lossless(entry.path()),
        });
    }

    for rel in &directories {
        let target = destination.join(rel);
        fs::create_dir_all(&target)
            .map_err(|err| format!("creating directory '{}': {err}", target.display()))?;
    }

    let (files, collisions) = resolve_collisions(files);
    let mut tasks = Vec::new();
    let mut skipped = collisions.len();

    for file in files {
        let output_rel = output_relative(&file.rel, file.lossless);
        let dest = destination.join(output_rel);
        match needs_update(file.mtime, &dest) {
            Ok(true) => tasks.push(Task {
                source: file.source,
                dest,
                action: if file.lossless {
                    Action::Encode
                } else {
                    Action::Copy
                },
            }),
            Ok(false) => skipped += 1,
            Err(message) => {
                failed += 1;
                eprintln!("syncopus: {}: {message}", file.source.display());
            }
        }
    }

    Ok(Work {
        tasks,
        skipped,
        failed,
        collisions,
    })
}

fn modified_time(entry: &walkdir::DirEntry) -> Result<SystemTime, String> {
    let metadata = entry.metadata().map_err(|err| err.to_string())?;
    metadata.modified().map_err(|err| err.to_string())
}

fn is_lossless(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            LOSSLESS_EXTENSIONS
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(extension))
        })
}

fn output_relative(rel: &Path, lossless: bool) -> PathBuf {
    let mut output = rel.to_path_buf();
    if lossless {
        output.set_extension("opus");
    }
    output
}

fn resolve_collisions(files: Vec<PlannedFile>) -> (Vec<PlannedFile>, Vec<Collision>) {
    let mut groups: HashMap<PathBuf, Vec<PlannedFile>> = HashMap::new();
    for file in files {
        let output = output_relative(&file.rel, file.lossless);
        groups.entry(output).or_default().push(file);
    }

    let mut kept = Vec::new();
    let mut collisions = Vec::new();
    for (output, mut group) in groups {
        if group.len() == 1 {
            kept.extend(group);
            continue;
        }

        let winner_index = newest_index(&group);
        let winner_rel = group[winner_index].rel.clone();
        for (index, file) in group.iter().enumerate() {
            if index == winner_index {
                continue;
            }
            collisions.push(Collision {
                discarded: file.rel.clone(),
                kept: winner_rel.clone(),
                output: output.clone(),
            });
        }
        kept.push(group.swap_remove(winner_index));
    }

    (kept, collisions)
}

fn newest_index(files: &[PlannedFile]) -> usize {
    let mut winner = 0;
    for (index, file) in files.iter().enumerate().skip(1) {
        if file.mtime > files[winner].mtime {
            winner = index;
        }
    }
    winner
}

fn needs_update(src_mtime: SystemTime, dest: &Path) -> Result<bool, String> {
    match dest.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            let dest_mtime = metadata
                .modified()
                .map_err(|err| format!("reading modified time of '{}': {err}", dest.display()))?;
            Ok(src_mtime > dest_mtime)
        }
        Ok(_) => Err(format!(
            "'{}' exists and is not a regular file",
            dest.display()
        )),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(true),
        Err(err) => Err(format!("inspecting '{}': {err}", dest.display())),
    }
}

fn execute(
    tasks: Vec<Task>,
    jobs: usize,
    bitrate: u32,
    discard_pictures: bool,
    already_done: usize,
) -> (usize, usize, usize) {
    let total = already_done + tasks.len();
    if total == 0 {
        return (0, 0, 0);
    }
    if tasks.is_empty() {
        draw_progress(already_done, total);
        eprintln!();
        return (0, 0, 0);
    }

    draw_progress(already_done, total);

    let workers = jobs.max(1).min(tasks.len());
    let (job_tx, job_rx) = mpsc::channel();
    let job_rx = Arc::new(Mutex::new(job_rx));
    let (result_tx, result_rx) = mpsc::channel();

    let (encoded, copied, failed, errors) = thread::scope(|scope| {
        for _ in 0..workers {
            let job_rx = Arc::clone(&job_rx);
            let result_tx = result_tx.clone();
            scope.spawn(move || worker(job_rx, result_tx, bitrate, discard_pictures));
        }
        drop(result_tx);
        for task in tasks {
            let _ = job_tx.send(task);
        }
        drop(job_tx);

        let mut encoded = 0;
        let mut copied = 0;
        let mut failed = 0;
        let mut errors = Vec::new();
        let mut done = already_done;
        for outcome in result_rx {
            match outcome {
                TaskOutcome::Encoded => encoded += 1,
                TaskOutcome::Copied => copied += 1,
                TaskOutcome::Failed { source, message } => {
                    failed += 1;
                    errors.push((source, message));
                }
            }
            done += 1;
            draw_progress(done, total);
        }
        (encoded, copied, failed, errors)
    });

    eprintln!();
    for (source, message) in errors {
        eprintln!("syncopus: {}: {message}", source.display());
    }
    (encoded, copied, failed)
}

fn progress_line(done: usize, total: usize) -> String {
    let percent = done * 100 / total;
    let width = total.to_string().len();
    format!("{done:>width$}/{total} {percent:>3}%")
}

fn draw_progress(done: usize, total: usize) {
    eprint!("\r{}", progress_line(done, total));
    let _ = io::stderr().flush();
}

fn worker(
    jobs: Arc<Mutex<Receiver<Task>>>,
    results: Sender<TaskOutcome>,
    bitrate: u32,
    discard_pictures: bool,
) {
    loop {
        let message = jobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv();
        let task = match message {
            Ok(task) => task,
            Err(_) => break,
        };
        let outcome = run_task(&task, bitrate, discard_pictures);
        let _ = results.send(outcome);
    }
}

fn run_task(task: &Task, bitrate: u32, discard_pictures: bool) -> TaskOutcome {
    let result = (|| {
        if let Some(parent) = task
            .dest
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)
                .map_err(|err| format!("creating directory '{}': {err}", parent.display()))?;
        }
        match task.action {
            Action::Encode => encode(&task.source, &task.dest, bitrate, discard_pictures),
            Action::Copy => copy_file(&task.source, &task.dest),
        }
    })();

    match result {
        Ok(()) => match task.action {
            Action::Encode => TaskOutcome::Encoded,
            Action::Copy => TaskOutcome::Copied,
        },
        Err(message) => TaskOutcome::Failed {
            source: task.source.clone(),
            message,
        },
    }
}

fn encode(source: &Path, dest: &Path, bitrate: u32, discard_pictures: bool) -> Result<(), String> {
    commit_output(dest, |temp| {
        let args = opusenc_args(bitrate, discard_pictures, source, temp);
        let output = Command::new("opusenc")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .map_err(|err| {
                if err.kind() == ErrorKind::NotFound {
                    "opusenc not found. Install opus-tools to provide opusenc.".to_string()
                } else {
                    format!("running opusenc: {err}")
                }
            })?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stderr = stderr.trim();
            if stderr.is_empty() {
                Err(format!("opusenc exited with {}", output.status))
            } else {
                Err(format!("opusenc exited with {}: {stderr}", output.status))
            }
        }
    })
}

fn opusenc_args(bitrate: u32, discard_pictures: bool, source: &Path, dest: &Path) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("--quiet"),
        OsString::from("--bitrate"),
        OsString::from(bitrate.to_string()),
        OsString::from("--vbr"),
    ];
    if discard_pictures {
        args.push(OsString::from("--discard-pictures"));
    }
    args.push(source.as_os_str().to_os_string());
    args.push(dest.as_os_str().to_os_string());
    args
}

fn copy_file(source: &Path, dest: &Path) -> Result<(), String> {
    commit_output(dest, |temp| {
        fs::copy(source, temp)
            .map(|_| ())
            .map_err(|err| format!("copying to '{}': {err}", temp.display()))
    })
}

/// Write the new bytes beside `dest`, then rename them into place.
///
/// The partial file is in the destination directory, so the rename stays on
/// that volume when the source is on another drive. The payload is written once.
fn commit_output(
    dest: &Path,
    produce: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let temp = partial_path(dest);
    if let Err(err) = produce(&temp) {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }

    match replace_file(&temp, dest) {
        Ok(()) => Ok(()),
        Err(err) => {
            // After a failed Windows delete-then-rename, `temp` may be the only
            // complete copy. Keep it when the destination name is already gone.
            if dest.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&temp);
            }
            Err(format!(
                "replacing '{}' with '{}': {err}",
                dest.display(),
                temp.display()
            ))
        }
    }
}

fn partial_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().unwrap_or(OsStr::new("output"));
    let mut partial = OsString::from(name);
    partial.push(".syncopus-partial");
    dest.with_file_name(partial)
}

fn replace_file(temp: &Path, dest: &Path) -> io::Result<()> {
    // Windows rename does not replace an existing name. Unix rename does.
    if cfg!(windows) && dest.symlink_metadata().is_ok() {
        fs::remove_file(dest)?;
    }
    fs::rename(temp, dest)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("syncopus-{name}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn abs(parts: &[&str]) -> PathBuf {
        let mut path = if cfg!(windows) {
            PathBuf::from(r"C:\")
        } else {
            PathBuf::from("/")
        };
        for part in parts {
            path.push(part);
        }
        path
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }

    fn planned(rel: &str, secs: u64, lossless: bool) -> PlannedFile {
        PlannedFile {
            rel: PathBuf::from(rel),
            source: PathBuf::from(rel),
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            lossless,
        }
    }

    fn write_silence_wav(path: &Path) -> io::Result<()> {
        let sample_rate: u32 = 8_000;
        let samples: u32 = sample_rate;
        let data_len = samples * 2;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(bytes.len() + data_len as usize, 0);
        fs::write(path, bytes)
    }

    #[test]
    fn progress_line_shows_count_and_percent() {
        assert_eq!(progress_line(0, 10), " 0/10   0%");
        assert_eq!(progress_line(1, 10), " 1/10  10%");
        assert_eq!(progress_line(10, 10), "10/10 100%");
        assert_eq!(progress_line(1, 3), "1/3  33%");
        assert_eq!(progress_line(2, 3), "2/3  66%");
    }

    #[test]
    fn classifies_native_lossless_extensions() {
        for name in [
            "a.flac", "a.FLAC", "a.wav", "a.WAVE", "a.aiff", "a.AIF", "a.aifc",
        ] {
            assert!(is_lossless(Path::new(name)), "{name}");
        }
        for name in ["a.mp3", "a.opus", "a.m4a", "a.txt", "a", "flac"] {
            assert!(!is_lossless(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn maps_lossless_extension_to_opus() {
        let rel = Path::new("Album").join("Track.FLAC");
        assert_eq!(
            output_relative(&rel, true),
            Path::new("Album").join("Track.opus")
        );
    }

    #[test]
    fn keeps_other_relative_paths() {
        let rel = Path::new("Album").join("cover.jpg");
        assert_eq!(output_relative(&rel, false), rel);
    }

    #[test]
    fn partial_name_stays_in_the_destination_directory() {
        let dest = Path::new("Album").join("Track.opus");
        let partial = partial_path(&dest);
        assert_eq!(partial.parent(), dest.parent());
        assert_eq!(partial.file_name().unwrap(), "Track.opus.syncopus-partial");
    }

    #[test]
    fn newer_source_replaces_older_destination() {
        let root = TempDir::new("newer");
        let source = root.path.join("source.bin");
        let dest = root.path.join("dest.bin");
        fs::write(&source, b"s").unwrap();
        fs::write(&dest, b"d").unwrap();
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = older + Duration::from_secs(60);
        set_mtime(&source, newer);
        set_mtime(&dest, older);
        assert!(needs_update(newer, &dest).unwrap());
    }

    #[test]
    fn older_or_equal_source_is_left_alone() {
        let root = TempDir::new("older");
        let dest = root.path.join("dest.bin");
        fs::write(&dest, b"d").unwrap();
        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let newer = older + Duration::from_secs(60);
        set_mtime(&dest, newer);
        assert!(!needs_update(older, &dest).unwrap());
        set_mtime(&dest, older);
        assert!(!needs_update(older, &dest).unwrap());
    }

    #[test]
    fn missing_destination_is_written() {
        let root = TempDir::new("missing");
        let dest = root.path.join("dest.bin");
        assert!(needs_update(SystemTime::UNIX_EPOCH, &dest).unwrap());
    }

    #[test]
    fn destination_directory_is_an_error() {
        let root = TempDir::new("dest-dir");
        let dest = root.path.join("track.opus");
        fs::create_dir(&dest).unwrap();
        let err = needs_update(SystemTime::UNIX_EPOCH, &dest).unwrap_err();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn detects_overlapping_directories() {
        let source = abs(&["music"]);
        let nested = abs(&["music", "opus"]);
        let sibling = abs(&["music-backup"]);
        let elsewhere = abs(&["other"]);

        assert!(directories_overlap(&source, &source).is_some());
        assert!(directories_overlap(&source, &nested).is_some());
        assert!(directories_overlap(&nested, &source).is_some());
        assert!(directories_overlap(&source, &sibling).is_none());
        assert!(directories_overlap(&source, &elsewhere).is_none());
    }

    #[test]
    fn rejects_overlapping_directories_before_encoding() {
        let root = TempDir::new("overlap");
        let source = root.path.join("source");
        let dest = source.join("out");
        fs::create_dir_all(&dest).unwrap();

        let nested = run(Options {
            source: source.clone(),
            destination: dest,
            bitrate: 128,
            jobs: 1,
            discard_pictures: false,
        })
        .unwrap_err();
        assert!(nested.contains("inside"), "{nested}");

        let same = run(Options {
            source: source.clone(),
            destination: source,
            bitrate: 128,
            jobs: 1,
            discard_pictures: false,
        })
        .unwrap_err();
        assert!(same.contains("same directory"), "{same}");
    }

    #[test]
    fn rejects_a_missing_source_directory() {
        let root = TempDir::new("missing-source");
        let err = run(Options {
            source: root.path.join("nope"),
            destination: root.path.join("out"),
            bitrate: 128,
            jobs: 1,
            discard_pictures: false,
        })
        .unwrap_err();
        assert!(err.contains("not a directory"), "{err}");
        assert!(!root.path.join("out").exists());
    }

    #[test]
    fn keeps_the_newer_source_when_outputs_collide() {
        let (kept, discarded) = resolve_collisions(vec![
            planned("Song.wav", 10, true),
            planned("Song.flac", 20, true),
        ]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].rel, PathBuf::from("Song.flac"));
        assert_eq!(discarded.len(), 1);
        assert_eq!(discarded[0].discarded, PathBuf::from("Song.wav"));
        assert_eq!(discarded[0].kept, PathBuf::from("Song.flac"));
        assert_eq!(discarded[0].output, PathBuf::from("Song.opus"));

        let (kept, discarded) = resolve_collisions(vec![
            planned("Song.flac", 20, true),
            planned("Song.wav", 10, true),
        ]);
        assert_eq!(kept[0].rel, PathBuf::from("Song.flac"));
        assert_eq!(discarded[0].discarded, PathBuf::from("Song.wav"));
    }

    #[test]
    fn equal_mtime_collision_keeps_the_first_source() {
        let (kept, discarded) = resolve_collisions(vec![
            planned("Song.flac", 5, true),
            planned("Song.wav", 5, true),
        ]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].rel, PathBuf::from("Song.flac"));
        assert_eq!(discarded[0].discarded, PathBuf::from("Song.wav"));
    }

    #[test]
    fn distinct_outputs_are_all_kept() {
        let (kept, discarded) =
            resolve_collisions(vec![planned("A.flac", 1, true), planned("B.txt", 1, false)]);
        assert_eq!(kept.len(), 2);
        assert!(discarded.is_empty());
    }

    #[test]
    fn opusenc_args_include_vbr_and_optional_picture_flag() {
        let source = Path::new("in.flac");
        let dest = Path::new("out.opus.syncopus-partial");
        let args = opusenc_args(128, false, source, dest);
        assert_eq!(
            args.iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>(),
            [
                "--quiet",
                "--bitrate",
                "128",
                "--vbr",
                "in.flac",
                "out.opus.syncopus-partial"
            ]
        );

        let args = opusenc_args(96, true, source, dest);
        assert_eq!(args[4], OsString::from("--discard-pictures"));
        assert_eq!(args[5], source.as_os_str());
    }

    #[test]
    fn commit_replaces_destination_and_removes_partial() {
        let root = TempDir::new("commit");
        let dest = root.path.join("notes.txt");
        fs::write(&dest, b"old").unwrap();
        commit_output(&dest, |temp| {
            fs::write(temp, b"new").map_err(|err| err.to_string())
        })
        .unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert!(!partial_path(&dest).exists());
    }

    #[test]
    fn failed_produce_leaves_the_destination_file() {
        let root = TempDir::new("commit-fail");
        let dest = root.path.join("notes.txt");
        fs::write(&dest, b"old").unwrap();
        let err = commit_output(&dest, |temp| {
            fs::write(temp, b"partial").unwrap();
            Err("boom".into())
        })
        .unwrap_err();
        assert!(err.contains("boom"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!partial_path(&dest).exists());
    }

    #[test]
    fn mirrors_empty_directories_and_plans_copies() {
        let root = TempDir::new("dirs");
        let source = root.path.join("source");
        let dest = root.path.join("dest");
        fs::create_dir_all(source.join("Album").join("empty")).unwrap();
        fs::write(source.join("Album").join("notes.txt"), b"x").unwrap();
        fs::create_dir_all(&dest).unwrap();

        let work = collect_work(&source, &dest).unwrap();
        assert!(dest.join("Album").join("empty").is_dir());
        assert_eq!(work.tasks.len(), 1);
        assert_eq!(work.tasks[0].action, Action::Copy);
        assert_eq!(work.tasks[0].dest, dest.join("Album").join("notes.txt"));
    }

    #[test]
    fn smoke_sync_with_opusenc() {
        if !opusenc_available() {
            eprintln!("skipping opusenc smoke test: opusenc not found");
            return;
        }

        let root = TempDir::new("smoke");
        let source = root.path.join("source");
        let dest = root.path.join("dest");
        fs::create_dir_all(source.join("Album").join("empty")).unwrap();
        fs::create_dir_all(&dest).unwrap();

        let song = source.join("Album").join("song.wav");
        write_silence_wav(&song).unwrap();
        fs::write(source.join("notes.txt"), b"hello").unwrap();

        let held_src = source.join("held.wav");
        write_silence_wav(&held_src).unwrap();
        let held_dest = dest.join("held.opus");
        fs::write(&held_dest, b"KEPT").unwrap();

        let aged_src = source.join("aged.wav");
        write_silence_wav(&aged_src).unwrap();
        let aged_dest = dest.join("aged.opus");
        fs::write(&aged_dest, b"OLD").unwrap();

        let bad = source.join("bad.wav");
        fs::write(&bad, b"not a wav").unwrap();
        let bad_dest = dest.join("bad.opus");
        fs::write(&bad_dest, b"SAFE").unwrap();

        let older = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let middle = older + Duration::from_secs(60);
        let newer = older + Duration::from_secs(120);
        set_mtime(&held_src, middle);
        set_mtime(&held_dest, newer);
        set_mtime(&aged_src, middle);
        set_mtime(&aged_dest, older);
        set_mtime(&bad, middle);
        set_mtime(&bad_dest, older);

        let summary = run(Options {
            source: source.clone(),
            destination: dest.clone(),
            bitrate: 64,
            jobs: 2,
            discard_pictures: true,
        })
        .unwrap();

        assert_eq!(summary.failed, 1, "bad.wav should fail");
        assert_eq!(summary.encoded, 2, "song.wav and aged.wav");
        assert_eq!(summary.copied, 1, "notes.txt");
        assert_eq!(summary.skipped, 1, "held.wav");
        assert!(dest.join("Album").join("empty").is_dir());
        assert!(
            fs::read(dest.join("Album").join("song.opus"))
                .unwrap()
                .starts_with(b"OggS")
        );
        assert_eq!(fs::read(dest.join("notes.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(&held_dest).unwrap(), b"KEPT");
        assert!(fs::read(&aged_dest).unwrap().starts_with(b"OggS"));
        assert_eq!(fs::read(&bad_dest).unwrap(), b"SAFE");
        assert!(!partial_path(&dest.join("Album").join("song.opus")).exists());
        assert!(!partial_path(&bad_dest).exists());
    }
}
