//! Repository-wide open-source hygiene, security boundary, Mermaid diagram,
//! shell template, and CI topology verification tests (100% offline).

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn walk_repo_files(root: &Path, out: &mut Vec<PathBuf>) {
    let skip = [".git", "__pycache__", "node_modules", "target", ".pytest_cache"];
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if skip.contains(&name) {
                continue;
            }
        }
        if p.is_dir() {
            walk_repo_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

#[test]
fn hygiene_zero_secrets_private_ips_or_legacy_prefixes() {
    let root = repo_root();
    // Dynamically joined at runtime so this test file itself does not embed forbidden literals.
    let forbidden: Vec<(&str, String)> = vec![
        ("private_ip_1", ["35", "206", "204", "203"].join(".")),
        ("private_ip_2", ["192", "168", "3", "27"].join(".")),
        ("repo_name", ["alpha", "lab", "v4"].join("_")),
        ("venv_path", ["", "project", "alpha_lab", ".venv"].join("/")),
        ("ssh_root", ["", "root", ".ssh", ""].join("/")),
        ("legacy_agent_dir", ["alpha", "gemini", "agents"].join("-")),
        ("private_key_pem", ["BEGIN", "OPENSSH", "PRIVATE", "KEY"].join(" ")),
        ("rsa_key_pem", ["BEGIN", "RSA", "PRIVATE", "KEY"].join(" ")),
    ];
    let old_short = format!("{}{}", "a", "gm");
    let old_long = format!("{}{}{}", "anti", "gravity-", "gemini-web");
    let old_tokens = [
        format!("{old_short}_"),
        format!("{old_short}-"),
        format!("{old_short}config"),
        format!("{old_short}plugin"),
        old_long,
    ];

    let mut files = Vec::new();
    walk_repo_files(&root, &mut files);
    assert!(files.len() >= 25, "expected >=25 repo files, found {}", files.len());

    let mut violations = Vec::new();
    for path in files {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let rel = path.strip_prefix(&root).unwrap().display().to_string();
        for (label, needle) in &forbidden {
            if content.contains(needle) {
                violations.push(format!("{rel}: contains forbidden {label}"));
            }
        }
        let lower = content.to_ascii_lowercase();
        for tok in &old_tokens {
            if lower.contains(tok) {
                violations.push(format!("{rel}: contains legacy prefix token {tok}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "Hygiene violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn hygiene_bilingual_readme_mermaid_and_required_markers() {
    let root = repo_root();
    let supported_headers = [
        "flowchart ",
        "graph ",
        "sequenceDiagram",
        "stateDiagram",
        "classDiagram",
        "erDiagram",
        "xychart-beta",
    ];
    let required_markers = [
        "GW_UNAUTHORIZED",
        "GW_WEB_LIMIT",
        "GW_CLEANUP_FAILED",
        "GWM_CDP_URL",
        "GWM_PACE_FILE",
        "GW_PROMPT_REF",
        "gwm init",
        "gwm doctor",
        "GwmPlugin",
        "14330",
    ];

    for readme in ["README.md", "README.zh-CN.md"] {
        let content = fs::read_to_string(root.join(readme)).expect("read README");
        let mut blocks = Vec::new();
        let mut rest = content.as_str();
        while let Some(pos) = rest.find("```mermaid\n") {
            let after = &rest[pos + "```mermaid\n".len()..];
            let end = after.find("\n```").expect("closing mermaid fence");
            blocks.push(&after[..end]);
            rest = &after[end + 4..];
        }
        assert!(
            blocks.len() >= 3,
            "{readme} must contain at least 3 Mermaid diagrams"
        );
        for (idx, block) in blocks.iter().enumerate() {
            let lines: Vec<&str> = block
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            assert!(!lines.is_empty(), "{readme} diagram #{} is empty", idx + 1);
            assert!(
                supported_headers.iter().any(|h| lines[0].starts_with(h)),
                "{readme} diagram #{} unsupported header: {}",
                idx + 1,
                lines[0]
            );
            let low = block.to_ascii_lowercase();
            assert!(!low.contains("<br") && !low.contains("<b>"));
            for line in &lines {
                assert_eq!(
                    line.matches('"').count() % 2,
                    0,
                    "{readme} unbalanced quotes: {line}"
                );
            }
            if lines[0].starts_with("flowchart ") || lines[0].starts_with("graph ") {
                let subgraphs = lines.iter().filter(|l| l.starts_with("subgraph ")).count();
                let ends = lines.iter().filter(|l| **l == "end").count();
                assert_eq!(subgraphs, ends, "{readme} subgraph/end mismatch");
            }
            if lines[0].starts_with("sequenceDiagram") {
                let opens = lines
                    .iter()
                    .filter(|l| {
                        l.starts_with("alt ")
                            || l.starts_with("opt ")
                            || l.starts_with("loop ")
                            || l.starts_with("par ")
                    })
                    .count();
                let ends = lines.iter().filter(|l| **l == "end").count();
                assert_eq!(opens, ends, "{readme} sequence alt/end mismatch");
            }
        }
        for marker in &required_markers {
            assert!(
                content.contains(marker),
                "{readme} missing required marker {marker}"
            );
        }
    }
}

#[test]
fn hygiene_templates_installer_systemd_and_ci() {
    let root = repo_root();
    let templates = root.join("templates");

    // 1. bash -n on install.sh and all shell templates
    for sh in [
        root.join("install.sh"),
        templates.join("worker.sh.example"),
        templates.join("run-next.sh.example"),
        templates.join("browser-local.sh.example"),
    ] {
        assert!(sh.is_file(), "missing {}", sh.display());
        let out = Command::new("bash")
            .args(["-n", sh.to_str().unwrap()])
            .output()
            .expect("run bash -n");
        assert!(
            out.status.success(),
            "bash -n failed for {}: {}",
            sh.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 2. worker.sh.example safe SSH quoting
    let worker_sh = fs::read_to_string(templates.join("worker.sh.example")).unwrap();
    assert!(worker_sh.contains("printf -v remote_cmd"));
    assert!(worker_sh.contains(r#"-- "${GWM_REMOTE_USER}@${GWM_REMOTE_HOST}""#));

    // 3. gateway.env.example required keys & no unexpanded $HOME
    let env_text = fs::read_to_string(templates.join("gateway.env.example")).unwrap();
    for key in [
        "GWM_GATEWAY_TOKEN",
        "GWM_CDP_URL",
        "GWM_STATE_DIR",
        "GWM_GATEWAY_PORT",
        "GWM_SLOTS",
        "GWM_PACE_FILE",
        "GWM_PROXY_URL",
    ] {
        assert!(env_text.contains(key), "gateway.env.example missing {key}");
    }
    for line in env_text.lines() {
        let s = line.trim();
        if !s.is_empty() && !s.starts_with('#') {
            assert!(!s.contains("$HOME"), "unexpanded $HOME in gateway.env.example: {s}");
        }
    }

    // 3b. gateway.env.example must parse cleanly through gwm::config::parse_env_file
    let parsed_env = gwm::config::parse_env_file(&templates.join("gateway.env.example"))
        .expect("gateway.env.example must parse cleanly");
    assert!(parsed_env.contains_key("GWM_CDP_URL"));

    // 4. Hardened systemd units
    for unit in [
        templates.join("systemd/gwm-browser.service.example"),
        templates.join("systemd/gwm-gateway.service.example"),
    ] {
        let txt = fs::read_to_string(&unit).unwrap();
        assert!(txt.contains("[Unit]") && txt.contains("[Service]") && txt.contains("[Install]"));
        assert!(txt.contains("UMask=0077"));
    }

    // 5. run-next.sh.example uses Rust `gwm worker`, unified alpha-mcp*.lock, and login lease (exit 75)
    // GNU flock(1) is Linux-native; run execution check on Linux so macOS CI does not require util-linux.
    #[cfg(target_os = "linux")]
    {
        let tmp = TempDir::new().unwrap();
        let fake_gwm = tmp.path().join("fake-gwm");
        fs::write(
            &fake_gwm,
            "#!/usr/bin/env bash\nprintf 'ARGS=%s SEL=%s SLOT=%s\\n' \"$*\" \"${GWM_SELECTORS_FILE:-}\" \"${GWM_SLOT:-}\"\n",
        )
        .unwrap();
        fs::set_permissions(&fake_gwm, fs::Permissions::from_mode(0o700)).unwrap();
        let lock_dir = tmp.path().join("locks");
        let lease_file = tmp.path().join("approved");

        let ok_res = Command::new("bash")
            .args([templates.join("run-next.sh.example").to_str().unwrap(), "2"])
            .env("XDG_RUNTIME_DIR", &lock_dir)
            .env("GWM_LOGIN_LEASE_FILE", &lease_file)
            .env("GWM_BIN", &fake_gwm)
            .env("GWM_SELECTORS_FILE", "/tmp/custom-selectors.json")
            .output()
            .unwrap();
        assert!(ok_res.status.success(), "{}", String::from_utf8_lossy(&ok_res.stderr));
        let stdout = String::from_utf8_lossy(&ok_res.stdout);
        assert!(stdout.contains("worker --cdp-url"));
        assert!(stdout.contains("SEL=/tmp/custom-selectors.json SLOT=2"));
        assert!(lock_dir.join("alpha-mcp.lock").is_file());
        assert!(lock_dir.join("alpha-mcp-2.lock").is_file());

        // Active login lease exits 75 (GW_BUSY)
        fs::write(&lease_file, "1").unwrap();
        let busy_res = Command::new("bash")
            .args([templates.join("run-next.sh.example").to_str().unwrap(), "2"])
            .env("XDG_RUNTIME_DIR", &lock_dir)
            .env("GWM_LOGIN_LEASE_FILE", &lease_file)
            .env("GWM_BIN", &fake_gwm)
            .output()
            .unwrap();
        assert_eq!(busy_res.status.code(), Some(75));
    }

    // 6. magpie-plugin/package.json version must match lib/constants.mjs PACKAGE_VERSION
    let pkg: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root.join("magpie-plugin/package.json")).unwrap(),
    )
    .unwrap();
    let constants_js = fs::read_to_string(root.join("magpie-plugin/lib/constants.mjs")).unwrap();
    let pkg_ver = pkg["version"].as_str().unwrap();
    assert!(
        constants_js.contains(&format!("PACKAGE_VERSION = \"{pkg_ver}\"")),
        "magpie-plugin package.json version {pkg_ver} must match PACKAGE_VERSION in lib/constants.mjs"
    );

    // 7. Native Antigravity plugin bundle (`extensions/antigravity/`)
    let agy_dir = root.join("extensions/antigravity");
    let agy_manifest: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(agy_dir.join("plugin.json")).expect("missing extensions/antigravity/plugin.json"),
    )
    .expect("valid extensions/antigravity/plugin.json");
    assert_eq!(agy_manifest["name"], "gwm");
    let agy_mcp: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(agy_dir.join("mcp_config.json")).expect("missing mcp_config.json"),
    )
    .expect("valid mcp_config.json");
    assert_eq!(agy_mcp["mcpServers"]["mcp"]["command"], "gwm");
    let agy_worker = fs::read_to_string(agy_dir.join("agents/gwm-worker.md")).unwrap();
    assert!(agy_worker.contains("name: gwm-worker") && agy_worker.contains("subagent: true"));
    assert!(agy_dir.join("rules/AGENTS.md").is_file());
    assert!(agy_dir.join("skills/gwm/SKILL.md").is_file());
    assert!(agy_dir.join("README.md").is_file());

    // 8. Standalone CI & legal files
    let ci_text = fs::read_to_string(root.join(".github/workflows/ci.yml")).unwrap();
    assert!(!ci_text.contains("working-directory:"));
    assert!(!ci_text.contains("paths:"));
    assert!(ci_text.contains("ubuntu-latest") && ci_text.contains("macos-latest"));
    assert!(root.join("LICENSE").is_file());
    assert!(root.join("SECURITY.md").is_file());
}
