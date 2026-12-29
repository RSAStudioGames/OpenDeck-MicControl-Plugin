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
if [ "$1" = "-f" ]; then
    [ "$*" = "-f json list sources" ]
    printf '[{"name":"sink.monitor","mute":false}'
    if [ -f usb ]; then
        printf ',{"name":"usb","description":"Desk Mic","mute":%s}' "$(cat usb)"
    fi
    echo ']'
    exit
fi
if [ "$2" = usb ]; then
    [ "$1" = set-source-mute ] && [ "$3" = toggle ] && [ -f usb ] || exit 1
    if [ "$(cat usb)" = true ]; then echo false > usb; else echo true > usb; fi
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
        if event == "willAppear" {
            for state in 0..=1 {
                let msg = receive!();
                assert_eq!(msg["event"], "setImage");
                assert_eq!(msg["payload"]["state"], state);
            }
        }
        assert_eq!(
            receive!(),
            json!({"event":"setState","context":"key","payload":{"state":state}})
        );
    }
    let settings = json!({
        "style":"filled","theme":"custom",
        "mutedIcon":"#ff0055","mutedBackground":"#112233",
        "unmutedIcon":"#11ff55","unmutedBackground":"#445566"
    });
    ws.send(Message::text(
        json!({"event":"didReceiveSettings","context":"key",
        "payload":{"settings":settings}})
        .to_string(),
    ))
    .await
    .unwrap();
    for (state, fg, bg) in [
        (0, [17, 255, 85], [68, 85, 102]),
        (1, [255, 0, 85], [17, 34, 51]),
    ] {
        use base64::prelude::*;
        let msg = receive!();
        assert_eq!(msg["event"], "setImage");
        assert_eq!(msg["context"], "key");
        assert_eq!(msg["payload"]["state"], state);
        let uri = msg["payload"]["image"].as_str().unwrap();
        let bytes = BASE64_STANDARD
            .decode(uri.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
        decoder.next_frame(&mut pixels).unwrap();
        assert!(pixels.as_chunks::<3>().0.contains(&fg));
        assert!(pixels.as_chunks::<3>().0.contains(&bg));
    }
    assert_eq!(fs::read_to_string(dir.join("mute")).unwrap().trim(), "yes");
    macro_rules! send {
        ($event:expr, $payload:expr) => {
            ws.send(Message::text(json!({"event":$event,"context":"second","payload":$payload}).to_string())).await.unwrap()
        };
    }
    let usb = dir.join("usb");
    fs::write(&usb, "false").unwrap();
    let request = json!({"request":"devices"});
    send!("sendToPlugin", request);
    let devices = json!([{"name":"usb","label":"Desk Mic"}]);
    assert_eq!(receive!()["payload"]["devices"], devices);
    send!("willAppear", json!({"settings":{"source":"usb"}}));
    for _ in 0..2 {
        assert_eq!(receive!()["event"], "setImage");
    }
    assert_eq!(
        receive!(),
        json!({"event":"setState","context":"second","payload":{"state":0}})
    );
    send!("keyDown", json!({}));
    assert_eq!(receive!()["payload"]["state"], 1);
    assert_eq!(fs::read_to_string(&usb).unwrap().trim(), "true");
    fs::remove_file(&usb).unwrap();
    writeln!(events, "source").unwrap();
    assert_eq!(receive!()["payload"]["devices"], json!([]));
    send!("keyDown", json!({}));
    send!("sendToPlugin", request);
    assert_eq!(receive!()["payload"]["devices"], json!([]));
    assert_eq!(fs::read_to_string(dir.join("mute")).unwrap().trim(), "yes");
    fs::write(&usb, "false").unwrap();
    writeln!(events, "source").unwrap();
    assert_eq!(receive!()["payload"]["devices"], devices);
    assert_eq!(
        receive!(),
        json!({"event":"setState","context":"second","payload":{"state":0}})
    );
    send!("didReceiveSettings", json!({"settings":{"source":""}}));
    for _ in 0..2 {
        assert_eq!(receive!()["event"], "setImage");
    }
    assert_eq!(receive!()["payload"]["state"], 1);
    fs::remove_file(usb).unwrap();
    ws.close(None).await.unwrap();
    assert!(child.wait().await.unwrap().success());
    for file in ["events", "mute", "pactl"] {
        fs::remove_file(dir.join(file)).unwrap();
    }
    fs::remove_dir(dir).unwrap();
}
