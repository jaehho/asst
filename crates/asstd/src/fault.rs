//! What a panic does to asstd.

use std::path::{Path, PathBuf};

use asst_core::api::Fault;

/// From here on a panic ends the process, whichever thread or task it is in,
/// and systemd starts asstd again. Tokio would catch it: a loop would be gone
/// with asstd answering as if well, and no sync or no reminder (#84), and a
/// call would never be answered (#93). When the process ends, the bus answers
/// for it. Nothing is flushed, since the panic can have left anything half
/// done; the edits on their way out are in the cache for the next start.
/// `note` gets what happened, for that start's status.
pub fn end_on_panic(note: PathBuf) {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        report(panic);
        let said = panic.payload_as_str().unwrap_or("no message");
        let place = panic.location().map(|l| format!(", at {l}"));
        let fault = Fault {
            at: chrono::Utc::now(),
            what: format!("{said}{}", place.unwrap_or_default()),
        };
        // The journal has it too, should this fail.
        let _ = serde_json::to_vec(&fault).map(|f| std::fs::write(&note, f));
        std::process::exit(1);
    }));
}

/// What the last panic left in `note`.
pub fn last(note: &Path) -> Option<Fault> {
    serde_json::from_slice(&std::fs::read(note).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    /// Set in the copy of this test that panics, to the file for its note.
    const PANICS: &str = "ASSTD_TEST_PANICS";

    #[test]
    fn a_panic_in_a_task_ends_the_process() {
        if let Some(note) = std::env::var_os(PANICS) {
            super::end_on_panic(note.into());
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                tokio::spawn(async { panic!("made up") });
                tokio::time::sleep(Duration::from_secs(1)).await;
            });
            return;
        }
        let me = "fault::tests::a_panic_in_a_task_ends_the_process";
        let note = std::env::temp_dir().join(format!("asstd-fault-{}", std::process::id()));
        assert_eq!(super::last(&note), None, "no fault yet");
        let ended = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", me, "--nocapture"])
            .env(PANICS, &note)
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(1));
        let said = String::from_utf8_lossy(&ended.stderr);
        assert!(said.contains("made up"), "the journal has it: {said}");
        let left = super::last(&note).expect("a note for the next start");
        std::fs::remove_file(&note).unwrap();
        assert!(left.what.starts_with("made up, at "), "{}", left.what);
        assert!((chrono::Utc::now() - left.at).num_seconds() < 60);
    }
}
