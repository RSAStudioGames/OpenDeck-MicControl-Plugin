mod appearance;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{collections::HashMap, env, io, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const SOURCE: &str = "@DEFAULT_SOURCE@";

fn pactl() -> Command {
    let mut command = Command::new("pactl");
    command.env("LC_ALL", "C").kill_on_drop(true);
    command
}

async fn run(args: &[&str]) -> io::Result<String> {
    let output = timeout(Duration::from_secs(2), pactl().args(args).output()).await??;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

async fn muted() -> io::Result<bool> {
    match run(&["get-source-mute", SOURCE]).await?.as_str() {
        "Mute: yes" => Ok(true),
        "Mute: no" => Ok(false),
        other => Err(io::Error::other(format!(
            "Unexpected mute response: {other}"
        ))),
    }
}

// A server event can mean the default input changed. Always query the current default.
async fn subscribe(changes: &mpsc::Sender<()>) -> io::Result<()> {
    let mut child = pactl().arg("subscribe").stdout(Stdio::piped()).spawn()?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let _ = changes.try_send(());
    while let Some(line) = lines.next_line().await? {
        if line.contains(" on source #") || line.contains(" on server #") {
            // One pending read covers a burst of audio events.
            let _ = changes.try_send(());
        }
    }
    child.wait().await?;
    Ok(())
}

async fn watch(changes: mpsc::Sender<()>) {
    loop {
        if let Err(error) = subscribe(&changes).await {
            eprintln!("Audio subscription failed: {error}");
        }
        sleep(Duration::from_secs(1)).await;
    }
}

fn argument(name: &str) -> io::Result<String> {
    env::args()
        .skip_while(|arg| arg != name)
        .nth(1)
        .ok_or_else(|| io::Error::other(format!("Missing {name}")))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = argument("-port")?.parse()?;
    let registration = json!({
        "event": argument("-registerEvent")?,
        "uuid": argument("-pluginUUID")?
    });
    let (mut socket, _) = connect_async(format!("ws://127.0.0.1:{port}")).await?;
    socket.send(Message::text(registration.to_string())).await?;

    let (tx, mut changes) = mpsc::channel(1);
    tokio::spawn(watch(tx));
    let mut keys = HashMap::<String, Option<bool>>::new();
    let mut retry = false;
    loop {
        tokio::select! {
            message = socket.next() => {
                let Some(message) = message else { break };
                let text = match message? {
                    Message::Text(text) => text,
                    Message::Close(_) => break,
                    _ => continue,
                };
                let event: Value = serde_json::from_str(&text)?;
                let Some(context) = event["context"].as_str() else { continue };
                match event["event"].as_str() {
                    Some("willAppear" | "didReceiveSettings") => {
                        let settings = &event["payload"]["settings"];
                        for state in [0, 1] {
                            let image = appearance::image(settings, state == 1)?;
                            let update = json!({"event":"setImage","context":context,
                                "payload":{"state":state,"image":image,"target":0}});
                            socket.send(Message::text(update.to_string())).await?;
                        }
                        if event["event"] == "didReceiveSettings" { continue; }
                        keys.insert(context.to_owned(), None);
                    }
                    Some("willDisappear") => { keys.remove(context); continue; }
                    Some("keyDown") => {
                        keys.insert(context.to_owned(), None);
                        if let Err(error) = run(&["set-source-mute", SOURCE, "toggle"]).await {
                            eprintln!("Toggle failed: {error}");
                        }
                    }
                    _ => continue,
                }
            }
            _ = changes.recv() => {}
            _ = sleep(Duration::from_secs(1)), if retry => {}
        }
        retry = false;
        if keys.is_empty() {
            continue;
        }
        let state = match muted().await {
            Ok(state) => state,
            Err(error) => {
                eprintln!("Cannot read microphone mute state: {error}");
                retry = true;
                continue;
            }
        };
        for (context, previous) in &mut keys {
            if *previous == Some(state) {
                continue;
            }
            let update = json!({
                "event": "setState", "context": context,
                "payload": {"state": u8::from(state)}
            });
            socket.send(Message::text(update.to_string())).await?;
            *previous = Some(state);
        }
    }
    Ok(())
}
