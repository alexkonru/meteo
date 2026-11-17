use core_logic::HolidayCalendar;
use std::fs;
use std::path::{Path, PathBuf};

fn audio_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdcard_voices")
}

#[test]
fn canonical_audio_bank_exists_and_is_complete() {
    let root = audio_root();
    let canonical = fs::canonicalize(&root).unwrap_or_else(|error| {
        panic!(
            "canonical audio bank missing at {}: {error}",
            root.display()
        )
    });
    assert!(
        canonical.ends_with("sdcard_voices"),
        "audio root must be the repository-level sdcard_voices, got {}",
        canonical.display()
    );

    let mut voices = Vec::new();
    for entry in fs::read_dir(&canonical).expect("read sdcard_voices") {
        let entry = entry.expect("read directory entry");
        let path = entry.path();
        let name = entry.file_name();
        if path.is_dir() && name.to_string_lossy().starts_with("voice_") {
            voices.push(path);
        }
    }
    voices.sort();
    assert_eq!(
        voices.len(),
        4,
        "expected exactly 4 voice_* profiles, got {voices:?}"
    );

    for voice in &voices {
        let wav_count = fs::read_dir(voice)
            .unwrap_or_else(|error| panic!("read {}: {error}", voice.display()))
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .and_then(|extension| extension.to_str())
                    == Some("wav")
            })
            .count();
        assert!(
            wav_count >= 600,
            "{} contains only {wav_count} WAV files",
            voice.display()
        );
    }

    let calendar_path = canonical.join("holidays_calendar.json");
    let file = fs::File::open(&calendar_path)
        .unwrap_or_else(|error| panic!("open {}: {error}", calendar_path.display()));
    let calendar: HolidayCalendar = serde_json::from_reader(file)
        .unwrap_or_else(|error| panic!("parse {}: {error}", calendar_path.display()));
    calendar
        .validate()
        .unwrap_or_else(|error| panic!("invalid {}: {error:?}", calendar_path.display()));
}
