use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use walker::WalkError;

use crate::{hashing::get_hashes, walker::walk};

mod hashing;
mod walker;

#[derive(thiserror::Error, Debug, Clone)]
pub enum SortError {
    #[error("Could not get EXIF data for {0}")]
    InvalidExifFormat(String),
    #[error("I/O Error: {0}")]
    Io(Arc<std::io::Error>),
    #[error("Error walking files: {0}")]
    Walking(#[from] WalkError),
    #[error("EXIF error: {0}")]
    Exif(Arc<exif::Error>),
    #[error("Join error: Failed to join task")]
    Join,
}
impl From<std::io::Error> for SortError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(Arc::new(e))
    }
}
impl From<exif::Error> for SortError {
    fn from(e: exif::Error) -> Self {
        Self::Exif(Arc::new(e))
    }
}

impl From<Box<dyn std::any::Any + Send>> for SortError {
    fn from(_: Box<dyn std::any::Any + Send>) -> Self {
        Self::Join
    }
}

#[derive(Debug, Clone)]
pub enum SortProgress {
    Started,
    Hashing(f32),
    MovingPhotos(f32),
    Done(String),
    Error(SortError),
}

impl SortProgress {
    pub fn completion(&self) -> f32 {
        match self {
            Self::Started => 0.0,
            Self::Hashing(v) => v * 0.9,
            Self::MovingPhotos(v) => v * 0.1,
            Self::Done(_) => 1.0,
            Self::Error(_) => 0.0,
        }
    }
}

pub fn sort(
    infolder: PathBuf,
    outfolder: PathBuf,
    sender: watch::WatchSender<SortProgress>,
) -> Result<(), SortError> {
    sender.send(SortProgress::Started);
    let mut pathlist = walk(&infolder)?;
    let existing_files = walk(&outfolder)?;
    let in_pathlist = pathlist.clone();
    let total_files = existing_files.len() + pathlist.len();
    let input_file_count = in_pathlist.len();
    let finished_files = Arc::new(AtomicUsize::new(0));
    let ff1 = finished_files.clone();
    let ff2 = finished_files.clone();
    let inhashes_handle = std::thread::spawn(move || get_hashes(in_pathlist, ff1));
    let outhashes_handle = std::thread::spawn(move || get_hashes(existing_files, ff2));
    while total_files > finished_files.load(Ordering::Relaxed) {
        let percentage = finished_files.load(Ordering::Relaxed) as f32 / total_files as f32;
        sender.send(SortProgress::Hashing(percentage))
    }
    let inhashes = inhashes_handle.join()??;
    let outhashes = outhashes_handle.join()??;
    for hash in outhashes.keys() {
        if let Some(path) = inhashes.get(hash) {
            pathlist.retain(|p| p != path);
        }
    }
    let deduped_count = pathlist.len();
    let deduped_pathlist_length = deduped_count as f32;
    let mut moved_counter = 0.0;
    let mut unknown_counter = 0usize;
    for path in pathlist {
        if let Some(datetime) = extract_exif_datetime(&path)? {
            copy_to_dated_folder(&path, &outfolder, &datetime)?;
        } else {
            handle_unknown(&path, &outfolder)?;
            unknown_counter += 1;
        }
        moved_counter += 1.0;
        sender.send(SortProgress::MovingPhotos(
            moved_counter / deduped_pathlist_length,
        ));
    }
    let skipped_duplicates = input_file_count.saturating_sub(deduped_count);
    let sorted_counter = deduped_count - unknown_counter;
    sender.send(SortProgress::Done(format!(
        "Sorting complete! Sorted {} files, moved {} unknown files, skipped {} duplicate files",
        sorted_counter, unknown_counter, skipped_duplicates
    )));
    Ok(())
}

fn extract_exif_datetime(path: &std::path::Path) -> std::io::Result<Option<exif::DateTime>> {
    let mut file_reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let exifreader = exif::Reader::new();
    let exif = match exifreader.read_from_container(&mut file_reader) {
        Ok(ex) => ex,
        Err(err) => {
            tracing::warn!("Could not read EXIF data for {}: {err}", path.display());
            return Ok(None);
        }
    };
    let Some(field) = exif.get_field(exif::Tag::DateTime, exif::In::PRIMARY) else {
        return Ok(None);
    };
    let exif::Value::Ascii(ref vec) = field.value else {
        return Ok(None);
    };
    let Some(first) = vec.first() else {
        return Ok(None);
    };
    Ok(exif::DateTime::from_ascii(first).ok())
}

fn copy_to_dated_folder(
    path: &std::path::Path,
    outfolder: &std::path::Path,
    datetime: &exif::DateTime,
) -> std::io::Result<()> {
    let folder_year = datetime.year.to_string();
    let folder_month = int_to_month_name(datetime.month);
    let day_raw = datetime.day.to_string();
    let day_suffix = get_day_suffix(&day_raw);
    let mut datafolder = outfolder.to_path_buf();
    datafolder.push(folder_year);
    datafolder.push(folder_month);
    if let Err(e) = std::fs::create_dir_all(&datafolder) {
        match e.kind() {
            std::io::ErrorKind::AlreadyExists => {}
            _ => {
                eprintln!("{e:?}")
            }
        }
    };
    datafolder.push("dummy_path_will_always_be_overwritten.tmp");
    let default_name = format!(
        "{day_raw}{day_suffix}.{}",
        path.extension()
            .unwrap_or_else(|| std::ffi::OsStr::new(""))
            .to_string_lossy()
    );
    let mut destination = datafolder.with_file_name(default_name);
    let mut file_counter = 0;
    loop {
        file_counter += 1;
        if !destination.exists() {
            break;
        }
        destination = datafolder.with_file_name(format!(
            "{day_raw}{day_suffix} - {file_counter}.{}",
            path.extension()
                .unwrap_or_else(|| std::ffi::OsStr::new(""))
                .to_string_lossy()
        ))
    }
    std::fs::copy(path, &destination)?;
    Ok(())
}

fn int_to_month_name(num: u8) -> &'static str {
    match num {
        1 => "1 - January",
        2 => "2 - Febuary",
        3 => "3 - March",
        4 => "4 - April",
        5 => "5 - May",
        6 => "6 - June",
        7 => "7 - July",
        8 => "8 - August",
        9 => "9 - September",
        10 => "10 - October",
        11 => "11 - November",
        12 => "12 - December",
        _ => "Invalid month",
    }
}

fn get_day_suffix(data: &str) -> &'static str {
    match data {
        "1" => "st",
        "2" => "nd",
        "3" => "rd",
        "21" => "st",
        "22" => "nd",
        "23" => "rd",
        "31" => "st",
        "32" => "nd",
        "33" => "rd",
        _ => "th",
    }
}

fn handle_unknown(path: &std::path::Path, outfolder: &std::path::Path) -> std::io::Result<()> {
    let unknown_dir = outfolder.join("Unknown");
    std::fs::create_dir_all(&unknown_dir)?;
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy())
        .unwrap_or_default();
    let mut file_counter = 0usize;
    let destination = loop {
        let filename = if ext.is_empty() {
            file_counter.to_string()
        } else {
            format!("{file_counter}.{ext}")
        };
        let candidate = unknown_dir.join(filename);
        if !candidate.exists() {
            break candidate;
        }
        file_counter += 1;
    };
    std::fs::copy(path, &destination)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let unique = format!(
                "sortphoto_test_{name}_{}_{:?}",
                std::process::id(),
                std::thread::current().id()
            );
            let path = std::env::temp_dir().join(unique);
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn minimal_exif_jpeg(datetime: &[u8; 20]) -> Vec<u8> {
        let mut bytes = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE1, // APP1
            0x00, 0x36, // APP1 length = 54
            b'E', b'x', b'i', b'f', 0x00, 0x00, // Exif header
            0x49, 0x49, // Little-endian ("II")
            0x2A, 0x00, // TIFF magic 42
            0x08, 0x00, 0x00, 0x00, // IFD0 offset = 8
            0x01, 0x00, // 1 IFD entry
            0x32, 0x01, // Tag: DateTime (0x0132)
            0x02, 0x00, // Type: ASCII (2)
            0x14, 0x00, 0x00, 0x00, // Count: 20
            0x1A, 0x00, 0x00, 0x00, // Offset: 26
            0x00, 0x00, 0x00, 0x00, // Next IFD offset: 0
        ];
        bytes.extend_from_slice(datetime);
        bytes.extend_from_slice(&[0xFF, 0xD9]); // EOI
        bytes
    }

    #[test]
    fn unrecognized_files_are_moved_to_unknown_without_aborting_photos() {
        let root = TempDir::new("unrecognized_files");
        let in_dir = root.path().join("in");
        let out_dir = root.path().join("out");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        std::fs::write(in_dir.join("notes.txt"), b"not an image").unwrap();
        std::fs::write(in_dir.join("binary.bin"), [0x00, 0x01, 0x02, 0x03]).unwrap();
        std::fs::write(in_dir.join("noext"), b"plain text without extension").unwrap();
        std::fs::write(
            in_dir.join("photo.jpg"),
            minimal_exif_jpeg(b"2023:05:01 12:00:00\0"),
        )
        .unwrap();

        let (tx, mut rx) = watch::channel(SortProgress::Started);
        let result = sort(in_dir, out_dir.clone(), tx);
        assert!(result.is_ok(), "sort failed: {result:?}");
        assert!(
            matches!(rx.get(), SortProgress::Done(_)),
            "expected SortProgress::Done, got {:?}",
            rx.get()
        );

        let sorted_photo = out_dir.join("2023").join("5 - May").join("1st.jpg");
        assert!(
            sorted_photo.exists(),
            "expected sorted photo at {sorted_photo:?}"
        );

        let unknown_dir = out_dir.join("Unknown");
        assert!(unknown_dir.is_dir(), "expected Unknown directory to exist");
        let unknown_entries: Vec<_> = std::fs::read_dir(&unknown_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            unknown_entries.len(),
            3,
            "expected 3 unrecognized files in Unknown, found {unknown_entries:?}"
        );
    }

    #[test]
    fn duplicate_unknown_file_does_not_drop_new_photos() {
        let root = TempDir::new("duplicate_unknown");
        let in_dir = root.path().join("in");
        let out_dir = root.path().join("out");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(out_dir.join("Unknown")).unwrap();

        std::fs::write(in_dir.join("notes.txt"), b"same unknown content").unwrap();
        std::fs::write(
            out_dir.join("Unknown").join("0.txt"),
            b"same unknown content",
        )
        .unwrap();
        std::fs::write(
            in_dir.join("photo.jpg"),
            minimal_exif_jpeg(b"2024:03:02 09:30:00\0"),
        )
        .unwrap();

        let (tx, mut rx) = watch::channel(SortProgress::Started);
        let result = sort(in_dir, out_dir.clone(), tx);
        assert!(result.is_ok(), "sort failed: {result:?}");
        assert!(
            matches!(rx.get(), SortProgress::Done(_)),
            "expected SortProgress::Done, got {:?}",
            rx.get()
        );

        let sorted_photo = out_dir.join("2024").join("3 - March").join("2nd.jpg");
        assert!(
            sorted_photo.exists(),
            "new photo should still be sorted even when an unknown file is duplicated"
        );
    }

    #[test]
    fn only_unrecognized_and_exifless_files_complete_without_overwrite() {
        let root = TempDir::new("only_unknown");
        let in_dir = root.path().join("in");
        let out_dir = root.path().join("out");
        std::fs::create_dir_all(&in_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        std::fs::write(in_dir.join("a.txt"), b"first text").unwrap();
        std::fs::write(in_dir.join("b.txt"), b"second text").unwrap();
        std::fs::write(in_dir.join("no_exif.jpg"), [0xFF, 0xD8, 0xFF, 0xD9]).unwrap();

        let (tx, mut rx) = watch::channel(SortProgress::Started);
        let result = sort(in_dir, out_dir.clone(), tx);
        assert!(result.is_ok(), "sort failed: {result:?}");
        assert!(
            matches!(rx.get(), SortProgress::Done(_)),
            "expected SortProgress::Done, got {:?}",
            rx.get()
        );

        let unknown_dir = out_dir.join("Unknown");
        assert!(unknown_dir.join("0.txt").exists());
        assert!(unknown_dir.join("1.txt").exists());
        assert!(unknown_dir.join("0.jpg").exists());
    }
}
