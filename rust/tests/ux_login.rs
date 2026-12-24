use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    process::{Command, Stdio},
};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

fn cli(home: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_gwm"));
    cmd.env_clear()
        .env("HOME", home.path())
        .env("DISPLAY", ":99")
        .env("GWM_LOCK_DIR", home.path().join("locks"))
        .env("GWM_LOGIN_LEASE_FILE", home.path().join("lease"))
        .stdin(Stdio::piped());
    cmd
}

#[test]
fn b06_init_only_changes_explicit_fields() {
    let home = TempDir::new().unwrap();
    let init = |args: &[&str]| {
        let out = cli(&home).arg("init").args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let state = home.path().join("custom");
    let first = init(&[
        "--state-dir",
        state.to_str().unwrap(),
        "--port",
        "9001",
        "--slots",
        "3",
        "--proxy-url",
        "http://localhost:8123",
        "--cdp-url",
        "http://localhost:9222",
    ]);
    let path = home.path().join(".config/gwm/gateway.env");
    let original = fs::read_to_string(&path).unwrap()
        + "# manual
GWM_TIMEOUT_SEC=123
EXTRA='x y'";
    fs::write(&path, &original).unwrap();
    for _ in 0..2 {
        let out = init(&[]);
        assert!(fs::read_to_string(&path).unwrap() == original);
        for k in ["port", "slots", "cdp_url", "state_dir", "pace_file"] {
            assert_eq!(out[k], first[k]);
        }
    }
    init(&["--port", "8765"]);
    let updated = original.replace("GWM_GATEWAY_PORT=9001", "GWM_GATEWAY_PORT=8765");
    assert_eq!(fs::read_to_string(&path).unwrap(), updated);
    assert!(fs::read_to_string(path.with_extension("env.bak")).unwrap() == original);
    let forced = init(&["--force"]);
    assert_eq!(forced["token_created"], true);
    let backup = path.with_extension("env.bak");
    assert_eq!(fs::read_to_string(&backup).unwrap(), updated);
    assert_eq!(
        fs::metadata(backup).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let new = fs::read_to_string(path).unwrap();
    assert_ne!(new, updated);
    assert_eq!(
        new.lines().skip(3).collect::<Vec<_>>(),
        updated.lines().skip(3).collect::<Vec<_>>()
    );
}

#[test]
fn p06_login_rejects_invalid_config_before_locking() {
    for (key, value) in [
        ("GWM_GATEWAY_PORT", "oops"),
        ("GWM_SLOTS", "0"),
        ("GWM_TIMEOUT_SEC", "0"),
        ("GWM_PROXY_URL", "private-invalid"),
        ("GWM_GATEWAY_HOST", "example.org"),
        ("GWM_CDP_URL", "invalid"),
    ] {
        let home = TempDir::new().unwrap();
        fs::create_dir_all(home.path().join("locks/alpha-mcp.lock")).unwrap();
        let out = cli(&home).env(key, value).arg("login").output().unwrap();
        assert!(!out.status.success());
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(key), "{key}: {err}");
        assert!(!err.contains("private-invalid"));
    }
}

#[tokio::test]
async fn b01_desktop_keeps_login_page_after_guest_probe() {
    let home = TempDir::new().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut child = tokio::process::Command::from(cli(&home))
        .args([
            "login",
            "--timeout-sec",
            "1",
            "--cdp-url",
            &format!("http://{addr}"),
        ])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut pages = std::collections::BTreeMap::from([("blank".to_owned(), json!("about:blank"))]);
    let mut probed = false;
    loop {
        let (mut socket, _) = tokio::select! {
            result = child.wait() => {assert_eq!(result.unwrap().code(),Some(1));break;},
            conn = listener.accept() => conn.unwrap(),
        };
        let mut buf = [0; 1024];
        let n = socket.peek(&mut buf).await.unwrap();
        let request = String::from_utf8_lossy(&buf[..n]);
        let path = request.split_whitespace().nth(1).unwrap();
        if path.starts_with("/devtools/") {
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(Ok(tokio_tungstenite::tungstenite::Message::Text(msg))) = ws.next().await
            {
                let req: Value = serde_json::from_str(&msg).unwrap();
                let url = &req["params"]["url"];
                let result = match req["method"].as_str().unwrap() {
                    "Target.createTarget" => {
                        let id = if url.as_str().unwrap().starts_with("about:blank#") {
                            "probe"
                        } else {
                            "login"
                        };
                        pages.insert(id.into(), url.clone());
                        json!({"targetId":id})
                    }
                    "Target.getTargetInfo" => {
                        json!({"targetInfo":{"type":"page","targetId":"probe","url":pages["probe"]}})
                    }
                    "Page.navigate" => {
                        pages.insert(path.rsplit('/').next().unwrap().into(), url.clone());
                        json!({})
                    }
                    "Runtime.evaluate" => {
                        probed = true;
                        json!({"result":{"value":{"authenticated":false}}})
                    }
                    _ => json!({}),
                };
                ws.send(json!({"id":req["id"],"result":result}).to_string().into())
                    .await
                    .unwrap();
            }
            continue;
        }
        use tokio::io::AsyncReadExt;
        socket.read_exact(&mut vec![0; n]).await.unwrap();
        let body = match path {
            "/json/version" => json!({"webSocketDebuggerUrl":format!("ws://{addr}/devtools/browser/mock")}),
            "/json/list" => Value::Array(pages.iter().map(|(id,url)|json!({"type":"page","id":id,"url":url,"webSocketDebuggerUrl":format!("ws://{addr}/devtools/page/{id}")})).collect()),
            _ => {pages.remove(path.rsplit('/').next().unwrap());json!({})},
        }.to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
    assert!(probed && !pages.contains_key("probe"));
    assert_eq!(pages["blank"], "about:blank");
    assert!(!home.path().join("lease").exists());
    assert!(
        pages.values().any(|url| url
            .as_str()
            .unwrap()
            .starts_with("https://accounts.google.com/")),
        "{pages:?}"
    );
}
