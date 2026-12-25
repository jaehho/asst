//! What a panic does to asstd.

/// From here on a panic ends the process, whichever thread or task it is in,
/// and systemd starts asstd again. Tokio would catch it: a loop would be gone
/// with asstd answering as if well, and no sync or no reminder (#84), and a
/// call would never be answered (#93). When the process ends, the bus answers
/// for it. Nothing is flushed, since the panic can have left anything half
/// done; the edits on their way out are in the cache for the next start.
pub fn end_on_panic() {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        report(panic);
        std::process::exit(1);
    }));
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    /// Set in the copy of this test that panics.
    const PANICS: &str = "ASSTD_TEST_PANICS";

    #[test]
    fn a_panic_in_a_task_ends_the_process() {
        if std::env::var_os(PANICS).is_some() {
            super::end_on_panic();
            let runtime = tokio::runtime::Runtime::new().unwrap();
            runtime.block_on(async {
                tokio::spawn(async { panic!("made up") });
                tokio::time::sleep(Duration::from_secs(1)).await;
            });
            return;
        }
        let me = "fault::tests::a_panic_in_a_task_ends_the_process";
        let ended = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", me, "--nocapture"])
            .env(PANICS, "1")
            .output()
            .unwrap();
        assert_eq!(ended.status.code(), Some(1));
        let said = String::from_utf8_lossy(&ended.stderr);
        assert!(said.contains("made up"), "the journal has it: {said}");
    }
}
