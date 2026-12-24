use gwm::{routing::route_model, slots::admit_pace_with_clock};
use std::process::Command;

#[test]
fn plugin_pacing_and_mode() {
    // Exercise the same environment boundary as the plugin without mutating other tests' settings.
    if let Ok(expected) = std::env::var("GWM_TEST_EXPECTED_MS") {
        let interval: u64 = expected.parse().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pace");
        let admit = |now| admit_pace_with_clock(Some(&path), None, || now).unwrap();
        assert!(admit(100));
        assert!(!admit(99 + interval));
        assert!(admit(100 + interval));
        let now = 100 + interval;
        assert!(admit_pace_with_clock(Some(&path), Some("GW_WEB_LIMIT"), || now).unwrap());
        let cooldown = interval.max(60_000);
        assert!(!admit(now + cooldown - 1));
        assert!(admit(now + cooldown));
        let route = route_model("gemini-4-carbon", None, None).unwrap();
        assert_eq!(route.mode, if interval == 3500 { "task" } else { "chat" });
        return;
    }

    for (raw, expected) in [
        ("3500", 3500),
        ("2000", 2000),
        ("120000", 120000),
        ("1999", 2000),
        ("120001", 2000),
        ("", 2000),
        ("NaN", 2000),
        ("-1", 2000),
    ] {
        assert!(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "plugin_pacing_and_mode"])
                .env("GWM_TEST_EXPECTED_MS", expected.to_string())
                .env("GWM_PACE_MS", raw)
                .env(
                    "GWM_DEFAULT_MODE",
                    if raw == "3500" { "task" } else { "chat" }
                )
                .status()
                .unwrap()
                .success(),
            "pace value {raw:?}"
        );
    }
}

#[test]
fn saved_default_preserves_fixed_selection_and_explicit_temporary_mode() {
    if std::env::var_os("GWM_TEST_REGULAR").is_none() {
        assert!(Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "saved_default_preserves_fixed_selection_and_explicit_temporary_mode"])
            .env("GWM_TEST_REGULAR", "1")
            .env("GWM_DEFAULT_MODE", "regular")
            .status().unwrap().success());
        return;
    }
    for model in ["gemini-4-neon", "gemini-4-hydrogen", "gemini-4-carbon"] {
        for requested in [None, Some("low"), Some("medium"), Some("high")] {
            let route = route_model(model, None, requested).unwrap();
            assert_eq!(route.mode, "regular");
            assert_eq!(route.model, model);
            assert_eq!(route.effort, requested.unwrap_or(if model.ends_with("hydrogen") { "low" } else { "high" }));
            assert_eq!(route_model(model, Some("chat"), requested).unwrap().mode, "chat");
        }
        assert!(route_model(model, None, Some("xhigh")).is_err());
        assert_eq!(route_model(model, None, Some("default")).unwrap().mode, "task");
    }
    assert_eq!(route_model("gemini-auto", None, None).unwrap().mode, "chat");
}
