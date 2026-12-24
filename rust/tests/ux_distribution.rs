use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/..");

#[test]
fn p01_p09_quickstart_and_supported_clients() {
    for doc in ["README.md", "README.zh-CN.md"] {
        let text = fs::read_to_string(Path::new(ROOT).join(doc)).unwrap();
        let start = text.find("gwm init").unwrap();
        assert!(text[..start].contains("export PATH="));
        assert!(!text.contains("opencode|agy|mcp> --write"));
        assert!(text.contains("gwm launch agy"));
    }
}

#[test]
fn p04_service_respects_configured_port() {
    let service = include_str!("../../templates/systemd/gwm-gateway.service.example");
    let cmd = service
        .lines()
        .find(|s| s.starts_with("ExecStart="))
        .unwrap();
    assert!(!cmd.contains("--port"));
}

#[test]
fn p13_relay_stops_on_every_terminal_state() {
    let dir = tempfile::tempdir().unwrap();
    gwm::cli_ops::run_relay("install", Some(dir.path().into())).unwrap();
    let agent = fs::read_to_string(dir.path().join("agents/gwm-web.md")).unwrap();
    for state in ["completed", "failed", "cancelled", "cancelled_local"] {
        assert!(agent.contains(&format!("`{state}`")), "{state}");
    }
    assert!(agent.contains("deadline"));
}

#[test]
fn p14_ci_rejects_syntax_error_in_later_template() {
    let ci = include_str!("../../.github/workflows/ci.yml");
    let check = ci
        .lines()
        .find(|s| s.contains("bash -n"))
        .unwrap()
        .trim()
        .trim_start_matches("run: ");
    let dir = tempfile::tempdir().unwrap();
    let run = || {
        Command::new("bash")
            .args(["-ec", check])
            .current_dir(dir.path())
            .output()
            .unwrap()
            .status
            .success()
    };
    fs::create_dir(dir.path().join("templates")).unwrap();
    for file in [
        "install.sh",
        "templates/a.sh.example",
        "templates/b.sh.example",
    ] {
        fs::write(dir.path().join(file), "true").unwrap();
    }
    assert!(run());
    fs::write(dir.path().join("templates/b.sh.example"), "if then").unwrap();
    assert!(!run());
}

#[test]
fn p02_p03_install_and_pack_use_current_build_and_report_missing_x11() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let stub = |name: &str, body: &str| {
        let file = root.join(name);
        fs::write(&file, format!("#!/bin/bash\n{body}\n")).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    };
    for cmd in [
        "basename", "dirname", "mkdir", "install", "du", "cut", "tr", "bash",
    ] {
        std::os::unix::fs::symlink(
            if Path::new(&format!("/bin/{cmd}")).exists() {
                format!("/bin/{cmd}")
            } else {
                format!("/usr/bin/{cmd}")
            },
            root.join(cmd),
        )
        .unwrap();
    }
    stub(
        "uname",
        "if [[ $1 == -m ]]; then echo x86_64; else echo Linux; fi",
    );
    stub("id", "echo 0");
    stub("apt-get", "exit 1");
    stub("npm", "test \"$1\" = pack");
    stub(
        "cargo",
        "mkdir -p \"$CARGO_TARGET_DIR/release\"; echo fresh >\"$CARGO_TARGET_DIR/release/gwm\"; /bin/chmod +x \"$CARGO_TARGET_DIR/release/gwm\"",
    );
    stub("target-stale", "echo stale");
    fs::create_dir_all(root.join("target/release")).unwrap();
    fs::rename(root.join("target-stale"), root.join("target/release/gwm")).unwrap();
    fs::create_dir_all(root.join("magpie-plugin/scripts")).unwrap();
    for (script, out) in [
        ("install.sh", ".local/bin/gwm"),
        (
            "magpie-plugin/scripts/pack-local.sh",
            "magpie-plugin/bin/gwm-linux-x64",
        ),
    ] {
        fs::copy(Path::new(ROOT).join(script), root.join(script)).unwrap();
        let result = Command::new("/bin/bash")
            .arg(script)
            .current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("PATH", root)
            .env("CARGO_TARGET_DIR", root.join("custom target"))
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result);
        assert_eq!(fs::read_to_string(root.join(out)).unwrap(), "fresh\n");
        if script == "install.sh" {
            assert!(String::from_utf8_lossy(&result.stderr).contains("xvfb-run"));
        }
    }
}

#[test]
fn p03_refuse_wrong_override_version_before_packing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for path in ["magpie-plugin/scripts/pack-local.sh", "rust/Cargo.toml"] {
        let dest = root.join(path);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::copy(Path::new(ROOT).join(path), dest).unwrap();
    }
    std::os::unix::fs::symlink("/bin/true", root.join("npm")).unwrap();
    let out = Command::new("bash")
        .arg("magpie-plugin/scripts/pack-local.sh")
        .current_dir(root)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .env("GWM_BIN", "/bin/true")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!root.join("magpie-plugin/bin").exists());
}

#[test]
fn p09_connect_help_explains_agy_limits() {
    let out = Command::new(env!("CARGO_BIN_EXE_gwm"))
        .args(["connect", "--help"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("agy is preview-only"));
}
