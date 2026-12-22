//! `library-share`: share documents from your library to a bog, keep them
//! in sync, and stop sharing them.
//!
//! ```text
//! export LIBRARY_BOG_URL=https://shelf-xxxx.bog.run
//! export LIBRARY_BOG_KEY=...          # from `flop bog keys create`
//! library-share status
//! library-share push --doc field-guide --doc tide-tables
//! library-share push --shelf "Field Guides"
//! library-share push --shared         # re-sync everything already shared
//! library-share remove --doc tide-tables
//! ```
//!
//! It reads the library's own stores, which are single-process: quit The
//! Library first. Nothing is embedded here; the vectors uploaded are the
//! ones the library computed when it indexed each document.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use library_bog::client::{Outcome, Remote, check_models, sync};
use library_core::meta::Ctx;

#[derive(Parser)]
#[command(about = "Share documents from The Library to a bog")]
struct Cli {
    /// The bog's URL.
    #[arg(long, env = "LIBRARY_BOG_URL")]
    bog: String,
    /// The library's data directory (the app's support folder, or a dev
    /// build's `data/`).
    #[arg(long, env = "LIBRARY_DATA", default_value_os_t = default_data())]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// What the bog holds, and whether each document matches the library.
    Status,
    /// Share documents, or bring shared ones up to date.
    Push {
        /// A document id (repeatable).
        #[arg(long = "doc")]
        docs: Vec<String>,
        /// Every document on a shelf (collection), by name.
        #[arg(long)]
        shelf: Option<String>,
        /// Every document the bog already holds.
        #[arg(long)]
        shared: bool,
        /// Say what would be uploaded, and upload nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop sharing documents. The library itself is not touched.
    Remove {
        #[arg(long = "doc", required = true)]
        docs: Vec<String>,
    },
}

fn default_data() -> PathBuf {
    let app = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/Application Support/dev.thelibrary"));
    match app {
        Some(p) if p.join("library.db").exists() => p,
        _ => PathBuf::from("data"),
    }
}

fn open_library(data: &std::path::Path) -> Result<(library_core::Library, Ctx)> {
    if !data.join("library.db").exists() {
        bail!(
            "no library at {} (pass --data, or LIBRARY_DATA)",
            data.display()
        );
    }
    let lib = match library_core::try_open(data.join("library.db")) {
        Ok(lib) => lib,
        Err(fjall::Error::Locked) => {
            bail!(
                "the library is open in another process: quit The Library (or library-server) and run this again"
            )
        }
        Err(e) => return Err(e).context("open the library"),
    };
    let ctx = Ctx::open(data).context("open meta.db")?;
    Ok((lib, ctx))
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // never on the command line, where shells keep history
    let key = std::env::var("LIBRARY_BOG_KEY")
        .ok()
        .filter(|k| !k.is_empty());
    let remote = Remote::new(&cli.bog, key);

    match cli.cmd {
        Cmd::Status => {
            let (lib, ctx) = open_library(&cli.data)?;
            check_models(&remote, &ctx)?;
            let shared = remote.docs()?.docs;
            if shared.is_empty() {
                println!("nothing shared yet");
            }
            let ids: Vec<String> = shared.iter().map(|d| d.id.clone()).collect();
            let plan = sync(&remote, &lib, &ctx, &ids, true)?;
            for d in shared {
                let state = match plan.get(&d.id) {
                    Some(Outcome::InSync) => "in sync",
                    Some(Outcome::WouldShare { .. }) => "changed locally: push to update",
                    Some(Outcome::NotInLibrary) => "not in this library",
                    _ => "?",
                };
                println!(
                    "{}  {} passages  {}  ({})",
                    d.id, d.passages, d.title, state
                );
            }
        }
        Cmd::Push {
            mut docs,
            shelf,
            shared,
            dry_run,
        } => {
            let (lib, ctx) = open_library(&cli.data)?;
            if let Some(name) = shelf {
                match library_core::tools::resolve_collection(&ctx, &name) {
                    Ok(Some(members)) => docs.extend(members),
                    Ok(None) => {}
                    Err(e) => bail!("{}", e["error"].as_str().unwrap_or("no such shelf")),
                }
            }
            if shared {
                docs.extend(remote.docs()?.docs.into_iter().map(|d| d.id));
            }
            docs.sort();
            docs.dedup();
            if docs.is_empty() {
                bail!("nothing to push: name --doc, --shelf or --shared");
            }
            for (doc, outcome) in sync(&remote, &lib, &ctx, &docs, dry_run)? {
                match outcome {
                    Outcome::Shared(s) => println!(
                        "{doc}: shared {} passages ({} removed), version {}",
                        s.passages, s.removed, s.version
                    ),
                    Outcome::InSync => println!("{doc}: already in sync"),
                    Outcome::WouldShare { passages } => {
                        println!("{doc}: would share {passages} passages")
                    }
                    Outcome::NotInLibrary => println!("{doc}: not in this library, skipped"),
                }
            }
        }
        Cmd::Remove { docs } => {
            for doc in docs {
                if remote.remove(&doc)? {
                    println!("{doc}: no longer shared");
                } else {
                    println!("{doc}: was not shared");
                }
            }
        }
    }
    Ok(())
}
