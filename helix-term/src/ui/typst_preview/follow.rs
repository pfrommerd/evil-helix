//! Tinymist's source-to-output map is exposed by its preview service, not
//! by the SVG export command. Use a dedicated non-primary session on the
//! *same virtual entry* so its coordinates match the reflowed pages.
use anyhow::{Context, Result};
use futures_util::{SinkExt, StreamExt};
use helix_lsp::{lsp, Client};
use serde_json::{json, Value};
use std::{
    hash::{BuildHasher, RandomState},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, PartialEq)]
pub(super) struct Cursor {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

pub(super) struct Follow {
    requests: watch::Sender<Option<(u64, Cursor)>>,
    results: watch::Receiver<Option<(u64, usize, f32)>>,
    cursor: Option<Cursor>,
    generation: u64,
    clicks: tokio::sync::mpsc::Sender<String>,
}

impl Follow {
    pub fn new(client: Arc<Client>, entry: PathBuf) -> Self {
        let (requests, rx) = watch::channel(None);
        let (tx, results) = watch::channel(None);
        let (clicks, click_rx) = tokio::sync::mpsc::channel(8);
        tokio::spawn(async move {
            if let Err(err) = serve(client, entry, rx, tx, click_rx).await {
                log::warn!("Tinymist preview cursor sync: {err:#}");
                helix_event::request_redraw();
            }
        });
        Self {
            requests,
            results,
            cursor: None,
            generation: 0,
            clicks,
        }
    }

    pub fn update(&mut self, cursor: Option<Cursor>, force: bool) {
        if force || self.cursor != cursor {
            self.cursor = cursor;
            self.generation += 1;
            self.requests
                .send_replace(self.cursor.clone().map(|c| (self.generation, c)));
        }
    }

    pub fn available(&self) -> bool {
        !self.clicks.is_closed()
    }

    pub fn browse(&mut self) {
        // Ignore any outstanding jump; do not re-center until the cursor moves.
        self.generation += 1;
        self.requests.send_replace(None);
    }
    pub fn take(&mut self) -> Option<(usize, f32)> {
        if !self.results.has_changed().unwrap_or(false) {
            return None;
        }
        (*self.results.borrow_and_update())
            .and_then(|(g, p, y)| (g == self.generation).then_some((p, y)))
    }
    pub fn click(&self, page: usize, (x, y): (f32, f32)) {
        let point = json!({"page_no":page+1,"x":x,"y":y});
        log::debug!("Typst preview source lookup: {point}");
        let _ = self.clicks.try_send(format!("src-point {point}"));
    }
}

async fn command(client: &Client, name: &str, args: Vec<Value>) -> Result<Value> {
    Ok(client
        .command(lsp::Command {
            title: String::new(),
            command: name.into(),
            arguments: Some(args),
        })
        .context("Server does not support preview commands")?
        .await?
        .unwrap_or_default())
}

fn jump(bytes: &[u8]) -> Option<(usize, f32)> {
    let positions = std::str::from_utf8(bytes.strip_prefix(b"jump,")?).ok()?;
    let mut coords = positions.split(',').next()?.split_whitespace();
    let page = coords.next()?.parse::<usize>().ok()?.checked_sub(1)?;
    let _x = coords.next()?;
    let y = coords.next()?.parse::<f32>().ok()?;
    y.is_finite().then_some((page, y))
}

async fn serve(
    client: Arc<Client>,
    entry: PathBuf,
    mut rx: watch::Receiver<Option<(u64, Cursor)>>,
    tx: watch::Sender<Option<(u64, usize, f32)>>,
    mut clicks: tokio::sync::mpsc::Receiver<String>,
) -> Result<()> {
    let id = format!("hx-{:016x}", RandomState::new().hash_one(()));
    let result = command(
        &client,
        "tinymist.doStartPreview",
        vec![json!([
            "--no-open",
            "--not-primary",
            "--data-plane-host=127.0.0.1:0",
            "--control-plane-host=127.0.0.1:0",
            format!("--task-id={id}"),
            entry
        ])],
    )
    .await?;
    // Even if the pane closes during startup, release precisely this task.
    let session = async {
        let port = result["dataPlanePort"]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .context("Missing preview port")?;
        let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/")).await?;
        let (mut sink, ws) = ws.split();
        let send_clicks = async {
            while let Some(msg) = clicks.recv().await {
                sink.send(Message::text(msg)).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            r = send_clicks => r,
            r = resolve(&client, &id, ws, &mut rx, tx) => r,
        }
    }
    .await;
    let _ = command(&client, "tinymist.doKillPreview", vec![json!(id)]).await;
    session
}

async fn resolve(
    client: &Client,
    id: &str,
    mut ws: impl futures_util::Stream<
            Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>,
        > + Unpin,
    rx: &mut watch::Receiver<Option<(u64, Cursor)>>,
    tx: watch::Sender<Option<(u64, usize, f32)>>,
) -> Result<()> {
    loop {
        tokio::select! {
            changed = rx.changed() => if changed.is_err() { return Ok(()) },
            // Drain incremental preview frames even when the cursor is idle.
            msg = ws.next() => { if msg.transpose()?.is_none() {return Ok(())} continue },
        }
        let Some((generation, cursor)) = rx.borrow_and_update().clone() else {
            continue;
        };
        // The first compilation may not have finished yet. Non-rendered code
        // may not have a position at all, so bound both the wait and retries.
        for _ in 0..3 {
            if rx.has_changed().unwrap_or(true) {
                break;
            }
            let req = json!({"event":"panelScrollTo","filepath":cursor.path,"line":cursor.line,"character":cursor.column});
            command(client, "tinymist.scrollPreview", vec![json!(id), req]).await?;
            let answer = tokio::time::timeout(Duration::from_millis(220), async {
                while let Some(msg) = ws.next().await {
                    if let Message::Binary(bytes) = msg? {
                        if let Some(pos) = jump(&bytes) {
                            return Ok(Some(pos));
                        }
                    }
                }
                Ok::<_, anyhow::Error>(None)
            })
            .await;
            if let Ok(answer) = answer {
                let Some((page, y)) = answer? else {
                    return Ok(());
                };
                if !rx.has_changed().unwrap_or(true) {
                    tx.send_replace(Some((generation, page, y)));
                    helix_event::request_redraw();
                }
                break;
            }
        }
    }
}
