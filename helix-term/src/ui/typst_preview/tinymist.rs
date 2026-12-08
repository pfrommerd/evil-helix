use std::{
    hash::{BuildHasher, RandomState},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{anyhow, ensure, Context, Result};
use helix_core::{syntax::config::LanguageServerFeature, Rope};
use helix_lsp::{lsp, Client};
use helix_view::Document;
use serde::Deserialize;
use serde_json::json;

const EXPORT: &str = "tinymist.exportSvg";

pub(super) fn server(doc: &Document) -> Result<&Client> {
    let client = doc
        .language_servers_with_feature(LanguageServerFeature::WorkspaceCommand)
        .find(|ls| {
            ls.capabilities()
                .execute_command_provider
                .as_ref()
                .is_some_and(|p| p.commands.iter().any(|c| c == EXPORT))
        })
        .context("No Tinymist attached; install tinymist on PATH and enable the Typst LSP")?;
    // Older Tinymist versions advertise the same command but ignore write:false
    // and export into the user's project instead.
    let version = client
        .server_info()
        .and_then(|i| i.version.as_deref())
        .unwrap_or("");
    let mut v = version.split('.').take(2).map(|s| s.parse::<u32>().ok());
    ensure!(
        matches!(
            (v.next().flatten(), v.next().flatten()),
            (Some(1..), _) | (Some(0), Some(14..))
        ),
        "In-memory preview requires Tinymist 0.14 or newer (server reports {version:?})"
    );
    Ok(client)
}

pub(super) struct Source {
    pub client: Arc<Client>,
    pub path: PathBuf,
    pub ink: Option<[u8; 3]>,
    pub paper: Option<u32>,
    wrapper: Option<(PathBuf, lsp::Url)>,
    version: i32,
}

fn wrapper_text(path: &Path, ink: Option<[u8; 3]>, paper: Option<u32>) -> Result<String> {
    use std::fmt::Write;
    let filename = path
        .file_name()
        .and_then(|p| p.to_str())
        .context("Invalid Typst filename")?;
    let include = serde_json::to_string(&format!("./{filename}"))?;
    let mut text = String::new();
    if let Some(w) = paper {
        writeln!(text, "#set page(width: {w}pt, height: auto, margin: 0.6em)")?;
    }
    if let Some([r, g, b]) = ink {
        writeln!(
            text,
            "#set page(fill: none)\n#set text(fill: rgb(\"{r:02x}{g:02x}{b:02x}\"))"
        )?;
    }
    write!(text, "#include {include}")?;
    Ok(text)
}

impl Source {
    pub fn new(
        client: Arc<Client>,
        path: &Path,
        ink: Option<[u8; 3]>,
        paper: Option<u32>,
    ) -> Result<Self> {
        let wrapper = if ink.is_some() || paper.is_some() {
            // A virtual sibling can include the real document by name. Its
            // unsaved edits, relative imports, and diagnostic locations remain
            // those of the actual buffer. No didChange is sent for user files.
            let id = RandomState::new().hash_one(());
            let wrapper = path.with_file_name(format!(".hx-preview-{id:016x}.typ"));
            let uri =
                lsp::Url::from_file_path(&wrapper).map_err(|_| anyhow!("Invalid preview URI"))?;
            let text = wrapper_text(path, ink, paper)?;
            client.text_document_did_open(uri.clone(), 1, &Rope::from(text), "typst".into());
            Some((wrapper, uri))
        } else {
            None
        };
        Ok(Self {
            client,
            path: path.to_owned(),
            ink,
            paper,
            wrapper,
            version: 1,
        })
    }

    pub fn export_path(&self) -> &Path {
        self.wrapper.as_ref().map_or(&self.path, |(path, _)| path)
    }

    /// Keep the preview compiler and its source map alive across reflows.
    pub fn restyle(&mut self, ink: Option<[u8; 3]>, paper: Option<u32>) -> Result<bool> {
        let Some((_, uri)) = &self.wrapper else {
            return Ok(false);
        };
        if ink.is_none() && paper.is_none() {
            return Ok(false);
        }
        let text = wrapper_text(&self.path, ink, paper)?;
        self.version += 1;
        self.client
            .notify::<lsp::notification::DidChangeTextDocument>(lsp::DidChangeTextDocumentParams {
                text_document: lsp::VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: self.version,
                },
                content_changes: vec![lsp::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text,
                }],
            });
        self.ink = ink;
        self.paper = paper;
        Ok(true)
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some((_, uri)) = self.wrapper.take() {
            self.client
                .text_document_did_close(lsp::TextDocumentIdentifier { uri });
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Export {
    Paged { items: Vec<Page> },
    Single { data: String },
}

#[derive(Deserialize)]
struct Page {
    page: usize,
    data: String,
}

pub(super) async fn export(client: Arc<Client>, path: PathBuf) -> Result<Vec<String>> {
    let result = client
        .command(lsp::Command {
            title: String::new(),
            command: EXPORT.into(),
            arguments: Some(vec![
                json!(path),
                json!({"pageNumberTemplate": "{p}"}),
                json!({"write": false, "open": false}),
            ]),
        })
        .context("Tinymist does not support SVG export")?
        .await?
        .context("Tinymist produced no pages; check buffer diagnostics")?;
    match serde_json::from_value(result).context("Invalid in-memory SVG response from Tinymist")? {
        Export::Single { data } => Ok(vec![data]),
        Export::Paged { mut items } => {
            ensure!(!items.is_empty(), "Tinymist produced no pages");
            items.sort_unstable_by_key(|p| p.page);
            Ok(items.into_iter().map(|p| p.data).collect())
        }
    }
}
