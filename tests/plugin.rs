use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};
use tokio::{net::TcpListener, process::Command, time::timeout};
use tokio_tungstenite::{accept_async, tungstenite::Message};

#[tokio::test]
async fn sync_default_mic() {
    timeout(Duration::from_secs(5), exercise_plugin())
        .await
        .unwrap();
}

async fn exercise_plugin() {
    let dir = fs::canonicalize("target")
        .unwrap()
        .join(format!("mock-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let mock = dir.join("pactl");
    fs::write(
        &mock,
        r#"#!/bin/sh
set -eu
if [ "$1" = subscribe ]; then
    while read -r event; do echo "Event 'change' on $event #1"; done < events
    exit
fi
[ "$2" = '@DEFAULT_SOURCE@' ]
case "$1" in
    get-source-mute) echo "Mute: $(cat mute)" ;;
    set-source-mute)
        [ "$3" = toggle ]
        if [ "$(cat mute)" = yes ]; then echo no > mute; else echo yes > mute; fi ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&mock, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("mute"), "yes").unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(dir.join("events"))
            .status()
            .unwrap()
            .success()
    );
    let events = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("events"))
        .unwrap();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_miccontrol"))
        .current_dir(&dir)
        .env("PATH", format!("{}:/usr/bin", dir.display()))
        .args([
            "-port",
            &server.local_addr().unwrap().port().to_string(),
            "-registerEvent",
            "registerPlugin",
            "-pluginUUID",
            "local.miccontrol",
        ])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut ws = accept_async(server.accept().await.unwrap().0)
        .await
        .unwrap();
    let mut events = events;
    use std::io::Write;
    macro_rules! receive {
        () => {
            serde_json::from_str::<Value>(ws.next().await.unwrap().unwrap().to_text().unwrap())
                .unwrap()
        };
    }
    assert_eq!(
        receive!(),
        json!({"event":"registerPlugin","uuid":"local.miccontrol"})
    );
    for (event, state) in [
        ("willAppear", 1),
        ("keyDown", 0),
        ("source", 1),
        ("server", 0),
        ("keyDown", 1),
    ] {
        match event {
            "source" | "server" => {
                fs::write(dir.join("mute"), if state == 1 { "yes" } else { "no" }).unwrap();
                writeln!(events, "{event}").unwrap();
            }
            _ => ws
                .send(Message::text(
                    json!({"event":event,"context":"key"}).to_string(),
                ))
                .await
                .unwrap(),
        }
        assert_eq!(
            receive!(),
            json!({"event":"setState","context":"key","payload":{"state":state}})
        );
    }
    ws.close(None).await.unwrap();
    assert!(child.wait().await.unwrap().success());
    for file in ["events", "mute", "pactl"] {
        fs::remove_file(dir.join(file)).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}
