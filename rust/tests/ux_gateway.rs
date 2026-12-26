use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn run(home: &TempDir, args: &[&str]) -> Output {
    run_env(home, args, Default::default())
}

fn run_env(
    home: &TempDir,
    args: &[&str],
    env: std::collections::BTreeMap<String, String>,
) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gwm"))
        .env_clear()
        .envs(env)
        .env("HOME", home.path())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if args.contains(&"--port") {
        let mut url = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut url)
            .unwrap();
        if !url.is_empty() {
            child.kill().unwrap();
            assert!(url.starts_with("http://127.0.0.1:"));
        }
    }
    child.wait_with_output().unwrap()
}

fn initialized() -> TempDir {
    let home = tempfile::tempdir().unwrap();
    assert!(run(&home, &["init", "--slots", "2"]).status.success());
    home
}

const GATEWAY: &[&str] = &["gateway", "--port", "0"];
const REMOTE: &[&str] = &["remote-mcp", "start", "--port", "0"];

fn rejected(out: Output) {
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("GW_INVALID_REQUEST"));
}

#[test]
fn b05_gateway_uses_private_init_config() {
    let home = initialized();
    let out = run(&home, GATEWAY);
    assert!(!String::from_utf8_lossy(&out.stderr).contains("GW_INVALID_REQUEST"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LocalCdp"));
    fs::set_permissions(
        home.path().join(".config/gwm/gateway.env"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    rejected(run(&home, GATEWAY));
}

#[test]
fn p11_worker_discovery_requires_exact_valid_set_unless_cdp_explicit() {
    let home = initialized();
    let dir = home.path().join(".local/state/gwm/workers");
    let first = dir.join("worker-1");
    let second = dir.join("worker-2");
    fs::write(&first, "").unwrap();
    fs::set_permissions(&first, fs::Permissions::from_mode(0o700)).unwrap();
    rejected(run(&home, REMOTE));
    rejected(run(&home, GATEWAY));
    let local = run(
        &home,
        &[
            "gateway",
            "--port",
            "0",
            "--cdp-url",
            "http://127.0.0.1:9222",
        ],
    );
    assert!(String::from_utf8_lossy(&local.stderr).contains("LocalCdp"));
    let one = run(&home, &["gateway", "--port", "0", "--slots", "1"]);
    assert!(String::from_utf8_lossy(&one.stderr).contains("ExternalWorkers"));
    fs::hard_link(&first, &second).unwrap();
    rejected(run(&home, GATEWAY));
    fs::remove_file(&second).unwrap();
    fs::write(&second, "").unwrap();
    fs::set_permissions(&second, fs::Permissions::from_mode(0o600)).unwrap();
    rejected(run(&home, GATEWAY));
    fs::set_permissions(&second, fs::Permissions::from_mode(0o700)).unwrap();
    rejected(run(&home, &["gateway", "--port", "0", "--slots", "1"]));
    assert!(String::from_utf8_lossy(&run(&home, GATEWAY).stderr).contains("ExternalWorkers"));
    let env = gwm::config::parse_env_file(&home.path().join(".config/gwm/gateway.env")).unwrap();
    let prompt_dir = env["GWM_PROMPT_REF_DIR"].clone();
    let service = run_env(
        &home,
        &[
            "gateway",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--allow-prompt-ref",
            &prompt_dir,
        ],
        env,
    );
    assert!(String::from_utf8_lossy(&service.stderr).contains("ExternalWorkers"));
}

#[test]
fn p12_start_and_token_require_shared_auth() {
    let home = tempfile::tempdir().unwrap();
    let token = &["remote-mcp", "token"];
    rejected(run(&home, token));
    rejected(run(&home, REMOTE));
    let home = initialized();
    let out = run(&home, token);
    assert!(out.status.success());
    let env = gwm::config::parse_env_file(&home.path().join(".config/gwm/gateway.env")).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    gwm::remote_mcp::verify_scoped_token(
        &env["GWM_GATEWAY_TOKEN"],
        json["token"].as_str().unwrap(),
        None,
        &Default::default(),
    )
    .unwrap();
    let start = run(&home, REMOTE);
    assert!(String::from_utf8_lossy(&start.stderr).contains("LocalCdp"));
    assert!(!String::from_utf8_lossy(&start.stderr).contains("GW_INVALID_REQUEST"));
}

#[test]
fn p04_direct_gateway_uses_init_port_without_export() {
    let home = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let init = Command::new(env!("CARGO_BIN_EXE_gwm"))
        .env_clear()
        .env("HOME", home.path())
        .args(["init", "--port", &port.to_string()])
        .output()
        .unwrap();
    assert!(init.status.success());
    let mut child = Command::new(env!("CARGO_BIN_EXE_gwm"))
        .env_clear()
        .env("HOME", home.path())
        .arg("gateway")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut url = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut url)
        .unwrap();
    let _ = child.kill();
    child.wait().unwrap();
    assert_eq!(url.trim(), format!("http://127.0.0.1:{port}"));
}

#[test]
fn audit_gateway_follows_private_file_rotation_and_fails_closed() {
    use std::io::Write;
    let home = initialized();
    let path = home.path().join(".config/gwm/gateway.env");
    let token = || gwm::config::parse_env_file(&path).unwrap()["GWM_GATEWAY_TOKEN"].clone();
    let old = token();
    let mut child = Command::new(env!("CARGO_BIN_EXE_gwm"))
        .env_clear().env("HOME",home.path())
        .args(GATEWAY).stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let addr = line.trim().strip_prefix("http://").unwrap();
    let status = |key: &str| {
        let mut conn = std::net::TcpStream::connect(addr).unwrap();
        write!(conn, "GET /v1/models HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n").unwrap();
        let mut response = String::new();
        BufReader::new(conn).read_line(&mut response).unwrap();
        response.split_whitespace().nth(1).unwrap().parse::<u16>().unwrap()
    };
    let before = status(&old);
    let rotated = run(&home, &["init", "--force"]);
    let new = token();
    let after = [status(&old), status(&new)];
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let insecure = status(&new);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(rotated.status.success() && old != new);
    assert_eq!((before, after, insecure), (200, [401, 200], 401));
}
