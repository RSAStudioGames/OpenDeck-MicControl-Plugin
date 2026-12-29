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

const DEFAULT_SOURCE: &str = "@DEFAULT_SOURCE@";

#[derive(Default)]
struct Key {
    source: String,
    previous: Option<bool>,
}

struct Input {
    name: String,
    label: String,
    muted: bool,
}

async fn inputs() -> io::Result<Vec<Input>> {
    let output = run(&["-f", "json", "list", "sources"]).await?;
    let sources: Vec<Value> = serde_json::from_str(&output)?;
    Ok(sources
        .iter()
        .filter_map(|s| {
            let name = s["name"].as_str()?;
            if name.ends_with(".monitor") || s["properties"]["device.class"] == "monitor" {
                return None;
            }
            Some(Input {
                name: name.to_owned(),
                label: s["description"].as_str().unwrap_or(name).to_owned(),
                muted: s["mute"].as_bool()?,
            })
        })
        .collect())
}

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
    match run(&["get-source-mute", DEFAULT_SOURCE]).await?.as_str() {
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
    let mut keys = HashMap::<String, Key>::new();
    let mut inspector: Option<String> = None;
    let mut last_list = None;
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
                        let source = settings["source"].as_str().unwrap_or_default();
                        let key = keys.entry(context.to_owned()).or_default();
                        if event["event"] == "didReceiveSettings" && source == key.source { continue; }
                        key.source = source.to_owned();
                        key.previous = None;
                    }
                    Some("sendToPlugin") if event["payload"]["request"] == "devices" => {
                        inspector = Some(context.to_owned());
                        last_list = None;
                    }
                    Some("propertyInspectorDidDisappear") | Some("willDisappear") => {
                        if inspector.as_deref() == Some(context) { inspector = None; }
                        if event["event"] == "willDisappear" { keys.remove(context); }
                        continue;
                    }
                    Some("keyDown") => {
                        let Some(key) = keys.get_mut(context) else { continue };
                        let target = if key.source.is_empty() { DEFAULT_SOURCE } else { &key.source };
                        key.previous = None;
                        if let Err(error) = run(&["set-source-mute", target, "toggle"]).await {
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
        let devices = if inspector.is_some() || keys.values().any(|key| !key.source.is_empty()) {
            match inputs().await {
                Ok(devices) => devices,
                Err(error) => {
                    eprintln!("Cannot list microphones: {error}");
                    retry = true;
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        if let Some(context) = &inspector {
            let list: Vec<_> = devices
                .iter()
                .map(|d| json!({"name":d.name,"label":d.label}))
                .collect();
            if last_list.as_ref() != Some(&list) {
                let update = json!({"event":"sendToPropertyInspector", "action":"local.miccontrol.toggle",
                    "context":context, "payload":{"devices":list}});
                socket.send(Message::text(update.to_string())).await?;
                last_list = Some(list);
            }
        }
        let default_state = if keys.values().any(|key| key.source.is_empty()) {
            match muted().await {
                Ok(state) => Some(state),
                Err(error) => {
                    eprintln!("Cannot read default microphone: {error}");
                    retry = true;
                    None
                }
            }
        } else {
            None
        };
        for (context, key) in &mut keys {
            let state = if key.source.is_empty() {
                default_state
            } else {
                devices
                    .iter()
                    .find(|d| d.name == key.source)
                    .map(|d| d.muted)
            };
            // Keep the last icon while disconnected. Force a refresh on reconnect.
            let Some(state) = state else {
                key.previous = None;
                continue;
            };
            if key.previous == Some(state) {
                continue;
            }
            let update = json!({
                "event": "setState", "context": context,
                "payload": {"state": u8::from(state)}
            });
            socket.send(Message::text(update.to_string())).await?;
            key.previous = Some(state);
        }
    }
    Ok(())
}
