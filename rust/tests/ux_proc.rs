use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use tempfile::tempdir;

fn isolated(root: &Path, program: &str) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("HOME", root)
        .env("GWM_STATE_DIR", root)
        .env("GWM_CONFIG_DIR", root.join("config"))
        .env("GWM_LOCK_DIR", root.join("locks"))
        .env("GWM_LOGIN_LEASE_FILE", root.join("lease"))
        .env("GWM_CDP_URL", "http://127.0.0.1:1")
        .env("GWM_CHROME_BIN", root.join("chrome"));
    cmd
}

fn gwm(root: &Path, action: &str) -> Command {
    let mut cmd = isolated(root, env!("CARGO_BIN_EXE_gwm"));
    cmd.arg(action);
    cmd
}

fn json(root: &Path, action: &str) -> Value {
    let out = gwm(root, action).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn b03_legacy_pid_never_authorizes_a_signal() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    let mut unrelated = Command::new("sleep").arg("30").spawn().unwrap();
    fs::write(root.join("gateway.pid"), unrelated.id().to_string()).unwrap();
    let status = json(root, "status");
    let output = gwm(root, "down").output().unwrap();
    let down: Value = serde_json::from_slice(&output.stdout).unwrap();
    let alive = unrelated.try_wait().unwrap().is_none();
    let _ = unrelated.kill();
    unrelated.wait().unwrap();
    assert!(alive, "down killed an unrelated child");
    assert_eq!(status["gateway_running"], false);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(down["gateway_stopped"], false);
    assert_eq!(down["gateway_error"], "unverified_identity");
}

fn script(path: &Path, body: &str) {
    fs::write(
        path,
        format!(
            "#!/bin/sh
{body}
"
        ),
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn b04_early_browser_exit_fails_and_rolls_back() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    script(&root.join("chrome"), "touch \"$HOME/started\"; exit 42");
    let out = gwm(root, "up").env("DISPLAY", ":999").output().unwrap();
    assert!(root.join("started").exists(), "{out:?}");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!root.join("browser.pid").exists());
    assert!(!root.join("gateway.pid").exists());
}

#[test]
fn p10_status_observes_expiration() {
    let tmp = tempdir().unwrap();
    for (body, active) in [
        ("expires_at=1", false),
        ("1", true),
        ("expires_at=9999999999", true),
    ] {
        fs::write(tmp.path().join("lease"), body).unwrap();
        assert_eq!(json(tmp.path(), "status")["login_lease_active"], active);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn p10_template_observes_expiration() {
    let tmp = tempdir().unwrap();
    for (body, code) in [
        ("gwm-login expires_at=1", 0),
        ("1", 75),
        ("expires_at=9999999999", 75),
    ] {
        fs::write(tmp.path().join("lease"), body).unwrap();
        let out = isolated(tmp.path(), "bash")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../templates/run-next.sh.example"
            ))
            .arg("1")
            .env("GWM_BIN", "/bin/true")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
    }
}

#[test]
fn b04_timeout_reaps_wrapper_and_browser() {
    let tmp = tempdir().unwrap();
    let root = tmp.path();
    script(
        &root.join("xvfb-run"),
        r#"shift 2; trap 'wait; exit' TERM; echo $$ >"$HOME/wrapper"; "$@" & wait"#,
    );
    script(
        &root.join("chrome"),
        r#"echo $$ >"$HOME/child"; exec sleep 15"#,
    );
    let out = gwm(root, "up").output().unwrap();
    for name in ["wrapper", "child"] {
        let pid: i32 = fs::read_to_string(root.join(name))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(pid > 1);
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "{name} still exists");
    }
    assert_eq!(out.status.code(), Some(1));
    assert!(!root.join("browser.pid").exists());
    assert!(!root.join("gateway.pid").exists());
}

#[test]
fn audit_invalid_slots_never_switches_the_managed_state_directory() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    let state = h.join("custom");
    assert!(gwm(h, "init").arg("--state-dir").arg(&state).output().unwrap().status.success());
    // A live PID without its ownership record must report an error, not stop another instance.
    fs::write(state.join("gateway.pid"), std::process::id().to_string()).unwrap();
    for action in ["status", "down"] {
        let out = gwm(h, action).env_remove("GWM_STATE_DIR").env("GWM_SLOTS", "oops").output().unwrap();
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(result["gateway_error"], "unverified_identity", "{result}");
        assert!(state.join("gateway.pid").exists());
    }
}

#[test]
fn audit_failed_chrome_never_publishes_a_login_link() {
    let tmp = tempdir().unwrap();
    let h = tmp.path();
    script(&h.join("chrome"), "exit 42");
    let out = gwm(h, "login")
        .env("DISPLAY", ":999")
        .args(["--web", "--web-host", "127.0.0.1", "--timeout-sec", "1"])
        .output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(!err.contains("/login/"));
    assert!(err.contains("GW_BROWSER_UNAVAILABLE"));
    assert!(!h.join("lease").exists());
}
