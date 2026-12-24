use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;

fn gwm(home: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_gwm"));
    c.env_clear()
        .env("HOME", home)
        .env("PATH", home)
        .env("GWM_GATEWAY_TOKEN", "012345678901234567890123456789012345")
        .stdin(Stdio::inherit())
        .args(args);
    c
}

fn connect(home: &Path, client: &str, flag: &str) -> bool {
    gwm(home, &["connect", client, flag])
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn b02_roundtrip_and_ownership() {
    for (client, file, original) in [
        (
            "claude",
            ".claude/settings.json",
            json!({"env":{"ANTHROPIC_BASE_URL":"local","ANTHROPIC_API_KEY":"mine","ANTHROPIC_MODEL":"old","keep":1}}),
        ),
        (
            "pi",
            ".pi/agent/models.json",
            json!({"providers":{"gwm":{"custom":1}}}),
        ),
        (
            "opencode",
            ".config/opencode/opencode.json",
            json!({"provider":{"gwm":null}}),
        ),
        (
            "mcp",
            ".gemini/config/mcp_config.json",
            json!({"mcpServers":{"gwm":false}}),
        ),
    ] {
        let tmp = tempdir().unwrap();
        let h = tmp.path();
        let p = h.join(file);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, original.to_string()).unwrap();
        for _ in 0..2 {
            assert!(connect(h, client, "--write"));
        }
        let mut doc: Value = serde_json::from_slice(&fs::read(&p).unwrap()).unwrap();
        assert_ne!(doc, original);
        doc["extra"] = json!(42);
        fs::write(&p, doc.to_string()).unwrap();
        for _ in 0..2 {
            assert!(connect(h, client, "--remove"));
        }
        let mut expected = original;
        expected["extra"] = json!(42);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(p).unwrap()).unwrap(),
            expected
        );
    }
}

#[test]
fn b02_conflicts_leave_file_untouched() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let p = h.join(".claude/settings.json");
    fs::create_dir(p.parent().unwrap()).unwrap();
    fs::write(&p, r#"{"env":1}"#).unwrap();
    assert!(!connect(h, "claude", "--write"));
    assert_eq!(fs::read_to_string(&p).unwrap(), r#"{"env":1}"#);
    fs::write(&p, "{}").unwrap();
    assert!(connect(h, "claude", "--write"));
    let edited = r#"{"env":{"ANTHROPIC_MODEL":"manual"}}"#;
    fs::write(&p, edited).unwrap();
    for flag in ["--remove", "--write"] {
        assert!(!connect(h, "claude", flag));
        assert_eq!(fs::read_to_string(&p).unwrap(), edited);
    }
}

#[test]
fn p05_missing_token() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    for client in ["claude", "pi", "codex", "opencode", "mcp"] {
        let o = gwm(h, &["connect", client, "--write"])
            .env_remove("GWM_GATEWAY_TOKEN")
            .output()
            .unwrap();
        assert!(!o.status.success());
        assert!(String::from_utf8_lossy(&o.stderr).contains("gwm init"));
    }
    assert_eq!(fs::read_dir(h).unwrap().count(), 0);
}

#[test]
fn p06_invalid_config() {
    let tmp = tempdir().unwrap();
    assert!(!gwm(tmp.path(), &["connect", "codex"])
        .env("GWM_GATEWAY_PORT", "oops")
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn p07_reject_conflicts_and_restore_bytes() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let p = h.join(".codex/config.toml");
    fs::create_dir(p.parent().unwrap()).unwrap();
    for raw in [
        "[model_providers.'gwm']
name='mine'",
        "# >>> gwm-managed >>>
",
        "# <<< gwm-managed <<<
",
        "[broken",
    ] {
        fs::write(&p, raw).unwrap();
        assert!(!connect(h, "codex", "--write"));
        assert_eq!(fs::read_to_string(&p).unwrap(), raw);
    }
    let raw = "# user  \n\n";
    fs::write(&p, raw).unwrap();
    for flag in ["--write", "--write", "--remove"] {
        assert!(connect(h, "codex", flag));
    }
    assert_eq!(fs::read_to_string(p).unwrap(), raw);
}

#[test]
fn p08_pi_requires_matching_provider() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let pi = h.join("pi");
    fs::write(
        &pi,
        "#!/bin/sh
echo \"$@\" > \"$HOME/called\"
",
    )
    .unwrap();
    fs::set_permissions(pi, fs::Permissions::from_mode(0o700)).unwrap();
    let launch = |port| {
        gwm(h, &["launch", "pi"])
            .env("GWM_GATEWAY_PORT", port)
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(!launch("8765"));
    assert!(connect(h, "pi", "--write"));
    assert!(!launch("1234"));
    assert!(!h.join("called").exists());
    assert!(launch("8765"));
    assert_eq!(
        fs::read_to_string(h.join("called")).unwrap().trim(),
        "--model gwm/gemini-4-carbon-chat-high"
    );
}

#[test]
fn p07_reject_provider_array() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let path = h.join(".codex/config.toml");
    fs::create_dir(path.parent().unwrap()).unwrap();
    let raw = "[[model_providers]]\nname='mine'\n";
    fs::write(&path, raw).unwrap();
    assert!(!connect(h, "codex", "--write"));
    assert_eq!(fs::read_to_string(path).unwrap(), raw);
}

#[test]
fn b02_backup_collision_and_tokenless_cleanup() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let path = h.join(".claude/settings.json");
    let backup = path.with_added_extension("gwm-v1.json");
    fs::create_dir_all(&backup).unwrap();
    assert!(!connect(h, "claude", "--write"));
    assert!(!path.exists());
    fs::remove_dir(&backup).unwrap();
    assert!(connect(h, "claude", "--write"));
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(gwm(h, &["connect", "claude", "--remove"])
        .env_remove("GWM_GATEWAY_TOKEN")
        .output()
        .unwrap()
        .status
        .success());
    assert!(!path.exists() && !backup.exists());
}

#[test]
fn p05_preview_is_explicit() {
    let tmp = tempdir().unwrap();
    let out = gwm(tmp.path(), &["connect", "claude"])
        .env_remove("GWM_GATEWAY_TOKEN")
        .output()
        .unwrap();
    assert!(out.status.success());
    let preview = String::from_utf8(out.stdout).unwrap();
    assert!(preview.contains("gwm init"));
    assert!(!preview.contains("REPL...OKEN"));
}
