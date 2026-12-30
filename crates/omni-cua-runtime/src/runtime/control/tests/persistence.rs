#[cfg(test)]
mod cases {
    use super::super::*;
    #[test]
    fn steering_registration_does_not_wait_for_the_checkpoint() {
        let (dir, c) = setup();
        let pending = c
            .prepare_steer(
                SteerRequest {
                    mode: SteerMode::Enqueue,
                    instruction: "later".into(),
                },
                None,
            )
            .unwrap();
        assert_eq!(c.lock().state.queue.len(), 1);
        let persisted = || {
            std::fs::read_dir(dir.path().join("private"))
                .unwrap()
                .any(|e| {
                    e.unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("active-")
                })
        };
        assert!(!persisted(), "registration performed disk IO inline");
        c.stop();
        assert!(!c.lock().open());
        assert_eq!(pending().unwrap(), 1);
        assert!(persisted());
        assert!(!c.lock().open());
    }
}
